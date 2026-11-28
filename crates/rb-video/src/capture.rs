//! Захоплення веб-камери через Media Foundation (IMFSourceReader).
//!
//! Камера віддає MJPEG (для 1080p30 на C920 це єдиний варіант), Source Reader сам
//! вставляє декодер і конвертер кольору та віддає нам BGRA (RGB32) кадри.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use log::{info, warn};
use rb_core::{Frame, FrameSlot};
use windows::core::{GUID, PWSTR};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};

#[derive(Clone, Debug)]
pub struct CameraInfo {
    pub index: usize,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CameraMode {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub subtype: String,
    index: u32,
}

impl CameraMode {
    pub fn fps(&self) -> f32 {
        self.fps_num as f32 / self.fps_den.max(1) as f32
    }
}

impl std::fmt::Display for CameraMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{} @ {:.1} fps {}", self.width, self.height, self.fps(), self.subtype)
    }
}

#[derive(Clone, Debug)]
pub struct CaptureConfig {
    /// Частина назви камери (None = перша знайдена).
    pub camera: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Не відкривати камеру, доки не з'явиться глядач (запуск схованим у треї).
    pub start_paused: bool,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self { camera: None, width: 1920, height: 1080, fps: 30, start_paused: false }
    }
}

/// Статистика, яку читає UI.
#[derive(Default)]
pub struct CaptureStats {
    pub fps: rb_core::AtomicF32,
    pub mode: std::sync::Mutex<String>,
}

pub struct Capture {
    pub frames: Arc<FrameSlot>,
    pub stats: Arc<CaptureStats>,
    /// Результат ніхто не дивиться: веб-камера закривається повністю (світлодіод гасне)
    /// і відкривається знову, коли з'являється глядач.
    pub paused: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    pub fn start(cfg: CaptureConfig) -> Result<Self> {
        let frames = Arc::new(FrameSlot::default());
        let stats = Arc::new(CaptureStats::default());
        let running = Arc::new(AtomicBool::new(true));
        let paused = Arc::new(AtomicBool::new(cfg.start_paused));
        let thread = {
            let (frames, stats, running, paused) = (frames.clone(), stats.clone(), running.clone(), paused.clone());
            std::thread::Builder::new().name("rb-video-capture".into()).spawn(move || {
                rb_core::lower_thread_priority();
                if let Err(e) = mf_init() {
                    log::error!("Media Foundation: {e:#}");
                    return;
                }
                while running.load(Ordering::Relaxed) {
                    if paused.load(Ordering::Relaxed) {
                        // Камера закрита, поки немає глядачів (вікно сховане, віртуальну камеру
                        // ніхто не відкрив). Перевіряємо часто, щоб старт був швидким.
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    if let Err(e) = capture_loop(&cfg, &frames, &stats, &running, &paused) {
                        warn!("камера: {e:#}. Перезапуск через 2 с");
                        std::thread::sleep(Duration::from_secs(2));
                    }
                }
            })?
        };
        Ok(Self { frames, stats, paused, running, thread: Some(thread) })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub fn mf_init() -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup")?;
    }
    Ok(())
}

fn enum_activates() -> Result<Vec<IMFActivate>> {
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.ok_or_else(|| anyhow!("MFCreateAttributes"))?;
        attrs.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;
        let mut ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFEnumDeviceSources(&attrs, &mut ptr, &mut count)?;
        let mut out = Vec::with_capacity(count as usize);
        if !ptr.is_null() {
            for i in 0..count as usize {
                // Забираємо володіння кожним елементом, потім звільняємо масив.
                if let Some(a) = std::ptr::read(ptr.add(i)) {
                    out.push(a);
                }
            }
            CoTaskMemFree(Some(ptr as *const _));
        }
        Ok(out)
    }
}

fn activate_name(a: &IMFActivate) -> Result<String> {
    unsafe {
        let mut s = PWSTR::null();
        let mut len = 0u32;
        a.GetAllocatedString(&MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, &mut s, &mut len)?;
        let name = s.to_string().unwrap_or_default();
        CoTaskMemFree(Some(s.0 as *const _));
        Ok(name)
    }
}

