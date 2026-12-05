//! The Campfire server as a library, so the headless `campfire-server` binary
//! and the server manager app run exactly the same code.

mod auth;
pub mod backup;
mod calls;
mod connection;
mod db;
mod handlers;
mod identity;
mod media;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use campfire_proto::{
    ALPN, Channel, ChannelKind, Event, Fingerprint, INVITE_MAX_USES, INVITE_TTL_MAX_SECS,
    INVITE_TTL_MIN_SECS, InviteLink, ServerAddress, ServerChanges, ServerInfo, UserId, close,
};
use quinn::VarInt;
use rustls::pki_types::PrivateKeyDer;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

pub use campfire_proto as proto;

pub const DEFAULT_PORT: u16 = 7443;
const DATABASE_FILE: &str = "campfire.db";
const MAX_CONNECTIONS: usize = 256;
/// Open connections from one address, logged in or not; IPv6 addresses count
/// by their /64 network. Room for a household, or friends sharing a phone
/// carrier's address, without letting one address take every place.
const MAX_CONNECTIONS_PER_ADDRESS: usize = 16;
/// Requests a logged-in connection may have open at once.
const MAX_STREAMS: u32 = 32;
/// Requests a connection may have open at once before it logs in.
const FRESH_STREAMS: u32 = 4;
/// Largest request before logging in. Login requests are small.
const FRESH_FRAME_BYTES: usize = 64 * 1024;
/// Bytes a connection that hasn't logged in may have on their way to the
/// server, across all its requests.
const FRESH_RECEIVE_WINDOW: u32 = 256 * 1024;
/// Uploads one member may be sending at once. Each file is held in memory
/// until its image has been processed.
const UPLOADS_PER_MEMBER: usize = 2;
const EVENT_BUFFER: usize = 1024;
/// Password logins and registrations per address (IPv6: /64) per minute.
const AUTH_ATTEMPTS_PER_MINUTE: u32 = 10;
/// Reconnections with a saved session per address per minute. Session tokens
/// are 256-bit random values, so this limit is about load, not guessing, and
/// leaves room for many devices behind one address coming back at once.
const RESUMES_PER_MINUTE: u32 = 120;
/// Password checks for one member's account (changing the password or
/// deleting the account) in [`PASSWORD_CHECK_WINDOW`], so a stolen session
/// can't be used to guess the password.
const PASSWORD_CHECKS_PER_WINDOW: u32 = 5;
const PASSWORD_CHECK_WINDOW: Duration = Duration::from_secs(10 * 60);
/// Passwords hashed or checked at the same time; each takes 19 MiB and a CPU
/// core for a moment.
const PASSWORD_JOBS: usize = 2;
/// Messages one member may send in [`MESSAGE_WINDOW`], across all channels.
const MESSAGES_PER_WINDOW: u32 = 20;
const MESSAGE_WINDOW: Duration = Duration::from_secs(10);
/// Edits, and changes to conversations and the GIF library, one member may
/// make in [`MESSAGE_WINDOW`]. Each sends an event through the shared event
/// channel, so without a limit one member could flood it and make every app
/// start over with a fresh snapshot.
const EDITS_PER_WINDOW: u32 = 20;
/// Reactions one member may add or remove in [`MESSAGE_WINDOW`].
const REACTIONS_PER_WINDOW: u32 = 30;
/// Read positions and notification choices one member's other devices hear
/// about in [`MESSAGE_WINDOW`]. Beyond that they are still saved, just not
/// announced until the next snapshot.
const READ_MARKERS_PER_WINDOW: u32 = 30;
/// Images decoded at the same time; each can briefly use a lot of memory.
const MEDIA_JOBS: usize = 2;
const MEDIA_DIR: &str = "media";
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

/// Who receives an event.
#[derive(Clone)]
pub(crate) enum Audience {
    Everyone,
    Users(Vec<UserId>),
    /// One connection, such as a device in a call.
    Connection(u64),
}

impl Audience {
    fn includes(&self, user: UserId, connection: u64) -> bool {
        match self {
            Audience::Everyone => true,
            Audience::Users(users) => users.contains(&user),
            Audience::Connection(id) => *id == connection,
        }
    }

