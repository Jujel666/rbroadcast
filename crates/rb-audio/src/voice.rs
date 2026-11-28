//! Студійний голосовий ланцюг після шумодава — те, що звукорежисер робить з вокалом
//! дорогого конденсаторного мікрофона:
//!
//! ```text
//! динамічні смуги 300 Гц / 1 кГц (носове гудіння, гугнявість)
//!  -> low-shelf 150 Гц (теплота) + peak 220 Гц (тіло, «бархатність»)
//!  -> cut 400 Гц (прибирає «коробковість» дешевого мікрофона)
//!  -> dip 3.5 кГц (різкість) + presence 5 кГц (розбірливість, «перед» голосу)
//!  -> high-shelf 6 кГц (м'якість) + air-shelf 12 кГц («повітря», відкритий верх)
//!  -> де-есер 7 кГц (гасить «с/ш», які підсилив верх)
//!  -> вирівнювач гучності (повільний, лише під час мови)
//!  -> м'який компресор -> лампова сатурація (парні гармоніки)
//! ```
//! Підсилення верху без де-есера робить голос шиплячим, а де-есер без верху — тьмяним,
//! тому вони працюють у парі.

use std::sync::atomic::Ordering;

use crate::dsp::{Biquad, Compressor, DynamicBand, Leveler, TubeSaturator};
use crate::pipeline::AudioControls;

/// Значення регуляторів, від яких залежать коефіцієнти фільтрів.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct VoiceParams {
    pub nasal: f32,
    pub warmth_db: f32,
    pub soft_db: f32,
    pub velvet: f32,
    /// Розбірливість 0..1: presence 5 кГц + зрізання «коробки» 400 Гц.
    pub presence: f32,
    /// «Повітря», dB: полиця від 12 кГц.
    pub air_db: f32,
    /// Де-есер 0..1.
    pub deess: f32,
    pub compressor: bool,
    pub leveler: bool,
}

impl Default for VoiceParams {
    fn default() -> Self {
        Self {
            nasal: 0.6,
            warmth_db: 1.5,
            soft_db: 0.5,
            velvet: 0.5,
            presence: 0.5,
            air_db: 3.0,
            deess: 0.5,
            compressor: true,
            leveler: true,
        }
    }
}

pub struct VoiceChain {
    sr: f32,
    murmur: DynamicBand,
    honk: DynamicBand,
    warmth: Biquad,
    body: Biquad,
    boxy: Biquad,
    smooth: Biquad,
    presence: Biquad,
    soft: Biquad,
    air: Biquad,
    deess: DynamicBand,
    leveler: Leveler,
    comp: Compressor,
    tube: TubeSaturator,
    cur: Option<VoiceParams>,
    p: VoiceParams,
    speech_hold: u32,
}

const MURMUR_MAX_DB: f32 = 6.0;
const HONK_MAX_DB: f32 = 4.0;
const DEESS_MAX_DB: f32 = 8.0;

impl VoiceChain {
    pub fn new(sr: f32) -> Self {
        let mut s = Self {
            sr,
            murmur: DynamicBand::new(sr, 300.0, 1.4, -5.0, 0.0),
            honk: DynamicBand::new(sr, 1000.0, 1.6, -5.0, 0.0),
            warmth: Biquad::low_shelf(sr, 150.0, 0.0),
            body: Biquad::peaking(sr, 220.0, 0.9, 0.0),
            boxy: Biquad::peaking(sr, 400.0, 1.1, 0.0),
            smooth: Biquad::peaking(sr, 3500.0, 1.2, 0.0),
            presence: Biquad::peaking(sr, 5000.0, 0.9, 0.0),
            soft: Biquad::high_shelf(sr, 6000.0, 0.0),
            air: Biquad::high_shelf(sr, 12_000.0, 0.0),
            // Сибілянти домінують у смузі 5–9 кГц лише на «с/ш/ч» — на голосних не ріжемо.
            deess: DynamicBand::new(sr, 7000.0, 1.0, -9.0, 0.0),
            // Ціль -20 dBFS RMS (з компресором після нього — типовий рівень стріму).
            leveler: Leveler::new(sr, -20.0, 9.0, 6.0),
            comp: Compressor::new(sr, -24.0, 2.5, 8.0, 3.0),
            tube: TubeSaturator::new(sr),
            cur: None,
            p: VoiceParams::default(),
            speech_hold: 0,
        };
        s.set(VoiceParams::default());
        s
    }

