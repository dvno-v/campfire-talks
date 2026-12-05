//! Servers this device has joined, saved between runs.
//!
//! The file holds session tokens, so it is written with owner-only
//! permissions on Unix. On Android the app's internal storage is already
//! private to the app.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use campfire_client::proto::{ServerAddress, decode_fingerprint, encode_fingerprint};
use serde::{Deserialize, Serialize};

const FILE: &str = "servers.json";
const PREFS: &str = "prefs.json";

/// Choices that belong to this device rather than any server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prefs {
    #[serde(default)]
    pub recent_emoji: Vec<String>,
    #[serde(default)]
    pub skin_tone: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedServer {
    pub authority: String,
    pub fingerprint: String,
    pub name: String,
    pub username: String,
    pub token: String,
}

impl SavedServer {
    pub fn new(address: &ServerAddress, username: String, token: String) -> Self {
        Self {
            authority: address.authority.clone(),
            fingerprint: encode_fingerprint(&address.fingerprint),
            name: String::new(),
            username,
            token,
        }
    }

    pub fn address(&self) -> Option<ServerAddress> {
        let fingerprint = decode_fingerprint(&self.fingerprint).ok()?;
        ServerAddress::new(self.authority.clone(), fingerprint).ok()
    }
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn load(&self) -> Vec<SavedServer> {
        let Ok(bytes) = fs::read(self.dir.join(FILE)) else {
            return Vec::new();
        };
        serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            eprintln!("ignoring unreadable {FILE}: {error}");
            Vec::new()
        })
    }

    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    pub fn save(&self, servers: &[SavedServer]) -> std::io::Result<()> {
        self.write(
            FILE,
            &serde_json::to_vec_pretty(servers).map_err(std::io::Error::other)?,
        )
    }

    pub fn load_prefs(&self) -> Prefs {
        fs::read(self.dir.join(PREFS))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save_prefs(&self, prefs: &Prefs) -> std::io::Result<()> {
        self.write(
            PREFS,
            &serde_json::to_vec_pretty(prefs).map_err(std::io::Error::other)?,
        )
    }

    /// Replace a file atomically, readable only by this user.
    fn write(&self, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let temporary = self.dir.join(format!("{name}.tmp"));
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(temporary, self.dir.join(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_and_loads_servers() {
        let dir = std::env::temp_dir().join(format!("campfire-store-{}", std::process::id()));
        let store = Store::new(dir.clone());
        assert!(store.load().is_empty());
        let address = ServerAddress::new("127.0.0.1:7443", [9; 32]).unwrap();
        let saved = SavedServer::new(&address, "ash".into(), "token".into());
        store.save(std::slice::from_ref(&saved)).unwrap();
        assert_eq!(store.load(), vec![saved.clone()]);
        assert_eq!(saved.address(), Some(address));
        fs::remove_dir_all(dir).unwrap();
    }
}
