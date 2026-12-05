//! The Campfire server as a library, so the headless `campfire-server` binary
//! and the server manager app run exactly the same code.

mod auth;
mod connection;
mod db;
mod handlers;
mod identity;

use std::net::{Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use campfire_proto::{ALPN, Event, Fingerprint, InviteLink, ServerAddress, close};
use quinn::VarInt;
use rustls::pki_types::PrivateKeyDer;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

pub use campfire_proto as proto;

pub const DEFAULT_PORT: u16 = 7443;
const DATABASE_FILE: &str = "campfire.db";
const MAX_CONNECTIONS: usize = 256;
const EVENT_BUFFER: usize = 1024;
const AUTH_ATTEMPTS_PER_MINUTE: u32 = 10;
const HOUSEKEEPING_INTERVAL: Duration = Duration::from_secs(60);

pub struct Config {
    /// Holds the database and the server's TLS identity. Created if missing.
    pub data_dir: PathBuf,
    /// UDP address to listen on.
    pub listen: SocketAddr,
    /// Host name or IP address that invite links point at.
    pub advertise_host: String,
    /// Display name, used only when the server is created.
    pub server_name: String,
}

pub(crate) enum Broadcast {
    Event(Event),
    SessionEnded([u8; 32]),
}

pub(crate) struct State {
    pub db: db::Db,
    pub hub: broadcast::Sender<Arc<Broadcast>>,
    pub auth_limiter: auth::RateLimiter,
    open_connections: AtomicUsize,
}

impl State {
    pub fn publish(&self, event: Event) {
        // An error only means nobody is connected.
        let _ = self.hub.send(Arc::new(Broadcast::Event(event)));
    }
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

/// A running server. Dropping it leaves the server running; call
/// [`ServerHandle::shutdown`] to stop it.
pub struct ServerHandle {
    pub local_addr: SocketAddr,
    pub fingerprint: Fingerprint,
    /// One-use invite for the first account, which becomes the owner. Present
    /// only while nobody has registered; a restart replaces it.
    pub owner_invite: Option<InviteLink>,
    address: ServerAddress,
    endpoint: quinn::Endpoint,
    accept_task: JoinHandle<()>,
}

impl ServerHandle {
    /// Where clients should connect, as advertised in invite links.
    pub fn address(&self) -> &ServerAddress {
        &self.address
    }

    pub fn invite_link(&self, code: impl Into<String>) -> InviteLink {
        InviteLink {
            server: self.address.clone(),
            code: code.into(),
        }
    }

    pub async fn shutdown(self) {
        self.endpoint.close(
            VarInt::from_u32(close::SERVER_SHUTDOWN),
            b"server shutting down",
        );
        self.endpoint.wait_idle().await;
        // Closing the endpoint ends the accept loop, which also stops the
        // housekeeping task.
        let _ = self.accept_task.await;
    }
}

fn authority(host: &str, port: u16) -> String {
    match host.parse::<Ipv6Addr>() {
        Ok(ip) => format!("[{ip}]:{port}"),
        Err(_) => format!("{host}:{port}"),
    }
}

fn create_private_dir(path: &std::path::Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn quic_config(identity: &identity::Identity) -> anyhow::Result<quinn::ServerConfig> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(
            vec![identity.cert.clone()],
            PrivateKeyDer::Pkcs8(identity.key.clone_key()),
        )?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(tls)?,
    ));
    let mut transport = quinn::TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(VarInt::from_u32(32))
        // Only the server opens unidirectional streams.
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .max_idle_timeout(Some(Duration::from_secs(30).try_into()?));
    config.transport_config(Arc::new(transport));
    Ok(config)
}

pub async fn start(config: Config) -> anyhow::Result<ServerHandle> {
    create_private_dir(&config.data_dir)?;
    let identity = identity::load_or_create(&config.data_dir)?;
    let db = db::Db::open(&config.data_dir.join(DATABASE_FILE), &config.server_name)
        .context("opening the database")?;
    let owner_code = db.call(|db| db::prepare_owner_invite(db, now())).await?;

    let endpoint = quinn::Endpoint::server(quic_config(&identity)?, config.listen)
        .with_context(|| format!("listening on UDP {}", config.listen))?;
    let local_addr = endpoint.local_addr()?;
    let endpoint_for_accept = endpoint.clone();
    let address = ServerAddress::new(
        authority(&config.advertise_host, local_addr.port()),
        identity.fingerprint,
    )
    .context("advertised host is not a valid host name or IP address")?;

    let state = Arc::new(State {
        db,
        hub: broadcast::channel(EVENT_BUFFER).0,
        auth_limiter: auth::RateLimiter::new(AUTH_ATTEMPTS_PER_MINUTE, Duration::from_secs(60)),
        open_connections: AtomicUsize::new(0),
    });
    let housekeeping = tokio::spawn(housekeeping(state.clone()));
    let accept_task = tokio::spawn(async move {
        accept_loop(endpoint_for_accept, state).await;
        housekeeping.abort();
    });
    tracing::info!(%local_addr, "campfire server listening");

    Ok(ServerHandle {
        local_addr,
        fingerprint: identity.fingerprint,
        owner_invite: owner_code.map(|code| InviteLink {
            server: address.clone(),
            code,
        }),
        address,
        endpoint,
        accept_task,
    })
}

/// Once a minute (and once at startup): forget rate-limited addresses and
/// delete expired sessions and spent invites.
async fn housekeeping(state: Arc<State>) {
    let mut interval = tokio::time::interval(HOUSEKEEPING_INTERVAL);
    loop {
        interval.tick().await;
        state.auth_limiter.prune();
        if let Err(error) = state.db.call(|db| db::delete_expired(db, now())).await {
            tracing::error!("deleting expired sessions and invites failed: {error}");
        }
    }
}

struct ConnectionSlot(Arc<State>);

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.open_connections.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn accept_loop(endpoint: quinn::Endpoint, state: Arc<State>) {
    while let Some(incoming) = endpoint.accept().await {
        if state.open_connections.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
            state.open_connections.fetch_sub(1, Ordering::Relaxed);
            incoming.refuse();
            continue;
        }
        let slot = ConnectionSlot(state.clone());
        let state = state.clone();
        tokio::spawn(async move {
            let _slot = slot;
            match incoming.await {
                Ok(connection) => connection::serve(state, connection).await,
                Err(error) => tracing::debug!("handshake failed: {error}"),
            }
        });
    }
}
