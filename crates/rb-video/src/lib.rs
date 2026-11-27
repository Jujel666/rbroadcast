//! Захоплення камери (Media Foundation), нейромережевий матинг, ефекти фону.

pub mod capture;
pub mod effects;
pub mod matting;

pub use capture::{camera_modes, list_cameras, mf_init, Capture, CaptureConfig, CaptureStats};
pub use effects::{BgMode, EffectSettings, EffectStats, EffectsPipeline};
pub use rb_infer::Device;
