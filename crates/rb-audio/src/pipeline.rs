//! Реальночасовий аудіо-пайплайн:
//!
//! ```text
//! [мікрофон] -WASAPI-> потік capture: HPF -> DeepFilterNet -> gain -> limiter -> [rtrb]
//!                                                                                 |
//! [CABLE Input] <-WASAPI- потік render (компенсація дрейфу годинників) <----------+
//! ```
//!
//! Обробка йде прямо в потоці захоплення: DeepFilterNet3 витрачає ~1-2 мс CPU на кадр 10 мс,
//! а зайвий потік лише додав би затримку. Обидва потоки зареєстровані в MMCSS «Pro Audio».

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result};
use log::{error, info, warn};
use rb_core::{db_to_lin, AtomicF32};
use rtrb::{Consumer, Producer, RingBuffer};
use wasapi::{Direction, SampleType, StreamMode, WaveFormat};

use crate::denoise::Denoiser;
use crate::devices::find_device;
use crate::dsp::{Biquad, LookaheadLimiter};
use crate::voice::VoiceChain;

const SR: usize = 48_000;

/// Налаштування, які можна змінювати під час роботи (з UI/CLI).
#[derive(Debug)]
pub struct AudioControls {
    pub denoise_enabled: AtomicBool,
    /// Межа придушення шуму в dB: 100 = максимум, 20-30 = природніше звучання.
    pub atten_lim_db: AtomicF32,
    pub highpass_enabled: AtomicBool,
    /// Підсилення після шумодава, dB.
    pub output_gain_db: AtomicF32,
    /// Домішок оригінального голосу під час мови, 0..1 (природність тембру).
    pub natural: AtomicF32,
    /// Сила придушення носового гудіння/гугнявості, 0..1.
    pub nasal: AtomicF32,
    /// Теплота: підйом низу ~150 Гц, dB.
    pub warmth_db: AtomicF32,
    /// М'якість: зрізання верху від ~6 кГц, dB (додатне = м'якше).
    pub soft_db: AtomicF32,
    /// Бархатність 0..1: тіло голосу + м'який верх + лампова сатурація.
    pub velvet: AtomicF32,
    pub compressor_enabled: AtomicBool,
    /// Розбірливість 0..1 (presence 5 кГц + менше «коробки» 400 Гц).
    pub presence: AtomicF32,
    /// «Повітря»: полиця від 12 кГц, dB.
    pub air_db: AtomicF32,
    /// Де-есер 0..1.
    pub deess: AtomicF32,
    /// Вирівнювач гучності мови.
    pub leveler_enabled: AtomicBool,
    /// Поточне вирізання сибілянтів, dB (для UI).
    pub deess_cut_db: AtomicF32,
    /// Поточне підсилення вирівнювача, dB (для UI).
    pub leveler_gain_db: AtomicF32,
    /// Чи звучить мова зараз (для UI).
    pub speech: AtomicBool,
    /// Поточне вирізання носової смуги, dB (для UI).
    pub nasal_cut_db: AtomicF32,
    // --- метри (тільки читання для UI) ---
    pub input_peak: AtomicF32,
    pub output_peak: AtomicF32,
    pub lsnr_db: AtomicF32,
    /// Час обробки останнього кадру DeepFilterNet, мкс.
    pub dsp_time_us: AtomicF32,
    pub underruns: AtomicU64,
    pub drift_corrections: AtomicU64,
}

impl Default for AudioControls {
    fn default() -> Self {
        Self {
            denoise_enabled: AtomicBool::new(true),
            atten_lim_db: AtomicF32::new(53.0),
            highpass_enabled: AtomicBool::new(true),
            output_gain_db: AtomicF32::new(0.0),
            natural: AtomicF32::new(0.33),
            velvet: AtomicF32::new(0.5),
            nasal: AtomicF32::new(0.6),
            warmth_db: AtomicF32::new(1.5),
            soft_db: AtomicF32::new(0.5),
            compressor_enabled: AtomicBool::new(true),
            presence: AtomicF32::new(0.5),
            air_db: AtomicF32::new(3.0),
            deess: AtomicF32::new(0.5),
            leveler_enabled: AtomicBool::new(true),
            deess_cut_db: AtomicF32::new(0.0),
            leveler_gain_db: AtomicF32::new(0.0),
            speech: AtomicBool::new(false),
            nasal_cut_db: AtomicF32::new(0.0),
            input_peak: AtomicF32::new(0.0),
            output_peak: AtomicF32::new(0.0),
            lsnr_db: AtomicF32::new(0.0),
            dsp_time_us: AtomicF32::new(0.0),
            underruns: AtomicU64::new(0),
            drift_corrections: AtomicU64::new(0),
        }
    }
}

