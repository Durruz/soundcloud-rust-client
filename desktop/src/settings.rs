//! Local settings persisted between runs: theme, volume, window prefs and —
//! only when the user explicitly asks to be remembered — the OAuth token.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub theme_light: bool,
    #[serde(default = "default_volume")]
    pub volume: f32,
    /// OAuth access token; empty unless "remember session" was enabled.
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub remember_session: bool,
    #[serde(default)]
    pub shuffle: bool,
    /// "off" | "all" | "one"
    #[serde(default)]
    pub repeat: String,
    /// Last window size [w, h], restored on next launch.
    #[serde(default)]
    pub window: Option<[u32; 2]>,
}

fn default_volume() -> f32 {
    0.8
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme_light: false,
            volume: default_volume(),
            token: String::new(),
            remember_session: false,
            shuffle: false,
            repeat: String::new(),
            window: None,
        }
    }
}

pub fn config_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        return PathBuf::from(appdata).join("sc-desktop");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".config").join("sc-desktop");
    }
    std::env::temp_dir().join("sc-desktop")
}

fn path() -> PathBuf {
    config_dir().join("settings.json")
}

impl Settings {
    pub fn load() -> Self {
        match fs::read_to_string(path()) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) {
        let dir = config_dir();
        if fs::create_dir_all(&dir).is_err() {
            return;
        }
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = fs::write(path(), text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_json() {
        let s = Settings {
            theme_light: true,
            volume: 0.5,
            token: "abc".into(),
            remember_session: true,
            shuffle: true,
            repeat: "all".into(),
            window: Some([1024, 640]),
        };
        let text = serde_json::to_string(&s).unwrap();
        let back: Settings = serde_json::from_str(&text).unwrap();
        assert!(back.theme_light);
        assert_eq!(back.token, "abc");
        assert!(back.remember_session);
    }

    #[test]
    fn unknown_fields_and_defaults() {
        let back: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(back.volume, 0.8);
        assert!(!back.theme_light);
        assert_eq!(back.repeat, "");
        assert!(!back.shuffle);
    }
}
