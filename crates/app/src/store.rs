//! Servers this device has joined, saved between runs.
//!
//! Session tokens go to the system's credential store (Keychain, Windows
//! Credential Manager, or the Secret Service on Linux) when there is one.
//! Otherwise they stay in the servers file, which is written with
//! owner-only permissions on Unix; on Android the app's internal storage is
//! private to the app.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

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

/// The vault couldn't be read, such as when it's locked.
#[derive(Debug, PartialEq, Eq)]
pub struct Unreadable;

/// Somewhere safer than a file to keep secrets. Used from a background
/// thread, as it may wait for the person to unlock it.
pub trait Vault: Send + Sync {
    /// The secret under `key`, or `None` if there isn't one.
    fn get(&self, key: &str) -> Result<Option<String>, Unreadable>;
    fn set(&self, key: &str, secret: &str) -> bool;
    fn delete(&self, key: &str);
}

/// The platform's credential store.
#[cfg(not(target_os = "android"))]
pub struct SystemVault;

#[cfg(not(target_os = "android"))]
impl Vault for SystemVault {
    fn get(&self, key: &str) -> Result<Option<String>, Unreadable> {
        let entry = keyring::Entry::new("Campfire", key).map_err(|_| Unreadable)?;
        match entry.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(Unreadable),
        }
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

/// What this app knows about the vault's contents.
#[derive(Default)]
struct Vaulted {
    /// What the vault holds, so unchanged tokens aren't written again.
    tokens: HashMap<String, String>,
    /// Entries that couldn't be read at startup. Their tokens are most
    /// likely still there, so they stay marked as in the vault and are
    /// never deleted for looking empty.
    unread: HashSet<String>,
}

/// Work for the thread that writes the servers file.
enum StoreJob {
    Save(Vec<SavedServer>, Box<dyn FnOnce(String) + Send>),
    Flush(mpsc::Sender<()>),
}

pub struct Store {
    dir: PathBuf,
    vault: Option<Arc<dyn Vault>>,
    vaulted: Arc<Mutex<Vaulted>>,
    /// The writer thread, started on the first save.
    writer: RefCell<Option<mpsc::Sender<StoreJob>>>,
}

impl Store {
    pub fn new(dir: PathBuf, vault: Option<Box<dyn Vault>>) -> Self {
        Self {
            dir,
            vault: vault.map(Arc::from),
            vaulted: Arc::default(),
            writer: RefCell::new(None),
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
        let mut vaulted = self.vaulted.lock().unwrap_or_else(|e| e.into_inner());
        for server in &mut servers {
            if server.in_vault {
                let key = server.vault_key();
                server.token.clear();
                match self.vault.as_ref().map(|vault| vault.get(&key)) {
                    Some(Ok(Some(token))) => {
                        server.token = token.clone();
                        vaulted.tokens.insert(key, token);
                    }
                    // Gone from the vault: logged out.
                    Some(Ok(None)) => {}
                    // Locked or missing: log in again for now, but leave it.
                    Some(Err(Unreadable)) | None => {
                        vaulted.unread.insert(key);
                    }
                }
            }
        }
        servers
    }

    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    /// Save the servers now, waiting on the vault if it's slow.
    pub fn save(&self, servers: &[SavedServer]) -> std::io::Result<()> {
        save(&self.dir, self.vault.as_deref(), &self.vaulted, servers)
    }

    /// Save the servers on a background thread, as the vault may stop to
    /// ask the person to unlock it. Saves happen in order; `failed` hears
    /// why one didn't.
    pub fn save_later(
        &self,
        servers: Vec<SavedServer>,
        failed: impl FnOnce(String) + Send + 'static,
    ) {
        let mut job = StoreJob::Save(servers, Box::new(failed));
        if let Some(writer) = self.writer() {
            match writer.send(job) {
                Ok(()) => return,
                Err(mpsc::SendError(unsent)) => job = unsent,
            }
        }
        // No thread: save here instead.
        if let StoreJob::Save(servers, failed) = job
            && let Err(error) = self.save(&servers)
        {
            failed(error.to_string());
        }
    }

    /// Wait (briefly) for saves still under way, such as before quitting.
    pub fn flush(&self) {
        let Some(writer) = self.writer.borrow().clone() else {
            return;
        };
        let (done, wait) = mpsc::channel();
        if writer.send(StoreJob::Flush(done)).is_ok() {
            let _ = wait.recv_timeout(Duration::from_secs(3));
        }
    }

    fn writer(&self) -> Option<mpsc::Sender<StoreJob>> {
        let mut writer = self.writer.borrow_mut();
        if writer.is_none() {
            let (sender, jobs) = mpsc::channel::<StoreJob>();
            let dir = self.dir.clone();
            let vault = self.vault.clone();
            let vaulted = self.vaulted.clone();
            std::thread::Builder::new()
                .name("campfire-store".into())
                .spawn(move || {
                    while let Ok(first) = jobs.recv() {
                        // Only the newest list of servers matters; flushes
                        // wait for it.
                        let mut newest = None;
                        let mut flushes = Vec::new();
                        for job in std::iter::once(first).chain(jobs.try_iter()) {
                            match job {
                                StoreJob::Save(servers, failed) => newest = Some((servers, failed)),
                                StoreJob::Flush(done) => flushes.push(done),
                            }
                        }
                        if let Some((servers, failed)) = newest
                            && let Err(error) = save(&dir, vault.as_deref(), &vaulted, &servers)
                        {
                            failed(error.to_string());
                        }
                        for done in flushes {
                            let _ = done.send(());
                        }
                    }
                })
                .ok()?;
            *writer = Some(sender);
        }
        writer.clone()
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

    fn write(&self, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        write(&self.dir, name, bytes)
    }
}

/// Put tokens in the vault, if there is one, and the rest in the servers
/// file.
fn save(
    dir: &Path,
    vault: Option<&dyn Vault>,
    vaulted: &Mutex<Vaulted>,
    servers: &[SavedServer],
) -> std::io::Result<()> {
    let mut on_disk = servers.to_vec();
    let mut vaulted = vaulted.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(vault) = vault {
        for server in &mut on_disk {
            let key = server.vault_key();
            if server.token.is_empty() {
                if vaulted.unread.contains(&key) {
                    server.in_vault = true;
                    continue;
                }
                if vaulted.tokens.remove(&key).is_some() {
                    vault.delete(&key);
                }
                server.in_vault = false;
                continue;
            }
            vaulted.unread.remove(&key);
            let stored =
                vaulted.tokens.get(&key) == Some(&server.token) || vault.set(&key, &server.token);
            server.in_vault = stored;
            if stored {
                vaulted
                    .tokens
                    .insert(key, std::mem::take(&mut server.token));
            }
        }
        // Clear the tokens of servers that are gone.
        let keys: HashSet<String> = servers.iter().map(SavedServer::vault_key).collect();
        let gone: Vec<String> = vaulted
            .tokens
            .keys()
            .chain(&vaulted.unread)
            .filter(|key| !keys.contains(*key))
            .cloned()
            .collect();
        for key in gone {
            vaulted.tokens.remove(&key);
            vaulted.unread.remove(&key);
            vault.delete(&key);
        }
    } else {
        for server in &mut on_disk {
            server.in_vault =
                server.token.is_empty() && vaulted.unread.contains(&server.vault_key());
        }
    }
    write(
        dir,
        FILE,
        &serde_json::to_vec_pretty(&on_disk).map_err(std::io::Error::other)?,
    )
}

/// Replace a file atomically, readable only by this user.
fn write(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let temporary = dir.join(format!("{name}.tmp"));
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
    fs::rename(temporary, dir.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default, Clone)]
    struct FakeVault {
        secrets: Arc<Mutex<HashMap<String, String>>>,
        locked: Arc<AtomicBool>,
    }

    impl FakeVault {
        fn len(&self) -> usize {
            self.secrets.lock().unwrap().len()
        }
    }

    impl Vault for FakeVault {
        fn get(&self, key: &str) -> Result<Option<String>, Unreadable> {
            if self.locked.load(Ordering::Relaxed) {
                return Err(Unreadable);
            }
            Ok(self.secrets.lock().unwrap().get(key).cloned())
        }
        fn set(&self, key: &str, secret: &str) -> bool {
            self.secrets
                .lock()
                .unwrap()
                .insert(key.into(), secret.into());
            true
        }
        fn delete(&self, key: &str) {
            self.secrets.lock().unwrap().remove(key);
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
        assert_eq!(vault.len(), 1);

        let reopened = Store::new(dir.clone(), Some(Box::new(vault.clone())));
        assert_eq!(reopened.load()[0].token, "secret-token");
        reopened.save(&[]).unwrap();
        assert_eq!(vault.len(), 0, "forgetting a server clears its token");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_locked_vault_keeps_its_tokens() {
        let dir = std::env::temp_dir().join(format!("campfire-locked-{}", std::process::id()));
        let vault = FakeVault::default();
        let address = ServerAddress::new("127.0.0.1:7443", [9; 32]).unwrap();
        let saved = SavedServer::new(&address, "ash".into(), "secret-token".into());
        Store::new(dir.clone(), Some(Box::new(vault.clone())))
            .save(std::slice::from_ref(&saved))
            .unwrap();

        // Locked at startup: no token for now, and saving loses nothing.
        vault.locked.store(true, Ordering::Relaxed);
        let locked = Store::new(dir.clone(), Some(Box::new(vault.clone())));
        let loaded = locked.load();
        assert_eq!(loaded[0].token, "");
        locked.save(&loaded).unwrap();
        assert_eq!(vault.len(), 1, "the token stays in the vault");

        // Unlocked next time: logged in as before.
        vault.locked.store(false, Ordering::Relaxed);
        let reopened = Store::new(dir.clone(), Some(Box::new(vault.clone())));
        assert_eq!(reopened.load()[0].token, "secret-token");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saves_in_the_background_in_order() {
        let dir = std::env::temp_dir().join(format!("campfire-later-{}", std::process::id()));
        let store = Store::new(dir.clone(), None);
        let address = ServerAddress::new("127.0.0.1:7443", [9; 32]).unwrap();
        let first = SavedServer::new(&address, "ash".into(), "one".into());
        let second = SavedServer::new(&address, "ash".into(), "two".into());
        store.save_later(vec![first], |_| panic!("saving fails"));
        store.save_later(vec![second.clone()], |_| panic!("saving fails"));
        store.flush();
        assert_eq!(store.load(), vec![second]);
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
