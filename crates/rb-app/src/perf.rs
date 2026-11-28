//! Скільки ресурсів комп'ютера займає сама програма (для вкладки «Загальне»).

use std::time::Instant;

use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

pub struct ProcStats {
    last: Option<(Instant, u64)>,
    /// Навантаження CPU у відсотках від одного ядра.
    pub cpu_core_pct: f32,
    /// Навантаження у відсотках від усього процесора.
    pub cpu_total_pct: f32,
    pub mem_mb: f32,
    cores: f32,
}

impl Default for ProcStats {
    fn default() -> Self {
        Self {
            last: None,
            cpu_core_pct: 0.0,
            cpu_total_pct: 0.0,
            mem_mb: 0.0,
            cores: std::thread::available_parallelism().map_or(1, |n| n.get()) as f32,
        }
    }
}

fn ft(t: FILETIME) -> u64 {
    ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64
}

impl ProcStats {
    /// Оновлює не частіше разу на секунду (дешево — два системні виклики).
    pub fn tick(&mut self) {
        if self.last.is_some_and(|(t, _)| t.elapsed().as_secs_f32() < 1.0) {
            return;
        }
        unsafe {
            let p = GetCurrentProcess();
            let (mut c, mut e, mut k, mut u) = Default::default();
            if GetProcessTimes(p, &mut c, &mut e, &mut k, &mut u).is_ok() {
                let busy = ft(k) + ft(u); // одиниці 100 нс
                let now = Instant::now();
                if let Some((t0, b0)) = self.last {
                    let wall = now.duration_since(t0).as_secs_f32();
                    self.cpu_core_pct = (busy - b0) as f32 / 1e7 / wall * 100.0;
                    self.cpu_total_pct = self.cpu_core_pct / self.cores;
                }
                self.last = Some((now, busy));
            }
            let mut m = PROCESS_MEMORY_COUNTERS { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
            if GetProcessMemoryInfo(p, &mut m, m.cb).is_ok() {
                self.mem_mb = m.WorkingSetSize as f32 / (1024.0 * 1024.0);
            }
        }
    }
}
