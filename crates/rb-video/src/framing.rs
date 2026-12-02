//! Автокадрування (камера «стежить» за людиною, як Center Stage) і відзеркалення.
//!
//! Положення голови беремо з маски RVM, яку й так рахує нейромережа для ефектів фону:
//! верх силуету — маківка, центр мас верхньої частини — центр обличчя, ширина на рівні
//! плечей — масштаб. Окрема модель детектора обличчя не потрібна.

use std::sync::Arc;

use rayon::prelude::*;
use rb_core::Frame;

use crate::effects::{keep_pooled, take_pooled};

/// Найбільше наближення (частка кадру, яку лишаємо: 0.5 = зум ×2).
const MIN_CROP: f32 = 0.5;

/// Плавне стеження за людиною за маскою.
#[derive(Default)]
pub struct AutoFrame {
    /// Поточний кадр: центр x, центр y, ширина (пікселі вихідного кадру).
    cur: Option<[f32; 3]>,
    lost: u32,
}

impl AutoFrame {
    pub fn reset(&mut self) {
        self.cur = None;
        self.lost = 0;
    }

    /// Оновлює ціль за маскою `alpha` (w×h, 0..1) і плавно рухає кадр до неї.
    pub fn update(&mut self, alpha: &[f32], w: usize, h: usize) {
        if alpha.len() < w * h || w < 64 || h < 64 {
            return;
        }
        let (wf, hf) = (w as f32, h as f32);
        let full = [wf / 2.0, hf / 2.0, wf];
        const STEP: usize = 8;
        let row = |y: usize| {
            let r = &alpha[y * w..(y + 1) * w];
            let (mut n, mut sx, mut lo, mut hi) = (0u32, 0f32, usize::MAX, 0usize);
            for x in (0..w).step_by(STEP) {
                if r[x] > 0.5 {
                    n += 1;
                    sx += x as f32;
                    lo = lo.min(x);
                    hi = hi.max(x);
                }
            }
            (n, sx, lo, hi)
        };

        // Маківка: перший рядок, де силует ширший за кілька точок (шум маски ігноруємо).
        let top = (0..h).step_by(STEP).find(|&y| row(y).0 >= 3);
        let target = match top {
            None => {
                self.lost += 1;
                // Людина пішла з кадру — через ~1 с плавно повертаємось до повного кадру.
                if self.lost < 30 {
                    return;
                }
                full
            }
            Some(top) => {
                self.lost = 0;
                // Центр обличчя — центр мас верхньої шостої частини кадру від маківки.
                let (mut n, mut sx) = (0u32, 0f32);
                for y in (top..(top + h / 6).min(h)).step_by(STEP) {
                    let (rn, rs, _, _) = row(y);
                    n += rn;
                    sx += rs;
                }
                let cx = if n > 0 { sx / n as f32 } else { wf / 2.0 };
                // Ширина плечей ~на 28% висоти кадру нижче маківки.
                let (sn, _, lo, hi) = row((top + h * 28 / 100).min(h - 1));
                let shoulders = if sn >= 3 { (hi - lo) as f32 } else { hf * 0.35 };
                let cw = (shoulders * 2.4).clamp(wf * MIN_CROP, wf);
                let ch = cw * hf / wf;
                // Маківка — на 10% висоти кадру від верхнього краю.
                let cy = top as f32 - 0.10 * ch + ch / 2.0;
                [cx, cy, cw]
            }
        };

        let cur = self.cur.get_or_insert(full);
        // Мертва зона: дрібні рухи голови не смикають кадр; великі — плавний наїзд.
        let dead = cur[2] * 0.04;
        for (i, k) in [(0, 0.05f32), (1, 0.05), (2, 0.03)] {
            let d = target[i] - cur[i];
            let k = if d.abs() < dead { k * 0.15 } else { k };
            cur[i] += d * k;
        }
    }

    /// Поточна область (x0, y0, ширина, висота) або None — повний кадр.
    pub fn crop(&self, w: usize, h: usize) -> Option<[f32; 4]> {
        let [cx, cy, cw] = self.cur?;
        let (wf, hf) = (w as f32, h as f32);
        let cw = cw.clamp(wf * MIN_CROP, wf);
        if cw >= wf - 1.0 {
            return None;
        }
        let ch = cw * hf / wf;
        let x0 = (cx - cw / 2.0).clamp(0.0, wf - cw);
        let y0 = (cy - ch / 2.0).clamp(0.0, hf - ch);
        Some([x0, y0, cw, ch])
    }
}

