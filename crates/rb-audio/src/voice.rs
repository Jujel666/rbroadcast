//! Голосовий ланцюг після шумодава: робить голос м'якшим, теплішим, «оксамитовим»,
//! прибирає носове гудіння.
//!
//! ```text
//! динамічна смуга 300 Гц (носове «мммм»-гудіння)
//!  -> динамічна смуга 1 кГц (гугнявість, «говоріння в ніс»)
//!  -> low-shelf 150 Гц (теплота)
//!  -> бархатність: peak +220 Гц (тіло) і dip 3.5 кГц (різкість)
//!  -> high-shelf 6 кГц (м'якість, менше різких «с/ш»)
//!  -> м'який компресор (рівна гучність)
//!  -> лампова сатурація (парні гармоніки — «оксамит»)
//! ```
//! Сатурація стоїть після компресора, щоб забарвлення було рівним на тихих і гучних словах.

use std::sync::atomic::Ordering;

use crate::dsp::{Biquad, Compressor, DynamicBand, TubeSaturator};
use crate::pipeline::AudioControls;

pub struct VoiceChain {
    sr: f32,
    murmur: DynamicBand,
    honk: DynamicBand,
    warmth: Biquad,
    body: Biquad,
    smooth: Biquad,
    soft: Biquad,
    comp: Compressor,
    tube: TubeSaturator,
    comp_on: bool,
    cur: [f32; 4],
}

const MURMUR_MAX_DB: f32 = 6.0;
const HONK_MAX_DB: f32 = 4.0;

impl VoiceChain {
    pub fn new(sr: f32) -> Self {
        let mut s = Self {
            sr,
            murmur: DynamicBand::new(sr, 300.0, 1.4, -5.0, 0.0),
            honk: DynamicBand::new(sr, 1000.0, 1.6, -5.0, 0.0),
            warmth: Biquad::low_shelf(sr, 150.0, 0.0),
            body: Biquad::peaking(sr, 220.0, 0.9, 0.0),
            smooth: Biquad::peaking(sr, 3500.0, 1.2, 0.0),
            soft: Biquad::high_shelf(sr, 6000.0, 0.0),
            comp: Compressor::new(sr, -26.0, 2.5, 8.0, 4.0),
            tube: TubeSaturator::new(sr),
            comp_on: true,
            cur: [f32::NAN; 4],
        };
        s.set(0.6, 1.5, 2.5, 0.5, true);
        s
    }

    fn set(&mut self, nasal: f32, warmth_db: f32, soft_db: f32, velvet: f32, comp_on: bool) {
        if nasal != self.cur[0] {
            self.cur[0] = nasal;
            let n = nasal.clamp(0.0, 1.0);
            self.murmur.max_cut_db = MURMUR_MAX_DB * n;
            self.honk.max_cut_db = HONK_MAX_DB * n;
        }
        // Коефіцієнти міняємо зі збереженням стану фільтра — без клацань під час руху повзунка.
        if warmth_db != self.cur[1] {
            self.cur[1] = warmth_db;
            self.warmth.set_from(&Biquad::low_shelf(self.sr, 150.0, warmth_db.clamp(-6.0, 6.0)));
        }
        if soft_db != self.cur[2] {
            self.cur[2] = soft_db;
            self.soft.set_from(&Biquad::high_shelf(self.sr, 6000.0, -soft_db.clamp(-6.0, 9.0)));
        }
        if velvet != self.cur[3] {
            self.cur[3] = velvet;
            let v = velvet.clamp(0.0, 1.0);
            self.body.set_from(&Biquad::peaking(self.sr, 220.0, 0.9, 3.0 * v));
            self.smooth.set_from(&Biquad::peaking(self.sr, 3500.0, 1.2, -2.5 * v));
            self.tube.set_amount(v);
        }
        self.comp_on = comp_on;
    }

    /// Підтягує налаштування з UI (раз на кадр, дешево).
    pub fn update(&mut self, ctl: &AudioControls) {
        self.set(
            ctl.nasal.load(),
            ctl.warmth_db.load(),
            ctl.soft_db.load(),
            ctl.velvet.load(),
            ctl.compressor_enabled.load(Ordering::Relaxed),
        );
    }

    pub fn nasal_cut_db(&self) -> f32 {
        self.murmur.current_cut_db().max(self.honk.current_cut_db())
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let mut y = self.murmur.process(x);
        y = self.honk.process(y);
        y = self.warmth.process(y);
        y = self.body.process(y);
        y = self.smooth.process(y);
        y = self.soft.process(y);
        if self.comp_on {
            y = self.comp.process(y);
        }
        self.tube.process(y)
    }
}
