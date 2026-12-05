//! The Campfire wire protocol, shared by the server and every client.
//!
//! Transport is QUIC on a single UDP port. Each request travels on its own
//! bidirectional stream: the client writes one encoded [`Request`] and finishes
//! the stream, the server answers with one encoded [`Response`]. After a
//! connection authenticates, the server opens a single unidirectional stream and
//! pushes length-prefixed [`Event`] frames on it for as long as the connection
//! lives.
//!
//! Servers use a self-signed certificate. Clients learn its SHA-256
//! fingerprint from the invite link and refuse any other certificate, so no
//! domain name or certificate authority is involved.

mod invite;
mod wire;

pub use invite::{InviteLink, ParseError, ServerAddress, decode_fingerprint, encode_fingerprint};
pub use wire::{WireError, decode, encode, read_frame, write_frame};

use serde::{Deserialize, Serialize};

/// ALPN identifier; bumped whenever the protocol changes incompatibly.
pub const ALPN: &[u8] = b"campfire/1";
/// TLS server name used on every connection. Trust comes from the pinned
/// fingerprint, not from this name.
pub const SERVER_NAME: &str = "campfire";
/// Largest encoded request or response accepted on a request stream.
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
/// Largest single event frame accepted on the event stream.
pub const MAX_EVENT_BYTES: usize = 256 * 1024;

pub const USERNAME_MIN: usize = 2;
pub const USERNAME_MAX: usize = 32;
pub const PASSWORD_MIN: usize = 12;
pub const PASSWORD_MAX: usize = 1024;
pub const CHANNEL_NAME_MAX: usize = 32;
pub const MESSAGE_MAX_CHARS: usize = 4000;
pub const HISTORY_PAGE_MAX: u16 = 100;
pub const INVITE_MAX_USES: u32 = 100;
pub const INVITE_TTL_MIN_SECS: u64 = 5 * 60;
pub const INVITE_TTL_MAX_SECS: u64 = 30 * 24 * 60 * 60;

/// QUIC application close codes the server uses, so a client can explain why
/// it was disconnected.
pub mod close {
    pub const NORMAL: u32 = 0;
    pub const SERVER_SHUTDOWN: u32 = 1;
    /// The session was logged out, possibly from another device.
    pub const SESSION_ENDED: u32 = 2;
    /// The connection did not authenticate in time.
    pub const AUTH_TIMEOUT: u32 = 3;
}

/// SHA-256 of the server certificate's DER encoding.
pub type Fingerprint = [u8; 32];
pub type UserId = i64;
pub type ChannelId = i64;
pub type MessageId = i64;
/// Seconds since the Unix epoch.
pub type Timestamp = i64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    Owner,
    Admin,
    Member,
}

impl Role {
    pub fn can_manage_channels(self) -> bool {
        matches!(self, Role::Owner | Role::Admin)
    }

    pub fn can_invite(self) -> bool {
        matches!(self, Role::Owner | Role::Admin)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub id: UserId,
    pub username: String,
    pub role: Role,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    pub id: ChannelId,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: MessageId,
    pub channel: ChannelId,
    /// `None` once the author's account has been deleted.
    pub author: Option<UserId>,
    pub body: String,
    pub created_at: Timestamp,
    pub edited_at: Option<Timestamp>,
}

/// Everything a client needs to draw the server after connecting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub server_name: String,
    pub me: User,
    pub members: Vec<User>,
    pub channels: Vec<Channel>,
    /// Members with at least one logged-in connection right now.
    pub online: Vec<UserId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Create an account with an invite code. The first account on a fresh
    /// server registers with the owner invite printed at startup.
    Register {
        invite: String,
        username: String,
        password: String,
    },
    Login {
        username: String,
        password: String,
    },
    /// Re-authenticate a new connection with a session token from earlier.
    Resume {
        token: String,
    },
    /// End this session. Every other connection using it is closed with
    /// [`close::SESSION_ENDED`]; this one stays open but unauthenticated and
    /// cannot log in again.
    Logout,
    Snapshot,
    CreateChannel {
        name: String,
    },
    /// Newest-first page of messages strictly older than `before`.
    History {
        channel: ChannelId,
        before: Option<MessageId>,
        limit: u16,
    },
    SendMessage {
        channel: ChannelId,
        body: String,
    },
    CreateInvite {
        max_uses: u32,
        ttl_secs: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    Session { token: String, user: User },
    Snapshot(Snapshot),
    Channel(Channel),
    Messages(Vec<Message>),
    Message(Message),
    Invite { code: String, expires_at: Timestamp },
    Ok,
    Error(ApiError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
}

impl ApiError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorCode {
    /// The request needs a logged-in connection.
    Unauthenticated,
    /// Wrong username/password, expired session, or unusable invite.
    InvalidCredentials,
    Forbidden,
    NotFound,
    InvalidInput,
    Conflict,
    RateLimited,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    MessageCreated(Message),
    ChannelCreated(Channel),
    MemberJoined(User),
    /// A member's first connection logged in, or their last one closed.
    PresenceChanged {
        user: UserId,
        online: bool,
    },
    /// The server dropped events for this connection; refetch state.
    Resync,
}