    /// Who may see a channel and what happens in it.
    pub fn of(channel: &Channel) -> Self {
        match channel.kind {
            ChannelKind::Text | ChannelKind::Voice => Audience::Everyone,
            ChannelKind::Direct => Audience::Users(channel.members.clone()),
        }
    }
}

/// Which logged-in connections to close.
pub(crate) enum SessionTarget {
    One([u8; 32]),
    /// Every session of a user, optionally sparing one.
    User {
        user: UserId,
        except: Option<[u8; 32]>,
    },
}

/// One event and who receives it.
pub(crate) struct Broadcast {
    pub event: Event,
    pub audience: Audience,
}

pub(crate) struct State {
    pub db: db::Db,
    pub hub: broadcast::Sender<Arc<Broadcast>>,
    pub auth_limiter: auth::RateLimiter<IpAddr>,
    pub resume_limiter: auth::RateLimiter<IpAddr>,
    pub password_limiter: auth::RateLimiter<UserId>,
    pub password_jobs: tokio::sync::Semaphore,
    pub message_limiter: auth::RateLimiter<UserId>,
    pub typing_limiter: auth::RateLimiter<UserId>,
    pub edit_limiter: auth::RateLimiter<UserId>,
    pub reaction_limiter: auth::RateLimiter<UserId>,
    pub read_limiter: auth::RateLimiter<UserId>,
    pub media_dir: PathBuf,
    pub media_jobs: tokio::sync::Semaphore,
    pub calls: calls::Calls,
    next_connection: AtomicU64,
    open_connections: AtomicUsize,
    /// Open connections per address, from [`address_key`].
    per_address: Mutex<HashMap<IpAddr, usize>>,
    /// Each member's upload places, see [`UPLOADS_PER_MEMBER`].
    upload_slots: Mutex<HashMap<UserId, Arc<tokio::sync::Semaphore>>>,
    /// Logged-in connections by id, so ending a session closes them directly
    /// instead of relying on their event streams, which a stalled app might
    /// never read.
    live: Mutex<HashMap<u64, Weak<connection::Conn>>>,
    /// Logged-in connection count per member. Memory only, never stored.
    presence: Mutex<HashMap<UserId, usize>>,
}

impl State {
    /// Send an event to every logged-in connection.
    pub fn publish(&self, event: Event) {
        self.publish_to(Audience::Everyone, event);
    }

    pub fn publish_to(&self, audience: Audience, event: Event) {
        // An error only means nobody is connected.
        let _ = self.hub.send(Arc::new(Broadcast { event, audience }));
    }

    /// Send an event to everyone who can read `channel`.
    pub fn publish_in(&self, channel: &Channel, event: Event) {
        self.publish_to(Audience::of(channel), event);
    }

    /// Tell everyone who can see a call that it changed.
    pub fn call_changed(&self, changed: calls::Changed) {
        self.publish_to(
            changed.audience,
            Event::CallChanged {
                channel: changed.channel,
                participants: changed.participants,
            },
        );
        self.tell_sharers(changed.watchers);
    }

    /// Tell each sharer how many are watching, so nobody sends a screen to
    /// an empty room.
    pub fn tell_sharers(&self, watchers: Vec<(u64, u16)>) {
        for (conn, count) in watchers {
            self.publish_to(Audience::Connection(conn), Event::ScreenWatchers { count });
        }
    }

    pub fn connection_id(&self) -> u64 {
        self.next_connection.fetch_add(1, Ordering::Relaxed)
    }