    pub fn set(&mut self, p: VoiceParams) {
        if self.cur == Some(p) {
            return;
        }
        let old = self.cur.unwrap_or(p);
        let first = self.cur.is_none();
        let sr = self.sr;
        // Коефіцієнти міняємо зі збереженням стану фільтрів — без клацань під час руху повзунка.
        if first || p.nasal != old.nasal {
            let n = p.nasal.clamp(0.0, 1.0);
            self.murmur.max_cut_db = MURMUR_MAX_DB * n;
            self.honk.max_cut_db = HONK_MAX_DB * n;
        }
        if first || p.warmth_db != old.warmth_db {
            self.warmth.set_from(&Biquad::low_shelf(sr, 150.0, p.warmth_db.clamp(-6.0, 6.0)));
        }
        if first || p.soft_db != old.soft_db {
            self.soft.set_from(&Biquad::high_shelf(sr, 6000.0, -p.soft_db.clamp(-6.0, 9.0)));
        }
        if first || p.velvet != old.velvet {
            let v = p.velvet.clamp(0.0, 1.0);
            self.body.set_from(&Biquad::peaking(sr, 220.0, 0.9, 3.0 * v));
            self.smooth.set_from(&Biquad::peaking(sr, 3500.0, 1.2, -2.0 * v));
            self.tube.set_amount(v);
        }
        if first || p.presence != old.presence {
            let c = p.presence.clamp(0.0, 1.0);
            self.presence.set_from(&Biquad::peaking(sr, 5000.0, 0.9, 4.0 * c));
            self.boxy.set_from(&Biquad::peaking(sr, 400.0, 1.1, -3.0 * c));
        }
        if first || p.air_db != old.air_db {
            self.air.set_from(&Biquad::high_shelf(sr, 12_000.0, p.air_db.clamp(-3.0, 8.0)));
        }
        if first || p.deess != old.deess {
            self.deess.max_cut_db = DEESS_MAX_DB * p.deess.clamp(0.0, 1.0);
        }
        self.p = p;
        self.cur = Some(p);
    }

    /// Підтягує налаштування з UI (раз на кадр, дешево).
    pub fn update(&mut self, ctl: &AudioControls) {
        self.set(VoiceParams {
            nasal: ctl.nasal.load(),
            warmth_db: ctl.warmth_db.load(),
            soft_db: ctl.soft_db.load(),
            velvet: ctl.velvet.load(),
            presence: ctl.presence.load(),
            air_db: ctl.air_db.load(),
            deess: ctl.deess.load(),
            compressor: ctl.compressor_enabled.load(Ordering::Relaxed),
            leveler: ctl.leveler_enabled.load(Ordering::Relaxed),
        });
    }

    /// Детектор мови для кадру 10 мс: SNR від шумодава (якщо він увімкнений) і рівень сигналу.
    /// Утримання 250 мс, щоб паузи між складами не рахувались тишею.
    /// Вирівнювач працює лише на мові — у паузах не підтягує залишковий шум.
    pub fn detect_speech(&mut self, lsnr_db: Option<f32>, rms_db: f32) -> bool {
        let now = match lsnr_db {
            Some(snr) => snr > 6.0 && rms_db > -55.0,
            None => rms_db > -42.0,
        };
        if now {
            self.speech_hold = 25;
        } else {
            self.speech_hold = self.speech_hold.saturating_sub(1);
        }
        let speech = self.speech_hold > 0;
        self.leveler.speech = speech;
        speech
    }

    pub fn nasal_cut_db(&self) -> f32 {
        self.murmur.current_cut_db().max(self.honk.current_cut_db())
    }

    pub fn deess_cut_db(&self) -> f32 {
        self.deess.current_cut_db()
    }

    pub fn leveler_gain_db(&self) -> f32 {
        if self.p.leveler {
            self.leveler.gain_db()
        } else {
            0.0
        }
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let mut y = self.murmur.process(x);
        y = self.honk.process(y);
        y = self.warmth.process(y);
        y = self.body.process(y);
        y = self.boxy.process(y);
        y = self.smooth.process(y);
        y = self.presence.process(y);
        y = self.soft.process(y);
        y = self.air.process(y);
        y = self.deess.process(y);
        if self.p.leveler {
            y = self.leveler.process(y);
        }
        if self.p.compressor {
            y = self.comp.process(y);
        }
        self.tube.process(y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    /// АЧХ ланцюга на тихому тоні (компресор/вирівнювач вимкнені — лише тембр).
    fn gain_db(freq: f32) -> f32 {
        let sr = 48_000.0;
        let mut v = VoiceChain::new(sr);
        v.set(VoiceParams { compressor: false, leveler: false, velvet: 0.0, nasal: 0.0, deess: 0.0, ..Default::default() });
        let (mut pin, mut pout) = (0.0, 0.0);
        for i in 0..48_000 {
            let x = 0.01 * (2.0 * PI * freq * i as f32 / sr).sin();
            let y = v.process(x);
            if i > 24_000 {
                pin += x * x;
                pout += y * y;
            }
        }
        10.0 * (pout / pin).log10()
    }

    #[test]
    fn studio_curve_opens_top_and_trims_box() {
        let mid = gain_db(1000.0);
        assert!(gain_db(400.0) < mid - 0.5, "коробка 400 Гц не зрізана");
        assert!(gain_db(5000.0) > mid + 1.0, "немає presence");
        assert!(gain_db(14_000.0) > mid + 1.5, "немає «повітря»");
    }
}
