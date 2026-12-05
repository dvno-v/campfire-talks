//! The background task that owns the running server, the router mapping, and
//! backups. The UI sends it [`Command`]s and gets [`Update`]s back.
//!
//! Nothing in its loop waits on the person: the system's password store,
//! which may ask to be unlocked, is only consulted from a backup's own task.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use campfire_server::backup::{self, DiskUsage};
use campfire_server::proto::{INVITE_MAX_USES, INVITE_TTL_MAX_SECS, ServerChanges, ServerInfo};
use campfire_server::{Config, ServerHandle, ServerStatus};
use tokio::sync::mpsc;

use crate::config::{self, HostConfig, Passphrases, PermanentMapping};
use crate::network::{self, Mapping, Report};

const STATUS_EVERY: Duration = Duration::from_secs(3);
const STORAGE_EVERY: Duration = Duration::from_secs(30);
const BACKUP_CHECK_EVERY: Duration = Duration::from_secs(15 * 60);
const BACKUP_INTERVAL_SECS: i64 = 24 * 60 * 60;
const BACKUPS_KEPT: usize = 7;
/// How long a backup waits for the system's password store to answer.
const PASSPHRASE_WAIT: Duration = Duration::from_secs(120);
/// Marks the backups made every day, the only ones ever deleted.
const AUTOMATIC: &str = "automatic";
/// The time in a backup's name, like 2026-12-05-1830.
const STAMP: &str = "%Y-%m-%d-%H%M";

pub enum Command {
    Start(HostConfig),
    Stop,
    NewInvite {
        uses: u32,
        hours: u64,
    },
    /// Use this host in invite links instead of the detected one.
    Advertise(String),
    Settings(ServerChanges),
    BackUp,
    Restore {
        file: PathBuf,
        passphrase: String,
    },
    /// Stop everything and end the task.
    Quit,
}

pub enum Update {
    Starting(String),
    Running {
        owner_link: Option<String>,
        local: String,
        public: String,
        port_ok: bool,
        /// Can friends get in, in one plain sentence.
        port_headline: String,
        port_advice: String,
        /// The technical detail, shown on request.
        port_details: String,
    },
    Stopped,
    Failed(String),
    Status(ServerStatus),
    Storage(DiskUsage, ServerInfo),
    Invite(String),
    InviteFailed(String),
    SettingsSaved(Result<(), String>),
    /// Whether a backup passphrase is saved.
    HasPassphrase(bool),
    BackingUp(bool),
    BackedUp,
    Restored,
    RestoreFailed(String),
    Notice(String),
    // A server on a VPS.
    VpsBusy(bool, String),
    VpsInstalled(Option<String>),
    VpsFailed(String),
    /// The server's SSH key needs checking before logging in. `pinned` is
    /// the different key seen there before, if any.
    VpsConfirmKey {
        fingerprint: String,
        pinned: Option<String>,
    },
    /// What systemd says ("active", "inactive", "failed"…), and when it
    /// failed, the end of the server's log.
    VpsState(String, Option<String>),
    VpsOwnerLink(Option<String>),
    VpsLogs(String),
}

pub type Poster = Arc<dyn Fn(Update) + Send + Sync>;

struct Running {
    server: ServerHandle,
    mapping: Option<Mapping>,
    report: Report,
    /// The host the person chose for invite links; empty to use the
    /// detected one.
    chosen_host: String,
}