#[derive(Clone, Debug)]
pub struct AudioConfig {
    /// Частина назви мікрофона (None = пристрій за замовчуванням).
    pub input: Option<String>,
    /// Частина назви виходу, напр. "CABLE Input".
    pub output: String,
    /// Цільова затримка буфера між потоками, мс.
    pub target_latency_ms: f32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            input: None,
            output: "CABLE Input".into(),
            target_latency_ms: 20.0,
        }
    }
}

pub struct AudioPipeline {
    pub controls: Arc<AudioControls>,
    running: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl AudioPipeline {
    pub fn start(cfg: AudioConfig, controls: Arc<AudioControls>) -> Result<Self> {
        let running = Arc::new(AtomicBool::new(true));
        // 1 секунда запасу — більше ніж достатньо; реальне заповнення тримаємо біля target.
        let (prod, cons) = RingBuffer::<f32>::new(SR);

        let capture = {
            let (cfg, controls, running) = (cfg.clone(), controls.clone(), running.clone());
            let prod = std::cell::RefCell::new(prod);
            std::thread::Builder::new()
                .name("rb-audio-capture".into())
                .spawn(move || {
                    supervise("capture", &running, |running| {
                        capture_loop(&cfg, &controls, running, &mut prod.borrow_mut())
                    })
                })?
        };
        let render = {
            let (cfg, controls, running) = (cfg.clone(), controls.clone(), running.clone());
            let cons = std::cell::RefCell::new(cons);
            std::thread::Builder::new()
                .name("rb-audio-render".into())
                .spawn(move || {
                    supervise("render", &running, |running| {
                        render_loop(&cfg, &controls, running, &mut cons.borrow_mut())
                    })
                })?
        };

        Ok(Self {
            controls,
            running,
            threads: vec![capture, render],
        })
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for AudioPipeline {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Перезапускає потік при помилці (наприклад, мікрофон перепідключили або змінили формат).
fn supervise<F>(name: &str, running: &AtomicBool, mut body: F)
where
    F: FnMut(&AtomicBool) -> Result<()>,
{
    if let Err(e) = wasapi::initialize_mta().ok() {
        error!("{name}: COM init failed: {e}");
        return;
    }
    let _mmcss = MmcssGuard::new();
    enable_flush_to_zero();
    // Пауза між спробами росте до 10 с: якщо пристрою немає (VB-Cable не встановлено,
    // мікрофон відключено), журнал не засмічується щосекунди.
    let mut backoff = Duration::from_secs(1);
    while running.load(Ordering::Relaxed) {
        let t0 = std::time::Instant::now();
        match body(running) {
            Ok(()) => break,
            Err(e) => {
                if t0.elapsed() > Duration::from_secs(30) {
                    backoff = Duration::from_secs(1); // працював довго — це новий збій
                }
                warn!("{name}: {e:#}. Перезапуск через {} с", backoff.as_secs());
                let until = std::time::Instant::now() + backoff;
                while running.load(Ordering::Relaxed) && std::time::Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(100));
                }
                backoff = (backoff * 2).min(Duration::from_secs(10));
            }
        }
    }
}

/// Денормалізовані числа (хвости фільтрів у тиші) на x86 обробляються в десятки разів
/// повільніше й дають стрибки навантаження CPU. FTZ/DAZ округлюють їх до нуля — нечутно.
fn enable_flush_to_zero() {
    #[cfg(target_arch = "x86_64")]
    #[allow(deprecated)]
    unsafe {
        use std::arch::x86_64::{_mm_getcsr, _mm_setcsr};
        _mm_setcsr(_mm_getcsr() | 0x8040); // FTZ (bit 15) | DAZ (bit 6)
    }
}

fn capture_loop(
    cfg: &AudioConfig,
    ctl: &AudioControls,
    running: &AtomicBool,
    prod: &mut Producer<f32>,
) -> Result<()> {
    let device = find_device(Direction::Capture, cfg.input.as_deref())?;
    let mic_name = device.get_friendlyname()?;
    anyhow::ensure!(
        !crate::devices::is_virtual_cable(&mic_name),
        "«{mic_name}» — це віртуальний кабель, а не мікрофон (замкнене коло)"
    );
    info!("Мікрофон: {mic_name}");

    let mut client = device.get_iaudioclient()?;
    // Просимо mono f32 48 кГц; Windows сам зробить ресемплінг/даунмікс (autoconvert).
    let fmt = WaveFormat::new(32, 32, SampleType::Float, SR, 1, None);
    let (_def, min) = client.get_device_period()?;
    client.initialize_client(
        &fmt,
        Direction::Capture,
        // Буфер 4x мінімального періоду: запас на піки навантаження CPU під час гри.
        StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns: min * 4,
        },
        None,
    )?;
    let event = client.set_get_eventhandle()?;
    let cap = client.get_audiocaptureclient()?;
    let buf_frames = client.get_buffer_size()? as usize;

    let mut denoiser = Denoiser::new(ctl.atten_lim_db.load()).context("DeepFilterNet init")?;
    anyhow::ensure!(denoiser.sample_rate() == SR, "модель очікує {} Гц", denoiser.sample_rate());
    let hop = denoiser.hop_size();
    let mut hpf = Biquad::highpass(SR as f32, 80.0, std::f32::consts::FRAC_1_SQRT_2);
    let mut voice = VoiceChain::new(SR as f32);
    // Передбачення 2 мс: піки гасяться плавно, без клацань (+2 мс затримки).
    let mut limiter = LookaheadLimiter::new(SR as f32, -1.0, 2.0, 80.0);

    let mut raw = vec![0u8; buf_frames * 4 * 2];
    let mut acc: Vec<f32> = Vec::with_capacity(hop * 4);
    let mut frame = vec![0f32; hop];

    client.start_stream()?;
    while running.load(Ordering::Relaxed) {
        event
            .wait_for_event(1000)
            .map_err(|e| anyhow::anyhow!("таймаут мікрофона: {e}"))?;
        loop {
            let Some(n) = cap.get_next_packet_size()? else { break };
            if n == 0 {
                break;
            }
            let need = n as usize * 4;
            if raw.len() < need {
                raw.resize(need, 0);
            }
            let (got, _info) = cap.read_from_device(&mut raw[..need])?;
            for s in raw[..got as usize * 4].chunks_exact(4) {
                acc.push(f32::from_le_bytes([s[0], s[1], s[2], s[3]]));
            }
        }

        while acc.len() >= hop {
            frame.copy_from_slice(&acc[..hop]);
            acc.drain(..hop);
            process_frame(ctl, &mut denoiser, &mut hpf, &mut voice, &mut limiter, &mut frame)?;
            if prod.slots() >= hop {
                let chunk = prod.write_chunk_uninit(hop)?;
                chunk.fill_from_iter(frame.iter().copied());
            }
        }
    }
    client.stop_stream()?;
    Ok(())
}

#[inline]
fn process_frame(
    ctl: &AudioControls,
    denoiser: &mut Denoiser,
    hpf: &mut Biquad,
    voice: &mut VoiceChain,
    limiter: &mut LookaheadLimiter,
    frame: &mut [f32],
) -> Result<()> {
    ctl.input_peak.store(peak(frame));

    if ctl.highpass_enabled.load(Ordering::Relaxed) {
        for s in frame.iter_mut() {
            *s = hpf.process(*s);
        }
    }

    let lsnr = if ctl.denoise_enabled.load(Ordering::Relaxed) {
        denoiser.set_atten_lim(ctl.atten_lim_db.load());
        denoiser.natural = ctl.natural.load();
        let t = std::time::Instant::now();
        denoiser.process_hop(frame)?;
        ctl.dsp_time_us.store(t.elapsed().as_secs_f32() * 1e6);
        ctl.lsnr_db.store(denoiser.last_lsnr);
        Some(denoiser.last_lsnr)
    } else {
        None
    };

    voice.update(ctl);
    let speech = voice.detect_speech(lsnr, rms_db(frame));
    ctl.speech.store(speech, Ordering::Relaxed);
    for s in frame.iter_mut() {
        *s = voice.process(*s);
    }
    ctl.nasal_cut_db.store(voice.nasal_cut_db());
    ctl.deess_cut_db.store(voice.deess_cut_db());
    ctl.leveler_gain_db.store(voice.leveler_gain_db());

    let g = db_to_lin(ctl.output_gain_db.load());
    for s in frame.iter_mut() {
        *s = limiter.process(*s * g);
    }
    ctl.output_peak.store(peak(frame));
    Ok(())
}

fn render_loop(
    cfg: &AudioConfig,
    ctl: &AudioControls,
    running: &AtomicBool,
    cons: &mut Consumer<f32>,
) -> Result<()> {
    let device = find_device(Direction::Render, Some(&cfg.output))?;
    info!("Вихід: {}", device.get_friendlyname()?);

    let mut client = device.get_iaudioclient()?;
    const CH: usize = 2;
    let fmt = WaveFormat::new(32, 32, SampleType::Float, SR, CH, None);
    let (_def, min) = client.get_device_period()?;
    client.initialize_client(
        &fmt,
        Direction::Render,
        StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns: min * 2,
        },
        None,
    )?;
    let event = client.set_get_eventhandle()?;
    let rc = client.get_audiorenderclient()?;

