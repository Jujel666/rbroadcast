//! Налаштування програми: %APPDATA%\rbroadcast\config.toml.
//! Невідомі/відсутні поля беруть значення за замовчуванням — старі конфіги не ламаються.

use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Config {
    /// Версія формату конфігу — для одноразового оновлення старих значень.
    pub version: u32,
    pub audio: AudioCfg,
    pub video: VideoCfg,
    pub general: GeneralCfg,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct AudioCfg {
    pub enabled: bool,
    /// Частина назви мікрофона; None = системний за замовчуванням.
    pub input: Option<String>,
    pub output: String,
    pub denoise: bool,
    pub strength: f32,
    pub natural: f32,
    pub velvet: f32,
    pub nasal: f32,
    pub warmth: f32,
    pub soft: f32,
    pub gain: f32,
    pub compressor: bool,
    pub highpass: bool,
    /// Розбірливість 0..1.
    pub presence: f32,
    /// «Повітря», dB.
    pub air: f32,
    /// Де-есер 0..1.
    pub deess: f32,
    /// Вирівнювач гучності.
    pub leveler: bool,
}

impl Default for AudioCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            input: None,
            output: "CABLE Input".into(),
            denoise: true,
            strength: 53.0,
            natural: 0.33,
            velvet: 0.5,
            nasal: 0.6,
            warmth: 1.5,
            soft: 0.5,
            gain: 0.0,
            compressor: true,
            highpass: true,
            presence: 0.5,
            air: 3.0,
            deess: 0.5,
            leveler: true,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BgModeCfg {
    Off,
    Blur,
    Remove,
    Replace,
}

impl From<BgModeCfg> for rb_video::BgMode {
    fn from(m: BgModeCfg) -> Self {
        match m {
            BgModeCfg::Off => Self::Off,
            BgModeCfg::Blur => Self::Blur,
            BgModeCfg::Remove => Self::Remove,
            BgModeCfg::Replace => Self::Replace,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct VideoCfg {
    pub enabled: bool,
    pub camera: Option<String>,
    pub mode: BgModeCfg,
    pub blur: f32,
    pub edge_soften: f32,
    pub remove_color: [u8; 3],
    pub bg_image: Option<PathBuf>,
    pub vcam: bool,
    pub mirror_h: bool,
    pub mirror_v: bool,
    pub auto_frame: bool,
}

impl Default for VideoCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            camera: None,
            mode: BgModeCfg::Blur,
            blur: 0.6,
            edge_soften: 0.3,
            remove_color: [24, 24, 24],
            bg_image: None,
            vcam: true,
            mirror_h: false,
            mirror_v: false,
            auto_frame: false,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GameMode {
    /// Полегшувати обробку, коли відеокарта зайнята грою.
    Auto,
    /// Завжди легкий режим.
    On,
    /// Завжди повна якість.
    Off,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct GeneralCfg {
    pub game_mode: GameMode,
    /// Закриття вікна ховає програму в трей (а не завершує її).
    pub close_to_tray: bool,
    /// Згортання вікна (кнопка «_») теж ховає програму в трей.
    pub minimize_to_tray: bool,
    /// Автоматично затримувати звук під відео віртуальної камери.
    pub av_sync: bool,
    /// Ручна поправка синхронізації, мс (додатне = звук пізніше).
    pub av_offset_ms: f32,
}

impl Default for GeneralCfg {
    fn default() -> Self {
        Self { game_mode: GameMode::Auto, close_to_tray: true, minimize_to_tray: true, av_sync: true, av_offset_ms: 0.0 }
    }
}

pub const CONFIG_VERSION: u32 = 2;

pub fn path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join("rbroadcast").join("config.toml")
}

impl Config {
    pub fn load() -> Self {
        let mut c: Self = match std::fs::read_to_string(path()) {
            Ok(s) => toml::from_str(&s).unwrap_or_else(|e| {
                log::warn!("config.toml пошкоджений ({e}), використовую стандартні налаштування");
                Self::default()
            }),
            Err(_) => Self::default(),
        };
        c.migrate();
        c
    }

    /// v2: студійний ланцюг — верх відкривається «повітрям», тож старе зрізання верху 2.5 dB
    /// (тодішнє значення за замовчуванням) зменшуємо до нового стандарту.
    fn migrate(&mut self) {
        if self.version < 2 && (self.audio.soft - 2.5).abs() < 0.01 {
            self.audio.soft = AudioCfg::default().soft;
        }
        self.version = CONFIG_VERSION;
    }

    pub fn save(&self) -> Result<()> {
        let p = path();
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        // Пишемо через тимчасовий файл, щоб збій посеред запису не зіпсував конфіг.
        let tmp = p.with_extension("toml.tmp");
        std::fs::write(&tmp, toml::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, &p)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_partial() {
        let c = Config::default();
        let s = toml::to_string_pretty(&c).unwrap();
        assert_eq!(toml::from_str::<Config>(&s).unwrap(), c);
        // Частковий конфіг: решта — за замовчуванням.
        // Старий конфіг (v1) зі старим зрізанням верху оновлюється один раз.
        let mut old: Config = toml::from_str("[audio]\nsoft = 2.5\n").unwrap();
        old.migrate();
        assert_eq!((old.audio.soft, old.version), (0.5, CONFIG_VERSION));
        let p: Config = toml::from_str("[audio]\nstrength = 70.0\n").unwrap();
        assert_eq!(p.audio.strength, 70.0);
        assert_eq!(p.video, VideoCfg::default());
    }
}
