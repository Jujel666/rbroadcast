//! Захоплення камери (Media Foundation), нейромережевий матинг, ефекти фону.

pub mod capture;
pub mod effects;
pub mod framing;
pub mod matting;

pub use capture::{camera_modes, list_cameras, mf_init, Capture, CaptureConfig, CaptureStats};
pub use effects::{BgMode, EffectSettings, EffectStats, EffectsPipeline};
pub use rb_infer::Device;

/// Один спільний пул rayon на весь процес (ефекти, підготовка кадру для мережі,
/// конвертація в NV12 для віртуальної камери): 4 потоки зі зниженим пріоритетом.
/// Без цього кожен пул і глобальний пул (= кількість логічних ядер) тримали б
/// десятки потоків, що «крутяться» в очікуванні роботи й заважають грі.
pub fn init_thread_pool() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let n = std::env::var("RB_FX_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or(4);
        let r = rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            .thread_name(|i| format!("rb-pool-{i}"))
            .start_handler(|_| rb_core::lower_thread_priority())
            .build_global();
        if let Err(e) = r {
            log::debug!("пул rayon уже створено: {e}");
        }
    });
}
