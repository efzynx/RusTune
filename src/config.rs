use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Persisted settings. Stored as JSON in the app-private data directory.
/// Note: the OpenSubsonic password is stored in plain text inside the
/// app sandbox, which is the same approach most Subsonic clients take
/// because token authentication needs the password for every request.
/// Use a dedicated server account / app password where possible.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub server_url: String,
    pub username: String,
    pub password: String,
    /// 0 = original quality (no transcoding request).
    pub max_bit_rate_kbps: u32,
    pub audio: crate::player::AudioSettings,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server_url: String::new(),
            username: String::new(),
            password: String::new(),
            max_bit_rate_kbps: 0,
            audio: crate::player::AudioSettings::default(),
        }
    }
}

impl Config {
    pub fn is_configured(&self) -> bool {
        !self.server_url.trim().is_empty() && !self.username.trim().is_empty()
    }

    pub fn load(dir: &PathBuf) -> Self {
        let path = dir.join("config.json");
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, dir: &PathBuf) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(dir.join("config.json"), text).map_err(|e| e.to_string())
    }
}

/// Where config and the stream cache live.
/// Android passes the app-private internal data path; desktop falls back
/// to $XDG_CONFIG_HOME/rustune or ~/.config/rustune.
pub fn data_dir(android_internal: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = android_internal {
        return dir;
    }
    if let Ok(dir) = std::env::var("RUSTUNE_DATA_DIR") {
        return PathBuf::from(dir);
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        return PathBuf::from(xdg).join("rustune");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".config").join("rustune")
}
