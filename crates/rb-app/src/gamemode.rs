//! Ігровий режим: стежимо за завантаженням GPU (NVML з драйвера NVIDIA) і, коли гра
//! навантажує відеокарту, полегшуємо нейромережу (половинна роздільність входу).
//! Гістерезис, щоб режим не «стрибав»: вмикаємо після 3 с >= 88%, вимикаємо після 10 с < 65%.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::GameMode;

pub struct GameMonitor {
    pub gpu_util: Arc<AtomicU32>,
    pub available: Arc<AtomicBool>,
    auto_light: Arc<AtomicBool>,
    _thread: Option<std::thread::JoinHandle<()>>,
}

impl GameMonitor {
    pub fn start() -> Self {
        let gpu_util = Arc::new(AtomicU32::new(0));
        let available = Arc::new(AtomicBool::new(false));
        let auto_light = Arc::new(AtomicBool::new(false));
        let thread = {
            let (gpu_util, available, auto_light) = (gpu_util.clone(), available.clone(), auto_light.clone());
            std::thread::Builder::new()
                .name("rb-gamemode".into())
                .spawn(move || monitor(gpu_util, available, auto_light))
                .ok()
        };
        Self { gpu_util, available, auto_light, _thread: thread }
    }

    pub fn is_light(&self, mode: GameMode) -> bool {
        match mode {
            GameMode::On => true,
            GameMode::Off => false,
            GameMode::Auto => self.auto_light.load(Ordering::Relaxed),
        }
    }

    pub fn util(&self) -> Option<u32> {
        self.available.load(Ordering::Relaxed).then(|| self.gpu_util.load(Ordering::Relaxed))
    }
}

fn monitor(util: Arc<AtomicU32>, available: Arc<AtomicBool>, light: Arc<AtomicBool>) {
    let nvml = match nvml_wrapper::Nvml::init() {
        Ok(n) => n,
        Err(e) => {
            log::warn!("NVML недоступний ({e}) — ігровий режим «Авто» не працюватиме");
            return;
        }
    };
    let dev = match nvml.device_by_index(0) {
        Ok(d) => d,
        Err(e) => return log::warn!("NVML: {e}"),
    };
    available.store(true, Ordering::Relaxed);
    let mut high_since: Option<Instant> = None;
    let mut low_since: Option<Instant> = None;
    loop {
        if let Ok(u) = dev.utilization_rates() {
            util.store(u.gpu, Ordering::Relaxed);
            let now = Instant::now();
            if u.gpu >= 88 {
                low_since = None;
                let t = *high_since.get_or_insert(now);
                if !light.load(Ordering::Relaxed) && now - t >= Duration::from_secs(3) {
                    light.store(true, Ordering::Relaxed);
                    log::info!("Ігровий режим: GPU {}% — полегшую обробку", u.gpu);
                }
            } else if u.gpu < 65 {
                high_since = None;
                let t = *low_since.get_or_insert(now);
                if light.load(Ordering::Relaxed) && now - t >= Duration::from_secs(10) {
                    light.store(false, Ordering::Relaxed);
                    log::info!("Ігровий режим: GPU {}% — повна якість", u.gpu);
                }
            } else {
                high_since = None;
                low_since = None;
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}