    let target = (cfg.target_latency_ms * 0.001 * SR as f32) as usize;
    let high = target * 2 + 480;
    let mut primed = false;
    let mut out: Vec<u8> = Vec::new();
    // Лічильник для плавної корекції дрейфу: 1 семпл на кожні DRIFT_STEP семплів.
    const DRIFT_STEP: usize = 480;
    let mut since_fix = 0usize;

    // Старі дані в кільці після перезапуску потоку нам не потрібні.
    let stale = cons.slots();
    if stale > 0 {
        cons.read_chunk(stale)?.commit_all();
    }

    client.start_stream()?;
    while running.load(Ordering::Relaxed) {
        event
            .wait_for_event(1000)
            .map_err(|e| anyhow::anyhow!("таймаут виходу: {e}"))?;
        let n = client.get_available_space_in_frames()? as usize;
        if n == 0 {
            continue;
        }
        out.clear();
        out.reserve(n * CH * 4);

        let avail = cons.slots();
        if !primed && avail >= target {
            primed = true;
        }

        for _ in 0..n {
            let s = if primed {
                match cons.pop() {
                    Ok(v) => v,
                    Err(_) => {
                        // Недобір: глушимо до наступного накопичення буфера.
                        primed = false;
                        ctl.underruns.fetch_add(1, Ordering::Relaxed);
                        0.0
                    }
                }
            } else {
                0.0
            };

            // Мікрофон і CABLE мають різні кварцові генератори → буфер повільно
            // росте або спадає. Викидаємо/дублюємо по одному семплу — це нечутно.
            since_fix += 1;
            if primed && since_fix >= DRIFT_STEP {
                let fill = cons.slots();
                if fill > high {
                    let _ = cons.pop();
                    since_fix = 0;
                    ctl.drift_corrections.fetch_add(1, Ordering::Relaxed);
                }
            }
            let b = s.to_le_bytes();
            for _ in 0..CH {
                out.extend_from_slice(&b);
            }
        }
        rc.write_to_device(&out, None)?;
    }
    client.stop_stream()?;
    Ok(())
}

