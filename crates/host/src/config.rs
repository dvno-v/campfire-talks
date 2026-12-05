//! The manager's own settings, next to the server's data directory.

use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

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
    /// A port forward the router made without an expiry time, so it stays
    /// until removed. Kept here so a crash doesn't leave it there for good.
    #[serde(default)]
    pub permanent_mapping: Option<PermanentMapping>,
}

/// A UPnP port forward that doesn't expire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermanentMapping {
    pub router: IpAddr,
    pub port: u16,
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
            permanent_mapping: None,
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
    !cfg!(test) && std::env::var_os("CAMPFIRE_HOST_DIR").is_none()
}

/// Reads the password store, which may wait for the person to unlock it:
/// call it through [`Passphrases`], never on the window's thread or in the
/// hosting loop.
fn load_passphrase(dir: &Path) -> Option<String> {
    use_keyring()
        .then(|| keyring::Entry::new("Campfire Host", "backup passphrase").ok())
        .flatten()
        .and_then(|entry| entry.get_password().ok())
        .or_else(|| fs::read_to_string(dir.join(PASSPHRASE_FILE)).ok())
        .filter(|passphrase| !passphrase.is_empty())
}

/// Like [`load_passphrase`], this may wait on the password store.
fn save_passphrase(dir: &Path, passphrase: &str) -> std::io::Result<()> {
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

/// The backup passphrase, looked up away from whoever asks. The system's
/// password store may wait for the person to unlock it; that must hold up
/// neither the window nor the server.
#[derive(Clone)]
pub struct Passphrases {
    dir: PathBuf,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    /// What was found or saved, and a count of saves, so a lookup that
    /// started before a save can't overwrite it with the old passphrase.
    known: Mutex<(u64, Option<String>)>,
    /// A lookup is waiting on the password store.
    looking: AtomicBool,
    finished: Notify,
}

impl Passphrases {
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
            shared: Arc::default(),
        }
    }

    fn known(&self) -> std::sync::MutexGuard<'_, (u64, Option<String>)> {
        self.shared
            .known
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The passphrase, or `None` when there isn't one or the password store
    /// didn't answer within `wait`. A lookup that takes longer carries on,
    /// and a later call gets its answer; only one runs at a time.
    pub async fn get(&self, wait: Duration) -> Option<String> {
        if let Some(known) = self.known().1.clone() {
            return Some(known);
        }
        let finished = self.shared.finished.notified();
        tokio::pin!(finished);
        finished.as_mut().enable();
        if !self.shared.looking.swap(true, Ordering::SeqCst) {
            let (dir, this) = (self.dir.clone(), self.clone());
            let saves = self.known().0;
            tokio::task::spawn_blocking(move || {
                let found = load_passphrase(&dir);
                {
                    let mut known = this.known();
                    if known.0 == saves && found.is_some() {
                        known.1 = found;
                    }
                }
                this.shared.looking.store(false, Ordering::SeqCst);
                this.shared.finished.notify_waiters();
            });
        }
        let _ = tokio::time::timeout(wait, finished).await;
        self.known().1.clone()
    }

    /// Save a new passphrase. This may wait for the password store to be
    /// unlocked, so call it away from the window's thread.
    pub fn save(&self, passphrase: &str) -> std::io::Result<()> {
        save_passphrase(&self.dir, passphrase)?;
        let mut known = self.known();
        known.0 += 1;
        known.1 = Some(passphrase.to_owned());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_passphrase_is_found_and_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let passphrases = Passphrases::new(dir.path());
        assert_eq!(passphrases.get(Duration::from_secs(5)).await, None);
        // Saved by an earlier run.
        save_passphrase(dir.path(), "correct horse").unwrap();
        let wait = Duration::from_secs(5);
        assert_eq!(
            passphrases.get(wait).await.as_deref(),
            Some("correct horse")
        );
        std::fs::remove_file(dir.path().join(PASSPHRASE_FILE)).unwrap();
        assert_eq!(
            passphrases.get(wait).await.as_deref(),
            Some("correct horse"),
            "remembered"
        );
        passphrases.save("battery staple").unwrap();
        assert_eq!(
            passphrases.get(wait).await.as_deref(),
            Some("battery staple")
        );
    }

    #[test]
    fn older_settings_still_load() {
        let config: HostConfig =
            serde_json::from_str(r#"{"name": "Friends", "port": 7443}"#).unwrap();
        assert_eq!(config.permanent_mapping, None);
        assert!(config.keep_in_tray);
    }
}
