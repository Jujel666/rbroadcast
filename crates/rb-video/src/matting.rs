//! Robust Video Matting (RVM) — нейромережа, що відділяє людину від фону.
//!
//! Чому RVM: вона рекурентна (пам'ятає попередні кадри через стани r1..r4), тому край
//! не «мерехтить» між кадрами, і вона добре тримає волосся завдяки вбудованому
//! guided-filter refiner на повній роздільності. Це найближчий відкритий аналог
//! Background Removal з NVIDIA Maxine.
//!
//! FP16-модель на NVIDIA RTX через DirectML виконується на тензорних ядрах
//! (драйвер підставляє metacommands для згорток/GEMM у half precision).
//!
//! Входи:  src [1,3,H,W] RGB 0..1, r1i..r4i (стани), downsample_ratio [1] (завжди f32)
//! Виходи: fgr [1,3,H,W], pha [1,1,H,W], r1o..r4o

use std::path::Path;

use anyhow::{anyhow, Result};
use half::f16;
use rayon::prelude::*;
use rb_core::Frame;
use rb_infer::ort::session::{HasSelectedOutputs, OutputSelector, RunOptions, SessionInputValue};
use rb_infer::ort::value::TensorElementType;
use rb_infer::{Device, DynValue, Session, Tensor};

pub struct Matting {
    session: Session,
    fp16: bool,
    states: Option<[DynValue; 4]>,
    size: (u32, u32),
    src32: Option<Tensor<f32>>,
    src16: Option<Tensor<f16>>,
    /// Частка роздільності для основної мережі. RVM рекомендує 0.25 для 1080p, 0.4 для 720p.
    pub downsample: f32,
    /// Розбивка часу останнього кадру, мс: [підготовка, мережа, виходи].
    pub timings: [f32; 3],
    /// Дільник роздільності входу мережі: 1 = повний кадр, 2 = вдвічі менший (у 4 рази менше даних).
    pub scale: u32,
    pha: Vec<f32>,
    run_opts: RunOptions<HasSelectedOutputs>,
}

impl Matting {
    pub fn load(model: &Path, device: Device) -> Result<Self> {
        let session = rb_infer::load_session(model, device)?;
        let fp16 = session
            .inputs()
            .iter()
            .find(|i| i.name() == "src")
            .and_then(|i| i.dtype().tensor_type())
            .map(|t| t == TensorElementType::Float16)
            .unwrap_or(false);
        log::info!("RVM: точність {}", if fp16 { "FP16 (тензорні ядра)" } else { "FP32" });
        for i in session.inputs() {
            log::debug!("RVM вхід {}: {:?}", i.name(), i.dtype());
        }
        for o in session.outputs() {
            log::debug!("RVM вихід {}: {:?}", o.name(), o.dtype());
        }
        Ok(Self {
            session,
            fp16,
            states: None,
            size: (0, 0),
            src32: None,
            src16: None,
            downsample: 0.25,
            timings: [0.0; 3],
            scale: 1,
            pha: Vec::new(),
            // fgr (передній план) нам не потрібен — не тягнемо 12 MB з GPU щокадру.
            run_opts: RunOptions::new()
                .map_err(|e| anyhow!("{e}"))?
                .with_outputs(
                    OutputSelector::no_default()
                        .with("pha")
                        .with("r1o")
                        .with("r2o")
                        .with("r3o")
                        .with("r4o"),
                ),
        })
    }

    pub fn is_fp16(&self) -> bool {
        self.fp16
    }

    /// Скидає пам'ять мережі (наприклад, після різкої зміни сцени).
    pub fn reset(&mut self) {
        self.states = None;
    }

    pub fn recommended_downsample(w: u32, h: u32) -> f32 {
        let px = (w * h) as f32;
        // ~ 512x288 пікселів для основної мережі — компроміс якості та швидкості.
        (512.0 * 288.0 / px).sqrt().clamp(0.2, 1.0)
    }

    fn zero_state(&self) -> Result<DynValue> {
        Ok(if self.fp16 {
            Tensor::from_array(([1usize, 1, 1, 1], vec![f16::ZERO]))
                .map_err(|e| anyhow!("{e}"))?
                .into_dyn()
        } else {
            Tensor::from_array(([1usize, 1, 1, 1], vec![0f32]))
                .map_err(|e| anyhow!("{e}"))?
                .into_dyn()
        })
    }