/// Камери, видимі через DirectShow (так їх шукають Discord, Zoom, старі програми).
pub fn list_dshow_cameras() -> Result<Vec<String>> {
    use windows::Win32::Media::DirectShow::ICreateDevEnum;
    use windows::Win32::Media::MediaFoundation::{CLSID_SystemDeviceEnum, CLSID_VideoInputDeviceCategory};
    use windows::Win32::System::Com::StructuredStorage::IPropertyBag;
    use windows::Win32::System::Com::{CoCreateInstance, IEnumMoniker, IMoniker, CLSCTX_INPROC_SERVER};
    use windows::Win32::System::Variant::VARIANT;

    let mut out = Vec::new();
    unsafe {
        let dev: ICreateDevEnum = CoCreateInstance(&CLSID_SystemDeviceEnum, None, CLSCTX_INPROC_SERVER)?;
        let mut en: Option<IEnumMoniker> = None;
        dev.CreateClassEnumerator(&CLSID_VideoInputDeviceCategory, &mut en, 0)?;
        let Some(en) = en else { return Ok(out) };
        loop {
            let mut m: [Option<IMoniker>; 1] = [None];
            if en.Next(&mut m, None).0 != 0 {
                break;
            }
            let Some(m) = m[0].take() else { break };
            let Ok(bag) = m.BindToStorage::<_, _, IPropertyBag>(None, None) else { continue };
            let mut v = VARIANT::default();
            if bag.Read(windows::core::w!("FriendlyName"), &mut v, None).is_ok() {
                out.push(v.to_string());
            }
        }
    }
    Ok(out)
}

pub fn list_cameras() -> Result<Vec<CameraInfo>> {
    Ok(enum_activates()?
        .iter()
        .enumerate()
        .map(|(index, a)| CameraInfo { index, name: activate_name(a).unwrap_or_default() })
        .collect())
}

fn open_reader(name: Option<&str>) -> Result<(IMFSourceReader, String)> {
    let acts = enum_activates()?;
    let needle = name.map(|n| n.to_lowercase());
    for a in &acts {
        let n = activate_name(a)?;
        if needle.as_ref().is_none_or(|s| n.to_lowercase().contains(s)) {
            unsafe {
                let source: IMFMediaSource = a.ActivateObject()?;
                let mut attrs: Option<IMFAttributes> = None;
                MFCreateAttributes(&mut attrs, 2)?;
                let attrs = attrs.ok_or_else(|| anyhow!("MFCreateAttributes"))?;
                // Дозволяємо Source Reader вставити MJPEG-декодер і конвертер кольору.
                attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
                if std::env::var_os("RB_CAM_HW").is_some() {
                    attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
                }
                let reader = MFCreateSourceReaderFromMediaSource(&source, &attrs)?;
                return Ok((reader, n));
            }
        }
    }
    bail!("камеру «{}» не знайдено", name.unwrap_or("*"))
}

const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

