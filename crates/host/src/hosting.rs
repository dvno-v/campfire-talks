//! The background task that owns the running server and the router mapping.
//! The UI sends it [`Command`]s and gets [`Update`]s back.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use campfire_server::{Config, ServerHandle, ServerStatus};
use tokio::sync::mpsc;

use crate::config::{self, HostConfig};
use crate::network::{self, Mapping, Report};

const STATUS_EVERY: Duration = Duration::from_secs(3);
const INVITE_USES: u32 = 10;
const INVITE_LIFETIME: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub enum Command {
    Start(HostConfig),
    Stop,
    NewInvite,
    /// Use this host in invite links instead of the detected one.
    Advertise(String),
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
    Invite(String),
    Notice(String),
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
                }
                Some(Command::Stop) => {
                    if let Some(old) = running.take() {
                        stop(old).await;
                    }
                    post(Update::Stopped);
                }
                Some(Command::NewInvite) => {
                    if let Some(current) = &running {
                        match current.server.create_invite(INVITE_USES, INVITE_LIFETIME).await {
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
                            Ok(()) => post(running_update(current)),
                            Err(error) => post(Update::Notice(format!("{error:#}"))),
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
            _ = renew_tick.tick() => {
                if let Some(Running { mapping: Some(mapping), .. }) = &mut running {
                    match mapping.renew().await {
                        // The router may grant a different lease each time.
                        Ok(()) if mapping.renew_every() != renew_tick.period() => {
                            renew_tick = renew_timer(mapping.renew_every());
                        }
                        Ok(()) => {}
                        Err(error) => post(Update::Notice(format!(
                            "Couldn't renew the router port: {error}"
                        ))),
                    }
                }
            }
        }
    }
    if let Some(old) = running.take() {
        stop(old).await;
    }
}

/// Ticks every `every`, starting `every` from now.
fn renew_timer(every: Duration) -> tokio::time::Interval {
    tokio::time::interval_at(tokio::time::Instant::now() + every, every)
}

async fn start(data_dir: &std::path::Path, host: HostConfig, post: &Poster) -> Option<Running> {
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
            post(Update::Failed(format!("{error:#}")));
            return None;
        }
    };
    post(Update::Starting(
        "Asking your router to open the port…".into(),
    ));
    let (report, mapping) = network::open_port(server.local_addr.port()).await;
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
}
