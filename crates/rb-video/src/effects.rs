//! Ефекти фону: розмиття, видалення, заміна. Аналог Background Blur / Removal /
//! Replacement з NVIDIA Broadcast.
//!
//! Потік ефектів бере найсвіжіший кадр з камери, проганяє RVM на GPU, змішує
//! передній план із новим фоном і публікує результат (для прев'ю і віртуальної камери).
//!
//! Розмиття робиться на зменшеній у 4 рази копії кадру (3 проходи box blur ≈ гаусове),
//! потім білінійно збільшується — дешево і дає м'яке «оптичне» боке.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use log::{error, info, warn};
use rayon::prelude::*;
use rb_core::{AtomicF32, Frame, FrameSlot};
use rb_infer::Device;

use crate::matting::Matting;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BgMode {
    Off = 0,
    Blur = 1,
    Remove = 2,
    Replace = 3,
}

impl BgMode {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Blur,
            2 => Self::Remove,
            3 => Self::Replace,
            _ => Self::Off,
        }
    }
}

/// Налаштування, що змінюються «на льоту» з UI.
pub struct EffectSettings {
    mode: AtomicU8,
    /// Сила розмиття 0..1.
    pub blur: AtomicF32,
    /// Колір фону для режиму Remove (RGB).
    pub remove_color: Mutex<[u8; 3]>,
    /// Зображення для Replace (BGRA, будь-якого розміру — масштабується).
    pub replace_image: Mutex<Option<Arc<Frame>>>,
    /// Пом'якшення краю маски 0..1 (прибирає «ореол»).
    pub edge_soften: AtomicF32,
    /// Дільник роздільності для нейромережі: 1 = повний кадр (якість), 2 = швидше.
    pub infer_scale: AtomicU8,
    /// Пауза: результат ніхто не дивиться (вікно сховане, камеру не відкрито) — не навантажуємо GPU/CPU.
    pub paused: AtomicBool,
}

impl Default for EffectSettings {
    fn default() -> Self {
        Self {
            mode: AtomicU8::new(BgMode::Blur as u8),
            blur: AtomicF32::new(0.6),
            remove_color: Mutex::new([24, 24, 24]),
            replace_image: Mutex::new(None),
            edge_soften: AtomicF32::new(0.3),
            infer_scale: AtomicU8::new(
                std::env::var("RB_INFER_SCALE").ok().and_then(|v| v.parse().ok()).unwrap_or(1),
            ),
            paused: AtomicBool::new(false),
        }
    }
}

impl EffectSettings {
    pub fn mode(&self) -> BgMode {
        BgMode::from_u8(self.mode.load(Ordering::Relaxed))
    }
    pub fn set_mode(&self, m: BgMode) {
        self.mode.store(m as u8, Ordering::Relaxed)
    }
}

#[derive(Default)]
pub struct EffectStats {
    /// Час нейромережі на кадр, мс.
    pub infer_ms: AtomicF32,
    /// Повний час обробки кадру, мс.
    pub total_ms: AtomicF32,
    pub fps: AtomicF32,
    pub device: Mutex<String>,
    /// Детальна розбивка часу останнього кадру (для діагностики).
    pub breakdown: Mutex<String>,
}