/// Ініціалізація COM (MTA) для поточного потоку — потрібна перед будь-якими викликами WASAPI.
pub fn com_init() -> Result<()> {
    wasapi::initialize_mta()
        .ok()
        .map_err(|e| anyhow::anyhow!("COM init: {e}"))
}

#[inline]
fn rms_db(x: &[f32]) -> f32 {
    let p = x.iter().map(|s| s * s).sum::<f32>() / x.len().max(1) as f32;
    10.0 * p.max(1e-12).log10()
}

#[inline]
fn peak(x: &[f32]) -> f32 {
    x.iter().fold(0f32, |m, s| m.max(s.abs()))
}

/// Реєструє потік у MMCSS як «Pro Audio» — Windows дає йому пріоритет над грою.
struct MmcssGuard(Option<windows::Win32::Foundation::HANDLE>);

impl MmcssGuard {
    fn new() -> Self {
        use windows::core::w;
        use windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW;
        let mut idx = 0u32;
        match unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut idx) } {
            Ok(h) => Self(Some(h)),
            Err(e) => {
                warn!("MMCSS недоступний: {e}");
                Self(None)
            }
        }
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            unsafe {
                let _ = windows::Win32::System::Threading::AvRevertMmThreadCharacteristics(h);
            }
        }
    }
}
