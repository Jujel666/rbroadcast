//! Оркестрація: аудіо-пайплайн, камера + ефекти, віртуальна камера.
//! `apply()` ідемпотентний: виклик з тим самим конфігом нічого не перезапускає.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use rb_audio::{AudioConfig, AudioControls, AudioPipeline};
use rb_core::FrameSlot;
use rb_video::{Capture, CaptureConfig, Device, EffectSettings, EffectsPipeline};

use crate::config::Config;
use crate::gamemode::GameMonitor;
use crate::vcam::VcamOutput;

pub struct Engine {
    pub audio_ctl: Arc<AudioControls>,
    audio: Option<AudioPipeline>,
    audio_key: Option<(Option<String>, String)>,

    pub fx_settings: Arc<EffectSettings>,
    /// Вихід ефектів; живе весь час роботи програми (його читає віртуальна камера і прев'ю).
    pub program_out: Arc<FrameSlot>,
    pub cap: Option<Capture>,
    pub fx: Option<EffectsPipeline>,
    video_key: Option<Option<String>>,
    bg_loaded: Option<PathBuf>,

    pub vcam: Option<VcamOutput>,
    pub game: GameMonitor,
    model: Option<PathBuf>,
    pub errors: Vec<String>,
}

impl Engine {
    pub fn new(model: Option<PathBuf>) -> Self {
        Self {
            audio_ctl: Arc::new(AudioControls::default()),
            audio: None,
            audio_key: None,
            fx_settings: Arc::new(EffectSettings::default()),
            program_out: Arc::new(FrameSlot::default()),
            cap: None,
            fx: None,
            video_key: None,
            bg_loaded: None,
            vcam: None,
            game: GameMonitor::start(),
            model,
            errors: Vec::new(),
        }
    }

    fn error(&mut self, e: String) {
        log::error!("{e}");
        self.errors.push(e);
        if self.errors.len() > 5 {
            self.errors.remove(0);
        }
    }

    pub fn apply(&mut self, cfg: &Config) {
        self.apply_audio(cfg);
        self.apply_video(cfg);
    }

    fn apply_audio(&mut self, cfg: &Config) {
        let a = &cfg.audio;
        let c = &self.audio_ctl;
        c.denoise_enabled.store(a.denoise, Ordering::Relaxed);
        c.atten_lim_db.store(a.strength);
        c.natural.store(a.natural);
        c.velvet.store(a.velvet);
        c.nasal.store(a.nasal);
        c.warmth_db.store(a.warmth);
        c.soft_db.store(a.soft);
        c.output_gain_db.store(a.gain);
        c.compressor_enabled.store(a.compressor, Ordering::Relaxed);
        c.highpass_enabled.store(a.highpass, Ordering::Relaxed);
        c.presence.store(a.presence);
        c.air_db.store(a.air);
        c.deess.store(a.deess);
        c.leveler_enabled.store(a.leveler, Ordering::Relaxed);
        c.av_sync_auto.store(cfg.general.av_sync, Ordering::Relaxed);
        c.av_offset_ms.store(cfg.general.av_offset_ms);

        if !a.enabled {
            self.audio = None;
            self.audio_key = None;
            return;
        }
        let key = (a.input.clone(), a.output.clone());
        if self.audio.is_some() && self.audio_key.as_ref() == Some(&key) {
            return;
        }
        self.audio = None; // спершу зупиняємо старий, щоб звільнити пристрої
        let acfg = AudioConfig { input: a.input.clone(), output: a.output.clone(), ..Default::default() };
        match AudioPipeline::start(acfg, self.audio_ctl.clone()) {
            Ok(p) => {
                self.audio = Some(p);
                self.audio_key = Some(key);
            }
            Err(e) => self.error(format!("аудіо: {e:#}")),
        }
    }

    fn apply_video(&mut self, cfg: &Config) {
        let v = &cfg.video;
        let s = &self.fx_settings;
        s.set_mode(v.mode.into());
        s.blur.store(v.blur);
        s.edge_soften.store(v.edge_soften);
        s.mirror_h.store(v.mirror_h, Ordering::Relaxed);
        s.mirror_v.store(v.mirror_v, Ordering::Relaxed);
        s.auto_frame.store(v.auto_frame, Ordering::Relaxed);
        *s.remove_color.lock().unwrap() = v.remove_color;
        let light = self.game.is_light(cfg.general.game_mode);
        s.infer_scale.store(if light { 2 } else { 1 }, Ordering::Relaxed);

        if self.bg_loaded != v.bg_image {
            self.bg_loaded = v.bg_image.clone();
            let img = match &v.bg_image {
                Some(p) => match crate::load_image(p) {
                    Ok(i) => Some(Arc::new(i)),
                    Err(e) => {
                        self.error(format!("фон: {e:#}"));
                        None
                    }
                },
                None => None,
            };
            *self.fx_settings.replace_image.lock().unwrap() = img;
        }

        if v.enabled {
            let key = v.camera.clone();
            if self.cap.is_none() || self.video_key.as_ref() != Some(&key) {
                self.fx = None;
                self.cap = None;
                let start_paused = self.fx_settings.paused.load(Ordering::Relaxed);
                match Capture::start(CaptureConfig { camera: key.clone(), start_paused, ..Default::default() }) {
                    Ok(cap) => {
                        match self.model.clone() {
                            Some(m) => match EffectsPipeline::start_with_output(
                                cap.frames.clone(),
                                self.program_out.clone(),
                                m,
                                Device::Gpu,
                                self.fx_settings.clone(),
                            ) {
                                Ok(fx) => self.fx = Some(fx),
                                Err(e) => self.error(format!("ефекти: {e:#}")),
                            },
                            None => self.error("модель RVM не знайдено (папка models)".into()),
                        }
                        self.cap = Some(cap);
                        self.video_key = Some(key);
                    }
                    Err(e) => self.error(format!("камера: {e:#}")),
                }
            }
        } else {
            // Звільняємо веб-камеру й GPU; віртуальна камера покаже заставку.
            self.fx = None;
            self.cap = None;
            self.video_key = None;
        }

        if v.vcam && self.vcam.is_none() {
            self.vcam = Some(VcamOutput::start(self.program_out.clone(), self.audio_ctl.video_latency_ms.clone()));
        } else if !v.vcam {
            self.vcam = None;
        }
    }

    /// Викликається регулярно: підхоплює зміни ігрового режиму без зміни конфігу.
    pub fn tick(&mut self, cfg: &Config, window_visible: bool) {
        let light = self.game.is_light(cfg.general.game_mode);
        self.fx_settings.infer_scale.store(if light { 2 } else { 1 }, Ordering::Relaxed);
        let watched = window_visible || self.vcam.as_ref().is_some_and(|v| v.client_active());
        self.fx_settings.paused.store(!watched, Ordering::Relaxed);
        // Без глядачів і камера не декодує кожен кадр (MJPEG 1080p — найдорожче для CPU).
        if let Some(cap) = &self.cap {
            cap.paused.store(!watched, Ordering::Relaxed);
        }
    }

    pub fn is_paused(&self) -> bool {
        self.fx_settings.paused.load(Ordering::Relaxed)
    }

    pub fn is_light(&self, cfg: &Config) -> bool {
        self.game.is_light(cfg.general.game_mode)
    }

    pub fn audio_running(&self) -> bool {
        self.audio.is_some()
    }
}