pub async fn run(
    data_dir: PathBuf,
    mut commands: mpsc::UnboundedReceiver<Command>,
    post: Poster,
    passphrases: Passphrases,
) {
    let mut running: Option<Running> = None;
    let backing_up = Arc::new(AtomicBool::new(false));
    let mut status_tick = tokio::time::interval(STATUS_EVERY);
    let mut storage_tick = tokio::time::interval(STORAGE_EVERY);
    let mut backup_tick = tokio::time::interval(BACKUP_CHECK_EVERY);
    let mut renew_tick = renew_timer(network::RENEW_EVERY);
    loop {
        tokio::select! {
            command = commands.recv() => match command {
                None | Some(Command::Quit) => break,
                Some(Command::Start(config)) => {
                    if let Some(old) = running.take() {
                        stop(&data_dir, old).await;
                    }
                    running = start(&data_dir, config, &post).await;
                    renew_tick = renew_timer_for(&running);
                    storage_tick.reset_immediately();
                }
                Some(Command::Stop) => {
                    if let Some(old) = running.take() {
                        stop(&data_dir, old).await;
                    }
                    post(Update::Stopped);
                }
                Some(Command::NewInvite { uses, hours }) => match &running {
                    Some(current) => {
                        let lifetime = Duration::from_secs(hours.max(1) * 60 * 60)
                            .min(Duration::from_secs(INVITE_TTL_MAX_SECS));
                        match current.server.create_invite(uses.clamp(1, INVITE_MAX_USES), lifetime).await {
                            Ok(link) => post(Update::Invite(link.to_string())),
                            Err(error) => post(Update::InviteFailed(format!("Couldn't create an invite: {error:#}"))),
                        }
                    }
                    None => post(Update::InviteFailed("Start the server first.".into())),
                },
                Some(Command::Advertise(host)) => {
                    if let Some(current) = &mut running {
                        current.chosen_host = host.trim().to_owned();
                        advertise(current, &post);
                    }
                }
                Some(Command::Settings(changes)) => match &running {
                    Some(current) => match current.server.update(changes).await {
                        Ok(info) => {
                            post(Update::Storage(storage(&data_dir), info));
                            post(Update::SettingsSaved(Ok(())));
                        }
                        Err(error) => post(Update::SettingsSaved(Err(format!("{error:#}")))),
                    },
                    None => post(Update::SettingsSaved(Err("Start the server to change these.".into()))),
                },
                Some(Command::BackUp) => {
                    spawn_backup(&data_dir, &post, &passphrases, &backing_up, false);
                }
                Some(Command::Restore { file, passphrase }) => {
                    if backing_up.load(Ordering::SeqCst) {
                        post(Update::RestoreFailed("A backup is being made right now. Try again when it's done.".into()));
                    } else {
                        running = restore(&data_dir, running.take(), file, passphrase, &post).await;
                        renew_tick = renew_timer_for(&running);
                        storage_tick.reset_immediately();
                    }
                }
            },
            _ = status_tick.tick() => {
                if let Some(current) = &running
                    && let Ok(status) = current.server.status().await
                {
                    post(Update::Status(status));
                }
            }
            _ = storage_tick.tick() => {
                if let Some(current) = &running
                    && let Ok(info) = current.server.info().await
                {
                    post(Update::Storage(storage(&data_dir), info));
                }
            }
            _ = backup_tick.tick() => {
                let due = config::load(&data_dir).is_some_and(|config| {
                    config.daily_backups
                        && config
                            .last_backup
                            .is_none_or(|last| now() - last >= BACKUP_INTERVAL_SECS)
                });
                if due && running.is_some() {
                    spawn_backup(&data_dir, &post, &passphrases, &backing_up, true);
                }
            }
            _ = renew_tick.tick() => {
                if let Some(current) = &mut running
                    && let Some(mapping) = &mut current.mapping
                {
                    match mapping.renew().await {
                        Ok(wan) => {
                            // The router may grant a different lease each time.
                            if mapping.renew_every() != renew_tick.period() {
                                renew_tick = renew_timer(mapping.renew_every());
                            }
                            // Home internet addresses change now and then.
                            if current.report.renewed(wan) {
                                tracing::info!("router: {}", current.report.details());
                                advertise(current, &post);
                            }
                        }
                        Err(error) => {
                            tracing::warn!("renewing the router port failed: {error}");
                            post(Update::Notice(format!("Couldn't renew the router port: {error}")));
                        }
                    }
                }
            }
        }
    }
    if let Some(old) = running.take() {
        stop(&data_dir, old).await;
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn storage(data_dir: &Path) -> DiskUsage {
    backup::disk_usage(&config::server_dir(data_dir))
}

/// The server's name as it goes into backup file names.
fn slug(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect()
}

/// The file name of a backup of the server called `name`. Daily ones are
/// marked, so pruning can tell them from any other backup in the folder.
fn backup_name(name: &str, automatic: bool, at: chrono::DateTime<chrono::Local>) -> String {
    let kind = if automatic {
        format!("-{AUTOMATIC}")
    } else {
        String::new()
    };
    format!(
        "{}{kind}-{}.{}",
        slug(name),
        at.format(STAMP),
        backup::EXTENSION
    )
}

/// Whether `file` is one of the daily backups of the server called `name`.
fn is_automatic_backup(file: &str, name: &str) -> bool {
    let prefix = format!("{}-{AUTOMATIC}-", slug(name));
    file.strip_prefix(&prefix)
        .and_then(|rest| rest.strip_suffix(&format!(".{}", backup::EXTENSION)))
        .is_some_and(|stamp| {
            chrono::NaiveDateTime::parse_from_str(&format!("{stamp}00"), &format!("{STAMP}%S"))
                .is_ok()
        })
}

/// Back up in a task of its own, so a slow backup, or a password store
/// waiting to be unlocked, holds up nothing else. One at a time.
fn spawn_backup(
    data_dir: &Path,
    post: &Poster,
    passphrases: &Passphrases,
    busy: &Arc<AtomicBool>,
    automatic: bool,
) {
    if busy.swap(true, Ordering::SeqCst) {
        if !automatic {
            post(Update::Notice("A backup is being made already.".into()));
        }
        return;
    }
    let (data_dir, post, passphrases, busy) = (
        data_dir.to_owned(),
        post.clone(),
        passphrases.clone(),
        busy.clone(),
    );
    tokio::spawn(async move {
        back_up(&data_dir, &post, &passphrases, automatic).await;
        busy.store(false, Ordering::SeqCst);
    });
}

/// Write a backup into the configured folder. Daily backups keep the last
/// few daily ones and stay quiet unless something goes wrong.
async fn back_up(data_dir: &Path, post: &Poster, passphrases: &Passphrases, automatic: bool) {
    post(Update::BackingUp(true));
    let Some(config) = config::load(data_dir) else {
        post(Update::BackingUp(false));
        return;
    };
    let Some(passphrase) = passphrases.get(PASSPHRASE_WAIT).await else {
        post(Update::BackingUp(false));
        if automatic {
            tracing::warn!(
                "skipped the daily backup: no passphrase, or the password store is locked"
            );
        } else {
            post(Update::Notice("Set a backup passphrase first.".into()));
        }
        return;
    };
    let folder = config.backup_folder();
    let file = folder.join(backup_name(&config.name, automatic, chrono::Local::now()));
    let server_dir = config::server_dir(data_dir);
    let name = config.name.clone();
    let result = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&folder)?;
        let size = backup::create(&server_dir, &file, &passphrase)?;
        if automatic {
            backup::prune(&folder, BACKUPS_KEPT, |file| {
                is_automatic_backup(file, &name)
            })?;
        }
        anyhow::Ok((file, size))
    })
    .await
    .unwrap_or_else(|error| Err(anyhow::anyhow!("{error}")));
    post(Update::BackingUp(false));
    match result {
        Ok((file, size)) => {
            tracing::info!("backed up to {} ({size} bytes)", file.display());
            config::update(data_dir, |config| config.last_backup = Some(now()));
            post(Update::BackedUp);
            if !automatic {
                post(Update::Notice(format!("Backed up to {}", file.display())));
            }
        }
        Err(error) => {
            tracing::error!("backup failed: {error:#}");
            post(Update::Notice(format!("The backup failed: {error:#}")));
        }
    }
}

