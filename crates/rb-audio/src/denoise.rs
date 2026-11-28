//! Шумозаглушення на DeepFilterNet3 (аналог Noise Removal з Maxine Audio Effects).
//!
//! Модель працює на 48 кГц кадрами по `hop_size` (480 семплів = 10 мс).
//!
//! Що зроблено для природності голосу:
//! * пост-фільтр вимкнено — він додатково притискав слабкі гармоніки голосу;
//! * поріг «тиші» знижено до -15 dB SNR — тихі закінчення слів більше не обнуляються;
//! * при чистій мові (SNR > 35 dB) модель пропускає сигнал без змін;
//! * «natural blend»: коли ти говориш, до результату домішується трохи оригінального
//!   голосу, вирівняного за затримкою моделі. Шум у цей момент маскується голосом,
//!   а тембр і «тіло» голосу повертаються. У паузах домішку плавно прибрано.

use anyhow::Result;
use df::tract::{DfParams, DfTract, ReduceMask, RuntimeParams};
use ndarray::Array2;

pub struct Denoiser {
    df: DfTract,
    noisy: Array2<f32>,
    enh: Array2<f32>,
    atten_lim_db: f32,
    /// Оцінка SNR останнього кадру (dB) — корисно для індикатора в UI.
    pub last_lsnr: f32,
    // --- natural blend ---
    delay: usize,
    dry_line: Vec<f32>,
    dry_pos: usize,
    dry_gain: f32,
    /// Скільки оригінального голосу домішувати під час мови (0..1).
    pub natural: f32,
}

fn make_runtime(atten_lim_db: f32) -> RuntimeParams {
    RuntimeParams::default_with_ch(1)
        .with_atten_lim(atten_lim_db)
        .with_post_filter(0.0)
        .with_thresholds(-15.0, 35.0, 35.0)
        .with_mask_reduce(ReduceMask::MAX)
}

impl Denoiser {
    pub fn new(atten_lim_db: f32) -> Result<Self> {
        let df = DfTract::new(DfParams::default(), &make_runtime(atten_lim_db))?;
        let delay = measure_delay(&df)?;
        log::info!("DeepFilterNet: затримка {} семплів ({:.1} мс)", delay, delay as f32 / 48.0);
        let hop = df.hop_size;
        Ok(Self {
            noisy: Array2::zeros((1, hop)),
            enh: Array2::zeros((1, hop)),
            df,
            atten_lim_db,
            last_lsnr: 0.0,
            delay,
            dry_line: vec![0.0; delay + hop + 1],
            dry_pos: 0,
            dry_gain: 0.0,
            natural: 0.35,
        })
    }

    pub fn sample_rate(&self) -> usize {
        self.df.sr
    }

    pub fn hop_size(&self) -> usize {
        self.df.hop_size
    }

    /// Затримка моделі в семплах (виміряна при старті).
    pub fn delay_samples(&self) -> usize {
        self.delay
    }

    pub fn set_atten_lim(&mut self, db: f32) {
        if (db - self.atten_lim_db).abs() > 0.01 {
            self.atten_lim_db = db;
            self.df.set_atten_lim(db);
        }
    }

    /// Обробляє рівно один кадр (`hop_size` семплів) на місці.
    pub fn process_hop(&mut self, frame: &mut [f32]) -> Result<()> {
        debug_assert_eq!(frame.len(), self.df.hop_size);
        self.noisy
            .as_slice_mut()
            .expect("contiguous")
            .copy_from_slice(frame);
        self.last_lsnr = self.df.process(self.noisy.view(), self.enh.view_mut())?;
        let enh = self.enh.as_slice().expect("contiguous");

        // Ціль домішку: повна при впевненій мові (SNR >= 12 dB), нуль при SNR <= 3 dB.
        let speech = ((self.last_lsnr - 3.0) / 9.0).clamp(0.0, 1.0);
        let target = speech * self.natural * 0.35;
        let len = self.dry_line.len();
        for (i, s) in frame.iter_mut().enumerate() {
            let x = *s;
            // Атака ~5 мс, відпускання ~60 мс.
            let k = if target > self.dry_gain { 0.004 } else { 0.00035 };
            self.dry_gain += (target - self.dry_gain) * k;
            self.dry_line[self.dry_pos] = x;
            let read = (self.dry_pos + len - self.delay) % len;
            let dry = self.dry_line[read];
            self.dry_pos = (self.dry_pos + 1) % len;
            *s = enh[i] + self.dry_gain * dry;
        }
        Ok(())
    }
}

/// Вимірює реальну затримку моделі: проганяє шум через копію моделі з майже повним
/// «прозорим» режимом і шукає зсув з максимальною кореляцією.
fn measure_delay(df: &DfTract) -> Result<usize> {
    let mut m = df.clone();
    m.set_atten_lim(1.0); // 1 dB → вихід майже цілком складається з (затриманого) входу
    let hop = m.hop_size;
    let frames = 40;
    let mut rng = 0x1234_5678u32;
    let mut input = Vec::with_capacity(hop * frames);
    for _ in 0..hop * frames {
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        input.push(((rng as f32 / u32::MAX as f32) - 0.5) * 0.2);
    }
    let mut output = vec![0f32; input.len()];
    let mut a = Array2::<f32>::zeros((1, hop));
    let mut b = Array2::<f32>::zeros((1, hop));
    for f in 0..frames {
        a.as_slice_mut().unwrap().copy_from_slice(&input[f * hop..(f + 1) * hop]);
        m.process(a.view(), b.view_mut())?;
        output[f * hop..(f + 1) * hop].copy_from_slice(b.as_slice().unwrap());
    }
    let max_lag = hop * 6;
    let start = hop * 10;
    let (mut best, mut best_lag) = (f32::MIN, 0);
    for lag in 0..max_lag {
        let mut c = 0.0;
        for i in start..input.len() - max_lag {
            c += input[i] * output[i + lag];
        }
        if c > best {
            best = c;
            best_lag = lag;
        }
    }
    Ok(best_lag)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_is_reasonable() {
        let d = Denoiser::new(40.0).unwrap();
        // STFT 960/480 + lookahead 2 кадри → очікуємо в межах 10..60 мс.
        assert!(d.delay >= 480 && d.delay <= 2880, "delay {}", d.delay);
    }
}