fn unpack(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

fn subtype_name(g: &GUID) -> String {
    // Для відео-підтипів перші 4 байти GUID — це FourCC.
    let b = g.data1.to_le_bytes();
    if b.iter().all(|c| c.is_ascii_graphic()) {
        String::from_utf8_lossy(&b).into_owned()
    } else {
        format!("{:08X}", g.data1)
    }
}

pub fn list_modes(reader: &IMFSourceReader) -> Vec<CameraMode> {
    let mut modes = Vec::new();
    for i in 0.. {
        let Ok(t) = (unsafe { reader.GetNativeMediaType(STREAM, i) }) else { break };
        unsafe {
            let (Ok(size), Ok(rate), Ok(sub)) = (
                t.GetUINT64(&MF_MT_FRAME_SIZE),
                t.GetUINT64(&MF_MT_FRAME_RATE),
                t.GetGUID(&MF_MT_SUBTYPE),
            ) else {
                continue;
            };
            let (w, h) = unpack(size);
            let (n, d) = unpack(rate);
            modes.push(CameraMode {
                width: w,
                height: h,
                fps_num: n,
                fps_den: d,
                subtype: subtype_name(&sub),
                index: i,
            });
        }
    }
    modes
}

/// Повертає режими камери (для CLI `camera --list`).
pub fn camera_modes(name: Option<&str>) -> Result<(String, Vec<CameraMode>)> {
    let (r, n) = open_reader(name)?;
    Ok((n, list_modes(&r)))
}

/// Обирає режим: точна роздільність і fps >= бажаного; серед рівних — MJPG/NV12 (дешевше за YUY2
/// на USB 2.0 і дає повні 30 fps).
fn pick_mode(modes: &[CameraMode], cfg: &CaptureConfig) -> Option<CameraMode> {
    let score = |m: &CameraMode| {
        let res = (m.width as i64 - cfg.width as i64).abs() + (m.height as i64 - cfg.height as i64).abs();
        let fps_pen = if m.fps() + 0.5 >= cfg.fps as f32 { 0 } else { 10_000 };
        let fmt_pen = match m.subtype.as_str() {
            "MJPG" => 0,
            "NV12" => 1,
            "YUY2" => 2,
            _ => 3,
        };
        (fps_pen + res * 4, fmt_pen, -(m.fps() as i64))
    };
    modes.iter().min_by_key(|m| score(m)).cloned()
}

fn capture_loop(
    cfg: &CaptureConfig,
    slot: &FrameSlot,
    stats: &CaptureStats,
    running: &AtomicBool,
    paused: &AtomicBool,
) -> Result<()> {
    let (reader, name) = open_reader(cfg.camera.as_deref())?;
    let modes = list_modes(&reader);
    let mode = pick_mode(&modes, cfg).ok_or_else(|| anyhow!("камера не має відеорежимів"))?;
    info!("Камера: {name}, режим {mode}");
    *stats.mode.lock().unwrap() = format!("{name}: {mode}");

    unsafe {
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(STREAM, true)?;
        let native = reader.GetNativeMediaType(STREAM, mode.index)?;
        reader.SetCurrentMediaType(STREAM, None, &native).context("встановлення режиму камери")?;

        let out = MFCreateMediaType()?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        out.SetUINT64(&MF_MT_FRAME_SIZE, ((mode.width as u64) << 32) | mode.height as u64)?;
        out.SetUINT64(&MF_MT_FRAME_RATE, ((mode.fps_num as u64) << 32) | mode.fps_den as u64)?;
        // Додатній stride = рядки зверху вниз.
        out.SetUINT32(&MF_MT_DEFAULT_STRIDE, mode.width * 4)?;
        reader.SetCurrentMediaType(STREAM, None, &out).context("вихідний формат RGB32")?;
    }

    let (w, h) = (mode.width, mode.height);
    let frame_bytes = (w * h * 4) as usize;
    let mut seq = 0u64;
    let mut fps_t0 = Instant::now();
    let mut fps_n = 0u32;
    while running.load(Ordering::Relaxed) {
        if paused.load(Ordering::Relaxed) {
            // Ніхто не дивиться — закриваємо камеру повністю (reader завершує джерело,
            // пристрій звільняється і світлодіод гасне). Відкриємо знову, щойно з'явиться глядач.
            info!("Камера: пауза — пристрій звільнено");
            stats.fps.store(0.0);
            return Ok(());
        }
        let mut flags = 0u32;
        let mut ts = 0i64;
        let mut sample: Option<IMFSample> = None;
        unsafe {
            reader.ReadSample(STREAM, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
        }
        if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
            bail!("помилка потоку камери (відключена?)");
        }
        if sample.is_none() {
            log::debug!("ReadSample без кадру, flags=0x{flags:X}");
        }
        let Some(sample) = sample else { continue };
        // Позначка часу камери — у шкалі QPC (момент зйомки). Різниця з «зараз» — власна
        // затримка камери (експозиція, USB, декодування MJPEG); без неї синхронізація звуку
        // недооцінювала б відставання відео. Неправдоподібні значення ігноруємо.
        let cam_age = rb_core::qpc_100ns() - ts;
        let captured_at = if (0..4_000_000).contains(&cam_age) {
            if seq == 0 {
                info!("Камера: власна затримка {:.0} мс", cam_age as f32 / 10_000.0);
            }
            Instant::now().checked_sub(Duration::from_nanos(cam_age as u64 * 100)).unwrap_or_else(Instant::now)
        } else {
            if seq == 0 {
                info!("Камера: позначки часу не в шкалі QPC ({ts}), затримку камери не враховано");
            }
            Instant::now()
        };

        let mut data = vec![0u8; frame_bytes];
        unsafe {
            let buf = sample.ConvertToContiguousBuffer()?;
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            buf.Lock(&mut ptr, None, Some(&mut len))?;
            let n = (len as usize).min(frame_bytes);
            std::ptr::copy_nonoverlapping(ptr, data.as_mut_ptr(), n);
            buf.Unlock()?;
        }
        // RGB32 = BGRX: альфа не визначена, але її ніхто не читає (композитор пише 255 сам,
        // прев'ю і NV12 беруть лише RGB) — окремий прохід по 2 млн пікселів не потрібен.

        seq += 1;
        slot.publish(Frame { width: w, height: h, data, timestamp_hns: ts, captured_at, seq });

        fps_n += 1;
        let el = fps_t0.elapsed();
        if el >= Duration::from_secs(1) {
            stats.fps.store(fps_n as f32 / el.as_secs_f32());
            fps_n = 0;
            fps_t0 = Instant::now();
        }
    }
    Ok(())
}