/// Stop the server, replace its data with the backup's, and start it again.
async fn restore(
    data_dir: &Path,
    running: Option<Running>,
    file: PathBuf,
    passphrase: String,
    post: &Poster,
) -> Option<Running> {
    let config = config::load(data_dir);
    if let Some(old) = running {
        stop(data_dir, old).await;
    }
    let server_dir = config::server_dir(data_dir);
    let result = tokio::task::spawn_blocking(move || {
        let info = backup::inspect(&file, &passphrase)?;
        backup::restore(&file, &passphrase, &server_dir)?;
        anyhow::Ok(info)
    })
    .await
    .unwrap_or_else(|error| Err(anyhow::anyhow!("{error}")));
    match result {
        Ok(info) => {
            tracing::info!("restored \"{}\" from a backup", info.server_name);
            let config = config.unwrap_or_else(|| {
                let config =
                    HostConfig::new(info.server_name.clone(), campfire_server::DEFAULT_PORT);
                let _ = config::save(data_dir, &config);
                config
            });
            post(Update::Restored);
            start(data_dir, config, post).await
        }
        Err(error) => {
            post(Update::RestoreFailed(format!("{error:#}")));
            match config {
                Some(config) => start(data_dir, config, post).await,
                None => None,
            }
        }
    }
}

