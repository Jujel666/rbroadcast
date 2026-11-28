//! Віртуальна камера з боку програми: встановлення DLL, створення камери, передача кадрів.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use rb_core::{AtomicF32, FrameSlot};
use rb_vcam::shm::{self, Shared};

/// %ProgramFiles%\rbroadcast (64-бітна Program Files, навіть якщо Windows не на диску C:).
fn install_dir() -> PathBuf {
    std::env::var_os("ProgramW6432")
        .or_else(|| std::env::var_os("ProgramFiles"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
        .join("rbroadcast")
}

/// Команда без чорного вікна консолі (програма — GUI-застосунок).
fn hidden_cmd(cmd: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut c = std::process::Command::new(cmd);
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum VcamState {
    NotInstalled = 0,
    Starting = 1,
    /// Камера є в системі, але жодна програма її ще не відкрила.
    WaitingClient = 2,
    /// Кадри йдуть у камеру.
    Streaming = 3,
    Error = 4,
}

impl VcamState {
    pub fn label(self) -> &'static str {
        match self {
            Self::NotInstalled => "не встановлена (rbroadcast vcam install)",
            Self::Starting => "запуск…",
            Self::WaitingClient => "готова, чекає на OBS/Discord",
            Self::Streaming => "транслює",
            Self::Error => "помилка (див. консоль)",
        }
    }
}

pub struct VcamOutput {
    pub state: Arc<AtomicU8>,
    /// Чи читає зараз якась програма (OBS/Discord) нашу камеру.
    pub client: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl VcamOutput {
    /// `latency` — куди писати затримку відео (мс від зйомки до камери; 0 = клієнта немає),
    /// за нею аудіо-пайплайн синхронізує звук.
    pub fn start(frames: Arc<FrameSlot>, latency: Arc<AtomicF32>) -> Self {
        let state = Arc::new(AtomicU8::new(VcamState::Starting as u8));
        let client = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicBool::new(true));
        let thread = {
            let (state, client, running) = (state.clone(), client.clone(), running.clone());
            std::thread::Builder::new()
                .name("rb-vcam-out".into())
                .spawn(move || {
                    rb_core::lower_thread_priority();
                    rb_video::init_thread_pool();
                    let r = run(&frames, &state, &client, &running, &latency);
                    latency.store(0.0);
                    if let Err(e) = r {
                        log::error!("віртуальна камера: {e:#}");
                        state.store(VcamState::Error as u8, Ordering::Relaxed);
                    }
                })
                .ok()
        };
        Self { state, client, running, thread }
    }

    pub fn client_active(&self) -> bool {
        self.client.load(Ordering::Relaxed)
    }

    pub fn state(&self) -> VcamState {
        match self.state.load(Ordering::Relaxed) {
            0 => VcamState::NotInstalled,
            1 => VcamState::Starting,
            2 => VcamState::WaitingClient,
            3 => VcamState::Streaming,
            _ => VcamState::Error,
        }
    }
}

impl Drop for VcamOutput {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(
    frames: &FrameSlot,
    state: &AtomicU8,
    client: &AtomicBool,
    running: &AtomicBool,
    latency: &AtomicF32,
) -> Result<()> {
    if !rb_vcam::is_registered() {
        state.store(VcamState::NotInstalled as u8, Ordering::Relaxed);
        log::warn!("віртуальна камера не встановлена — виконай `rbroadcast vcam install`");
        return Ok(());
    }
    rb_video::mf_init()?;
    let _cam = rb_vcam::host::VirtualCamera::start().context("MFCreateVirtualCamera")?;
    log::info!("Віртуальна камера «{}» створена", rb_vcam::CAMERA_NAME);
    state.store(VcamState::WaitingClient as u8, Ordering::Relaxed);

    let mut nv12 = vec![0u8; shm::FRAME_BYTES];
    let mut shared: Option<Shared> = None;
    let mut last_try = Instant::now() - Duration::from_secs(10);
    let mut gen = 0;
    let mut lat_ema: Option<f32> = None;

    while running.load(Ordering::Relaxed) {
        if shared.is_none() && last_try.elapsed() > Duration::from_millis(200) {
            // Пам'ять створює DLL, коли якась програма відкриває камеру.
            last_try = Instant::now();
            shared = Shared::open().ok();
            if shared.is_some() {
                log::info!("Віртуальна камера: клієнт підключився");
            }
        }
        let active = shared.as_ref().is_some_and(|s| s.client_active(1500));
        client.store(active, Ordering::Relaxed);
        if !active {
            lat_ema = None;
            latency.store(0.0);
        }
        state.store(
            if active { VcamState::Streaming } else { VcamState::WaitingClient } as u8,
            Ordering::Relaxed,
        );
        let Some(f) = frames.wait_next(&mut gen, Duration::from_millis(200)) else { continue };
        if let Some(s) = &shared {
            shm::bgra_to_nv12(&f.data, f.width as usize, f.height as usize, &mut nv12);
            s.write(&nv12);
            if active {
                // Від зйомки до запису в спільну пам'ять + у середньому пів кадру, поки клієнт
                // забере кадр (DLL віддає найсвіжіший на запит, з позначкою часу доставки).
                let ms = f.captured_at.elapsed().as_secs_f32() * 1000.0 + 500.0 / shm::FPS as f32;
                if ms < 1000.0 {
                    let e = lat_ema.map_or(ms, |e| e + (ms - e) * 0.05);
                    lat_ema = Some(e);
                    latency.store(e);
                }
            }
        }
    }
    Ok(())
}

/// Встановлення: копіювання DLL у Program Files, журнал у ProgramData, реєстрація COM.
/// Потребує прав адміністратора — якщо їх немає, перезапускає себе через UAC.
pub fn install() -> Result<()> {
    let exe = std::env::current_exe()?;
    let src_dll = exe.with_file_name("rb_vcam.dll");
    if !src_dll.exists() {
        bail!("не знайдено {}", src_dll.display());
    }
    let inst = install_dir();
    if std::fs::create_dir_all(&inst).is_err() || !can_write(&inst) {
        return relaunch_elevated("install");
    }
    let dst = inst.join("rb_vcam.dll");
    // Програму встановлено інсталятором — DLL уже на місці, копіювати нічого (інакше стерли б джерело).
    let same = matches!(
        (std::fs::canonicalize(&src_dll), std::fs::canonicalize(&dst)),
        (Ok(a), Ok(b)) if a == b
    );
    if !same {
        // Якщо стара версія зайнята службою Frame Server — перейменовуємо її, а не перезаписуємо.
        if dst.exists() && std::fs::remove_file(&dst).is_err() {
            let old = dst.with_extension(format!("old{}.dll", shm::now_ms()));
            std::fs::rename(&dst, &old).context("стара DLL зайнята")?;
        }
        std::fs::copy(&src_dll, &dst).with_context(|| format!("копіювання в {}", dst.display()))?;
    }

    let data = rb_vcam::data_dir();
    std::fs::create_dir_all(&data)?;
    let logf = data.join("vcam.log");
    if !logf.exists() {
        std::fs::write(&logf, b"")?;
    }
    // LOCAL SERVICE (S-1-5-19) — обліковий запис служби Frame Server: право писати журнал.
    let (data_s, inst_s) = (data.to_string_lossy(), inst.to_string_lossy());
    run_cmd("icacls", &[&data_s, "/grant", "*S-1-5-19:(OI)(CI)M", "/T", "/Q"])?;
    run_cmd("icacls", &[&inst_s, "/grant", "*S-1-5-19:(OI)(CI)RX", "/T", "/Q"])?;
    run_cmd("regsvr32", &["/s", &dst.to_string_lossy()])?;
    if !rb_vcam::is_registered() {
        bail!("реєстрація не вдалася");
    }
    println!("Віртуальну камеру встановлено: {}", dst.display());
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let inst = install_dir();
    let dst = inst.join("rb_vcam.dll");
    if !can_write(&inst) {
        return relaunch_elevated("uninstall");
    }
    if dst.exists() {
        run_cmd("regsvr32", &["/s", "/u", &dst.to_string_lossy()])?;
    }
    println!("Віртуальну камеру видалено з реєстру (файли в {} можна стерти вручну).", inst.display());
    Ok(())
}

fn can_write(dir: &Path) -> bool {
    let probe = dir.join(".rb_probe");
    let ok = std::fs::write(&probe, b"x").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

fn run_cmd(cmd: &str, args: &[&str]) -> Result<()> {
    let st = hidden_cmd(cmd).args(args).status().with_context(|| format!("запуск {cmd}"))?;
    if !st.success() {
        bail!("{cmd} {:?} завершився з кодом {:?}", args, st.code());
    }
    Ok(())
}

/// Перезапускає себе з правами адміністратора (запит UAC) і чекає завершення.
/// Напряму через ShellExecuteEx "runas" — без PowerShell (не ламається від лапок у шляху).
fn relaunch_elevated(action: &str) -> Result<()> {
    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    println!("Потрібні права адміністратора — з'явиться запит UAC…");
    let exe = HSTRING::from(std::env::current_exe()?.as_os_str());
    let params = HSTRING::from(format!("vcam {action}"));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info).context("запит прав адміністратора скасовано")?;
        let mut code = 1u32;
        if !info.hProcess.is_invalid() {
            WaitForSingleObject(info.hProcess, INFINITE);
            let _ = GetExitCodeProcess(info.hProcess, &mut code);
            let _ = CloseHandle(info.hProcess);
        }
        if code != 0 {
            bail!("дія з правами адміністратора не вдалася (код {code})");
        }
    }
    Ok(())
}
