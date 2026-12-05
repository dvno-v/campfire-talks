//! The Campfire wire protocol, shared by the server and every client.
//!
//! Transport is QUIC on a single UDP port. Each request travels on its own
//! bidirectional stream: the client writes one length-prefixed [`Request`]
//! frame, then (for uploads only) the raw file bytes, and finishes the stream.
//! The server answers with one [`Response`] frame, followed by raw bytes for
//! downloads and exports. After a connection authenticates, the server opens a
//! single unidirectional stream and pushes [`Event`] frames on it for as long as
//! the connection lives.
//!
//! Servers use a self-signed certificate. Clients learn its SHA-256
//! fingerprint from the invite link and refuse any other certificate, so no
//! domain name or certificate authority is involved.

mod invite;
pub mod validate;
mod wire;

pub use invite::{InviteLink, ParseError, ServerAddress, decode_fingerprint, encode_fingerprint};
pub use wire::{WireError, decode, encode, read_frame, write_frame};

use serde::{Deserialize, Serialize};

/// ALPN identifier; bumped whenever the protocol changes incompatibly.
pub const ALPN: &[u8] = b"campfire/2";
/// TLS server name used on every connection. Trust comes from the pinned
/// fingerprint, not from this name.
pub const SERVER_NAME: &str = "campfire";
/// Largest encoded request or response frame.
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
/// Largest single event frame accepted on the event stream.
pub const MAX_EVENT_BYTES: usize = 256 * 1024;

pub const USERNAME_MIN: usize = 2;
pub const USERNAME_MAX: usize = 32;
pub const PASSWORD_MIN: usize = 12;
pub const PASSWORD_MAX: usize = 1024;
pub const SERVER_NAME_MAX: usize = 40;
pub const CHANNEL_NAME_MAX: usize = 32;
pub const TOPIC_MAX_CHARS: usize = 200;
pub const GROUP_NAME_MAX_CHARS: usize = 40;
/// Most people in one direct conversation, including the person starting it.
pub const DIRECT_MAX_MEMBERS: usize = 10;
pub const MESSAGE_MAX_CHARS: usize = 4000;
pub const MAX_ATTACHMENTS: usize = 10;
pub const MAX_REACTIONS_PER_MESSAGE: usize = 20;
pub const HISTORY_PAGE_MAX: u16 = 100;
pub const SEARCH_PAGE: u16 = 50;
pub const SEARCH_QUERY_MAX_CHARS: usize = 100;
pub const INVITE_MAX_USES: u32 = 100;
pub const INVITE_TTL_MIN_SECS: u64 = 5 * 60;
pub const INVITE_TTL_MAX_SECS: u64 = 30 * 24 * 60 * 60;
pub const SLOW_MODE_MAX_SECS: u32 = 6 * 60 * 60;
pub const RETENTION_MAX_DAYS: u32 = 10 * 365;
pub const DEVICE_LABEL_MAX: usize = 64;
/// Largest file accepted by [`Request::Upload`].
pub const UPLOAD_MAX_BYTES: u64 = 16 * 1024 * 1024;
pub const GIF_TAGS_MAX: usize = 8;
pub const GIF_TAG_MAX_CHARS: usize = 24;

/// QUIC application close codes the server uses, so a client can explain why
/// it was disconnected.
pub mod close {
    pub const NORMAL: u32 = 0;
    pub const SERVER_SHUTDOWN: u32 = 1;
    /// The session was logged out or revoked, possibly from another device.
    pub const SESSION_ENDED: u32 = 2;
    /// The connection did not authenticate in time.
    pub const AUTH_TIMEOUT: u32 = 3;
    /// A moderator removed this account from the server.
    pub const REMOVED: u32 = 4;
    /// A moderator banned this account.
    pub const BANNED: u32 = 5;
    /// The account was deleted.
    pub const ACCOUNT_DELETED: u32 = 6;
}

/// SHA-256 of the server certificate's DER encoding.
pub type Fingerprint = [u8; 32];
pub type UserId = i64;
pub type ChannelId = i64;
pub type MessageId = i64;
pub type MediaId = i64;
pub type GifId = i64;
/// Seconds since the Unix epoch.
pub type Timestamp = i64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Role {
    Member,
    Moderator,
    Admin,
    Owner,
}

impl Role {
    /// Create, rename, and delete channels; change channel rules.
    pub fn can_manage_channels(self) -> bool {
        self >= Role::Admin
    }

    pub fn can_invite(self) -> bool {
        self >= Role::Admin
    }

    /// Server name and retention settings.
    pub fn can_manage_server(self) -> bool {
        self >= Role::Admin
    }

    /// Delete other people's messages, remove and ban members. Only ever
    /// applies to someone of a lower role.
    pub fn can_moderate(self) -> bool {
        self >= Role::Moderator
    }

    /// Whether someone with this role may act on someone with `other`.
    pub fn outranks(self, other: Role) -> bool {
        self > other
    }

