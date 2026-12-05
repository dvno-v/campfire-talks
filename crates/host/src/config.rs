//! The manager's own settings, next to the server's data directory.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const FILE: &str = "host.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostConfig {
    pub name: String,
    pub port: u16,
    /// Host name or IP written into invite links instead of the detected
    /// public address. Empty means "detect".
    #[serde(default)]
    pub advertise_override: String,
}

pub fn load(dir: &Path) -> Option<HostConfig> {
    let bytes = fs::read(dir.join(FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn save(dir: &Path, config: &HostConfig) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let temporary = dir.join(format!("{FILE}.tmp"));
    fs::write(
        &temporary,
        serde_json::to_vec_pretty(config).map_err(std::io::Error::other)?,
    )?;
    fs::rename(temporary, dir.join(FILE))
}

pub fn server_dir(dir: &Path) -> PathBuf {
    dir.join("server")
}
