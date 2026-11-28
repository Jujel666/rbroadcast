//! Обгортка над ONNX Runtime.
//!
//! Провайдер за замовчуванням — DirectML: працює на будь-якій DX12-відеокарті, вже є в
//! Windows і не вимагає встановлення CUDA/cuDNN. Для RTX 4070 Ti SUPER цього з запасом
//! вистачає для RVM у реальному часі. TensorRT/CUDA можна додати пізніше як опцію.

use std::path::Path;
use std::sync::OnceLock;

use anyhow::{anyhow, Context, Result};
use ort::ep;
use ort::environment::Environment;
use ort::session::builder::GraphOptimizationLevel;

pub use ort;
pub use ort::session::{Session, SessionOutputs};
pub use ort::value::{DynValue, Tensor};

static ENV: OnceLock<Environment> = OnceLock::new();

fn env() -> Result<&'static Environment> {
    if let Some(e) = ENV.get() {
        return Ok(e);
    }
    let e = ort::init()
        .with_name("rbroadcast")
        .build()
        .map_err(|e| anyhow!("ONNX Runtime init: {e}"))?;
    let _ = ENV.set(e);
    Ok(ENV.get().expect("env set"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Device {
    /// DirectML на відеокарті.
    Gpu,
    /// Резервний варіант (повільно для відео, але завжди працює).
    Cpu,
}

/// Створює сесію для моделі з файлу.
pub fn load_session(path: &Path, device: Device) -> Result<Session> {
    let env = env()?;
    let mut b = Session::builder(env)
        .map_err(|e| anyhow!("{e}"))?
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .map_err(|e| anyhow!("{e}"))?
        // Потоки ONNX Runtime за замовчуванням «крутяться» в очікуванні роботи між кадрами —
        // це десятки відсотків CPU даремно (і менше FPS у грі). Вимикаємо: вони засинають.
        .with_intra_op_spinning(false)
        .map_err(|e| anyhow!("{e}"))?
        .with_inter_op_spinning(false)
        .map_err(|e| anyhow!("{e}"))?;
    if device == Device::Gpu {
        // DirectML не підтримує memory pattern і паралельне виконання графа.
        b = b
            .with_memory_pattern(false)
            .map_err(|e| anyhow!("{e}"))?
            .with_parallel_execution(false)
            .map_err(|e| anyhow!("{e}"))?
            // На GPU рахує відеокарта; CPU-потоків ORT вистачить двох (дрібні операції й копії).
            .with_intra_threads(2)
            .map_err(|e| anyhow!("{e}"))?
            // Фіксуємо відомі розміри: DirectML краще оптимізує статичні форми.
            .with_dimension_override("batch_size", 1)
            .map_err(|e| anyhow!("{e}"))?
            .with_execution_providers([ep::DirectML::default()
                .with_performance_preference(ep::directml::PerformancePreference::HighPerformance)
                .build()
                .error_on_failure()])
            .map_err(|e| anyhow!("DirectML: {e}"))?;
    } else {
        b = b.with_intra_threads(4).map_err(|e| anyhow!("{e}"))?;
    }
    b.commit_from_file(path)
        .map_err(|e| anyhow!("{e}"))
        .with_context(|| format!("завантаження моделі {}", path.display()))
}