    /// Обчислює альфа-маску (0..1) для кадру; записує у `alpha` (w*h).
    pub fn infer(&mut self, frame: &Frame, alpha: &mut Vec<f32>) -> Result<()> {
        let t0 = std::time::Instant::now();
        let (fw, fh) = (frame.width as usize, frame.height as usize);
        let s = self.scale.max(1) as usize;
        let (w, h) = (fw / s, fh / s);
        if self.size != (w as u32, h as u32) {
            self.size = (w as u32, h as u32);
            self.states = None;
        }

        // BGRA u8 -> планарний RGB 0..1 (NCHW) одразу в потрібний тип (f16/f32),
        // з усередненням блоків s×s при зменшенні.
        let plane = w * h;
        // Вхідний тензор створюється один раз на розмір і заповнюється на місці — без копіювання
        // 12 MB щокадру.
        let shape = [1usize, 3, h, w];
        if self.fp16 {
            if self.src16.as_ref().is_none_or(|t| t.shape().iter().map(|&d| d as usize).ne(shape)) {
                self.src16 = Some(Tensor::from_array((shape, vec![f16::ZERO; plane * 3])).map_err(|e| anyhow!("{e}"))?);
            }
            let t = self.src16.as_mut().expect("tensor");
            to_planar(&frame.data, fw, s, w, t.extract_tensor_mut().1);
        } else {
            if self.src32.as_ref().is_none_or(|t| t.shape().iter().map(|&d| d as usize).ne(shape)) {
                self.src32 = Some(Tensor::from_array((shape, vec![0f32; plane * 3])).map_err(|e| anyhow!("{e}"))?);
            }
            let t = self.src32.as_mut().expect("tensor");
            to_planar(&frame.data, fw, s, w, t.extract_tensor_mut().1);
        }
        let ratio = Tensor::from_array(([1usize], vec![self.downsample]))
            .map_err(|e| anyhow!("{e}"))?;
        let states: [DynValue; 4] = match self.states.take() {
            Some(s) => s,
            None => [self.zero_state()?, self.zero_state()?, self.zero_state()?, self.zero_state()?],
        };
        let [r1, r2, r3, r4] = states;
        let src: SessionInputValue = match (&self.src16, &self.src32) {
            (Some(t), _) if self.fp16 => t.into(),
            (_, Some(t)) => t.into(),
            _ => return Err(anyhow!("немає вхідного тензора")),
        };

        let t1 = std::time::Instant::now();
        let mut out = self
            .session
            .run_with_options(
                rb_infer::ort::inputs![
                    "src" => src,
                    "r1i" => r1,
                    "r2i" => r2,
                    "r3i" => r3,
                    "r4i" => r4,
                    "downsample_ratio" => ratio,
                ],
                &self.run_opts,
            )
            .map_err(|e| anyhow!("RVM: {e}"))?;
        let t2 = std::time::Instant::now();

        // Маска мережі (w×h) -> f32 0..1. На повній роздільності пишемо одразу в результат
        // (без проміжної копії 8 MB).
        alpha.resize(fw * fh, 0.0);
        let dst: &mut [f32] = if s == 1 {
            &mut alpha[..plane]
        } else {
            self.pha.resize(plane, 0.0);
            &mut self.pha
        };
        if self.fp16 {
            let (_, pha) = out["pha"].try_extract_tensor::<f16>().map_err(|e| anyhow!("{e}"))?;
            dst.par_chunks_mut(4096).zip(pha[..plane].par_chunks(4096)).for_each(|(d, s)| {
                for (d, s) in d.iter_mut().zip(s) {
                    *d = s.to_f32().clamp(0.0, 1.0);
                }
            });
        } else {
            let (_, pha) = out["pha"].try_extract_tensor::<f32>().map_err(|e| anyhow!("{e}"))?;
            dst.copy_from_slice(&pha[..plane]);
        }
        // Повертаємо до роздільності кадру (білінійно), якщо рахували на зменшеному.
        if s != 1 {
            upscale_bilinear(&self.pha, w, h, alpha, fw, fh);
        }

        let take = |out: &mut rb_infer::SessionOutputs, n: &str| -> Result<DynValue> {
            out.remove(n).ok_or_else(|| anyhow!("немає виходу {n}"))
        };
        self.states = Some([
            take(&mut out, "r1o")?,
            take(&mut out, "r2o")?,
            take(&mut out, "r3o")?,
            take(&mut out, "r4o")?,
        ]);
        let ms = |a: std::time::Instant, b: std::time::Instant| (b - a).as_secs_f32() * 1000.0;
        self.timings = [ms(t0, t1), ms(t1, t2), ms(t2, std::time::Instant::now())];
        Ok(())
    }
}

/// Тип елемента вхідного тензора: заповнення рядка з f32.
trait PlaneElem: Copy + Send + Sync {
    fn fill(dst: &mut [Self], src: &[f32]);
}

impl PlaneElem for f32 {
    fn fill(dst: &mut [f32], src: &[f32]) {
        dst.copy_from_slice(src);
    }
}

