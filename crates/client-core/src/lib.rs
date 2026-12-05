//! Connection and protocol logic shared by every Campfire client: desktop,
//! mobile, and the server manager. No UI code lives here.

mod pinning;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use campfire_proto::{
    ALPN, ApiError, Channel, ChannelId, Event, InviteLink, MAX_EVENT_BYTES, MAX_MESSAGE_BYTES,
    Message, MessageId, Request, Response, SERVER_NAME, ServerAddress, Snapshot, User, WireError,
    close, decode, encode, read_frame,
};
use quinn::VarInt;
use tokio::sync::mpsc;

pub use campfire_proto as proto;

const EVENT_QUEUE: usize = 256;
/// How long one address may take to complete the QUIC handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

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
    Read(#[from] quinn::ReadToEndError),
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

pub struct Client {
    endpoint: quinn::Endpoint,
    connection: quinn::Connection,
}

fn client_config(server: &ServerAddress) -> Result<quinn::ClientConfig, ClientError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = Arc::new(pinning::PinnedCertificate::new(
        server.fingerprint,
        provider.clone(),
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
        ));
    config.transport_config(Arc::new(transport));
    Ok(config)
}

impl Client {
    /// Connect to a server, refusing it unless its certificate matches the
    /// pinned fingerprint.
    pub async fn connect(server: &ServerAddress) -> Result<(Client, Events), ClientError> {
        let mut remotes: Vec<SocketAddr> =
            tokio::net::lookup_host(&server.authority).await?.collect();
        remotes.dedup();
        if remotes.is_empty() {
            return Err(ClientError::Resolve(server.authority.clone()));
        }
        let config = client_config(server)?;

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
                        },
                        events,
                    ));
                }
                Ok(Err(error)) => failure = Some(error),
                Err(_) => {}
            }
        }
        Err(failure.unwrap_or_else(|| ClientError::Resolve(server.authority.clone())))
    }

    /// Send one request on its own stream and wait for the answer.
    pub async fn request(&self, request: &Request) -> Result<Response, ClientError> {
        let (mut send, mut recv) = self.connection.open_bi().await?;
        send.write_all(&encode(request)?).await?;
        send.finish()?;
        let bytes = recv.read_to_end(MAX_MESSAGE_BYTES).await?;
        match decode::<Response>(&bytes)? {
            Response::Error(error) => Err(error.into()),
            response => Ok(response),
        }
    }

    async fn session(&self, request: Request) -> Result<Session, ClientError> {
        match self.request(&request).await? {
            Response::Session { token, user } => Ok(Session { token, user }),
            _ => Err(ClientError::Unexpected),
        }
    }

    /// Create an account with the code from an invite link.
    pub async fn register(
        &self,
        invite: &InviteLink,
        username: &str,
        password: &str,
    ) -> Result<Session, ClientError> {
        self.session(Request::Register {
            invite: invite.code.clone(),
            username: username.into(),
            password: password.into(),
        })
        .await
    }

    pub async fn login(&self, username: &str, password: &str) -> Result<Session, ClientError> {
        self.session(Request::Login {
            username: username.into(),
            password: password.into(),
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
        match self.request(&Request::Logout).await? {
            Response::Ok => Ok(()),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn snapshot(&self) -> Result<Snapshot, ClientError> {
        match self.request(&Request::Snapshot).await? {
            Response::Snapshot(snapshot) => Ok(snapshot),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn create_channel(&self, name: &str) -> Result<Channel, ClientError> {
        match self
            .request(&Request::CreateChannel { name: name.into() })
            .await?
        {
            Response::Channel(channel) => Ok(channel),
            _ => Err(ClientError::Unexpected),
        }
    }

    /// Newest-first messages older than `before` (or the newest, if `None`).
    pub async fn history(
        &self,
        channel: ChannelId,
        before: Option<MessageId>,
        limit: u16,
    ) -> Result<Vec<Message>, ClientError> {
        match self
            .request(&Request::History {
                channel,
                before,
                limit,
            })
            .await?
        {
            Response::Messages(messages) => Ok(messages),
            _ => Err(ClientError::Unexpected),
        }
    }

    pub async fn send_message(
        &self,
        channel: ChannelId,
        body: &str,
    ) -> Result<Message, ClientError> {
        match self
            .request(&Request::SendMessage {
                channel,
                body: body.into(),
            })
            .await?
        {
            Response::Message(message) => Ok(message),
            _ => Err(ClientError::Unexpected),
        }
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
        self.connection
            .close(VarInt::from_u32(close::NORMAL), b"bye");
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
        Ok(connection) => Ok((endpoint, connection?)),
        Err(_) => Err(ClientError::Connection(quinn::ConnectionError::TimedOut)),
    }
}

async fn read_events(connection: quinn::Connection, sender: mpsc::Sender<Event>) {
    while let Ok(mut stream) = connection.accept_uni().await {
        loop {
            match read_frame::<_, Event>(&mut stream, MAX_EVENT_BYTES).await {
                Ok(Some(event)) => {
                    if sender.send(event).await.is_err() {
                        return;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!("event stream failed: {error}");
                    break;
                }
            }
        }
    }
}
