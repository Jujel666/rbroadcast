//! Реальночасовий аудіо-пайплайн:
//!
//! ```text
//! [мікрофон] -WASAPI-> потік capture: HPF -> DeepFilterNet -> gain -> limiter -> [rtrb]
//!                                                                                 |
//! [CABLE Input] <-WASAPI- потік render (дрейф + синхронізація з відео) <---------+
//! ```
//!
//! Синхронізація з відео: віртуальна камера повідомляє, наскільки кадр відстає від моменту
//! зйомки (`video_latency_ms`). Потік render рахує затримку звуку тим самим годинником QPC
//! (позначки WASAPI + DFN + буфери) і плавно тримає заповнення кільця таким, щоб звук
//! відставав на стільки ж. Корекція — викиданням/повтором поодиноких семплів: у паузах
//! швидко, під час мови дуже повільно (нечутно).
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
use crate::diag::Tap;
use crate::dsp::{Biquad, LookaheadLimiter, Varispeed};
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
    /// Скільки разів вмикалась корекція затримки (дрейф годинників, синхронізація з відео).
    pub drift_corrections: AtomicU64,
    /// Кадри, викинуті через переповнене кільце (вихід не забирає звук).
    pub overflows: AtomicU64,
    /// Розриви в даних мікрофона, про які повідомив Windows (USB/драйвер/брак CPU).
    pub discontinuities: AtomicU64,
    /// Кадри, де мікрофон вперся в максимум (перевантаження входу).
    pub clipped: AtomicU64,
    /// Найдовша обробка кадру з моменту останнього скидання, мкс.
    pub dsp_max_us: AtomicF32,
    /// Останні секунди сирого мікрофона / готового виходу — для діагностики спотворень.
    pub diag_mic: Tap,
    pub diag_out: Tap,
    // --- синхронізація з відео ---
    /// Автоматично затримувати звук під відео віртуальної камери.
    pub av_sync_auto: AtomicBool,
    /// Ручна поправка, мс (додатне = звук пізніше).
    pub av_offset_ms: AtomicF32,
    /// Затримка відео від зйомки до віртуальної камери, мс (0 = камеру ніхто не дивиться).
    /// Пише віртуальна камера.
    pub video_latency_ms: Arc<AtomicF32>,
    /// Оцінка повної затримки звуку від мікрофона до CABLE, мс (для UI).
    pub audio_latency_ms: AtomicF32,
    /// Скільки затримки додано до звуку заради синхронізації, мс (для UI).
    pub sync_delay_ms: AtomicF32,
    /// Вік звуку на виході з обробки (від моменту запису мікрофоном), мс.
    capture_age_ms: AtomicF32,
    /// Алгоритмічна затримка обробки (DeepFilterNet + лімітер), мс.
    algo_delay_ms: AtomicF32,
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
            overflows: AtomicU64::new(0),
            discontinuities: AtomicU64::new(0),
            clipped: AtomicU64::new(0),
            dsp_max_us: AtomicF32::new(0.0),
            diag_mic: Tap::default(),
            diag_out: Tap::default(),
            av_sync_auto: AtomicBool::new(true),
            av_offset_ms: AtomicF32::new(0.0),
            video_latency_ms: Arc::new(AtomicF32::new(0.0)),
            audio_latency_ms: AtomicF32::new(0.0),
            sync_delay_ms: AtomicF32::new(0.0),
            capture_age_ms: AtomicF32::new(0.0),
            algo_delay_ms: AtomicF32::new(0.0),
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
    // QPC-час (100 нс) останнього семпла в `acc`; 0 — пристрій не дає позначок.
    let mut acc_end_qpc = 0f64;
    let mut age_ema: Option<f32> = None;
    const SAMPLE_HNS: f64 = 10_000_000.0 / SR as f64;

    client.start_stream()?;
    // Перший пакет після старту завжди позначений розривом — його не рахуємо.
    let started = std::time::Instant::now();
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
            let (got, info) = cap.read_from_device(&mut raw[..need])?;
            if info.flags.data_discontinuity && started.elapsed() > Duration::from_secs(1) {
                ctl.discontinuities.fetch_add(1, Ordering::Relaxed);
            }
            if info.timestamp > 0 && got > 0 {
                acc_end_qpc = info.timestamp as f64 + (got - 1) as f64 * SAMPLE_HNS;
            }
            for s in raw[..got as usize * 4].chunks_exact(4) {
                acc.push(f32::from_le_bytes([s[0], s[1], s[2], s[3]]));
            }
        }

        while acc.len() >= hop {
            // Час запису останнього семпла цього кадру.
            let hop_end = acc_end_qpc - (acc.len() - hop) as f64 * SAMPLE_HNS;
            frame.copy_from_slice(&acc[..hop]);
            acc.drain(..hop);
            process_frame(ctl, &mut denoiser, &mut hpf, &mut voice, &mut limiter, &mut frame)?;
            if prod.slots() >= hop {
                let chunk = prod.write_chunk_uninit(hop)?;
                chunk.fill_from_iter(frame.iter().copied());
            } else {
                ctl.overflows.fetch_add(1, Ordering::Relaxed);
            }
            if acc_end_qpc > 0.0 {
                let age = ((rb_core::qpc_100ns() as f64 - hop_end) / 10_000.0) as f32;
                if (0.0..500.0).contains(&age) {
                    let e = age_ema.map_or(age, |e| e + (age - e) * 0.05);
                    age_ema = Some(e);
                    ctl.capture_age_ms.store(e);
                }
            } else {
                ctl.capture_age_ms.store(10.0); // типовий буфер захоплення
            }
            let dfn = if ctl.denoise_enabled.load(Ordering::Relaxed) {
                denoiser.delay_samples() as f32 * 1000.0 / SR as f32
            } else {
                0.0
            };
            ctl.algo_delay_ms.store(dfn + 2.0); // + передбачення лімітера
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
    let in_peak = peak(frame);
    ctl.input_peak.store(in_peak);
    if in_peak >= 0.99 {
        ctl.clipped.fetch_add(1, Ordering::Relaxed);
    }
    ctl.diag_mic.push(frame);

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
        let us = t.elapsed().as_secs_f32() * 1e6;
        ctl.dsp_time_us.store(us);
        if us > ctl.dsp_max_us.load() {
            ctl.dsp_max_us.store(us);
        }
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

    let base_ms = cfg.target_latency_ms;
    let mut target_ms = base_ms; // поточна (згладжена) ціль заповнення кільця
    let mut fill_ema: Option<f32> = None;
    let mut correcting = false;
    let mut rate = 0f32; // поточне відхилення швидкості відтворення
    let mut vs = Varispeed::default();
    let mut primed = false;
    let mut fade = 0f32; // плавний вхід після тиші — без клацання
    let mut out: Vec<u8> = Vec::new();
    let mut mono: Vec<f32> = Vec::new();
    let ms_to_samples = SR as f32 / 1000.0;
    /// Найбільше відхилення швидкості під час мови (0.3% ≈ 5 центів — нечутно) і в паузах.
    const RATE_SPEECH: f32 = 0.003;
    const RATE_PAUSE: f32 = 0.02;
    const FADE_STEP: f32 = 1.0 / 240.0; // 5 мс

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
        mono.clear();
        mono.reserve(n);

        // --- ціль заповнення кільця ---
        let fill = cons.slots() as f32;
        let fe = fill_ema.map_or(fill, |e| e + (fill - e) * 0.1);
        fill_ema = Some(fe);
        let padding_ms = client.get_current_padding().unwrap_or(0) as f32 / ms_to_samples;
        // Затримка звуку без кільця: мікрофон→обробка, алгоритми, буфер виходу.
        let fixed_ms = ctl.capture_age_ms.load() + ctl.algo_delay_ms.load() + padding_ms;
        let video_ms = ctl.video_latency_ms.load();
        let offset = ctl.av_offset_ms.load();
        let want = if ctl.av_sync_auto.load(Ordering::Relaxed) && video_ms > 0.0 {
            video_ms + offset - fixed_ms
        } else {
            base_ms + offset
        };
        // Згладжування ~2 с: ціль не «смикається» від шуму вимірювань затримки відео.
        target_ms += (want.clamp(base_ms, 700.0) - target_ms) * 0.005;
        let target = target_ms * ms_to_samples;
        let err_ms = (fe - target) / ms_to_samples;
        ctl.sync_delay_ms.store(target_ms - base_ms);
        ctl.audio_latency_ms.store(fixed_ms + fe / ms_to_samples);

        // Гістерезис: починаємо коригувати від 3 мс розбіжності, зупиняємось біля 0.5 мс.
        if !correcting && err_ms.abs() > 3.0 {
            correcting = true;
            ctl.drift_corrections.fetch_add(1, Ordering::Relaxed);
        } else if correcting && err_ms.abs() < 0.5 {
            correcting = false;
        }
        // Затримку підганяємо плавною зміною швидкості, пропорційно розбіжності:
        // під час мови не більш як на 0.3% (3 мс/с), у паузах — до 2% (20 мс/с).
        if correcting && primed {
            let max = if ctl.speech.load(Ordering::Relaxed) { RATE_SPEECH } else { RATE_PAUSE };
            let want_rate = (err_ms / 1000.0).clamp(-max, max);
            rate += (want_rate - rate) * 0.2;
        } else {
            rate = 0.0;
        }

        if !primed && cons.slots() as f32 >= target {
            primed = true;
            fade = 0.0;
            vs.reset();
        }

        for _ in 0..n {
            let s = if primed {
                match vs.next(rate, || cons.pop().ok()) {
                    Some(v) => {
                        fade = (fade + FADE_STEP).min(1.0);
                        v * fade
                    }
                    None => {
                        // Недобір: глушимо до наступного накопичення буфера.
                        primed = false;
                        rate = 0.0;
                        ctl.underruns.fetch_add(1, Ordering::Relaxed);
                        0.0
                    }
                }
            } else {
                0.0
            };
            mono.push(s);
            let b = s.to_le_bytes();
            for _ in 0..CH {
                out.extend_from_slice(&b);
            }
        }
        rc.write_to_device(&out, None)?;
        ctl.diag_out.push(&mono);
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