/// Ticks every `every`, starting `every` from now.
fn renew_timer(every: Duration) -> tokio::time::Interval {
    tokio::time::interval_at(tokio::time::Instant::now() + every, every)
}

/// The renewal timer for a server that just started: the router's lease
/// starts now.
fn renew_timer_for(running: &Option<Running>) -> tokio::time::Interval {
    renew_timer(match running {
        Some(Running {
            mapping: Some(mapping),
            ..
        }) => mapping.renew_every(),
        _ => network::RENEW_EVERY,
    })
}

/// Why the server didn't start, in plain words where the reason is a common
/// one.
fn start_error(error: &anyhow::Error, port: u16) -> String {
    let io = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
        .map(std::io::Error::kind);
    match io {
        Some(std::io::ErrorKind::AddrInUse) => format!(
            "Another program is already using port {port}, maybe another copy of Campfire. Close it, then try again."
        ),
        Some(std::io::ErrorKind::PermissionDenied) => format!(
            "This computer didn't let Campfire use port {port}. A security program may be blocking it. ({error:#})"
        ),
        _ => format!("The server couldn't start: {error:#}"),
    }
}

async fn start(data_dir: &Path, host: HostConfig, post: &Poster) -> Option<Running> {
    post(Update::Starting("Starting the server…".into()));
    let server = campfire_server::start(Config {
        data_dir: config::server_dir(data_dir),
        listen: SocketAddr::from(([0, 0, 0, 0], host.port)),
        advertise_host: "127.0.0.1".into(),
        server_name: host.name.clone(),
    })
    .await;
    let server = match server {
        Ok(server) => server,
        Err(error) => {
            tracing::error!("the server didn't start: {error:#}");
            post(Update::Failed(start_error(&error, host.port)));
            return None;
        }
    };
    tracing::info!("server started on UDP port {}", server.local_addr.port());
    post(Update::Starting(
        "Asking your router to open the port…".into(),
    ));
    let stale = host
        .permanent_mapping
        .map(|mapping| (mapping.router, mapping.port));
    let (report, mapping) = network::open_port(server.local_addr.port(), stale).await;
    tracing::info!("router: {}", report.details());
    let permanent = mapping
        .as_ref()
        .and_then(Mapping::permanent)
        .map(|(router, port)| PermanentMapping { router, port });
    if permanent != host.permanent_mapping {
        config::update(data_dir, |config| config.permanent_mapping = permanent);
    }
    let mut running = Running {
        server,
        mapping,
        report,
        chosen_host: host.advertise_override.trim().to_owned(),
    };
    advertise(&mut running, post);
    Some(running)
}

