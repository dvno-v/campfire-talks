//! The background task that owns the running server, the router mapping, and
//! backups. The UI sends it [`Command`]s and gets [`Update`]s back.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use campfire_server::backup::{self, DiskUsage};
use campfire_server::proto::{ServerChanges, ServerInfo};
use campfire_server::{Config, ServerHandle, ServerStatus};
use tokio::sync::mpsc;

use crate::config::{self, HostConfig};
use crate::network::{self, Mapping, Report};

const STATUS_EVERY: Duration = Duration::from_secs(3);
const STORAGE_EVERY: Duration = Duration::from_secs(30);
const BACKUP_CHECK_EVERY: Duration = Duration::from_secs(15 * 60);
const BACKUP_INTERVAL_SECS: i64 = 24 * 60 * 60;
const BACKUPS_KEPT: usize = 7;

pub enum Command {
    Start(HostConfig),
    Stop,
    NewInvite {
        uses: u32,
        days: u64,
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
        port_summary: String,
        port_advice: String,
    },
    Stopped,
    Failed(String),
    Status(ServerStatus),
    Storage(DiskUsage, ServerInfo),
    Invite(String),
    BackingUp(bool),
    BackedUp,
    Restored,
    RestoreFailed(String),
    Notice(String),
    // A server on a VPS.
    VpsBusy(bool, String),
    VpsInstalled(Option<String>),
    VpsFailed(String),
    /// What systemd says: "active", "inactive", "failed"…
    VpsState(String),
    VpsOwnerLink(Option<String>),
    VpsLogs(String),
}

pub type Poster = Arc<dyn Fn(Update) + Send + Sync>;

struct Running {
    server: ServerHandle,
    mapping: Option<Mapping>,
    report: Report,
}

pub async fn run(data_dir: PathBuf, mut commands: mpsc::UnboundedReceiver<Command>, post: Poster) {
    let mut running: Option<Running> = None;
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
                        stop(old).await;
                    }
                    running = start(&data_dir, config, &post).await;
                    if let Some(Running { mapping: Some(mapping), .. }) = &running {
                        renew_tick = renew_timer(mapping.renew_every());
                    }
                    storage_tick.reset_immediately();
                }
                Some(Command::Stop) => {
                    if let Some(old) = running.take() {
                        stop(old).await;
                    }
                    post(Update::Stopped);
                }
                Some(Command::NewInvite { uses, days }) => {
                    if let Some(current) = &running {
                        let lifetime = Duration::from_secs(days.clamp(1, 30) * 24 * 60 * 60);
                        match current.server.create_invite(uses.clamp(1, 100), lifetime).await {
                            Ok(link) => post(Update::Invite(link.to_string())),
                            Err(error) => post(Update::Notice(format!("Couldn't create an invite: {error:#}"))),
                        }
                    }
                }
                Some(Command::Advertise(host)) => {
                    if let Some(current) = &mut running {
                        let host = if host.trim().is_empty() {
                            current.report.advertise_host()
                        } else {
                            host.trim().to_owned()
                        };
                        match current.server.set_advertise_host(&host) {
                            Ok(()) => {
                                tracing::info!("invite links now use {host}");
                                post(running_update(current));
                            }
                            Err(error) => post(Update::Notice(format!("{error:#}"))),
                        }
                    }
                }
                Some(Command::Settings(changes)) => {
                    if let Some(current) = &running {
                        match current.server.update(changes).await {
                            Ok(info) => {
                                post(Update::Storage(storage(&data_dir), info));
                                post(Update::Notice("Saved.".into()));
                            }
                            Err(error) => post(Update::Notice(format!("{error:#}"))),
                        }
                    }
                }
                Some(Command::BackUp) => back_up(&data_dir, &post, false).await,
                Some(Command::Restore { file, passphrase }) => {
                    let config = config::load(&data_dir);
                    if let Some(old) = running.take() {
                        stop(old).await;
                    }
                    let server_dir = config::server_dir(&data_dir);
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
                                let config = HostConfig::new(info.server_name.clone(), campfire_server::DEFAULT_PORT);
                                let _ = config::save(&data_dir, &config);
                                config
                            });
                            post(Update::Restored);
                            running = start(&data_dir, config, &post).await;
                        }
                        Err(error) => {
                            post(Update::RestoreFailed(format!("{error:#}")));
                            if let Some(config) = config {
                                running = start(&data_dir, config, &post).await;
                            }
                        }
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
                    back_up(&data_dir, &post, true).await;
                }
            }
            _ = renew_tick.tick() => {
                if let Some(Running { mapping: Some(mapping), .. }) = &mut running {
                    match mapping.renew().await {
                        // The router may grant a different lease each time.
                        Ok(()) if mapping.renew_every() != renew_tick.period() => {
                            renew_tick = renew_timer(mapping.renew_every());
                        }
                        Ok(()) => {}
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
        stop(old).await;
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

/// Write a backup into the configured folder. Daily backups keep the last
/// few and stay quiet unless something goes wrong.
async fn back_up(data_dir: &Path, post: &Poster, automatic: bool) {
    let Some(config) = config::load(data_dir) else {
        return;
    };
    let Some(passphrase) = config::load_passphrase(data_dir) else {
        if !automatic {
            post(Update::Notice("Set a backup passphrase first.".into()));
        }
        return;
    };
    let folder = config.backup_folder();
    let stamp = chrono::Local::now().format("%Y-%m-%d-%H%M");
    let slug: String = config
        .name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let file = folder.join(format!("{slug}-{stamp}.{}", backup::EXTENSION));
    let server_dir = config::server_dir(data_dir);
    post(Update::BackingUp(true));
    let result = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&folder)?;
        let size = backup::create(&server_dir, &file, &passphrase)?;
        if automatic {
            backup::prune(&folder, BACKUPS_KEPT)?;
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

/// Ticks every `every`, starting `every` from now.
fn renew_timer(every: Duration) -> tokio::time::Interval {
    tokio::time::interval_at(tokio::time::Instant::now() + every, every)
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
    let mut server = match server {
        Ok(server) => server,
        Err(error) => {
            tracing::error!("the server didn't start: {error:#}");
            post(Update::Failed(format!("{error:#}")));
            return None;
        }
    };
    tracing::info!("server started on UDP port {}", server.local_addr.port());
    post(Update::Starting(
        "Asking your router to open the port…".into(),
    ));
    let (report, mapping) = network::open_port(server.local_addr.port()).await;
    tracing::info!("router: {}", report.summary());
    let advertise = if host.advertise_override.trim().is_empty() {
        report.advertise_host()
    } else {
        host.advertise_override.trim().to_owned()
    };
    if let Err(error) = server.set_advertise_host(&advertise) {
        post(Update::Notice(format!(
            "Ignoring the saved public address: {error:#}"
        )));
        let _ = server.set_advertise_host(&report.advertise_host());
    }
    let running = Running {
        server,
        mapping,
        report,
    };
    post(running_update(&running));
    Some(running)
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
            .map_or_else(|| "unknown".into(), |ip| format!("{ip}:{port}")),
        public: report
            .public_ip
            .map_or_else(|| "unknown".into(), |ip| format!("{ip}:{port}")),
        port_ok: report.state == network::PortState::Opened,
        port_summary: report.summary(),
        port_advice: report.advice(),
    }
}

async fn stop(running: Running) {
    running.server.shutdown().await;
    if let Some(mapping) = running.mapping {
        mapping.remove().await;
    }
    tracing::info!("server stopped");
}