pub struct EffectsPipeline {
    pub output: Arc<FrameSlot>,
    pub settings: Arc<EffectSettings>,
    pub stats: Arc<EffectStats>,
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl EffectsPipeline {
    pub fn start(
        input: Arc<FrameSlot>,
        model: PathBuf,
        device: Device,
        settings: Arc<EffectSettings>,
    ) -> Result<Self> {
        Self::start_with_output(input, Arc::new(FrameSlot::default()), model, device, settings)
    }

    /// Те саме, але результат публікується у заданий слот (щоб він пережив перезапуск пайплайна).
    pub fn start_with_output(
        input: Arc<FrameSlot>,
        output: Arc<FrameSlot>,
        model: PathBuf,
        device: Device,
        settings: Arc<EffectSettings>,
    ) -> Result<Self> {
        let stats = Arc::new(EffectStats::default());
        let running = Arc::new(AtomicBool::new(true));
        // Спільний невеликий пул потоків: не забираємо всі ядра в гри.
        crate::init_thread_pool();
        let thread = {
            let (output, settings, stats, running) =
                (output.clone(), settings.clone(), stats.clone(), running.clone());
            std::thread::Builder::new().name("rb-effects".into()).spawn(move || {
                rb_core::lower_thread_priority();
                run(input, output, model, device, settings, stats, running)
            })?
        };
        Ok(Self { output, settings, stats, running, thread: Some(thread) })
    }
}

impl Drop for EffectsPipeline {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(
    input: Arc<FrameSlot>,
    output: Arc<FrameSlot>,
    model: PathBuf,
    device: Device,
    settings: Arc<EffectSettings>,
    stats: Arc<EffectStats>,
    running: Arc<AtomicBool>,
) {
    let mut matting = match Matting::load(&model, device) {
        Ok(m) => {
            *stats.device.lock().unwrap() = format!("{device:?}");
            m
        }
        Err(e) if device == Device::Gpu => {
            warn!("GPU недоступний ({e:#}), перемикаюсь на CPU");
            *stats.device.lock().unwrap() = "CPU (резерв)".into();
            match Matting::load(&model, Device::Cpu) {
                Ok(m) => m,
                Err(e) => return error!("модель не завантажилась: {e:#}"),
            }
        }
        Err(e) => return error!("модель не завантажилась: {e:#}"),
    };
    info!("RVM завантажено: {}", model.display());

    // Конвеєр із двох етапів: цей потік рахує нейромережу для кадру N+1, поки потік
    // композитора змішує кадр N. Пропускна здатність = max(етап), а не їх сума.
    let (tx, rx) = std::sync::mpsc::sync_channel::<Job>(1);
    let (ret_tx, ret_rx) = std::sync::mpsc::channel::<Vec<f32>>();
    let comp_thread = {
        let (output, settings, stats) = (output.clone(), settings.clone(), stats.clone());
        std::thread::Builder::new()
            .name("rb-compose".into())
            .spawn(move || {
                rb_core::lower_thread_priority();
                compose_loop(rx, ret_tx, output, settings, stats)
            })
            .expect("compose thread")
    };

    let mut seq = 0u64;
    let mut was_off = true;

    while running.load(Ordering::Relaxed) {
        let Some(frame) = input.wait_newer(seq, Duration::from_millis(500)) else { continue };
        seq = frame.seq;
        if settings.paused.load(Ordering::Relaxed) {
            was_off = true; // після паузи починаємо з чистої пам'яті мережі
            continue;
        }
        let t0 = Instant::now();
        let mode = settings.mode();

        if mode == BgMode::Off {
            // Без ефекту GPU не використовується взагалі.
            was_off = true;
            if tx.send(Job { frame, alpha: Vec::new(), mode, t0, timings: [0.0; 3] }).is_err() {
                break;
            }
            continue;
        }
        if was_off {
            matting.reset();
            was_off = false;
        }
        matting.scale = settings.infer_scale.load(Ordering::Relaxed).max(1) as u32;
        let s = matting.scale;
        matting.downsample = Matting::recommended_downsample(frame.width / s, frame.height / s);

        let mut alpha = ret_rx.try_recv().unwrap_or_default();
        let ti = Instant::now();
        if let Err(e) = matting.infer(&frame, &mut alpha) {
            error!("{e:#}");
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        stats.infer_ms.store(ti.elapsed().as_secs_f32() * 1000.0);
        if tx.send(Job { frame, alpha, mode, t0, timings: matting.timings }).is_err() {
            break;
        }
    }
    drop(tx);
    let _ = comp_thread.join();
}

struct Job {
    frame: Arc<Frame>,
    alpha: Vec<f32>,
    mode: BgMode,
    t0: Instant,
    timings: [f32; 3],
}

fn compose_loop(
    rx: std::sync::mpsc::Receiver<Job>,
    ret: std::sync::mpsc::Sender<Vec<f32>>,
    output: Arc<FrameSlot>,
    settings: Arc<EffectSettings>,
    stats: Arc<EffectStats>,
) {
    let mut comp = Compositor::default();
    let mut fps_t0 = Instant::now();
    let mut fps_n = 0u32;
    while let Ok(job) = rx.recv() {
        let tc = Instant::now();
        if job.mode == BgMode::Off {
            // Без ефекту — той самий кадр камери, без копіювання 8 MB.
            output.publish_arc(job.frame.clone());
        } else {
            let out = comp.compose(&job.frame, &job.alpha, job.mode, &settings);
            output.publish_arc(out);
            let t = job.timings;
            *stats.breakdown.lock().unwrap() = format!(
                "підготовка {:.1} | мережа {:.1} | виходи {:.1} | композит {:.1} мс",
                t[0],
                t[1],
                t[2],
                tc.elapsed().as_secs_f32() * 1000.0
            );
            // Повертаємо буфер маски для повторного використання (без алокацій 8 MB щокадру).
            let _ = ret.send(job.alpha);
        }
        stats.total_ms.store(job.t0.elapsed().as_secs_f32() * 1000.0);
        fps_n += 1;
        if fps_t0.elapsed() >= Duration::from_secs(1) {
            stats.fps.store(fps_n as f32 / fps_t0.elapsed().as_secs_f32());
            fps_n = 0;
            fps_t0 = Instant::now();
        }
    }
}

/// Змішування переднього плану з фоном. Буфери перевикористовуються між кадрами.
#[derive(Default)]
pub struct Compositor {
    small: Vec<f32>,
    tmp: Vec<f32>,
    replace_cache: Option<(u64, u32, u32, Vec<u8>)>,
    /// Вихідні кадри для повторного використання: свіжі 8 MB щокадру — це тисячі page fault-ів
    /// з обнуленням сторінок ядром (кілька мс CPU на кадр).
    pool: Vec<Arc<Frame>>,
}

const DOWN: usize = 4;

impl Compositor {
    /// Вільний буфер з пулу (його вже ніхто не читає) або новий.
    fn take_buffer(&mut self, f: &Frame) -> Arc<Frame> {
        let len = f.data.len();
        let free = self.pool.iter().rposition(|a| Arc::strong_count(a) == 1 && a.data.len() == len);
        let mut arc = match free {
            Some(i) => self.pool.swap_remove(i),
            None => {
                if self.pool.len() >= 4 {
                    self.pool.remove(0); // ще зайнятий кимось — просто забуваємо
                }
                Arc::new(Frame { data: vec![0u8; len], ..f.clone_meta() })
            }
        };
        let fr = Arc::get_mut(&mut arc).expect("буфер вільний");
        let data = std::mem::take(&mut fr.data);
        *fr = Frame { data, ..f.clone_meta() };
        arc
    }

    pub fn compose(&mut self, f: &Frame, alpha: &[f32], mode: BgMode, s: &EffectSettings) -> Arc<Frame> {
        let (w, h) = (f.width as usize, f.height as usize);
        // Пом'якшення краю рахується прямо в рядковому циклі змішування (без трьох окремих
        // проходів по кадру й проміжних буферів по 8 MB).
        let soften = s.edge_soften.load().clamp(0.0, 1.0);
        let mut arc = self.take_buffer(f);
        let out = &mut Arc::get_mut(&mut arc).expect("буфер вільний").data;

        match mode {
            BgMode::Blur => {
                let (sw, sh) = (w / DOWN, h / DOWN);
                self.downscale(f, sw, sh);
                // radius у пікселях зменшеної копії; 0..1 → 2..14 (≈ 8..56 px на повному кадрі)
                let r = (2.0 + s.blur.load().clamp(0.0, 1.0) * 12.0) as usize;
                for _ in 0..3 {
                    box_blur(&mut self.small, &mut self.tmp, sw, sh, r);
                }
                let small = &self.small;
                out.par_chunks_mut(w * 4).enumerate().for_each_init(
                    || (vec![[0u16; 3]; sw], vec![[0u8; 3]; w], RowBufs::new(w)),
                    |(vrow, brow, bufs), (y, row)| {
                        let src = &f.data[y * w * 4..(y + 1) * w * 4];
                        let a_row = bufs.weights(alpha, w, h, y, soften);
                        // Рядок повністю на людині — фон не потрібен.
                        if a_row.iter().all(|&a| a == 256) {
                            copy_opaque(row, src);
                            return;
                        }
                        // 1) вертикальна інтерполяція двох рядків маленького зображення (дешево: sw*3)
                        let fy = ((y as f32 + 0.5) / DOWN as f32 - 0.5).clamp(0.0, (sh - 1) as f32);
                        let y0 = fy as usize;
                        let y1 = (y0 + 1).min(sh - 1);
                        let ty = fy - y0 as f32;
                        let (r0, r1) = (&small[y0 * sw * 3..(y0 + 1) * sw * 3], &small[y1 * sw * 3..(y1 + 1) * sw * 3]);
                        for ((v, a), b) in vrow.as_flattened_mut().iter_mut().zip(r0).zip(r1) {
                            // SAFETY: інтерполяція значень 0..255, ×8 — у межах 0..=2040.
                            *v = unsafe { ((a + (b - a) * ty) * 8.0 + 0.5).to_int_unchecked::<i32>() } as u16;
                        }
                        // 2) горизонтальна інтерполяція у рядок фону, потім змішування без розгалужень
                        upscale4_row(vrow, brow);
                        blend_row::<3, 1>(row, src, a_row, brow);
                    },
                );
            }
            BgMode::Remove => {
                let [r, g, b] = *s.remove_color.lock().unwrap();
                let bg = [b, g, r];
                blend_rows::<3, 0>(out, f, alpha, w, h, soften, &[bg], 0);
            }
            BgMode::Replace => {
                let img = s.replace_image.lock().unwrap().clone();
                match img {
                    Some(img) => {
                        let bg = self.fit_replace(&img, w, h);
                        let (bg, _) = bg.as_chunks::<4>();
                        blend_rows::<4, 1>(out, f, alpha, w, h, soften, bg, w);
                    }
                    None => blend_rows::<3, 0>(out, f, alpha, w, h, soften, &[[24u8; 3]], 0),
                }
            }
            BgMode::Off => out.copy_from_slice(&f.data),
        }

        self.pool.push(arc.clone());
        arc
    }

    fn downscale(&mut self, f: &Frame, sw: usize, sh: usize) {
        let w = f.width as usize;
        self.small.resize(sw * sh * 3, 0.0);
        self.small.par_chunks_mut(sw * 3).enumerate().for_each(|(sy, row)| {
            let mut acc = vec![[0u32; 3]; sw];
            for dy in 0..DOWN {
                let line = &f.data[(sy * DOWN + dy) * w * 4..][..sw * DOWN * 4];
                for (a, block) in acc.iter_mut().zip(line.chunks_exact(DOWN * 4)) {
                    for p in block.chunks_exact(4) {
                        a[0] += p[0] as u32;
                        a[1] += p[1] as u32;
                        a[2] += p[2] as u32;
                    }
                }
            }
            let n = 1.0 / (DOWN * DOWN) as f32;
            for (o, a) in row.chunks_exact_mut(3).zip(&acc) {
                o[0] = a[0] as f32 * n;
                o[1] = a[1] as f32 * n;
                o[2] = a[2] as f32 * n;
            }
        });
    }

    /// Масштабує зображення фону «cover» під розмір кадру (кешується).
    fn fit_replace(&mut self, img: &Frame, w: usize, h: usize) -> &[u8] {
        let key = (img.seq, w as u32, h as u32);
        let hit = matches!(&self.replace_cache, Some((s, cw, ch, _)) if (*s, *cw, *ch) == key);
        if !hit {
            let (iw, ih) = (img.width as f32, img.height as f32);
            let scale = (w as f32 / iw).max(h as f32 / ih);
            let ox = (iw * scale - w as f32) / 2.0;
            let oy = (ih * scale - h as f32) / 2.0;
            let mut buf = vec![0u8; w * h * 4];
            buf.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
                let sy = (((y as f32 + oy) / scale) as usize).min(img.height as usize - 1);
                for x in 0..w {
                    let sx = (((x as f32 + ox) / scale) as usize).min(img.width as usize - 1);
                    let i = (sy * img.width as usize + sx) * 4;
                    row[x * 4..x * 4 + 4].copy_from_slice(&img.data[i..i + 4]);
                }
            });
            self.replace_cache = Some((key.0, key.1, key.2, buf));
        }
        &self.replace_cache.as_ref().unwrap().3
    }
}

/// 0..1 → 0..=256. Значення обмежене, тож дешеве перетворення без перевірок насичення.
#[inline(always)]
fn to_w(a: f32) -> u16 {
    let v = a.clamp(0.0, 1.0) * 256.0 + 0.5;
    // SAFETY: v у межах 0.5..256.5 і не NaN (clamp NaN → NaN тільки якщо a NaN; нижче замінюємо).
    if v.is_nan() { 0 } else { unsafe { v.to_int_unchecked::<i32>() as u16 } }
}

/// Буфери одного рядка маски.
struct RowBufs {
    col: Vec<f32>,
    w: Vec<u16>,
}

impl RowBufs {
    fn new(w: usize) -> Self {
        Self { col: vec![0.0; w], w: vec![0; w] }
    }