impl PlaneElem for f16 {
    /// Пакетне перетворення: інструкції F16C (по 8 значень за раз) замість поелементного.
    fn fill(dst: &mut [f16], src: &[f32]) {
        use half::slice::HalfFloatSliceExt;
        dst.convert_from_f32_slice(src);
    }
}

/// BGRA кадр (ширина `fw`) -> три площини R, G, B (0..1) шириною `w` у `out` (len = 3*w*h).
/// Рядок спершу розкладається на три f32-рядки (векторизується), потім пакетно в тип тензора.
fn to_planar<T: PlaneElem>(bgra: &[u8], fw: usize, s: usize, w: usize, out: &mut [T]) {
    let plane = out.len() / 3;
    let (r, rest) = out.split_at_mut(plane);
    let (g, b) = rest.split_at_mut(plane);
    let norm = 1.0 / (255.0 * (s * s) as f32);
    r.par_chunks_mut(w)
        .zip(g.par_chunks_mut(w))
        .zip(b.par_chunks_mut(w))
        .enumerate()
        .for_each_init(
            || vec![0f32; w * 3],
            |tmp, (y, ((r, g), b))| {
                let (tr, rest) = tmp.split_at_mut(w);
                let (tg, tb) = rest.split_at_mut(w);
                if s == 1 {
                    let (px, _) = bgra[y * fw * 4..(y * fw + w) * 4].as_chunks::<4>();
                    for (((p, r), g), b) in px.iter().zip(tr.iter_mut()).zip(tg.iter_mut()).zip(tb.iter_mut()) {
                        *b = p[0] as f32 * norm;
                        *g = p[1] as f32 * norm;
                        *r = p[2] as f32 * norm;
                    }
                } else {
                    for x in 0..w {
                        let mut acc = [0u32; 3];
                        for dy in 0..s {
                            let row = &bgra[((y * s + dy) * fw + x * s) * 4..];
                            for dx in 0..s {
                                let p = &row[dx * 4..dx * 4 + 3];
                                acc[0] += p[0] as u32;
                                acc[1] += p[1] as u32;
                                acc[2] += p[2] as u32;
                            }
                        }
                        tb[x] = acc[0] as f32 * norm;
                        tg[x] = acc[1] as f32 * norm;
                        tr[x] = acc[2] as f32 * norm;
                    }
                }
                T::fill(r, tr);
                T::fill(g, tg);
                T::fill(b, tb);
            },
        );
}

/// Білінійне збільшення одноканальної маски.
fn upscale_bilinear(src: &[f32], sw: usize, sh: usize, dst: &mut [f32], dw: usize, dh: usize) {
    let sx = sw as f32 / dw as f32;
    let sy = sh as f32 / dh as f32;
    dst.par_chunks_mut(dw).enumerate().for_each(|(y, row)| {
        let fy = ((y as f32 + 0.5) * sy - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = fy as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let ty = fy - y0 as f32;
        let (r0, r1) = (&src[y0 * sw..(y0 + 1) * sw], &src[y1 * sw..(y1 + 1) * sw]);
        for (x, d) in row.iter_mut().enumerate() {
            let fx = ((x as f32 + 0.5) * sx - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = fx as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let tx = fx - x0 as f32;
            let top = r0[x0] + (r0[x1] - r0[x0]) * tx;
            let bot = r1[x0] + (r1[x1] - r1[x0]) * tx;
            *d = top + (bot - top) * ty;
        }
    });
}

#[cfg(test)]
mod bench {
    use super::*;

    #[test]
    #[ignore]
    fn bench_planar() {
        let (w, h) = (1920usize, 1080usize);
        let data: Vec<u8> = (0..w * h * 4).map(|i| (i * 7 % 251) as u8).collect();
        let mut out = vec![f16::ZERO; w * h * 3];
        let n = 30;
        let t0 = std::time::Instant::now();
        for _ in 0..n { to_planar(&data, w, 1, w, &mut out); }
        println!("to_planar  {:.2} мс", t0.elapsed().as_secs_f64() * 1000.0 / n as f64);
        // Точність: R першого пікселя (байт 2) у площині R.
        assert!((out[0].to_f32() - data[2] as f32 / 255.0).abs() < 1e-3);
        assert!((out[w * h * 2].to_f32() - data[0] as f32 / 255.0).abs() < 1e-3);
        let pha = vec![f16::from_f32(0.5); w * h];
        let mut dst = vec![0f32; w * h];
        let t0 = std::time::Instant::now();
        for _ in 0..n {
            for (d, s) in dst.iter_mut().zip(&pha) { *d = s.to_f32().clamp(0.0, 1.0); }
            std::hint::black_box(&dst);
        }
        println!("pha f16    {:.2} мс", t0.elapsed().as_secs_f64() * 1000.0 / n as f64);
    }
}