    pub fn label(self) -> &'static str {
        match self {
            Role::Owner => "Owner",
            Role::Admin => "Admin",
            Role::Moderator => "Moderator",
            Role::Member => "Member",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemberStatus {
    Active,
    /// Removed by a moderator. Their messages stay; a new invite lets them
    /// back in with the same account.
    Removed,
    /// Banned: cannot log in or rejoin until unbanned.
    Banned,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub id: UserId,
    pub username: String,
    pub role: Role,
    pub status: MemberStatus,
    pub joined_at: Timestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelKind {
    /// A public channel every member can read.
    Text,
    /// A private conversation between up to [`DIRECT_MAX_MEMBERS`] people.
    Direct,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    pub id: ChannelId,
    pub kind: ChannelKind,
    /// Channel name, or a group conversation's optional name.
    pub name: String,
    pub topic: String,
    /// Lowest role allowed to post. `Member` means everyone.
    pub post_role: Role,
    /// Seconds a member must wait between messages; 0 for none. Moderators
    /// and above are exempt.
    pub slow_mode_secs: u32,
    /// Participants of a direct conversation; empty for text channels.
    pub members: Vec<UserId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotifyMode {
    All,
    Mentions,
    Nothing,
}

/// The reader's position in one channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelState {
    pub channel: ChannelId,
    /// Newest message in the channel, 0 if empty.
    pub last_message: MessageId,
    /// Newest message the reader has seen, 0 if none.
    pub last_read: MessageId,
    /// Messages after `last_read` by other people.
    pub unread: u32,
    /// Unread messages that mention the reader.
    pub mentions: u32,
    /// Per-channel override; `None` follows the account default.
    pub notify: Option<NotifyMode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reaction {
    pub emoji: String,
    /// Who reacted, oldest first.
    pub users: Vec<UserId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyPreview {
    pub id: MessageId,
    pub author: Option<UserId>,
    /// The start of the replied-to message.
    pub excerpt: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaKind {
    Image,
    /// An animated GIF.
    Animation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub id: MediaId,
    pub kind: MediaKind,
    /// `image/png`, `image/jpeg`, or `image/gif`.
    pub mime: String,
    pub name: String,
    pub size: u64,
    pub width: u32,
    pub height: u32,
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
    pub reply: Option<ReplyPreview>,
    pub reactions: Vec<Reaction>,
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ServerSettings {
    /// Delete messages older than this many days; 0 keeps them forever.
    pub message_retention_days: u32,
    /// Delete images older than this many days; 0 keeps them forever.
    pub media_retention_days: u32,
    /// Most bytes all uploaded images may take together.
    pub storage_limit_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub name: String,
    pub settings: ServerSettings,
    /// Bytes used by uploaded images.
    pub storage_used_bytes: u64,
}

/// Everything a client needs to draw the server after connecting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub server: ServerInfo,
    pub me: User,
    /// Everyone with an account, including removed and banned members, so old
    /// messages can still show their names.
    pub members: Vec<User>,
    /// Text channels plus the direct conversations the reader is part of.
    pub channels: Vec<Channel>,
    pub states: Vec<ChannelState>,
    pub default_notify: NotifyMode,
    /// Members with at least one logged-in connection right now.
    pub online: Vec<UserId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: i64,
    /// What the app called the device when logging in.
    pub label: String,
    pub created_at: Timestamp,
    pub last_used: Timestamp,
    /// The session this connection uses.
    pub current: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteInfo {
    pub id: i64,
    pub created_by: Option<UserId>,
    pub created_at: Timestamp,
    pub expires_at: Option<Timestamp>,
    pub uses: u32,
    pub max_uses: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gif {
    pub id: GifId,
    pub media: Attachment,
    pub tags: Vec<String>,
    pub added_by: Option<UserId>,
    pub added_at: Timestamp,
    pub uses: u32,
}

/// What deleting the account would do, shown before asking to confirm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletionPlan {
    pub messages: u64,
    pub uploads: u64,
    /// Who becomes owner, when the account owns the server.
    pub new_owner: Option<UserId>,
}

/// Changes to a channel; `None` leaves a field as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelChanges {
    pub name: Option<String>,
    pub topic: Option<String>,
    pub post_role: Option<Role>,
    pub slow_mode_secs: Option<u32>,
}

/// Changes to the server; `None` leaves a field as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerChanges {
    pub name: Option<String>,
    pub message_retention_days: Option<u32>,
    pub media_retention_days: Option<u32>,
    /// Owner only.
    pub storage_limit_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    // ----- Sessions -----
    /// Create an account with an invite code. The first account on a fresh
    /// server registers with the owner invite printed at startup. A member who
    /// was removed rejoins by registering with their old username and
    /// password.
    Register {
        invite: String,
        username: String,
        password: String,
        device: String,
    },
    Login {
        username: String,
        password: String,
        device: String,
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

    // ----- Channels -----
    CreateChannel {
        name: String,
    },
    UpdateChannel {
        channel: ChannelId,
        changes: ChannelChanges,
    },
    /// Deletes a text channel and everything in it.
    DeleteChannel {
        channel: ChannelId,
    },
    /// Find or start the direct conversation with exactly these people (the
    /// requester is added automatically).
    OpenDirect {
        members: Vec<UserId>,
    },
    /// Leave a group conversation. One-to-one conversations cannot be left.
    LeaveDirect {
        channel: ChannelId,
    },

    // ----- Messages -----
    /// Newest-first page of messages strictly older than `before`.
    History {
        channel: ChannelId,
        before: Option<MessageId>,
        limit: u16,
    },
    SendMessage {
        channel: ChannelId,
        body: String,
        reply_to: Option<MessageId>,
        /// Uploads from [`Request::Upload`] or images from the GIF library.
        attachments: Vec<MediaId>,
    },
    EditMessage {
        message: MessageId,
        body: String,
    },
    DeleteMessage {
        message: MessageId,
    },
    React {
        message: MessageId,
        emoji: String,
        add: bool,
    },
    /// Tell the others in a channel that you are typing.
    Typing {
        channel: ChannelId,
    },
    MarkRead {
        channel: ChannelId,
        message: MessageId,
    },
    /// Newest-first messages matching `query`, in every channel the reader
    /// can see or only in `channel`.
    Search {
        query: String,
        channel: Option<ChannelId>,
        before: Option<MessageId>,
    },

    // ----- Members -----
    SetRole {
        user: UserId,
        role: Role,
    },
    /// Remove a member, or ban them so they cannot come back.
    RemoveMember {
        user: UserId,
        ban: bool,
    },
    Unban {
        user: UserId,
    },

    // ----- Invites -----
    CreateInvite {
        max_uses: u32,
        ttl_secs: u64,
    },
    ListInvites,
    RevokeInvite {
        id: i64,
    },

    // ----- Account -----
    ChangePassword {
        current: String,
        new: String,
    },
    ListSessions,
    RevokeSession {
        id: i64,
    },
    /// `channel: None` sets the account default.
    SetNotify {
        channel: Option<ChannelId>,
        mode: Option<NotifyMode>,
    },
    /// A JSON file of everything stored about the account, sent as the
    /// response payload.
    ExportAccount,
    DeletionPlan,
    /// Erase the account with its messages, reactions, and uploads.
    DeleteAccount {
        password: String,
    },

    // ----- Server -----
    UpdateServer {
        changes: ServerChanges,
    },

    // ----- Media -----
    /// Followed on the stream by exactly `size` bytes of PNG, JPEG, GIF, or
    /// WebP. The server strips metadata and answers with the attachment to
    /// pass to [`Request::SendMessage`] within an hour.
    Upload {
        name: String,
        size: u64,
    },
    /// The response is followed by the file's bytes.
    Download {
        media: MediaId,
        /// A small still preview instead of the full file.
        thumbnail: bool,
    },

    // ----- GIF library -----
    /// Library entries matching every word of `query` against their tags,
    /// most used first. An empty query lists the most used.
    SearchGifs {
        query: String,
    },
    /// Add an animated image already on the server (an upload or an
    /// attachment) to the library.
    AddGif {
        media: MediaId,
        tags: Vec<String>,
    },
    RemoveGif {
        id: GifId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    Session {
        token: String,
        user: User,
    },
    Snapshot(Snapshot),
    Channel(Channel),
    Messages(Vec<Message>),
    Message(Message),
    Invite {
        code: String,
        expires_at: Timestamp,
    },
    Invites(Vec<InviteInfo>),
    Sessions(Vec<SessionInfo>),
    Attachment(Attachment),
    /// Followed by exactly `size` bytes.
    Payload {
        size: u64,
        mime: String,
    },
    Gifs(Vec<Gif>),
    Gif(Gif),
    DeletionPlan(DeletionPlan),
    Server(ServerInfo),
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
    /// The server's image storage is full.
    StorageFull,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    MessageCreated(Message),
    MessageEdited(Message),
    MessageDeleted {
        channel: ChannelId,
        message: MessageId,
    },
    ReactionChanged {
        channel: ChannelId,
        message: MessageId,
        emoji: String,
        user: UserId,
        added: bool,
    },
    Typing {
        channel: ChannelId,
        user: UserId,
    },
    /// A channel was created, changed, or a direct conversation started.
    ChannelUpdated(Channel),
    ChannelDeleted(ChannelId),
    MemberJoined(User),
    /// Role or status changed.
    MemberUpdated(User),
    /// The account was deleted; its messages are gone.
    MemberDeleted(UserId),
    /// A member's first connection logged in, or their last one closed.
    PresenceChanged {
        user: UserId,
        online: bool,
    },
    /// Sent only to the reader's own connections.
    ReadMarker {
        channel: ChannelId,
        last_read: MessageId,
    },
    /// Sent only to the reader's own connections.
    NotifyChanged {
        channel: Option<ChannelId>,
        mode: Option<NotifyMode>,
    },
    ServerUpdated(ServerInfo),
    GifAdded(Gif),
    GifRemoved(GifId),
    /// The server dropped events for this connection; refetch state.
    Resync,
}
