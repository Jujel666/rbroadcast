//! Налаштування програми: %APPDATA%\rbroadcast\config.toml.
//! Невідомі/відсутні поля беруть значення за замовчуванням — старі конфіги не ламаються.

use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Config {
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
            soft: 2.5,
            gain: 0.0,
            compressor: true,
            highpass: true,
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
}

impl Default for GeneralCfg {
    fn default() -> Self {
        Self { game_mode: GameMode::Auto, close_to_tray: true }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self { audio: AudioCfg::default(), video: VideoCfg::default(), general: GeneralCfg::default() }
    }
}

pub fn path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join("rbroadcast").join("config.toml")
}

impl Config {
    pub fn load() -> Self {
        match std::fs::read_to_string(path()) {
            Ok(s) => toml::from_str(&s).unwrap_or_else(|e| {
                log::warn!("config.toml пошкоджений ({e}), використовую стандартні налаштування");
                Self::default()
            }),
            Err(_) => Self::default(),
        }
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
        let p: Config = toml::from_str("[audio]\nstrength = 70.0\n").unwrap();
        assert_eq!(p.audio.strength, 70.0);
        assert_eq!(p.video, VideoCfg::default());
    }
}