/// Point invite links at the chosen host, or else the detected one, and
/// show the result.
fn advertise(running: &mut Running, post: &Poster) {
    let detected = running.report.advertise_host();
    let host = if running.chosen_host.is_empty() {
        detected.clone()
    } else {
        running.chosen_host.clone()
    };
    match running.server.set_advertise_host(&host) {
        Ok(()) => tracing::info!("invite links use {host}"),
        Err(error) => {
            post(Update::Notice(format!(
                "Ignoring the address “{host}”: {error:#}"
            )));
            let _ = running.server.set_advertise_host(&detected);
        }
    }
    post(running_update(running));
}

fn running_update(running: &Running) -> Update {
    let report = &running.report;
    let port = running.server.local_addr.port();
    Update::Running {
        owner_link: running
            .server
            .owner_invite
            .as_ref()
            .map(ToString::to_string),
        local: report
            .lan_ip
            .map_or_else(|| "Not known".into(), |ip| format!("{ip}:{port}")),
        public: report
            .public_ip
            .map_or_else(|| "Not known".into(), |ip| format!("{ip}:{port}")),
        port_ok: report.state == network::PortState::Opened,
        port_headline: report.headline(),
        port_advice: report.advice(),
        port_details: report.details(),
    }
}

async fn stop(data_dir: &Path, running: Running) {
    running.server.shutdown().await;
    if let Some(mapping) = running.mapping {
        let permanent = mapping.permanent().is_some();
        if mapping.remove().await && permanent {
            config::update(data_dir, |config| config.permanent_mapping = None);
        }
    }
    tracing::info!("server stopped");
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn daily_backups_are_named_apart_from_the_rest() {
        let at = chrono::Local
            .with_ymd_and_hms(2026, 12, 5, 18, 30, 0)
            .unwrap();
        assert_eq!(
            backup_name("Friday Night", true, at),
            "friday-night-automatic-2026-12-05-1830.campfire-backup"
        );
        assert_eq!(
            backup_name("Friday Night", false, at),
            "friday-night-2026-12-05-1830.campfire-backup"
        );
        let daily = backup_name("Friday Night", true, at);
        assert!(is_automatic_backup(&daily, "Friday Night"));
        assert!(!is_automatic_backup(&daily, "Friday"), "another server");
        assert!(!is_automatic_backup(
            "friday-night-2026-12-05-1830.campfire-backup",
            "Friday Night"
        ));
        assert!(!is_automatic_backup(
            "friday-night-automatic-copy.campfire-backup",
            "Friday Night"
        ));
    }

    /// Pruning deletes only this server's daily backups: never one made by
    /// hand, one from a VPS, or another server's.
    #[test]
    fn pruning_leaves_other_backups_alone() {
        let folder = tempfile::tempdir().unwrap();
        let start = chrono::Local
            .with_ymd_and_hms(2026, 11, 1, 3, 0, 0)
            .unwrap();
        let mut daily = Vec::new();
        for day in 0..10 {
            let at = start + chrono::Duration::days(day);
            let name = backup_name("Friends", true, at);
            std::fs::write(folder.path().join(&name), b"x").unwrap();
            daily.push(name);
            // Pruning goes by age.
            std::thread::sleep(Duration::from_millis(15));
        }
        let others = [
            backup_name("Friends", false, start),
            backup_name("Other Server", true, start),
            "203-0-113-5-2026-11-01-0300.campfire-backup".to_owned(),
            "notes.txt".to_owned(),
        ];
        for name in &others {
            std::fs::write(folder.path().join(name), b"keep").unwrap();
        }
        let removed = backup::prune(folder.path(), BACKUPS_KEPT, |file| {
            is_automatic_backup(file, "Friends")
        })
        .unwrap();
        assert_eq!(removed, 3);
        for name in &daily[..3] {
            assert!(!folder.path().join(name).exists(), "{name} is pruned");
        }
        for name in daily[3..].iter().chain(&others) {
            assert!(folder.path().join(name).exists(), "{name} stays");
        }
    }

    #[test]
    fn explains_a_port_in_use() {
        let error = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::AddrInUse))
            .context("listening on UDP 0.0.0.0:7443");
        assert!(
            start_error(&error, 7443).starts_with("Another program is already using port 7443")
        );
    }
}
