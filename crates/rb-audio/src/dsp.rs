//! Легкі DSP-блоки, що працюють до/після нейромережі.
//! Жодних алокацій під час обробки — усе в полях структур.

use rb_core::{db_to_lin, lin_to_db};
use std::f32::consts::PI;

/// Біквадратний фільтр (Direct Form II transposed), коефіцієнти за RBJ Audio EQ Cookbook.
#[derive(Clone, Debug)]
pub struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn from_raw(b0: f32, b1: f32, b2: f32, a0: f32, a1: f32, a2: f32) -> Self {
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// Замінює коефіцієнти, зберігаючи стан (без клацань при плавній зміні).
    pub fn set_from(&mut self, other: &Biquad) {
        self.b0 = other.b0;
        self.b1 = other.b1;
        self.b2 = other.b2;
        self.a1 = other.a1;
        self.a2 = other.a2;
    }

    /// ФВЧ 2-го порядку.
    pub fn highpass(sr: f32, freq: f32, q: f32) -> Self {
        let w0 = 2.0 * PI * freq / sr;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        Self::from_raw(
            (1.0 + cos) / 2.0,
            -(1.0 + cos),
            (1.0 + cos) / 2.0,
            1.0 + alpha,
            -2.0 * cos,
            1.0 - alpha,
        )
    }

    /// Смуговий фільтр з 0 dB на центральній частоті (для детекторів).
    pub fn bandpass(sr: f32, freq: f32, q: f32) -> Self {
        let w0 = 2.0 * PI * freq / sr;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        Self::from_raw(alpha, 0.0, -alpha, 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
    }

    /// Дзвоноподібний (peaking) EQ.
    pub fn peaking(sr: f32, freq: f32, q: f32, gain_db: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * freq / sr;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        Self::from_raw(
            1.0 + alpha * a,
            -2.0 * cos,
            1.0 - alpha * a,
            1.0 + alpha / a,
            -2.0 * cos,
            1.0 - alpha / a,
        )
    }

    /// Низькочастотна полиця (shelf slope S = 1).
    pub fn low_shelf(sr: f32, freq: f32, gain_db: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * freq / sr;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / 2.0 * std::f32::consts::SQRT_2;
        let sa = 2.0 * a.sqrt() * alpha;
        Self::from_raw(
            a * ((a + 1.0) - (a - 1.0) * cos + sa),
            2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
            a * ((a + 1.0) - (a - 1.0) * cos - sa),
            (a + 1.0) + (a - 1.0) * cos + sa,
            -2.0 * ((a - 1.0) + (a + 1.0) * cos),
            (a + 1.0) + (a - 1.0) * cos - sa,
        )
    }

    /// Високочастотна полиця (shelf slope S = 1).
    pub fn high_shelf(sr: f32, freq: f32, gain_db: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * freq / sr;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / 2.0 * std::f32::consts::SQRT_2;
        let sa = 2.0 * a.sqrt() * alpha;
        Self::from_raw(
            a * ((a + 1.0) + (a - 1.0) * cos + sa),
            -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
            a * ((a + 1.0) + (a - 1.0) * cos - sa),
            (a + 1.0) - (a - 1.0) * cos + sa,
            2.0 * ((a - 1.0) - (a + 1.0) * cos),
            (a + 1.0) - (a - 1.0) * cos - sa,
        )
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// Коефіцієнт однополюсного згладжування для заданої сталої часу.
#[inline]
fn smooth_coef(sr: f32, ms: f32) -> f32 {
    (-1.0 / (ms * 0.001 * sr)).exp()
}

/// Динамічна смуга EQ: вирізає резонанс лише тоді, коли він домінує над рештою спектра.
///
/// Так прибирається носове «гудіння» (murmur на «м/н» ~250–350 Гц) та «гугнявість»
/// (~1 кГц), не роблячи голос тоншим на звичайних голосних.
#[derive(Clone, Debug)]
pub struct DynamicBand {
    sr: f32,
    freq: f32,
    q: f32,
    detector: Biquad,
    filter: Biquad,
    env_band: f32,
    env_full: f32,
    env_coef: f32,
    /// Поріг: на скільки dB смуга може бути нижче за загальний рівень, перш ніж почнемо різати.
    pub thresh_db: f32,
    /// Максимальне вирізання, dB (додатне число).
    pub max_cut_db: f32,
    cut_db: f32,
    applied_db: f32,
    attack: f32,
    release: f32,
    counter: u32,
}

impl DynamicBand {
    pub fn new(sr: f32, freq: f32, q: f32, thresh_db: f32, max_cut_db: f32) -> Self {
        Self {
            sr,
            freq,
            q,
            detector: Biquad::bandpass(sr, freq, q),
            filter: Biquad::peaking(sr, freq, q, 0.0),
            env_band: 0.0,
            env_full: 0.0,
            env_coef: smooth_coef(sr, 15.0),
            thresh_db,
            max_cut_db,
            cut_db: 0.0,
            applied_db: 0.0,
            // Оновлюємо стан раз на 16 семплів, тому сталі часу перераховано під блок.
            attack: smooth_coef(sr / 16.0, 10.0),
            release: smooth_coef(sr / 16.0, 120.0),
            counter: 0,
        }
    }

    pub fn current_cut_db(&self) -> f32 {
        self.cut_db
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let b = self.detector.process(x);
        let c = self.env_coef;
        self.env_band = c * self.env_band + (1.0 - c) * b * b;
        self.env_full = c * self.env_full + (1.0 - c) * x * x;

        self.counter += 1;
        if self.counter >= 16 {
            self.counter = 0;
            let full_db = 10.0 * self.env_full.max(1e-12).log10();
            let target = if full_db > -55.0 && self.max_cut_db > 0.0 {
                let rel_db = 10.0 * (self.env_band.max(1e-12) / self.env_full.max(1e-12)).log10();
                ((rel_db - self.thresh_db) * 1.5).clamp(0.0, self.max_cut_db)
            } else {
                0.0
            };
            let k = if target > self.cut_db { self.attack } else { self.release };
            self.cut_db = target + (self.cut_db - target) * k;
            // Перераховуємо фільтр лише коли зміна відчутна (економія CPU).
            if (self.cut_db - self.applied_db).abs() > 0.05 {
                self.applied_db = self.cut_db;
                let nf = Biquad::peaking(self.sr, self.freq, self.q, -self.cut_db);
                self.filter.set_from(&nf);
            }
        }
        self.filter.process(x)
    }
}

/// М'який компресор з плавним коліном: вирівнює гучність, голос звучить «зібраніше» і м'якше.
#[derive(Clone, Debug)]
pub struct Compressor {
    thresh_db: f32,
    ratio: f32,
    knee_db: f32,
    makeup: f32,
    attack: f32,
    release: f32,
    env_db: f32,
}

impl Compressor {
    pub fn new(sr: f32, thresh_db: f32, ratio: f32, knee_db: f32, makeup_db: f32) -> Self {
        Self {
            thresh_db,
            ratio,
            knee_db,
            makeup: db_to_lin(makeup_db),
            attack: smooth_coef(sr, 8.0),
            release: smooth_coef(sr, 150.0),
            env_db: -120.0,
        }
    }

    #[inline]
    fn gain_reduction_db(&self, lvl: f32) -> f32 {
        let over = lvl - self.thresh_db;
        let slope = 1.0 - 1.0 / self.ratio;
        if 2.0 * over < -self.knee_db {
            0.0
        } else if 2.0 * over > self.knee_db {
            slope * over
        } else {
            let t = over + self.knee_db / 2.0;
            slope * t * t / (2.0 * self.knee_db)
        }
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let lvl = lin_to_db(x.abs());
        let k = if lvl > self.env_db { self.attack } else { self.release };
        self.env_db = lvl + (self.env_db - lvl) * k;
        x * db_to_lin(-self.gain_reduction_db(self.env_db)) * self.makeup
    }
}

/// М'яка «лампова» сатурація: асиметричний tanh дає переважно парні гармоніки,
/// які звучать тепло й «оксамитово». Після неї стоїть DC-блокер, бо асиметрія
/// зсуває постійну складову.
#[derive(Clone, Debug)]
pub struct TubeSaturator {
    drive: f32,
    bias: f32,
    offset: f32,
    norm: f32,
    mix: f32,
    dc_x1: f32,
    dc_y1: f32,
    dc_r: f32,
}

impl TubeSaturator {
    pub fn new(sr: f32) -> Self {
        let mut s = Self {
            drive: 1.0,
            bias: 0.15,
            offset: 0.0,
            norm: 1.0,
            mix: 0.0,
            dc_x1: 0.0,
            dc_y1: 0.0,
            dc_r: (-2.0 * PI * 15.0 / sr).exp(),
        };
        s.set_amount(0.0);
        s
    }

    /// amount 0..1: 0 — вимкнено, 1 — помітне «лампове» забарвлення.
    pub fn set_amount(&mut self, amount: f32) {
        let a = amount.clamp(0.0, 1.0);
        self.drive = 1.0 + 3.0 * a;
        self.mix = 0.45 * a;
        self.offset = (self.drive * self.bias).tanh();
        // Нахил кривої в нулі = sech²(drive·bias); ділимо на нього, щоб тихий сигнал
        // проходив з тим самим рівнем, а змінювався лише тембр.
        self.norm = 1.0 / (1.0 - self.offset * self.offset);
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        if self.mix <= 0.0 {
            return x;
        }
        let wet = ((self.drive * (x + self.bias)).tanh() - self.offset) * self.norm / self.drive;
        let y = x + self.mix * (wet - x);
        // DC-блокер: y[n] = x[n] - x[n-1] + R*y[n-1]
        let out = y - self.dc_x1 + self.dc_r * self.dc_y1;
        self.dc_x1 = y;
        self.dc_y1 = out;
        out
    }
}

/// Простий пік-лімітер з миттєвою атакою та плавним відпусканням.
/// Не дає голосу «перевантажити» стрім при крику.
#[derive(Clone, Debug)]
pub struct Limiter {
    ceiling: f32,
    release: f32,
    gain: f32,
}

impl Limiter {
    pub fn new(sr: f32, ceiling_db: f32, release_ms: f32) -> Self {
        Self {
            ceiling: db_to_lin(ceiling_db),
            release: smooth_coef(sr, release_ms),
            gain: 1.0,
        }
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let peak = x.abs();
        let target = if peak * self.gain > self.ceiling {
            self.ceiling / peak
        } else {
            1.0
        };
        if target < self.gain {
            self.gain = target;
        } else {
            self.gain = target + (self.gain - target) * self.release;
        }
        x * self.gain
    }
}

/// Вирівнювач гучності (як «leveler» у студійному ланцюгу): повільно підтягує середній рівень
/// мови до цілі, щоб тихі й гучні фрази звучали однаково. У паузах (за детектором мови від
/// шумодава) підсилення заморожується — залишковий шум не «випливає».
#[derive(Clone, Debug)]
pub struct Leveler {
    target_db: f32,
    max_boost_db: f32,
    max_cut_db: f32,
    env: f32,
    env_coef: f32,
    gain_db: f32,
    gain_coef: f32,
    pub speech: bool,
}

impl Leveler {
    pub fn new(sr: f32, target_db: f32, max_boost_db: f32, max_cut_db: f32) -> Self {
        Self {
            target_db,
            max_boost_db,
            max_cut_db,
            env: 0.0,
            env_coef: smooth_coef(sr, 300.0),
            gain_db: 0.0,
            gain_coef: smooth_coef(sr, 1500.0),
            speech: false,
        }
    }

    pub fn gain_db(&self) -> f32 {
        self.gain_db
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        if self.speech {
            self.env = self.env_coef * self.env + (1.0 - self.env_coef) * x * x;
            let lvl = 10.0 * self.env.max(1e-12).log10();
            if lvl > -50.0 {
                let want = (self.target_db - lvl).clamp(-self.max_cut_db, self.max_boost_db);
                self.gain_db = want + (self.gain_db - want) * self.gain_coef;
            }
        }
        x * db_to_lin(self.gain_db)
    }
}

/// Лімітер з передбаченням (lookahead): бачить пік заздалегідь і плавно опускає гучність
/// до нього — без клацань і спотворень, які дає миттєвий лімітер. Затримка = `lookahead`.
#[derive(Clone, Debug)]
pub struct LookaheadLimiter {
    ceiling: f32,
    delay: Vec<f32>,
    /// Потрібне підсилення для кожного семпла у вікні передбачення.
    need: Vec<f32>,
    pos: usize,
    gain: f32,
    attack: f32,
    release: f32,
}

impl LookaheadLimiter {
    pub fn new(sr: f32, ceiling_db: f32, lookahead_ms: f32, release_ms: f32) -> Self {
        let n = ((lookahead_ms * 0.001 * sr) as usize).max(1);
        Self {
            ceiling: db_to_lin(ceiling_db),
            delay: vec![0.0; n],
            need: vec![1.0; n],
            pos: 0,
            gain: 1.0,
            // Атака вкладається у вікно передбачення: до появи піка підсилення вже знижене.
            attack: smooth_coef(sr, lookahead_ms / 4.0),
            release: smooth_coef(sr, release_ms),
        }
    }

    pub fn latency(&self) -> usize {
        self.delay.len()
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let a = x.abs();
        let req = if a > self.ceiling { self.ceiling / a } else { 1.0 };
        let out = self.delay[self.pos];
        self.delay[self.pos] = x;
        self.need[self.pos] = req;
        self.pos = (self.pos + 1) % self.delay.len();
        // Мінімум потрібного підсилення у вікні (вікно коротке — 96 семплів, цикл дешевий).
        let target = self.need.iter().copied().fold(1.0f32, f32::min);
        let k = if target < self.gain { self.attack } else { self.release };
        self.gain = target + (self.gain - target) * k;
        // Страховка від перевищення через згладжування атаки.
        (out * self.gain).clamp(-self.ceiling, self.ceiling)
    }
}

/// Плавна зміна швидкості відтворення (кубічна інтерполяція Catmull-Rom).
///
/// Потрібна, щоб підганяти затримку звуку (дрейф годинників, синхронізація з відео) без
/// викидання чи повтору семплів: ті дають клацання з частотою корекції, і голос звучить
/// «роботизовано». Тут висота тону зсувається на частки відсотка — це нечутно.
/// Коли корекція не потрібна, фаза повертається до цілої і вихід біт-у-біт дорівнює входу.
#[derive(Clone, Debug, Default)]
pub struct Varispeed {
    h: [f32; 4],
    /// Позиція між `h[1]` і `h[2]`, 0..1.
    t: f32,
    dir: f32,
}

impl Varispeed {
    /// Швидкість повернення фази до цілої після корекції.
    const SETTLE: f32 = 0.0005;

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Видає один семпл. `offset` — відхилення швидкості: +0.003 = на 0.3% швидше
    /// (кільце спорожнюється), 0 = без корекції. `pop` бере наступний вхідний семпл;
    /// `None` (вхід порожній) повертається назовні.
    #[inline]
    pub fn next(&mut self, offset: f32, mut pop: impl FnMut() -> Option<f32>) -> Option<f32> {
        let settling = offset == 0.0 && self.t != 0.0;
        let r = if settling {
            Self::SETTLE.copysign(self.dir)
        } else {
            if offset != 0.0 {
                self.dir = offset;
            }
            offset
        };
        let mut t = self.t + 1.0 + r;
        if settling {
            // Дійшли до цілої фази — фіксуємо її точно.
            if r > 0.0 && t >= 2.0 {
                t = 2.0;
            } else if r < 0.0 && t <= 1.0 {
                t = 1.0;
            }
        }
        while t >= 1.0 {
            let s = pop()?;
            self.h = [self.h[1], self.h[2], self.h[3], s];
            t -= 1.0;
        }
        self.t = t;
        let [p0, p1, p2, p3] = self.h;
        if t == 0.0 {
            return Some(p1);
        }
        Some(p1 + 0.5 * t * (p2 - p0 + t * (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3 + t * (3.0 * (p1 - p2) + p3 - p0))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Частка енергії поза основним тоном після зміни швидкості, dB.
    fn varispeed_spur_db(offset: f32) -> f32 {
        let sr = 48_000.0;
        let f = 1000.0;
        let mut i = 0usize;
        let mut v = Varispeed::default();
        let out: Vec<f32> = (0..48_000)
            .map(|_| {
                v.next(offset, || {
                    i += 1;
                    Some(0.5 * (2.0 * PI * f * i as f32 / sr).sin())
                })
                .unwrap()
            })
            .collect();
        // Тон на виході має частоту f·(1+offset); віднімаємо його проєкцію.
        let fo = f * (1.0 + offset);
        let tail = &out[4800..];
        let (mut re, mut im, mut pow) = (0.0f64, 0.0f64, 0.0f64);
        for (n, y) in tail.iter().enumerate() {
            let ph = 2.0 * std::f64::consts::PI * fo as f64 * n as f64 / sr as f64;
            re += *y as f64 * ph.cos();
            im += *y as f64 * ph.sin();
            pow += (*y as f64).powi(2);
        }
        let m = tail.len() as f64;
        let tone = 2.0 * (re * re + im * im) / m;
        (10.0 * ((pow - tone).max(1e-12) / pow).log10()) as f32
    }

    #[test]
    fn varispeed_is_clean_and_bit_exact_at_rest() {
        // Корекція швидкості не додає чутних призвуків.
        assert!(varispeed_spur_db(0.003) < -55.0, "{}", varispeed_spur_db(0.003));
        assert!(varispeed_spur_db(-0.003) < -55.0, "{}", varispeed_spur_db(-0.003));
        // Після корекції фаза повертається до цілої: вихід точно дорівнює входу із затримкою 2.
        let mut v = Varispeed::default();
        let mut i = 0f32;
        let mut pop = || {
            i += 1.0;
            Some(i)
        };
        for _ in 0..1000 {
            v.next(0.003, &mut pop);
        }
        for _ in 0..5000 {
            v.next(0.0, &mut pop);
        }
        let a = v.next(0.0, &mut pop).unwrap();
        let b = v.next(0.0, &mut pop).unwrap();
        assert_eq!(a.fract(), 0.0);
        assert_eq!(b - a, 1.0);
    }

    #[test]
    fn lookahead_limiter_holds_ceiling() {
        let mut l = LookaheadLimiter::new(48_000.0, -1.0, 2.0, 80.0);
        let ceil = db_to_lin(-1.0);
        let mut max_out = 0f32;
        for i in 0..48_000 {
            let x = if i > 10_000 && i < 10_200 { 3.0 } else { 0.1 } * (i as f32 * 0.05).sin();
            max_out = max_out.max(l.process(x).abs());
        }
        assert!(max_out <= ceil + 1e-6, "{max_out}");
        // Тихий сигнал проходить без змін (після відпускання).
        let y = (0..2000).map(|i| l.process(0.1 * (i as f32 * 0.05).sin()).abs()).fold(0f32, f32::max);
        assert!((y - 0.1).abs() < 0.01, "{y}");
    }

    #[test]
    fn leveler_raises_quiet_speech_and_freezes_in_pauses() {
        let mut lv = Leveler::new(48_000.0, -20.0, 9.0, 6.0);
        lv.speech = true;
        for _ in 0..3 {
            let _ = rms_after(300.0, 0.03, |x| lv.process(x)); // ~ -33 dB RMS
        }
        let g = lv.gain_db();
        assert!(g > 5.0, "boost {g}");
        lv.speech = false;
        let _ = rms_after(300.0, 0.001, |x| lv.process(x));
        assert!((lv.gain_db() - g).abs() < 0.01);
    }

    fn rms_after<F: FnMut(f32) -> f32>(freq: f32, amp: f32, mut f: F) -> f32 {
        let sr = 48_000.0;
        let n = 48_000;
        let mut acc = 0.0;
        for i in 0..n {
            let y = f(amp * (2.0 * PI * freq * i as f32 / sr).sin());
            if i > n / 2 {
                acc += y * y;
            }
        }
        (acc / (n / 2) as f32).sqrt()
    }

    #[test]
    fn peaking_gain_at_center() {
        let mut p = Biquad::peaking(48_000.0, 1000.0, 1.0, -6.0);
        let r = rms_after(1000.0, 1.0, |x| p.process(x));
        let db = lin_to_db(r / std::f32::consts::FRAC_1_SQRT_2);
        assert!((db + 6.0).abs() < 0.3, "{db}");
    }

    #[test]
    fn shelves_have_expected_gain() {
        let mut lo = Biquad::low_shelf(48_000.0, 150.0, 3.0);
        let r = rms_after(40.0, 1.0, |x| lo.process(x));
        assert!((lin_to_db(r / std::f32::consts::FRAC_1_SQRT_2) - 3.0).abs() < 0.4);
        let mut hi = Biquad::high_shelf(48_000.0, 6000.0, -3.0);
        let r = rms_after(18_000.0, 1.0, |x| hi.process(x));
        assert!((lin_to_db(r / std::f32::consts::FRAC_1_SQRT_2) + 3.0).abs() < 0.4);
    }

    #[test]
    fn dynamic_band_cuts_dominant_resonance_only() {
        // Тон саме в смузі «носового гудіння» → має різатися.
        let mut d = DynamicBand::new(48_000.0, 300.0, 1.4, -5.0, 6.0);
        let _ = rms_after(300.0, 0.3, |x| d.process(x));
        assert!(d.current_cut_db() > 5.0, "cut {}", d.current_cut_db());
        // Тон далеко від смуги → не чіпаємо.
        let mut d = DynamicBand::new(48_000.0, 300.0, 1.4, -5.0, 6.0);
        let _ = rms_after(2500.0, 0.3, |x| d.process(x));
        assert!(d.current_cut_db() < 0.5, "cut {}", d.current_cut_db());
    }

    #[test]
    fn saturator_adds_harmonics_without_dc_or_level_jump() {
        let sr = 48_000.0;
        let mut s = TubeSaturator::new(sr);
        s.set_amount(1.0);
        let n = 48_000;
        let (mut sum, mut h2_re, mut h2_im, mut pow_in, mut pow_out) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for i in 0..n {
            let t = i as f32 / sr;
            let x = 0.3 * (2.0 * PI * 200.0 * t).sin();
            let y = s.process(x);
            if i > n / 2 {
                sum += y;
                h2_re += y * (2.0 * PI * 400.0 * t).cos();
                h2_im += y * (2.0 * PI * 400.0 * t).sin();
                pow_in += x * x;
                pow_out += y * y;
            }
        }
        let m = (n / 2) as f32;
        let h2 = 2.0 * (h2_re * h2_re + h2_im * h2_im).sqrt() / m;
        assert!((sum / m).abs() < 1e-3, "DC {}", sum / m);
        assert!(h2 > 0.002, "друга гармоніка {h2}");
        let ratio_db = 10.0 * (pow_out / pow_in).log10();
        assert!(ratio_db.abs() < 1.5, "зміна рівня {ratio_db} dB");
    }

    #[test]
    fn compressor_reduces_loud_signal() {
        let mut c = Compressor::new(48_000.0, -26.0, 2.5, 8.0, 0.0);
        let loud = rms_after(500.0, 0.5, |x| c.process(x));
        assert!(loud < 0.5 * std::f32::consts::FRAC_1_SQRT_2 * 0.6);
    }
}
