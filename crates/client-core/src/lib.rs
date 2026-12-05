//! Connection and protocol logic shared by every Campfire client: desktop,
//! mobile, and the server manager. No UI code lives here.

mod pinning;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use campfire_proto::{
    ALPN, ApiError, Attachment, Channel, ChannelChanges, ChannelId, CodeStep, DeletionPlan, Event,
    Gif, GifId, InviteInfo, InviteLink, MAX_EVENT_BYTES, MAX_MESSAGE_BYTES, MediaId, Message,
    MessageId, NotifyMode, Request, Response, Role, SERVER_NAME, SealedKey, ServerAddress,
    ServerChanges, ServerInfo, SessionInfo, Snapshot, User, UserId, VoiceParticipant, WireError,
    close, decode, read_frame, write_frame,
};
use quinn::VarInt;
use tokio::sync::mpsc;

pub use campfire_proto as proto;

const EVENT_QUEUE: usize = 256;
/// Largest download accepted: an image or an account export.
const MAX_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;
/// How long one address may take to complete the QUIC handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a request may wait for its answer. Keep-alives hold the
/// connection open even when a server stops answering, so without this a
/// request could wait forever.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Uploads and downloads get extra time for their bytes, as if the network
/// moved at least this many bytes a second.
const SLOWEST_TRANSFER: u64 = 32 * 1024;
/// Event frames larger than this aren't skipped over but end the connection.
const MAX_SKIPPED_EVENT: usize = 64 * 1024 * 1024;
/// The TLS alert a server sends when it speaks a different protocol version.
const NO_APPLICATION_PROTOCOL: u8 = 120;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("could not find server address {0}")]
    Resolve(String),
    #[error("could not reach the server: {0}")]
    Connect(#[from] quinn::ConnectError),
    #[error("connection lost: {0}")]
    Connection(#[from] quinn::ConnectionError),
    #[error("sending request failed: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("reading response failed: {0}")]
    Read(#[from] quinn::ReadExactError),
    #[error("stream closed early")]
    Closed(#[from] quinn::ClosedStream),
    #[error(transparent)]
    Wire(#[from] WireError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("server error: {0}")]
    Api(#[from] ApiError),
    #[error("unexpected response from server")]
    Unexpected,
    #[error("TLS setup failed: {0}")]
    Tls(String),
    #[error("couldn't send call media: {0}")]
    Datagram(#[from] quinn::SendDatagramError),
    #[error("the server didn't answer in time")]
    TimedOut,
    /// The server's certificate isn't the pinned one.
    #[error("the server's certificate doesn't match the pinned fingerprint")]
    WrongIdentity,
    /// The server speaks a different version of the protocol.
    #[error("the server speaks a different protocol version")]
    Incompatible,
}

/// Extra time to move `bytes` over a slow network.
fn transfer_time(bytes: u64) -> Duration {
    Duration::from_secs(bytes / SLOWEST_TRANSFER)
}

/// A logged-in session's credentials, worth saving so the app can reconnect
/// without asking for the password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub token: String,
    pub user: User,
}

/// Events pushed by the server once the connection has logged in.
pub type Events = mpsc::Receiver<Event>;

/// Call media forwarded by the server, as raw datagrams.
pub type Media = mpsc::Receiver<bytes::Bytes>;

const MEDIA_QUEUE: usize = 512;

pub struct Client {
    endpoint: quinn::Endpoint,
    connection: quinn::Connection,
    calls: Calls,
}

fn client_config(
    server: &ServerAddress,
    mismatch: Arc<AtomicBool>,
) -> Result<quinn::ClientConfig, ClientError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = Arc::new(pinning::PinnedCertificate::new(
        server.fingerprint,
        provider.clone(),
        mismatch,
    ));
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|error| ClientError::Tls(error.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
        .map_err(|error| ClientError::Tls(error.to_string()))?;
    let mut config = quinn::ClientConfig::new(Arc::new(quic));
    let mut transport = quinn::TransportConfig::default();
    transport
        .keep_alive_interval(Some(Duration::from_secs(10)))
        .max_idle_timeout(Some(
            Duration::from_secs(30)
                .try_into()
                .expect("30s is a valid idle timeout"),
        ))
        .datagram_receive_buffer_size(Some(512 * 1024))
        .datagram_send_buffer_size(256 * 1024);
    config.transport_config(Arc::new(transport));
    Ok(config)
}

impl Client {
    /// Connect to a server, refusing it unless its certificate matches the
    /// pinned fingerprint.
    pub async fn connect(server: &ServerAddress) -> Result<(Client, Events), ClientError> {
        let lookup = tokio::net::lookup_host(&server.authority);
        let mut remotes: Vec<SocketAddr> = tokio::time::timeout(CONNECT_TIMEOUT, lookup)
            .await
            .map_err(|_| ClientError::Resolve(server.authority.clone()))??
            .collect();
        remotes.dedup();
        if remotes.is_empty() {
            return Err(ClientError::Resolve(server.authority.clone()));
        }
        let mismatch = Arc::new(AtomicBool::new(false));
        let config = client_config(server, mismatch.clone())?;

        // A name often resolves to both IPv6 and IPv4 while the server listens
        // on only one, so try every address at once and keep the first that
        // completes a handshake.
        let mut attempts = tokio::task::JoinSet::new();
        for remote in remotes {
            attempts.spawn(connect_to(remote, config.clone()));
        }
        let mut failure = None;
        while let Some(attempt) = attempts.join_next().await {
            match attempt {
                Ok(Ok((endpoint, connection))) => {
                    attempts.abort_all();
                    let (sender, events) = mpsc::channel(EVENT_QUEUE);
                    tokio::spawn(read_events(connection.clone(), sender));
                    return Ok((
                        Client {
                            endpoint,
                            connection,
                            calls: Calls::default(),
                        },
                        events,
                    ));
                }
                // A server that answered says more than one that didn't.
                Ok(Err(error)) => {
                    if !matches!(failure, Some(ClientError::Incompatible)) {
                        failure = Some(error);
                    }
                }
                Err(_) => {}
            }
        }
        if mismatch.load(Ordering::Relaxed) {
            return Err(ClientError::WrongIdentity);
        }
        Err(failure.unwrap_or_else(|| ClientError::Resolve(server.authority.clone())))
    }

    /// Send one request on its own stream and wait for the answer.
    pub async fn request(&self, request: &Request) -> Result<Response, ClientError> {
        let (response, _) = self.exchange(request, None, false).await?;
        Ok(response)
    }

    /// One request stream: the request, an optional upload, the response, and
    /// any bytes that follow it. Gives up if the server takes too long.
    async fn exchange(
        &self,
        request: &Request,
        upload: Option<&[u8]>,
        want_payload: bool,
    ) -> Result<(Response, Vec<u8>), ClientError> {
        let sent = upload.map_or(0, |bytes| bytes.len() as u64);
        let answer = async {
            let (mut send, mut recv) = self.connection.open_bi().await?;
            write_frame(&mut send, request).await?;
            if let Some(bytes) = upload {
                send.write_all(bytes).await?;
            }
            send.finish()?;
            let response = read_frame::<_, Response>(&mut recv, MAX_MESSAGE_BYTES)
                .await?
                .ok_or(ClientError::Unexpected)?;
            Ok::<_, ClientError>((response, recv))
        };
        let (response, mut recv) =
            tokio::time::timeout(REQUEST_TIMEOUT + transfer_time(sent), answer)
                .await
                .map_err(|_| ClientError::TimedOut)??;
        let response = match response {
            Response::Error(error) => return Err(error.into()),
            response => response,
        };
        let mut payload = Vec::new();
        if want_payload && let Response::Payload { size, .. } = &response {
            if *size > MAX_DOWNLOAD_BYTES {
                return Err(ClientError::Unexpected);
            }
            payload = vec![0u8; *size as usize];
            tokio::time::timeout(
                REQUEST_TIMEOUT + transfer_time(*size),
                recv.read_exact(&mut payload),
            )
            .await
            .map_err(|_| ClientError::TimedOut)??;
        }
        Ok((response, payload))
    }

    async fn ok(&self, request: Request) -> Result<(), ClientError> {
        match self.request(&request).await? {
            Response::Ok => Ok(()),
            _ => Err(ClientError::Unexpected),
        }
    }

    async fn session(&self, request: Request) -> Result<Session, ClientError> {
        match self.request(&request).await? {
            Response::Session { token, user } => Ok(Session { token, user }),
            _ => Err(ClientError::Unexpected),
        }
    }

    async fn channel(&self, request: Request) -> Result<Channel, ClientError> {
        match self.request(&request).await? {
            Response::Channel(channel) => Ok(channel),
            _ => Err(ClientError::Unexpected),
        }
    }

    async fn messages(&self, request: Request) -> Result<Vec<Message>, ClientError> {
        match self.request(&request).await? {
            Response::Messages(messages) => Ok(messages),
            _ => Err(ClientError::Unexpected),
        }
    }

    async fn message(&self, request: Request) -> Result<Message, ClientError> {
        match self.request(&request).await? {
            Response::Message(message) => Ok(message),
            _ => Err(ClientError::Unexpected),
        }
    }

    // ----- Sessions -----

    /// Create an account with the code from an invite link. `device` names
    /// this device in the account's session list.
    pub async fn register(
        &self,
        invite: &InviteLink,
        username: &str,
        password: &str,
        device: &str,
    ) -> Result<Session, ClientError> {
        self.session(Request::Register {
            invite: invite.code.clone(),
            username: username.into(),
            password: password.into(),
            device: device.into(),
        })
        .await
    }

    pub async fn login(
        &self,
        username: &str,
        password: &str,
        device: &str,
    ) -> Result<Session, ClientError> {
        self.session(Request::Login {
            username: username.into(),
            password: password.into(),
            device: device.into(),
        })
        .await
    }

    pub async fn resume(&self, token: &str) -> Result<Session, ClientError> {
        self.session(Request::Resume {
            token: token.into(),
        })
        .await
    }

    pub async fn logout(&self) -> Result<(), ClientError> {
        self.ok(Request::Logout).await
    }

    pub async fn snapshot(&self) -> Result<Snapshot, ClientError> {
        match self.request(&Request::Snapshot).await? {
            Response::Snapshot(snapshot) => Ok(snapshot),
            _ => Err(ClientError::Unexpected),
        }
    }

    // ----- Channels -----

    pub async fn create_channel(&self, name: &str, voice: bool) -> Result<Channel, ClientError> {
        self.channel(Request::CreateChannel {
            name: name.into(),
            voice,
        })
        .await
    }

    pub async fn update_channel(
        &self,
        channel: ChannelId,
        changes: ChannelChanges,
    ) -> Result<Channel, ClientError> {
        self.channel(Request::UpdateChannel { channel, changes })
            .await
    }

    pub async fn delete_channel(&self, channel: ChannelId) -> Result<(), ClientError> {
        self.ok(Request::DeleteChannel { channel }).await
    }

    pub async fn open_direct(&self, members: Vec<UserId>) -> Result<Channel, ClientError> {
        self.channel(Request::OpenDirect { members }).await
    }

    pub async fn leave_direct(&self, channel: ChannelId) -> Result<(), ClientError> {
        self.ok(Request::LeaveDirect { channel }).await
    }

    // ----- Messages -----

    /// Newest-first messages older than `before` (or the newest, if `None`).
    pub async fn history(
        &self,
        channel: ChannelId,
        before: Option<MessageId>,
        limit: u16,
    ) -> Result<Vec<Message>, ClientError> {
        self.messages(Request::History {
            channel,
            before,
            limit,
        })
        .await
    }

    pub async fn send_message(
        &self,
        channel: ChannelId,
        body: &str,
        reply_to: Option<MessageId>,
        attachments: Vec<MediaId>,
    ) -> Result<Message, ClientError> {
        self.message(Request::SendMessage {
            channel,
            body: body.into(),
            reply_to,
            attachments,
        })
        .await
    }

    pub async fn edit_message(
        &self,
        message: MessageId,
        body: &str,
    ) -> Result<Message, ClientError> {
        self.message(Request::EditMessage {
            message,
            body: body.into(),
        })
        .await
    }

    pub async fn delete_message(&self, message: MessageId) -> Result<(), ClientError> {
        self.ok(Request::DeleteMessage { message }).await
    }

    pub async fn react(
        &self,
        message: MessageId,
        emoji: &str,
        add: bool,
    ) -> Result<(), ClientError> {
        self.ok(Request::React {
            message,
            emoji: emoji.into(),
            add,
        })
        .await
    }

    pub async fn typing(&self, channel: ChannelId) -> Result<(), ClientError> {
        self.ok(Request::Typing { channel }).await
    }

    pub async fn mark_read(
        &self,
        channel: ChannelId,
        message: MessageId,
    ) -> Result<(), ClientError> {
        self.ok(Request::MarkRead { channel, message }).await
    }

    pub async fn search(
        &self,
        query: &str,
        channel: Option<ChannelId>,
        before: Option<MessageId>,
    ) -> Result<Vec<Message>, ClientError> {
        self.messages(Request::Search {
            query: query.into(),
            channel,
            before,
        })
        .await
    }

    // ----- Members and invites -----

    pub async fn set_role(&self, user: UserId, role: Role) -> Result<(), ClientError> {
        self.ok(Request::SetRole { user, role }).await
    }

    pub async fn remove_member(&self, user: UserId, ban: bool) -> Result<(), ClientError> {
        self.ok(Request::RemoveMember { user, ban }).await
    }

    pub async fn unban(&self, user: UserId) -> Result<(), ClientError> {
        self.ok(Request::Unban { user }).await
    }

    /// Create an invite and return it as a shareable link to this server.
    pub async fn create_invite(
        &self,
        server: &ServerAddress,
        max_uses: u32,
        ttl: Duration,
    ) -> Result<InviteLink, ClientError> {
        match self
            .request(&Request::CreateInvite {
                max_uses,
                ttl_secs: ttl.as_secs(),
            })
            .await?
        {
            Response::Invite { code, .. } => Ok(InviteLink {
                server: server.clone(),
                code,
            }),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn list_invites(&self) -> Result<Vec<InviteInfo>, ClientError> {
        match self.request(&Request::ListInvites).await? {
            Response::Invites(invites) => Ok(invites),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn revoke_invite(&self, id: i64) -> Result<(), ClientError> {
        self.ok(Request::RevokeInvite { id }).await
    }

    // ----- Account -----

    pub async fn change_password(&self, current: &str, new: &str) -> Result<(), ClientError> {
        self.ok(Request::ChangePassword {
            current: current.into(),
            new: new.into(),
        })
        .await
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionInfo>, ClientError> {
        match self.request(&Request::ListSessions).await? {
            Response::Sessions(sessions) => Ok(sessions),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn revoke_session(&self, id: i64) -> Result<(), ClientError> {
        self.ok(Request::RevokeSession { id }).await
    }

    pub async fn set_notify(
        &self,
        channel: Option<ChannelId>,
        mode: Option<NotifyMode>,
    ) -> Result<(), ClientError> {
        self.ok(Request::SetNotify { channel, mode }).await
    }

    /// Everything the server stores about the account, as JSON.
    pub async fn export_account(&self) -> Result<Vec<u8>, ClientError> {
        let (_, bytes) = self.exchange(&Request::ExportAccount, None, true).await?;
        Ok(bytes)
    }

    pub async fn deletion_plan(&self) -> Result<DeletionPlan, ClientError> {
        match self.request(&Request::DeletionPlan).await? {
            Response::DeletionPlan(plan) => Ok(plan),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn delete_account(&self, password: &str) -> Result<(), ClientError> {
        self.ok(Request::DeleteAccount {
            password: password.into(),
        })
        .await
    }

    // ----- Server -----

    pub async fn update_server(&self, changes: ServerChanges) -> Result<ServerInfo, ClientError> {
        match self.request(&Request::UpdateServer { changes }).await? {
            Response::Server(info) => Ok(info),
            _ => Err(ClientError::Unexpected),
        }
    }

    // ----- Media -----

    /// Upload an image to attach to a message. The server strips metadata
    /// and may convert or shrink it.
    pub async fn upload(&self, name: &str, bytes: &[u8]) -> Result<Attachment, ClientError> {
        let request = Request::Upload {
            name: name.into(),
            size: bytes.len() as u64,
        };
        match self.exchange(&request, Some(bytes), false).await?.0 {
            Response::Attachment(attachment) => Ok(attachment),
            _ => Err(ClientError::Unexpected),
        }
    }

    /// An image's bytes, or its small preview.
    pub async fn download(&self, media: MediaId, thumbnail: bool) -> Result<Vec<u8>, ClientError> {
        let (_, bytes) = self
            .exchange(&Request::Download { media, thumbnail }, None, true)
            .await?;
        Ok(bytes)
    }

    // ----- Calls -----

    /// Join a call; returns this device's slot and everyone in the call.
    /// Joining and leaving reach the server in the order they're called
    /// (each waits for the one before to be answered), so leaving while a
    /// join is on its way can't be overtaken by it.
    pub async fn join_call(
        &self,
        channel: ChannelId,
        public_key: [u8; 32],
    ) -> Result<(u16, Vec<VoiceParticipant>), ClientError> {
        let _turn = self.calls.order.lock().await;
        match self
            .request(&Request::JoinCall {
                channel,
                public_key,
            })
            .await?
        {
            Response::Call { slot, participants } => Ok((slot, participants)),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn leave_call(&self) -> Result<(), ClientError> {
        let _turn = self.calls.order.lock().await;
        self.ok(Request::LeaveCall).await
    }

    /// Take a step of the call code for `round`.
    pub async fn call_code(&self, round: u32, step: CodeStep) -> Result<(), ClientError> {
        self.ok(Request::CallCode { round, step }).await
    }

    pub async fn call_state(
        &self,
        muted: bool,
        deafened: bool,
        sharing_screen: bool,
    ) -> Result<(), ClientError> {
        self.ok(Request::CallState {
            muted,
            deafened,
            sharing_screen,
        })
        .await
    }

    pub async fn share_keys(&self, keys: Vec<SealedKey>) -> Result<(), ClientError> {
        self.ok(Request::ShareKeys { keys }).await
    }

    /// Receive the screen shared from `slot`, or stop with `None`.
    pub async fn watch_screen(&self, slot: Option<u16>) -> Result<(), ClientError> {
        self.ok(Request::WatchScreen { slot }).await
    }

    /// Send one media datagram. It may be lost; that's expected for media.
    pub fn send_media(&self, datagram: Vec<u8>) -> Result<(), ClientError> {
        self.connection.send_datagram(datagram.into())?;
        Ok(())
    }

    /// Start receiving forwarded media. One reader serves the connection:
    /// calling this again (for the next call on the same connection) moves
    /// everything to the new receiver, and the old one ends.
    pub fn media(&self) -> Media {
        let (sender, receiver) = mpsc::channel(MEDIA_QUEUE);
        let mut route = lock(&self.calls.media);
        route.sender = Some(sender);
        if !route.reading {
            route.reading = true;
            tokio::spawn(read_media(
                self.connection.clone(),
                self.calls.media.clone(),
            ));
        }
        receiver
    }

    pub async fn search_gifs(&self, query: &str) -> Result<Vec<Gif>, ClientError> {
        match self
            .request(&Request::SearchGifs {
                query: query.into(),
            })
            .await?
        {
            Response::Gifs(gifs) => Ok(gifs),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn add_gif(&self, media: MediaId, tags: Vec<String>) -> Result<Gif, ClientError> {
        match self.request(&Request::AddGif { media, tags }).await? {
            Response::Gif(gif) => Ok(gif),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn remove_gif(&self, id: GifId) -> Result<(), ClientError> {
        self.ok(Request::RemoveGif { id }).await
    }

    /// Why the connection ended, once it has.
    pub fn close_reason(&self) -> Option<quinn::ConnectionError> {
        self.connection.close_reason()
    }

    /// The [`close`] code the server gave when it closed the connection, if
    /// the server is what closed it.
    pub fn server_close_code(&self) -> Option<u32> {
        match self.connection.close_reason()? {
            quinn::ConnectionError::ApplicationClosed(reason) => {
                u32::try_from(reason.error_code.into_inner()).ok()
            }
            _ => None,
        }
    }

    pub async fn close(self) {
        self.say_goodbye();
        self.endpoint.wait_idle().await;
    }

    /// Close the connection, so the server lets go of this device (and any
    /// call it was in) at once rather than when it stops hearing from it.
    /// [`Client::closed`] waits for the goodbye to go out.
    pub fn say_goodbye(&self) {
        self.connection
            .close(VarInt::from_u32(close::NORMAL), b"bye");
    }

    /// Wait until the connection has finished closing.
    pub async fn closed(&self) {
        self.endpoint.wait_idle().await;
    }
}

async fn connect_to(
    remote: SocketAddr,
    config: quinn::ClientConfig,
) -> Result<(quinn::Endpoint, quinn::Connection), ClientError> {
    let bind: SocketAddr = if remote.is_ipv6() {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    } else {
        (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
    };
    let mut endpoint = quinn::Endpoint::client(bind)?;
    endpoint.set_default_client_config(config);
    let connecting = endpoint.connect(remote, SERVER_NAME)?;
    match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
        Ok(Ok(connection)) => Ok((endpoint, connection)),
        Ok(Err(error)) if is_other_version(&error) => Err(ClientError::Incompatible),
        Ok(Err(error)) => Err(error.into()),
        Err(_) => Err(ClientError::Connection(quinn::ConnectionError::TimedOut)),
    }
}

/// Whether a handshake failed because the two sides agree on no protocol
/// version (ALPN), whichever side noticed.
fn is_other_version(error: &quinn::ConnectionError) -> bool {
    let refused = quinn::TransportErrorCode::crypto(NO_APPLICATION_PROTOCOL);
    match error {
        quinn::ConnectionError::ConnectionClosed(close) => close.error_code == refused,
        quinn::ConnectionError::TransportError(error) => error.code == refused,
        _ => false,
    }
}

/// One frame read from the event stream.
#[derive(Debug)]
enum Frame {
    Event(Box<Event>),
    /// An event this version can't read, such as a newer kind, already
    /// read past.
    Skipped,
    /// The stream ended cleanly between frames.
    End,
}

/// Read the next event frame. An event that can't be decoded, or is larger
/// than events may be, is skipped so the ones after it still arrive; only a
/// broken stream is an error.
async fn next_frame<R>(stream: &mut R) -> std::io::Result<Frame>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;

    let mut length = [0u8; 4];
    match stream.read_exact(&mut length).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(Frame::End),
        Err(error) => return Err(error),
    }
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_EVENT_BYTES {
        if length > MAX_SKIPPED_EVENT {
            return Err(std::io::Error::other(format!(
                "event of {length} bytes is too large"
            )));
        }
        let skipped = tokio::io::copy(
            &mut (&mut *stream).take(length as u64),
            &mut tokio::io::sink(),
        )
        .await?;
        if skipped < length as u64 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        tracing::warn!("skipped an event of {length} bytes");
        return Ok(Frame::Skipped);
    }
    let mut payload = vec![0u8; length];
    stream.read_exact(&mut payload).await?;
    match decode::<Event>(&payload) {
        Ok(event) => Ok(Frame::Event(Box::new(event))),
        Err(error) => {
            tracing::warn!("skipped an event this version can't read: {error}");
            Ok(Frame::Skipped)
        }
    }
}

/// A connection's call bookkeeping.
#[derive(Default)]
struct Calls {
    /// Held while joining or leaving, so those go out one at a time.
    order: tokio::sync::Mutex<()>,
    media: Arc<std::sync::Mutex<MediaRoute>>,
}

/// Where the connection's one media reader puts what arrives.
#[derive(Default)]
struct MediaRoute {
    sender: Option<mpsc::Sender<bytes::Bytes>>,
    reading: bool,
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Read the connection's datagrams until it closes, or until nobody wants
/// them any more.
async fn read_media(connection: quinn::Connection, route: Arc<std::sync::Mutex<MediaRoute>>) {
    while let Ok(datagram) = connection.read_datagram().await {
        let mut route = lock(&route);
        let sent = route
            .sender
            .as_ref()
            .map(|sender| sender.try_send(datagram));
        // A full queue means playback is behind: drop, don't wait.
        if let None | Some(Err(mpsc::error::TrySendError::Closed(_))) = sent {
            route.sender = None;
            route.reading = false;
            return;
        }
    }
    lock(&route).reading = false;
}

async fn read_events(connection: quinn::Connection, sender: mpsc::Sender<Event>) {
    while let Ok(mut stream) = connection.accept_uni().await {
        loop {
            match next_frame(&mut stream).await {
                Ok(Frame::Event(event)) => {
                    if sender.send(*event).await.is_err() {
                        return;
                    }
                }
                Ok(Frame::Skipped) => {}
                // The server ends the stream on logging out; the connection
                // stays usable.
                Ok(Frame::End) => break,
                Err(error) => {
                    // Events would stop arriving while keep-alives hold the
                    // connection open: close it, so the app reconnects. A
                    // connection that already ended keeps its reason.
                    tracing::warn!("event stream failed: {error}");
                    if connection.close_reason().is_none() {
                        connection.close(VarInt::from_u32(close::NORMAL), b"event stream failed");
                    }
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(bytes: &[u8]) -> Vec<u8> {
        let mut out = (bytes.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(bytes);
        out
    }

    #[tokio::test]
    async fn unreadable_events_are_skipped() {
        let good = campfire_proto::encode(&Event::Resync).unwrap();
        let mut stream = Vec::new();
        // An event kind from a newer server.
        stream.extend(frame(&[250, 1, 2, 3]));
        // One larger than events may be.
        stream.extend(frame(&vec![0; MAX_EVENT_BYTES + 1]));
        stream.extend(frame(&good));
        let mut reader = stream.as_slice();
        assert!(matches!(next_frame(&mut reader).await, Ok(Frame::Skipped)));
        assert!(matches!(next_frame(&mut reader).await, Ok(Frame::Skipped)));
        assert!(
            matches!(next_frame(&mut reader).await, Ok(Frame::Event(event)) if *event == Event::Resync)
        );
        assert!(matches!(next_frame(&mut reader).await, Ok(Frame::End)));
    }

    #[tokio::test]
    async fn a_cut_off_event_is_an_error() {
        let mut stream = frame(&[1, 2, 3, 4]);
        stream.truncate(6);
        assert!(next_frame(&mut stream.as_slice()).await.is_err());
        let huge = ((MAX_SKIPPED_EVENT + 1) as u32).to_be_bytes();
        assert!(next_frame(&mut huge.as_slice()).await.is_err());
    }

    #[test]
    fn big_transfers_get_more_time() {
        assert_eq!(transfer_time(0), Duration::ZERO);
        assert_eq!(transfer_time(16 * 1024 * 1024), Duration::from_secs(512));
    }
}
