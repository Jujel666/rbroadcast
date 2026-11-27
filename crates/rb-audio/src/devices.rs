//! Перелік і пошук аудіопристроїв за частиною назви.

use anyhow::{bail, Result};
use wasapi::{Device, DeviceEnumerator, Direction};

pub fn list_devices(dir: Direction) -> Result<Vec<String>> {
    let en = DeviceEnumerator::new()?;
    let col = en.get_device_collection(dir)?;
    let mut out = Vec::new();
    for i in 0..col.get_nbr_devices()? {
        out.push(col.get_device_at_index(i)?.get_friendlyname()?);
    }
    Ok(out)
}

/// `name = None` → пристрій за замовчуванням. Інакше — перший, чия назва містить рядок
/// (без урахування регістру).
/// Віртуальні кабелі, які не можна брати як мікрофон (інакше програма слухатиме власний вихід).
pub fn is_virtual_cable(name: &str) -> bool {
    let n = name.to_lowercase();
    n.contains("cable output") || n.contains("vb-audio") || n.contains("voicemeeter")
}

pub fn find_device(dir: Direction, name: Option<&str>) -> Result<Device> {
    let en = DeviceEnumerator::new()?;
    let Some(name) = name else {
        let def = en.get_default_device(dir)?;
        if dir == Direction::Capture && is_virtual_cable(&def.get_friendlyname()?) {
            // VB-Cable при встановленні стає пристроєм запису за замовчуванням — шукаємо справжній
            // мікрофон: спершу окремий (не віртуальний, не вбудований у веб-камеру), потім будь-який.
            let col = en.get_device_collection(dir)?;
            let mut fallback = None;
            for i in 0..col.get_nbr_devices()? {
                let d = col.get_device_at_index(i)?;
                let n = d.get_friendlyname()?.to_lowercase();
                if is_virtual_cable(&n) || n.contains("nvidia broadcast") || n.contains("rbroadcast") {
                    continue;
                }
                if n.contains("webcam") || n.contains("camera") {
                    fallback.get_or_insert(d);
                    continue;
                }
                return Ok(d);
            }
            return fallback.ok_or_else(|| anyhow::anyhow!("не знайдено жодного справжнього мікрофона"));
        }
        return Ok(def);
    };
    let needle = name.to_lowercase();
    let col = en.get_device_collection(dir)?;
    for i in 0..col.get_nbr_devices()? {
        let d = col.get_device_at_index(i)?;
        if d.get_friendlyname()?.to_lowercase().contains(&needle) {
            return Ok(d);
        }
    }
    bail!("пристрій «{name}» не знайдено ({dir:?})")
}
