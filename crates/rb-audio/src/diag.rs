//! Діагностика звуку: у пам'яті тримаються останні секунди сирого мікрофона і готового
//! виходу. Коли голос спотворився, їх можна зберегти у два WAV-файли й порівняти:
//! якщо спотворення є вже в записі мікрофона — винен мікрофон/USB, якщо лише у виході — програма.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};

use crate::pipeline::AudioControls;

const SR: u32 = 48_000;
/// Скільки секунд звуку пам'ятаємо (2 × 5.8 МБ пам'яті).
pub const SECONDS: usize = 30;

struct Ring {
    data: Box<[f32]>,
    pos: usize,
    filled: bool,
}

/// Кільце останніх семплів. Запис із потоку реального часу не блокується:
/// якщо саме йде збереження, шматок просто пропускається.
pub struct Tap(Mutex<Ring>);

impl Default for Tap {
    fn default() -> Self {
        Self(Mutex::new(Ring {
            data: vec![0.0; SR as usize * SECONDS].into_boxed_slice(),
            pos: 0,
            filled: false,
        }))
    }
}

impl std::fmt::Debug for Tap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Tap")
    }
}

impl Tap {
    #[inline]
    pub fn push(&self, x: &[f32]) {
        let Ok(mut r) = self.0.try_lock() else { return };
        let len = r.data.len();
        let mut pos = r.pos;
        for &s in x {
            r.data[pos] = s;
            pos += 1;
            if pos == len {
                pos = 0;
                r.filled = true;
            }
        }
        r.pos = pos;
    }

    /// Копія вмісту в порядку запису (від найстарішого).
    fn snapshot(&self) -> Vec<f32> {
        let r = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if r.filled {
            let mut v = Vec::with_capacity(r.data.len());
            v.extend_from_slice(&r.data[r.pos..]);
            v.extend_from_slice(&r.data[..r.pos]);
            v
        } else {
            r.data[..r.pos].to_vec()
        }
    }
}

fn write_wav(path: &Path, samples: &[f32]) -> Result<()> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // моно
    out.extend_from_slice(&SR.to_le_bytes());
    out.extend_from_slice(&(SR * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    std::fs::File::create(path)
        .and_then(|mut f| f.write_all(&out))
        .with_context(|| format!("запис {}", path.display()))
}

/// Зберігає останні секунди мікрофона і виходу в `dir` як `<name>_mic.wav` та `<name>_out.wav`.
pub fn save(ctl: &AudioControls, dir: &Path, name: &str) -> Result<(PathBuf, PathBuf)> {
    std::fs::create_dir_all(dir).with_context(|| format!("тека {}", dir.display()))?;
    let mic = dir.join(format!("{name}_mic.wav"));
    let out = dir.join(format!("{name}_out.wav"));
    write_wav(&mic, &ctl.diag_mic.snapshot())?;
    write_wav(&out, &ctl.diag_out.snapshot())?;
    Ok((mic, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tap_keeps_latest_samples_in_order() {
        let t = Tap::default();
        let n = SR as usize * SECONDS;
        let v: Vec<f32> = (0..n + 10).map(|i| i as f32).collect();
        t.push(&v);
        let s = t.snapshot();
        assert_eq!(s.len(), n);
        assert_eq!(s[0], 10.0);
        assert_eq!(*s.last().unwrap(), (n + 9) as f32);
    }
}