    /// Ваги маски рядка 0..=256 (256 = повністю людина). При `soften > 0` — пом'якшений край:
    /// розмиття 3×3 (з рядків y-1, y, y+1) + smoothstep, що прибирає напівпрозорий «ореол»
    /// навколо силуету, але зберігає волосся. Рахується на льоту для одного рядка.
    fn weights(&mut self, alpha: &[f32], w: usize, h: usize, y: usize, soften: f32) -> &[u16] {
        let row = &alpha[y * w..(y + 1) * w];
        if soften <= 0.01 {
            for (o, &a) in self.w.iter_mut().zip(row) {
                *o = to_w(a);
            }
            return &self.w;
        }
        let up = &alpha[y.saturating_sub(1) * w..][..w];
        let dn = &alpha[(y + 1).min(h - 1) * w..][..w];
        // Сума по вертикалі, потім по горизонталі (сепарабельно, без перевірок меж у циклі).
        for (((c, &u), &m), &d) in self.col.iter_mut().zip(up).zip(row).zip(dn) {
            *c = u + m + d;
        }
        let (lo, hi) = (0.04 * soften, 1.0 - 0.04 * soften);
        let inv = 1.0 / (hi - lo);
        let col = &self.col;
        let px = |x: usize, sum: f32| -> u16 {
            let b = row[x] + (sum * (1.0 / 9.0) - row[x]) * soften;
            let t = ((b - lo) * inv).clamp(0.0, 1.0);
            to_w(t * t * (3.0 - 2.0 * t))
        };
        self.w[0] = px(0, col[0] * 2.0 + col[1.min(w - 1)]);
        for x in 1..w - 1 {
            self.w[x] = px(x, col[x - 1] + col[x] + col[x + 1]);
        }
        if w > 1 {
            self.w[w - 1] = px(w - 1, col[w - 2] + col[w - 1] * 2.0);
        }
        &self.w
    }
}

/// Білінійне збільшення рядка фону в DOWN=4 рази (центри пікселів вирівняні як у
/// `(x + 0.5) / 4 - 0.5`). Ваги чотирьох вихідних пікселів сталі (3/8, 1/8 сусіда), тож
/// цілочисельно, без таблиць і gather. Вхід — значення ×8 (0..=2040).
fn upscale4_row(v: &[[u16; 3]], out: &mut [[u8; 3]]) {
    let sw = v.len();
    let w = out.len();
    let full = (w / 4).min(sw);
    for j in 0..full {
        let (l, c, r) = (v[j.saturating_sub(1)], v[j], v[(j + 1).min(sw - 1)]);
        let o = &mut out[j * 4..j * 4 + 4];
        for k in 0..3 {
            o[0][k] = ((l[k] * 3 + c[k] * 5 + 32) >> 6) as u8;
            o[1][k] = ((l[k] + c[k] * 7 + 32) >> 6) as u8;
            o[2][k] = ((r[k] + c[k] * 7 + 32) >> 6) as u8;
            o[3][k] = ((r[k] * 3 + c[k] * 5 + 32) >> 6) as u8;
        }
    }
    // Хвіст, якщо ширина не кратна 4.
    let last = v[sw - 1];
    for o in &mut out[full * 4..] {
        *o = last.map(|x| ((x + 4) >> 3) as u8);
    }
}

/// `bg[x * STEP]` — колір фону під пікселем x (STEP = 0: сталий колір, 1: рядок фону).
/// Фон передається зрізом, а не замиканням: так компілятор бачить, що він не перетинається
/// з виходом, і векторизує цикл (із замиканням — у 4–5 разів повільніше).
#[inline(always)]
fn blend_row<const N: usize, const STEP: usize>(row: &mut [u8], src: &[u8], a_row: &[u16], bg: &[[u8; N]]) {
    let (row, _) = row.as_chunks_mut::<4>();
    let (src, _) = src.as_chunks::<4>();
    let n = row.len().min(src.len()).min(a_row.len());
    let (row, src, a_row) = (&mut row[..n], &src[..n], &a_row[..n]);
    if STEP == 1 {
        assert!(bg.len() >= n);
    } else {
        assert!(!bg.is_empty());
    }
    for x in 0..n {
        let (b, s, a) = (bg[x * STEP], src[x], a_row[x]);
        let ia = 256 - a;
        // bg*(256-a) + s*a ≤ 255*256 + 128 — вміщається в u16 (16-бітні SIMD-множення).
        let mix = |c: usize| ((b[c] as u16 * ia + s[c] as u16 * a + 128) >> 8) as u8;
        row[x] = [mix(0), mix(1), mix(2), 255];
    }
}

#[inline]
fn copy_opaque(row: &mut [u8], src: &[u8]) {
    row.copy_from_slice(src);
    for o in row.chunks_exact_mut(4) {
        o[3] = 255;
    }
}

/// Змішування всього кадру; фон рядка y — `bg[y * bg_stride..]` (bg_stride = 0 для сталого кольору).
#[allow(clippy::too_many_arguments)]
fn blend_rows<const N: usize, const STEP: usize>(
    out: &mut [u8],
    f: &Frame,
    alpha: &[f32],
    w: usize,
    h: usize,
    soften: f32,
    bg: &[[u8; N]],
    bg_stride: usize,
) {
    out.par_chunks_mut(w * 4).enumerate().for_each_init(
        || RowBufs::new(w),
        |bufs, (y, row)| {
            let src = &f.data[y * w * 4..(y + 1) * w * 4];
            let a_row = bufs.weights(alpha, w, h, y, soften);
            blend_row::<N, STEP>(row, src, a_row, &bg[y * bg_stride..]);
        },
    );
}

/// Box blur для 3-канального зображення (горизонталь + вертикаль), ковзна сума — O(1) на піксель.
fn box_blur(img: &mut [f32], tmp: &mut Vec<f32>, w: usize, h: usize, r: usize) {
    tmp.resize(img.len(), 0.0);
    blur_pass::<3>(img, tmp, w, h, r, true);
    blur_pass::<3>(tmp, img, w, h, r, false);
}

/// Box blur для одноканальної маски.
#[cfg(test)]
fn box_blur_1(img: &mut [f32], tmp: &mut Vec<f32>, w: usize, h: usize, r: usize) {
    tmp.resize(img.len(), 0.0);
    blur_pass::<1>(img, tmp, w, h, r, true);
    blur_pass::<1>(tmp, img, w, h, r, false);
}

fn blur_pass<const C: usize>(src: &[f32], dst: &mut [f32], w: usize, h: usize, r: usize, horiz: bool) {
    let (len, lines) = if horiz { (w, h) } else { (h, w) };
    let norm = 1.0 / (2 * r + 1) as f32;
    let idx = move |line: usize, i: usize| if horiz { line * w + i } else { i * w + line };
    // Паралелимо по лініях; для вертикального проходу записи розкидані, тому пишемо через сирий вказівник.
    let dst_ptr = SendPtr(dst.as_mut_ptr());
    (0..lines).into_par_iter().for_each(|line| {
        let dst = dst_ptr;
        // Стартове вікно [-r, r]; за межами рядка повторюємо крайній піксель.
        let mut acc = [0f32; C];
        for k in 0..=2 * r {
            let j = (k as isize - r as isize).clamp(0, len as isize - 1) as usize;
            for c in 0..C {
                acc[c] += src[idx(line, j) * C + c];
            }
        }
        for i in 0..len {
            for c in 0..C {
                unsafe { *dst.0.add(idx(line, i) * C + c) = acc[c] * norm };
            }
            let out_j = (i as isize - r as isize).clamp(0, len as isize - 1) as usize;
            let in_j = (i + r + 1).min(len - 1);
            for c in 0..C {
                acc[c] += src[idx(line, in_j) * C + c] - src[idx(line, out_j) * C + c];
            }
        }
    });
}

#[derive(Clone, Copy)]
struct SendPtr(*mut f32);
unsafe impl Send for SendPtr {}
unsafe impl Sync for SendPtr {}

trait CloneMeta {
    fn clone_meta(&self) -> Frame;
}

impl CloneMeta for Frame {
    fn clone_meta(&self) -> Frame {
        Frame {
            width: self.width,
            height: self.height,
            data: Vec::new(),
            timestamp_hns: self.timestamp_hns,
            captured_at: self.captured_at,
            seq: self.seq,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_blur_preserves_constant_and_smooths_step() {
        let (w, h) = (32, 8);
        let mut img: Vec<f32> = (0..w * h).map(|i| if i % w < w / 2 { 0.0 } else { 1.0 }).collect();
        let mut tmp = Vec::new();
        box_blur_1(&mut img, &mut tmp, w, h, 3);
        // Далеко від сходинки значення не змінюються.
        assert!((img[0] - 0.0).abs() < 1e-5);
        assert!((img[w - 1] - 1.0).abs() < 1e-5);
        // На сходинці — проміжне значення.
        let mid = img[w / 2];
        assert!(mid > 0.3 && mid < 0.8, "{mid}");
    }
}

#[cfg(test)]
mod compose_tests {
    use super::*;

    #[test]
    fn blend_extremes_and_upscale() {
        let src = [10u8, 20, 30, 0, 200, 100, 50, 0];
        let mut out = [0u8; 8];
        blend_row::<3, 0>(&mut out, &src, &[256, 0], &[[1, 2, 3]]);
        assert_eq!(out, [10, 20, 30, 255, 1, 2, 3, 255]);
        blend_row::<3, 1>(&mut out, &src, &[128, 128], &[[0, 0, 0], [0, 0, 0]]);
        assert_eq!(&out[..3], &[5, 10, 15]);
        // Збільшення сталого рядка дає ту саму сталу; градієнт — монотонний.
        let v: Vec<[u16; 3]> = (0..8).map(|i| [i * 80; 3]).collect();
        let mut o = vec![[0u8; 3]; 8 * 4 + 2];
        upscale4_row(&v, &mut o);
        assert_eq!(o[0][0], 0);
        assert!(o.windows(2).all(|p| p[1][0] >= p[0][0]));
        assert_eq!(o[o.len() - 1][0], 70);
        let flat = vec![[800u16; 3]; 8];
        upscale4_row(&flat, &mut o);
        assert!(o.iter().all(|p| *p == [100; 3]));
    }

    #[test]
    fn compose_blur_keeps_foreground() {
        let (w, h) = (64usize, 32usize);
        let data: Vec<u8> = (0..w * h * 4).map(|i| (i % 200) as u8).collect();
        let f = Frame { width: w as u32, height: h as u32, data, timestamp_hns: 0, captured_at: Instant::now(), seq: 1 };
        let s = EffectSettings::default();
        s.edge_soften.store(0.0);
        let mut c = Compositor::default();
        let out = c.compose(&f, &vec![1.0; w * h], BgMode::Blur, &s);
        for (o, i) in out.data.chunks(4).zip(f.data.chunks(4)) {
            assert_eq!(&o[..3], &i[..3]);
        }
        // Повторне використання буфера після звільнення.
        drop(out);
        let out2 = c.compose(&f, &vec![0.0; w * h], BgMode::Remove, &s);
        assert!(out2.data.chunks(4).all(|p| p == [24, 24, 24, 255]));
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    /// cargo test -p rb-video --release bench_compose -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_compose() {
        let (w, h) = (1920usize, 1080usize);
        let data: Vec<u8> = (0..w * h * 4).map(|i| (i * 7 % 251) as u8).collect();
        let f = Frame { width: w as u32, height: h as u32, data, timestamp_hns: 0, captured_at: Instant::now(), seq: 1 };
        // Людина посередині: 0 зліва/справа, 1 у центрі, плавний край.
        let alpha: Vec<f32> = (0..w * h)
            .map(|i| {
                let x = (i % w) as f32 / w as f32;
                (1.0 - ((x - 0.5).abs() - 0.2) * 40.0).clamp(0.0, 1.0)
            })
            .collect();
        let s = EffectSettings::default();
        s.blur.store(0.3);
        let mut c = Compositor::default();
        for (mode, soft) in [(BgMode::Blur, 0.3), (BgMode::Remove, 0.3), (BgMode::Remove, 0.0)] {
            s.edge_soften.store(soft);
            c.compose(&f, &alpha, mode, &s);
            let t = Instant::now();
            let n = 60;
            for _ in 0..n {
                std::hint::black_box(c.compose(&f, &alpha, mode, &s));
            }
            println!("{mode:?} soft={soft}: {:.2} мс/кадр (wall)", t.elapsed().as_secs_f64() * 1000.0 / n as f64);
        }
    }
}
