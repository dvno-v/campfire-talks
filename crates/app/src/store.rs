//! Servers this device has joined, saved between runs.
//!
//! Session tokens go to the system's credential store (Keychain, Windows
//! Credential Manager, or the Secret Service on Linux) when there is one.
//! Otherwise they stay in the servers file, which is written with
//! owner-only permissions on Unix; on Android the app's internal storage is
//! private to the app.

use std::cell::RefCell;
use std::collections::HashMap;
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
    /// Chosen call devices, by cpal id; none means the system's default.
    #[serde(default)]
    pub microphone: Option<String>,
    #[serde(default)]
    pub speaker: Option<String>,
    /// How the last screen share was sent ("text", "720p", or "1080p"),
    /// offered again next time.
    #[serde(default)]
    pub share_quality: Option<String>,
    /// Leave the computer's sound out of screen shares.
    #[serde(default)]
    pub share_without_sound: bool,
    /// How loud a watched screen's sound plays, in percent.
    #[serde(default)]
    pub share_volume: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedServer {
    pub authority: String,
    pub fingerprint: String,
    pub name: String,
    pub username: String,
    pub token: String,
    /// The token lives in the system credential store, not in this file.
    #[serde(default)]
    pub in_vault: bool,
}

impl SavedServer {
    pub fn new(address: &ServerAddress, username: String, token: String) -> Self {
        Self {
            authority: address.authority.clone(),
            fingerprint: encode_fingerprint(&address.fingerprint),
            name: String::new(),
            username,
            token,
            in_vault: false,
        }
    }

    fn vault_key(&self) -> String {
        format!("{}@{}#{}", self.username, self.authority, self.fingerprint)
    }

    pub fn address(&self) -> Option<ServerAddress> {
        let fingerprint = decode_fingerprint(&self.fingerprint).ok()?;
        ServerAddress::new(self.authority.clone(), fingerprint).ok()
    }
}

/// Somewhere safer than a file to keep secrets.
pub trait Vault {
    fn get(&self, key: &str) -> Option<String>;
    fn set(&self, key: &str, secret: &str) -> bool;
    fn delete(&self, key: &str);
}

/// The platform's credential store.
#[cfg(not(target_os = "android"))]
pub struct SystemVault;

#[cfg(not(target_os = "android"))]
impl Vault for SystemVault {
    fn get(&self, key: &str) -> Option<String> {
        keyring::Entry::new("Campfire", key)
            .ok()?
            .get_password()
            .ok()
    }

    fn set(&self, key: &str, secret: &str) -> bool {
        keyring::Entry::new("Campfire", key)
            .and_then(|entry| entry.set_password(secret))
            .is_ok()
    }

    fn delete(&self, key: &str) {
        if let Ok(entry) = keyring::Entry::new("Campfire", key) {
            let _ = entry.delete_credential();
        }
    }
}

pub struct Store {
    dir: PathBuf,
    vault: Option<Box<dyn Vault>>,
    /// What the vault holds, so unchanged tokens aren't written again.
    vaulted: RefCell<HashMap<String, String>>,
}

impl Store {
    pub fn new(dir: PathBuf, vault: Option<Box<dyn Vault>>) -> Self {
        Self {
            dir,
            vault,
            vaulted: RefCell::new(HashMap::new()),
        }
    }

    /// Where tokens are kept, for the About page.
    pub fn uses_vault(&self) -> bool {
        self.vault.is_some()
    }

    pub fn load(&self) -> Vec<SavedServer> {
        let Ok(bytes) = fs::read(self.dir.join(FILE)) else {
            return Vec::new();
        };
        let mut servers: Vec<SavedServer> =
            serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                eprintln!("ignoring unreadable {FILE}: {error}");
                Vec::new()
            });
        for server in &mut servers {
            if server.in_vault {
                let key = server.vault_key();
                server.token = self
                    .vault
                    .as_ref()
                    .and_then(|vault| vault.get(&key))
                    .unwrap_or_default();
                self.vaulted.borrow_mut().insert(key, server.token.clone());
            }
        }
        servers
    }

    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    pub fn save(&self, servers: &[SavedServer]) -> std::io::Result<()> {
        let mut on_disk = servers.to_vec();
        if let Some(vault) = &self.vault {
            let mut vaulted = self.vaulted.borrow_mut();
            for server in &mut on_disk {
                let key = server.vault_key();
                if server.token.is_empty() {
                    if vaulted.remove(&key).is_some() {
                        vault.delete(&key);
                    }
                    server.in_vault = false;
                    continue;
                }
                let stored =
                    vaulted.get(&key) == Some(&server.token) || vault.set(&key, &server.token);
                server.in_vault = stored;
                if stored {
                    vaulted.insert(key, std::mem::take(&mut server.token));
                }
            }
            // Clear the tokens of servers that are gone.
            let keys: Vec<String> = servers.iter().map(SavedServer::vault_key).collect();
            let gone: Vec<String> = vaulted
                .keys()
                .filter(|key| !keys.contains(key))
                .cloned()
                .collect();
            for key in gone {
                vaulted.remove(&key);
                vault.delete(&key);
            }
        } else {
            for server in &mut on_disk {
                server.in_vault = false;
            }
        }
        self.write(
            FILE,
            &serde_json::to_vec_pretty(&on_disk).map_err(std::io::Error::other)?,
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

    use std::rc::Rc;

    #[derive(Default, Clone)]
    struct FakeVault(Rc<RefCell<HashMap<String, String>>>);

    impl Vault for FakeVault {
        fn get(&self, key: &str) -> Option<String> {
            self.0.borrow().get(key).cloned()
        }
        fn set(&self, key: &str, secret: &str) -> bool {
            self.0.borrow_mut().insert(key.into(), secret.into());
            true
        }
        fn delete(&self, key: &str) {
            self.0.borrow_mut().remove(key);
        }
    }

    #[test]
    fn tokens_go_to_the_vault_when_there_is_one() {
        let dir = std::env::temp_dir().join(format!("campfire-vault-{}", std::process::id()));
        let vault = FakeVault::default();
        let store = Store::new(dir.clone(), Some(Box::new(vault.clone())));
        let address = ServerAddress::new("127.0.0.1:7443", [9; 32]).unwrap();
        let saved = SavedServer::new(&address, "ash".into(), "secret-token".into());
        store.save(std::slice::from_ref(&saved)).unwrap();
        let file = fs::read_to_string(dir.join(FILE)).unwrap();
        assert!(
            !file.contains("secret-token"),
            "the token is not in the file"
        );
        assert_eq!(vault.0.borrow().len(), 1);

        let reopened = Store::new(dir.clone(), Some(Box::new(vault.clone())));
        assert_eq!(reopened.load()[0].token, "secret-token");
        reopened.save(&[]).unwrap();
        assert!(
            vault.0.borrow().is_empty(),
            "forgetting a server clears its token"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saves_and_loads_servers() {
        let dir = std::env::temp_dir().join(format!("campfire-store-{}", std::process::id()));
        let store = Store::new(dir.clone(), None);
        assert!(store.load().is_empty());
        let address = ServerAddress::new("127.0.0.1:7443", [9; 32]).unwrap();
        let saved = SavedServer::new(&address, "ash".into(), "token".into());
        store.save(std::slice::from_ref(&saved)).unwrap();
        assert_eq!(store.load(), vec![saved.clone()]);
        assert_eq!(saved.address(), Some(address));
        fs::remove_dir_all(dir).unwrap();
    }
}