    /// Wait for one of the member's upload places; dropping the permit frees
    /// it.
    pub async fn upload_slot(
        &self,
        user: UserId,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, tokio::sync::AcquireError> {
        let slots = self
            .upload_slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(user)
            .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(UPLOADS_PER_MEMBER)))
            .clone();
        slots.acquire_owned().await
    }

    pub fn live(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Weak<connection::Conn>>> {
        self.live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Close every connection logged in with an ended session, taking each
    /// out of its call. This doesn't depend on the connection reading its
    /// events, so an app that stalls or stops reading can't stay connected.
    pub fn end_sessions(&self, target: SessionTarget, code: u32) {
        let live: Vec<Arc<connection::Conn>> =
            self.live().values().filter_map(Weak::upgrade).collect();
        for conn in live {
            let Some((session, user)) = conn.login() else {
                continue;
            };
            let ends = match &target {
                SessionTarget::One(hash) => *hash == session,
                SessionTarget::User {
                    user: ended,
                    except,
                } => *ended == user && *except != Some(session),
            };
            if ends {
                conn.end();
                conn.connection
                    .close(VarInt::from_u32(code), b"session ended");
            }
        }
    }

    pub fn media_path(&self, id: campfire_proto::MediaId, thumbnail: bool) -> PathBuf {
        self.media_dir.join(if thumbnail {
            format!("{id}.thumb")
        } else {
            id.to_string()
        })
    }

    /// Remove media files whose rows are gone, on the blocking thread pool.
    /// A missing file is fine.
    pub async fn remove_media_files(&self, ids: Vec<campfire_proto::MediaId>) {
        if ids.is_empty() {
            return;
        }
        let paths: Vec<PathBuf> = ids
            .iter()
            .flat_map(|id| [self.media_path(*id, false), self.media_path(*id, true)])
            .collect();
        let removing = tokio::task::spawn_blocking(move || {
            for path in paths {
                let _ = std::fs::remove_file(path);
            }
        });
        if removing.await.is_err() {
            tracing::error!("removing image files failed");
        }
    }

    fn presence(&self) -> std::sync::MutexGuard<'_, HashMap<UserId, usize>> {
        self.presence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn came_online(&self, user: UserId) {
        let first = {
            let mut presence = self.presence();
            let count = presence.entry(user).or_insert(0);
            *count += 1;
            *count == 1
        };
        if first {
            self.publish(Event::PresenceChanged { user, online: true });
        }
    }

    pub fn went_offline(&self, user: UserId) {
        let last = {
            let mut presence = self.presence();
            match presence.get_mut(&user) {
                Some(count) if *count > 1 => {
                    *count -= 1;
                    false
                }
                Some(_) => {
                    presence.remove(&user);
                    true
                }
                None => false,
            }
        };
        if last {
            self.publish(Event::PresenceChanged {
                user,
                online: false,
            });
        }
    }

    pub fn online_users(&self) -> Vec<UserId> {
        let mut online: Vec<UserId> = self.presence().keys().copied().collect();
        online.sort_unstable();
        online
    }
}

/// A moment's view of a running server, for the operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerStatus {
    /// Open connections, logged in or not.
    pub connections: usize,
    /// Active accounts.
    pub members: usize,
    /// Usernames with at least one logged-in connection.
    pub online: Vec<String>,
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
    state: Arc<State>,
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

    /// Point invite links at a different host, for example once the public
    /// address is known. Links handed out earlier keep their old address.
    pub fn set_advertise_host(&mut self, host: &str) -> anyhow::Result<()> {
        self.address =
            ServerAddress::new(authority(host, self.local_addr.port()), self.fingerprint)
                .context("not a valid host name or IP address")?;
        if let Some(invite) = &mut self.owner_invite {
            invite.server = self.address.clone();
        }
        Ok(())
    }

    pub async fn status(&self) -> anyhow::Result<ServerStatus> {
        let online_ids = self.state.online_users();
        let (members, online) = self
            .state
            .db
            .call(move |db| -> rusqlite::Result<(usize, Vec<String>)> {
                let mut statement = db.prepare_cached(
                    "SELECT id, username FROM users WHERE status = 'active'
                     ORDER BY username COLLATE NOCASE",
                )?;
                let users = statement
                    .query_map([], |row| {
                        Ok((row.get::<_, UserId>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                let online = users
                    .iter()
                    .filter(|(id, _)| online_ids.binary_search(id).is_ok())
                    .map(|(_, name)| name.clone())
                    .collect();
                Ok((users.len(), online))
            })
            .await?;
        Ok(ServerStatus {
            connections: self.state.open_connections.load(Ordering::Relaxed),
            members,
            online,
        })
    }

    /// Create a member invite as the operator, without logging in.
    pub async fn create_invite(&self, max_uses: u32, ttl: Duration) -> anyhow::Result<InviteLink> {
        let ttl_secs = ttl.as_secs();
        anyhow::ensure!(
            (1..=INVITE_MAX_USES).contains(&max_uses)
                && (INVITE_TTL_MIN_SECS..=INVITE_TTL_MAX_SECS).contains(&ttl_secs),
            "invites allow 1–{INVITE_MAX_USES} uses and last 5 minutes to 30 days"
        );
        let (code, _) = self
            .state
            .db
            .call(move |db| db::insert_invite(db, None, max_uses, ttl_secs, now()))
            .await?;
        Ok(self.invite_link(code))
    }

    /// The server's name, settings, and storage use.
    pub async fn info(&self) -> anyhow::Result<ServerInfo> {
        Ok(self.state.db.call(|db| db::server_info(db)).await?)
    }

    /// Change server settings as the operator, without logging in.
    pub async fn update(&self, changes: ServerChanges) -> anyhow::Result<ServerInfo> {
        let info = handlers::apply_server_changes(&self.state, changes)
            .await
            .map_err(|error| anyhow::anyhow!(error.message))?;
        Ok(info)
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

/// Create a member invite straight in a server's data directory, for the
/// operator of a headless server. Safe while the server runs.
pub fn create_invite_offline(
    data_dir: &std::path::Path,
    advertise_host: &str,
    port: u16,
    max_uses: u32,
    ttl: Duration,
) -> anyhow::Result<InviteLink> {
    let ttl_secs = ttl.as_secs();
    anyhow::ensure!(
        (1..=INVITE_MAX_USES).contains(&max_uses)
            && (INVITE_TTL_MIN_SECS..=INVITE_TTL_MAX_SECS).contains(&ttl_secs),
        "invites allow 1–{INVITE_MAX_USES} uses and last 5 minutes to 30 days"
    );
    let cert = std::fs::read(data_dir.join(identity::CERT_FILE))
        .with_context(|| format!("there is no server in {}", data_dir.display()))?;
    let address = ServerAddress::new(
        authority(advertise_host, port),
        identity::fingerprint(&cert),
    )
    .context("not a valid host name or IP address")?;
    let connection = rusqlite::Connection::open(data_dir.join(DATABASE_FILE))?;
    connection.busy_timeout(Duration::from_secs(10))?;
    let (code, _) = db::insert_invite(&connection, None, max_uses, ttl_secs, now())?;
    Ok(InviteLink {
        server: address,
        code,
    })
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
        // Raised to MAX_STREAMS, with no overall receive window, on login.
        .max_concurrent_bidi_streams(VarInt::from_u32(FRESH_STREAMS))
        .receive_window(VarInt::from_u32(FRESH_RECEIVE_WINDOW))
        // Only the server opens unidirectional streams.
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .max_idle_timeout(Some(Duration::from_secs(30).try_into()?))
        // Call media travels as datagrams.
        .datagram_receive_buffer_size(Some(256 * 1024))
        .datagram_send_buffer_size(1024 * 1024);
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

    let media_dir = config.data_dir.join(MEDIA_DIR);
    create_private_dir(&media_dir)?;
    let state = Arc::new(State {
        db,
        hub: broadcast::channel(EVENT_BUFFER).0,
        auth_limiter: auth::RateLimiter::new(AUTH_ATTEMPTS_PER_MINUTE, Duration::from_secs(60)),
        resume_limiter: auth::RateLimiter::new(RESUMES_PER_MINUTE, Duration::from_secs(60)),
        password_limiter: auth::RateLimiter::new(PASSWORD_CHECKS_PER_WINDOW, PASSWORD_CHECK_WINDOW),
        password_jobs: tokio::sync::Semaphore::new(PASSWORD_JOBS),
        message_limiter: auth::RateLimiter::new(MESSAGES_PER_WINDOW, MESSAGE_WINDOW),
        typing_limiter: auth::RateLimiter::new(MESSAGES_PER_WINDOW, MESSAGE_WINDOW),
        edit_limiter: auth::RateLimiter::new(EDITS_PER_WINDOW, MESSAGE_WINDOW),
        reaction_limiter: auth::RateLimiter::new(REACTIONS_PER_WINDOW, MESSAGE_WINDOW),
        read_limiter: auth::RateLimiter::new(READ_MARKERS_PER_WINDOW, MESSAGE_WINDOW),
        media_dir,
        media_jobs: tokio::sync::Semaphore::new(MEDIA_JOBS),
        calls: calls::Calls::default(),
        next_connection: AtomicU64::new(1),
        open_connections: AtomicUsize::new(0),
        per_address: Mutex::new(HashMap::new()),
        upload_slots: Mutex::new(HashMap::new()),
        live: Mutex::new(HashMap::new()),
        presence: Mutex::new(HashMap::new()),
    });
    let housekeeping = tokio::spawn(housekeeping(state.clone()));
    let accept_state = state.clone();
    let accept_task = tokio::spawn(async move {
        accept_loop(endpoint_for_accept, accept_state).await;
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
        state,
        endpoint,
        accept_task,
    })
}

/// Once a minute (and once at startup): forget rate-limit entries, delete
/// expired sessions and spent invites, apply retention, and drop uploads that
/// were never sent.
async fn housekeeping(state: Arc<State>) {
    let mut interval = tokio::time::interval(HOUSEKEEPING_INTERVAL);
    loop {
        interval.tick().await;
        state.auth_limiter.prune();
        state.resume_limiter.prune();
        state.password_limiter.prune();
        state.message_limiter.prune();
        state.typing_limiter.prune();
        state.edit_limiter.prune();
        state.reaction_limiter.prune();
        state.read_limiter.prune();
        // A member's upload places are forgotten once nothing holds or
        // waits for one.
        state
            .upload_slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|_, slots| Arc::strong_count(slots) > 1);
        if let Err(error) = state.db.call(|db| db::delete_expired(db, now())).await {
            tracing::error!("deleting expired sessions and invites failed: {error}");
        }
        match state.db.call(|db| db::purge(db, now())).await {
            Ok(deleted) => state.remove_media_files(deleted).await,
            Err(error) => tracing::error!("applying retention failed: {error}"),
        }
    }
}

/// The address that per-address limits count against: an IPv4 address as
/// it is, an IPv6 address by its /64 network, since a home or a phone is
/// usually given a whole /64 and can use any address in it.
pub(crate) fn address_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(ip) => IpAddr::V6(Ipv6Addr::from(u128::from(ip) & !u128::from(u64::MAX))),
        ip => ip,
    }
}

/// A connection's place among [`MAX_CONNECTIONS`] and its address's
/// [`MAX_CONNECTIONS_PER_ADDRESS`], given back when dropped.
struct ConnectionSlot {
    state: Arc<State>,
    address: IpAddr,
}

impl ConnectionSlot {
    fn claim(state: &Arc<State>, address: IpAddr) -> Option<Self> {
        let mut per_address = state
            .per_address
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let count = per_address.get(&address).copied().unwrap_or(0);
        if count >= MAX_CONNECTIONS_PER_ADDRESS
            || state.open_connections.load(Ordering::Relaxed) >= MAX_CONNECTIONS
        {
            return None;
        }
        per_address.insert(address, count + 1);
        state.open_connections.fetch_add(1, Ordering::Relaxed);
        Some(Self {
            state: state.clone(),
            address,
        })
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        let mut per_address = self
            .state
            .per_address
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = per_address.get_mut(&self.address) {
            *count -= 1;
            if *count == 0 {
                per_address.remove(&self.address);
            }
        }
        self.state.open_connections.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn accept_loop(endpoint: quinn::Endpoint, state: Arc<State>) {
    while let Some(incoming) = endpoint.accept().await {
        let address = address_key(incoming.remote_address().ip());
        // Once an address already has a connection, or the server is half
        // full, a newcomer first proves it receives packets at its address
        // (a QUIC retry), so forged addresses can't use up anyone's places.
        let busy = state
            .per_address
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&address)
            || state.open_connections.load(Ordering::Relaxed) >= MAX_CONNECTIONS / 2;
        if busy && !incoming.remote_address_validated() && incoming.may_retry() {
            if let Err(error) = incoming.retry() {
                error.into_incoming().refuse();
            }
            continue;
        }
        let Some(slot) = ConnectionSlot::claim(&state, address) else {
            incoming.refuse();
            continue;
        };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_count_by_ipv4_address_or_ipv6_network() {
        let key = |ip: &str| address_key(ip.parse().unwrap());
        assert_eq!(key("192.0.2.7"), key("192.0.2.7"));
        assert_ne!(key("192.0.2.7"), key("192.0.2.8"));
        assert_eq!(key("2001:db8:1:2:aaaa::1"), key("2001:db8:1:2:bbbb::9"));
        assert_ne!(key("2001:db8:1:2::1"), key("2001:db8:1:3::1"));
        assert_eq!(key("::ffff:192.0.2.7"), key("192.0.2.7"));
    }
}