/// Масштабування області кадру на весь вихід + відзеркалення, одним проходом.
#[derive(Default)]
pub struct Transformer {
    pool: Vec<Arc<Frame>>,
    /// Для кожного вихідного x: (індекс лівого пікселя, вага правого 0..=256).
    xs: Vec<(u32, u32)>,
}

impl Transformer {
    pub fn apply(&mut self, src: &Arc<Frame>, crop: Option<[f32; 4]>, mirror_h: bool, mirror_v: bool) -> Arc<Frame> {
        if crop.is_none() && !mirror_h && !mirror_v {
            return src.clone();
        }
        let (w, h) = (src.width as usize, src.height as usize);
        let [x0, y0, cw, ch] = crop.unwrap_or([0.0, 0.0, w as f32, h as f32]);
        let (sx, sy) = (cw / w as f32, ch / h as f32);

        self.xs.clear();
        self.xs.extend((0..w).map(|ox| {
            let ox = if mirror_h { w - 1 - ox } else { ox };
            let fx = (x0 + (ox as f32 + 0.5) * sx - 0.5).clamp(0.0, (w - 1) as f32);
            let i = (fx as usize).min(w - 2);
            (i as u32, ((fx - i as f32) * 256.0) as u32)
        }));

        let mut out = take_pooled(&mut self.pool, src);
        let dst = &mut Arc::get_mut(&mut out).expect("буфер вільний").data;
        let (xs, s) = (&self.xs, &src.data);
        dst.par_chunks_mut(w * 4).enumerate().for_each(|(oy, drow)| {
            let oy = if mirror_v { h - 1 - oy } else { oy };
            let fy = (y0 + (oy as f32 + 0.5) * sy - 0.5).clamp(0.0, (h - 1) as f32);
            let y = (fy as usize).min(h - 2);
            let wy = ((fy - y as f32) * 256.0) as u32;
            let (r0, r1) = (&s[y * w * 4..(y + 1) * w * 4], &s[(y + 1) * w * 4..(y + 2) * w * 4]);
            for (d, &(i, wx)) in drow.chunks_exact_mut(4).zip(xs) {
                let i = i as usize * 4;
                for c in 0..3 {
                    let top = r0[i + c] as u32 * (256 - wx) + r0[i + 4 + c] as u32 * wx;
                    let bot = r1[i + c] as u32 * (256 - wx) + r1[i + 4 + c] as u32 * wx;
                    d[c] = ((top * (256 - wy) + bot * wy + 32768) >> 16) as u8;
                }
                d[3] = 255;
            }
        });
        keep_pooled(&mut self.pool, &out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: u32, h: u32) -> Arc<Frame> {
        let data = (0..w * h).flat_map(|i| [(i % w) as u8, (i / w) as u8, 0, 255]).collect();
        Arc::new(Frame { width: w, height: h, data, timestamp_hns: 0, captured_at: std::time::Instant::now(), seq: 0 })
    }

    #[test]
    fn mirror_h_flips_columns() {
        let f = frame(16, 8);
        let mut t = Transformer::default();
        let o = t.apply(&f, None, true, false);
        assert_eq!(o.data[0], 15); // перший піксель = колишній останній
        assert_eq!(o.data[15 * 4], 0);
    }

    #[test]
    fn autoframe_zooms_on_head() {
        let (w, h) = (320usize, 180usize);
        // «Людина»: голова 40 px у центрі зверху, плечі 80 px.
        let mut a = vec![0f32; w * h];
        for y in 40..h {
            let half = if y < 80 { 20 } else { 40 };
            for x in (160 - half)..(160 + half) {
                a[y * w + x] = 1.0;
            }
        }
        let mut af = AutoFrame::default();
        for _ in 0..300 {
            af.update(&a, w, h);
        }
        let [x0, _, cw, _] = af.crop(w, h).expect("має наблизити");
        assert!(cw < w as f32 * 0.8, "ширина {cw}");
        assert!((x0 + cw / 2.0 - 160.0).abs() < 10.0);
    }
}
