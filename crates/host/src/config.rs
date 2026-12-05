//! The manager's own settings, next to the server's data directory.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const FILE: &str = "host.json";
const PASSPHRASE_FILE: &str = "backup-passphrase";

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostConfig {
    pub name: String,
    pub port: u16,
    /// Host name or IP written into invite links instead of the detected
    /// public address. Empty means "detect".
    #[serde(default)]
    pub advertise_override: String,
    /// Where backups go; `None` means the default folder.
    #[serde(default)]
    pub backup_folder: Option<PathBuf>,
    #[serde(default)]
    pub daily_backups: bool,
    /// When the last backup finished, in seconds since the epoch.
    #[serde(default)]
    pub last_backup: Option<i64>,
    #[serde(default = "yes")]
    pub keep_in_tray: bool,
}

impl HostConfig {
    pub fn new(name: String, port: u16) -> Self {
        Self {
            name,
            port,
            advertise_override: String::new(),
            backup_folder: None,
            daily_backups: false,
            last_backup: None,
            keep_in_tray: true,
        }
    }

    pub fn backup_folder(&self) -> PathBuf {
        self.backup_folder
            .clone()
            .unwrap_or_else(default_backup_folder)
    }
}

pub fn default_backup_folder() -> PathBuf {
    dirs::document_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Campfire backups")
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

/// Change the saved settings in place.
pub fn update(dir: &Path, change: impl FnOnce(&mut HostConfig)) -> Option<HostConfig> {
    let mut config = load(dir)?;
    change(&mut config);
    save(dir, &config).ok()?;
    Some(config)
}

pub fn server_dir(dir: &Path) -> PathBuf {
    dir.join("server")
}

/// The backup passphrase is kept in the system's password store, so daily
/// backups can run unattended. Without one, it goes in an owner-only file
/// next to the server's data, which already holds everything a backup does.
///
/// Copies run with `CAMPFIRE_HOST_DIR` (for testing) leave the password store
/// alone and use the file.
fn use_keyring() -> bool {
    std::env::var_os("CAMPFIRE_HOST_DIR").is_none()
}

pub fn load_passphrase(dir: &Path) -> Option<String> {
    use_keyring()
        .then(|| keyring::Entry::new("Campfire Host", "backup passphrase").ok())
        .flatten()
        .and_then(|entry| entry.get_password().ok())
        .or_else(|| fs::read_to_string(dir.join(PASSPHRASE_FILE)).ok())
        .filter(|passphrase| !passphrase.is_empty())
}

pub fn save_passphrase(dir: &Path, passphrase: &str) -> std::io::Result<()> {
    let stored = use_keyring()
        && keyring::Entry::new("Campfire Host", "backup passphrase")
            .and_then(|entry| entry.set_password(passphrase))
            .is_ok();
    let path = dir.join(PASSPHRASE_FILE);
    if stored {
        let _ = fs::remove_file(path);
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write;
    options.open(path)?.write_all(passphrase.as_bytes())
}
