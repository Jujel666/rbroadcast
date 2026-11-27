//! Віртуальна камера з боку програми: встановлення DLL, створення камери, передача кадрів.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use rb_core::FrameSlot;
use rb_vcam::shm::{self, Shared};

pub const INSTALL_DIR: &str = r"C:\Program Files\rbroadcast";
pub const DATA_DIR: &str = r"C:\ProgramData\rbroadcast";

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
    pub fn start(frames: Arc<FrameSlot>) -> Self {
        let state = Arc::new(AtomicU8::new(VcamState::Starting as u8));
        let client = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicBool::new(true));
        let thread = {
            let (state, client, running) = (state.clone(), client.clone(), running.clone());
            std::thread::Builder::new()
                .name("rb-vcam-out".into())
                .spawn(move || {
                    if let Err(e) = run(&frames, &state, &client, &running) {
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

fn run(frames: &FrameSlot, state: &AtomicU8, client: &AtomicBool, running: &AtomicBool) -> Result<()> {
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

    while running.load(Ordering::Relaxed) {
        if shared.is_none() && last_try.elapsed() > Duration::from_millis(500) {
            // Пам'ять створює DLL, коли якась програма відкриває камеру.
            last_try = Instant::now();
            shared = Shared::open().ok();
            if shared.is_some() {
                log::info!("Віртуальна камера: клієнт підключився");
            }
        }
        let active = shared.as_ref().is_some_and(|s| s.client_active(1500));
        client.store(active, Ordering::Relaxed);
        state.store(
            if active { VcamState::Streaming } else { VcamState::WaitingClient } as u8,
            Ordering::Relaxed,
        );
        let Some(f) = frames.wait_next(&mut gen, Duration::from_millis(200)) else { continue };
        if let Some(s) = &shared {
            shm::bgra_to_nv12(&f.data, f.width as usize, f.height as usize, &mut nv12);
            s.write(&nv12);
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
    if std::fs::create_dir_all(INSTALL_DIR).is_err() || !can_write(Path::new(INSTALL_DIR)) {
        return relaunch_elevated("install");
    }
    let dst = PathBuf::from(INSTALL_DIR).join("rb_vcam.dll");
    // Якщо стара версія зайнята службою Frame Server — перейменовуємо її, а не перезаписуємо.
    if dst.exists() && std::fs::remove_file(&dst).is_err() {
        let old = dst.with_extension(format!("old{}.dll", shm::now_ms()));
        std::fs::rename(&dst, &old).context("стара DLL зайнята")?;
    }
    std::fs::copy(&src_dll, &dst).with_context(|| format!("копіювання в {}", dst.display()))?;

    std::fs::create_dir_all(DATA_DIR)?;
    let logf = PathBuf::from(DATA_DIR).join("vcam.log");
    if !logf.exists() {
        std::fs::write(&logf, b"")?;
    }
    // LOCAL SERVICE (S-1-5-19) — обліковий запис служби Frame Server: право писати журнал.
    run_cmd("icacls", &[DATA_DIR, "/grant", "*S-1-5-19:(OI)(CI)M", "/T", "/Q"])?;
    run_cmd("icacls", &[INSTALL_DIR, "/grant", "*S-1-5-19:(OI)(CI)RX", "/T", "/Q"])?;
    run_cmd("regsvr32", &["/s", dst.to_str().unwrap_or_default()])?;
    if !rb_vcam::is_registered() {
        bail!("реєстрація не вдалася");
    }
    println!("Віртуальну камеру встановлено: {}", dst.display());
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let dst = PathBuf::from(INSTALL_DIR).join("rb_vcam.dll");
    if !can_write(Path::new(INSTALL_DIR)) {
        return relaunch_elevated("uninstall");
    }
    if dst.exists() {
        run_cmd("regsvr32", &["/s", "/u", dst.to_str().unwrap_or_default()])?;
    }
    println!("Віртуальну камеру видалено з реєстру (файли в {INSTALL_DIR} можна стерти вручну).");
    Ok(())
}

fn can_write(dir: &Path) -> bool {
    let probe = dir.join(".rb_probe");
    let ok = std::fs::write(&probe, b"x").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

fn run_cmd(cmd: &str, args: &[&str]) -> Result<()> {
    let st = std::process::Command::new(cmd).args(args).status().with_context(|| format!("запуск {cmd}"))?;
    if !st.success() {
        bail!("{cmd} {:?} завершився з кодом {:?}", args, st.code());
    }
    Ok(())
}

fn relaunch_elevated(action: &str) -> Result<()> {
    println!("Потрібні права адміністратора — з'явиться запит UAC…");
    let exe = std::env::current_exe()?;
    let ps = format!(
        "$p = Start-Process -FilePath '{}' -ArgumentList 'vcam','{}' -Verb RunAs -Wait -PassThru; exit $p.ExitCode",
        exe.display(),
        action
    );
    let st = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", &ps])
        .status()?;
    if !st.success() {
        bail!("встановлення з правами адміністратора не вдалося (код {:?})", st.code());
    }
    Ok(())
}
