//! SQLite storage. One connection behind a mutex is plenty for a friend-group
//! server; every call runs on the blocking thread pool so the async runtime is
//! never stalled by disk I/O.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use campfire_proto::{
    Attachment, Channel, ChannelId, ChannelKind, MediaId, MediaKind, MemberStatus, Message,
    MessageId, NotifyMode, Reaction, ReplyPreview, Role, ServerInfo, ServerSettings, User, UserId,
};
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};

use crate::auth;

/// Ordered schema versions. Never edit an entry once released; append a new one.
const MIGRATIONS: &[&str] = &[
    r#"
CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE users (
    id            INTEGER PRIMARY KEY,
    username      TEXT NOT NULL UNIQUE COLLATE NOCASE,
    password_hash TEXT NOT NULL,
    role          TEXT NOT NULL CHECK (role IN ('owner', 'admin', 'member')),
    created_at    INTEGER NOT NULL
);
CREATE TABLE sessions (
    token_hash BLOB PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE INDEX sessions_user ON sessions(user_id);
CREATE TABLE invites (
    code_hash  BLOB PRIMARY KEY,
    role       TEXT NOT NULL CHECK (role IN ('owner', 'admin', 'member')),
    created_by INTEGER REFERENCES users(id) ON DELETE SET NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER,
    max_uses   INTEGER NOT NULL,
    uses       INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE channels (
    id         INTEGER PRIMARY KEY,
    name       TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL
);
CREATE TABLE messages (
    id         INTEGER PRIMARY KEY,
    channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    author_id  INTEGER REFERENCES users(id) ON DELETE SET NULL,
    body       TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    edited_at  INTEGER
);
CREATE INDEX messages_channel ON messages(channel_id, id);
INSERT INTO channels(name, created_at) VALUES ('general', unixepoch());
"#,
    // Version 2: moderation, direct conversations, reactions, replies, read
    // markers, images, the GIF library, and search. Sessions and invites are
    // rebuilt with ids, so everyone logs in once more.
    r#"
CREATE TABLE users2 (
    id            INTEGER PRIMARY KEY,
    username      TEXT NOT NULL UNIQUE COLLATE NOCASE,
    password_hash TEXT NOT NULL,
    role          TEXT NOT NULL CHECK (role IN ('owner', 'admin', 'moderator', 'member')),
    status        TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'removed', 'banned')),
    notify        TEXT NOT NULL DEFAULT 'all' CHECK (notify IN ('all', 'mentions', 'nothing')),
    created_at    INTEGER NOT NULL
);
INSERT INTO users2(id, username, password_hash, role, created_at)
    SELECT id, username, password_hash, role, created_at FROM users;
DROP TABLE users;
ALTER TABLE users2 RENAME TO users;

DROP TABLE sessions;
CREATE TABLE sessions (
    id         INTEGER PRIMARY KEY,
    token_hash BLOB NOT NULL UNIQUE,
    user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    label      TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    last_used  INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE INDEX sessions_user ON sessions(user_id);

DROP TABLE invites;
CREATE TABLE invites (
    id         INTEGER PRIMARY KEY,
    code_hash  BLOB NOT NULL UNIQUE,
    role       TEXT NOT NULL CHECK (role IN ('owner', 'member')),
    created_by INTEGER REFERENCES users(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    expires_at INTEGER,
    max_uses   INTEGER NOT NULL,
    uses       INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE channels2 (
    id             INTEGER PRIMARY KEY,
    kind           TEXT NOT NULL DEFAULT 'text' CHECK (kind IN ('text', 'direct')),
    name           TEXT NOT NULL,
    topic          TEXT NOT NULL DEFAULT '',
    post_role      TEXT NOT NULL DEFAULT 'member'
                   CHECK (post_role IN ('owner', 'admin', 'moderator', 'member')),
    slow_mode_secs INTEGER NOT NULL DEFAULT 0,
    created_at     INTEGER NOT NULL
);
INSERT INTO channels2(id, name, created_at) SELECT id, name, created_at FROM channels;
DROP TABLE channels;
ALTER TABLE channels2 RENAME TO channels;
CREATE UNIQUE INDEX channels_name ON channels(name) WHERE kind = 'text';
CREATE TABLE channel_members (
    channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    PRIMARY KEY (channel_id, user_id)
) WITHOUT ROWID;
CREATE INDEX channel_members_user ON channel_members(user_id);

ALTER TABLE messages ADD COLUMN reply_to INTEGER REFERENCES messages(id) ON DELETE SET NULL;
CREATE INDEX messages_author ON messages(author_id);
CREATE INDEX messages_reply ON messages(reply_to) WHERE reply_to IS NOT NULL;

CREATE TABLE reactions (
    message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    emoji      TEXT NOT NULL,
    user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (message_id, emoji, user_id)
) WITHOUT ROWID;
CREATE INDEX reactions_user ON reactions(user_id);

CREATE TABLE channel_reads (
    user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    last_read  INTEGER NOT NULL DEFAULT 0,
    notify     TEXT CHECK (notify IN ('all', 'mentions', 'nothing')),
    PRIMARY KEY (user_id, channel_id)
) WITHOUT ROWID;

CREATE TABLE media (
    id          INTEGER PRIMARY KEY,
    uploader_id INTEGER REFERENCES users(id) ON DELETE SET NULL,
    kind        TEXT NOT NULL CHECK (kind IN ('image', 'animation')),
    mime        TEXT NOT NULL,
    name        TEXT NOT NULL,
    size        INTEGER NOT NULL,
    thumb_size  INTEGER NOT NULL,
    width       INTEGER NOT NULL,
    height      INTEGER NOT NULL,
    created_at  INTEGER NOT NULL
);
CREATE INDEX media_uploader ON media(uploader_id);
CREATE TABLE attachments (
    message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    position   INTEGER NOT NULL,
    media_id   INTEGER NOT NULL REFERENCES media(id),
    PRIMARY KEY (message_id, position)
) WITHOUT ROWID;
CREATE INDEX attachments_media ON attachments(media_id);
CREATE TABLE gifs (
    id         INTEGER PRIMARY KEY,
    media_id   INTEGER NOT NULL UNIQUE REFERENCES media(id),
    tags       TEXT NOT NULL,
    added_by   INTEGER REFERENCES users(id) ON DELETE SET NULL,
    created_at INTEGER NOT NULL,
    uses       INTEGER NOT NULL DEFAULT 0
);

CREATE VIRTUAL TABLE messages_fts USING fts5(
    body, content = 'messages', content_rowid = 'id', tokenize = 'unicode61 remove_diacritics 2'
);
INSERT INTO messages_fts(messages_fts) VALUES ('rebuild');
CREATE TRIGGER messages_fts_insert AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, body) VALUES (new.id, new.body);
END;
CREATE TRIGGER messages_fts_delete AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, body) VALUES ('delete', old.id, old.body);
END;
CREATE TRIGGER messages_fts_update AFTER UPDATE OF body ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, body) VALUES ('delete', old.id, old.body);
    INSERT INTO messages_fts(rowid, body) VALUES (new.id, new.body);
END;
"#,
    // Version 3: voice channels.
    r#"
CREATE TABLE channels3 (
    id             INTEGER PRIMARY KEY,
    kind           TEXT NOT NULL DEFAULT 'text' CHECK (kind IN ('text', 'direct', 'voice')),
    name           TEXT NOT NULL,
    topic          TEXT NOT NULL DEFAULT '',
    post_role      TEXT NOT NULL DEFAULT 'member'
                   CHECK (post_role IN ('owner', 'admin', 'moderator', 'member')),
    slow_mode_secs INTEGER NOT NULL DEFAULT 0,
    created_at     INTEGER NOT NULL
);
INSERT INTO channels3(id, kind, name, topic, post_role, slow_mode_secs, created_at)
    SELECT id, kind, name, topic, post_role, slow_mode_secs, created_at FROM channels;
DROP TABLE channels;
ALTER TABLE channels3 RENAME TO channels;
CREATE UNIQUE INDEX channels_name ON channels(name) WHERE kind != 'direct';
"#,
];

/// Default ceiling for uploaded images, changeable by the owner.
pub const DEFAULT_STORAGE_LIMIT: u64 = 2_000_000_000;

#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

impl Db {
    pub fn open(path: &Path, server_name: &str) -> anyhow::Result<Self> {
        let mut connection = Connection::open(path)?;
        connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;",
        )?;
        migrate(&mut connection)?;
        connection.execute_batch("PRAGMA foreign_keys = ON;")?;
        connection.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES ('server_name', ?1)",
            [server_name],
        )?;
        Ok(Self(Arc::new(Mutex::new(connection))))
    }

    /// Run `f` with exclusive access to the connection on the blocking pool.
    pub async fn call<T, F>(&self, f: F) -> T
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> T + Send + 'static,
    {
        let inner = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut connection = inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            f(&mut connection)
        })
        .await
        .expect("database task panicked")
    }

    #[cfg(test)]
    pub fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.0.lock().unwrap()
    }
}

/// Apply pending migrations. Foreign keys are off meanwhile, as SQLite
/// requires for rebuilding tables, and checked before switching them back on.
fn migrate(connection: &mut Connection) -> anyhow::Result<()> {
    connection.execute_batch("PRAGMA foreign_keys = OFF;")?;
    let applied: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    for (index, step) in MIGRATIONS.iter().enumerate().skip(applied as usize) {
        let transaction = connection.transaction()?;
        transaction.execute_batch(step)?;
        let broken: i64 =
            transaction.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })?;
        anyhow::ensure!(
            broken == 0,
            "schema step {} left {broken} broken references",
            index + 1
        );
        transaction.pragma_update(None, "user_version", index as i64 + 1)?;
        transaction.commit()?;
    }
    Ok(())
}

fn invalid(column: usize, what: &str) -> rusqlite::Error {
    rusqlite::Error::InvalidColumnType(column, what.into(), rusqlite::types::Type::Text)
}

pub fn role_name(role: Role) -> &'static str {
    match role {
        Role::Owner => "owner",
        Role::Admin => "admin",
        Role::Moderator => "moderator",
        Role::Member => "member",
    }
}

pub fn parse_role(raw: &str) -> rusqlite::Result<Role> {
    match raw {
        "owner" => Ok(Role::Owner),
        "admin" => Ok(Role::Admin),
        "moderator" => Ok(Role::Moderator),
        "member" => Ok(Role::Member),
        other => Err(invalid(0, &format!("unknown role {other}"))),
    }
}

pub fn status_name(status: MemberStatus) -> &'static str {
    match status {
        MemberStatus::Active => "active",
        MemberStatus::Removed => "removed",
        MemberStatus::Banned => "banned",
    }
}

fn parse_status(raw: &str) -> rusqlite::Result<MemberStatus> {
    match raw {
        "active" => Ok(MemberStatus::Active),
        "removed" => Ok(MemberStatus::Removed),
        "banned" => Ok(MemberStatus::Banned),
        other => Err(invalid(0, &format!("unknown status {other}"))),
    }
}

pub fn notify_name(mode: NotifyMode) -> &'static str {
    match mode {
        NotifyMode::All => "all",
        NotifyMode::Mentions => "mentions",
        NotifyMode::Nothing => "nothing",
    }
}

pub fn parse_notify(raw: &str) -> rusqlite::Result<NotifyMode> {
    match raw {
        "all" => Ok(NotifyMode::All),
        "mentions" => Ok(NotifyMode::Mentions),
        "nothing" => Ok(NotifyMode::Nothing),
        other => Err(invalid(0, &format!("unknown notification mode {other}"))),
    }
}

pub const USER_COLUMNS: &str = "id, username, role, status, created_at";

/// Maps [`USER_COLUMNS`].
pub fn user_row(row: &Row<'_>) -> rusqlite::Result<User> {
    Ok(User {
        id: row.get(0)?,
        username: row.get(1)?,
        role: parse_role(&row.get::<_, String>(2)?)?,
        status: parse_status(&row.get::<_, String>(3)?)?,
        joined_at: row.get(4)?,
    })
}

pub fn user(connection: &Connection, id: UserId) -> rusqlite::Result<Option<User>> {
    connection
        .query_row(
            &format!("SELECT {USER_COLUMNS} FROM users WHERE id = ?1"),
            [id],
            user_row,
        )
        .optional()
}

pub fn users(connection: &Connection) -> rusqlite::Result<Vec<User>> {
    connection
        .prepare_cached(&format!(
            "SELECT {USER_COLUMNS} FROM users ORDER BY username COLLATE NOCASE"
        ))?
        .query_map([], user_row)?
        .collect()
}

const CHANNEL_COLUMNS: &str = "id, kind, name, topic, post_role, slow_mode_secs";

fn channel_row(row: &Row<'_>) -> rusqlite::Result<Channel> {
    Ok(Channel {
        id: row.get(0)?,
        kind: match row.get::<_, String>(1)?.as_str() {
            "direct" => ChannelKind::Direct,
            "voice" => ChannelKind::Voice,
            _ => ChannelKind::Text,
        },
        name: row.get(2)?,
        topic: row.get(3)?,
        post_role: parse_role(&row.get::<_, String>(4)?)?,
        slow_mode_secs: row.get(5)?,
        members: Vec::new(),
    })
}

fn fill_members(connection: &Connection, channel: &mut Channel) -> rusqlite::Result<()> {
    if channel.kind == ChannelKind::Direct {
        channel.members = connection
            .prepare_cached(
                "SELECT user_id FROM channel_members WHERE channel_id = ?1 ORDER BY user_id",
            )?
            .query_map([channel.id], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
    }
    Ok(())
}

pub fn channel(connection: &Connection, id: ChannelId) -> rusqlite::Result<Option<Channel>> {
    let channel = connection
        .query_row(
            &format!("SELECT {CHANNEL_COLUMNS} FROM channels WHERE id = ?1"),
            [id],
            channel_row,
        )
        .optional()?;
    let Some(mut channel) = channel else {
        return Ok(None);
    };
    fill_members(connection, &mut channel)?;
    Ok(Some(channel))
}

/// Text channels plus the direct conversations `reader` is part of.
pub fn visible_channels(connection: &Connection, reader: UserId) -> rusqlite::Result<Vec<Channel>> {
    let mut channels: Vec<Channel> = connection
        .prepare_cached(&format!(
            "SELECT {CHANNEL_COLUMNS} FROM channels WHERE kind != 'direct'
             OR id IN (SELECT channel_id FROM channel_members WHERE user_id = ?1)
             ORDER BY kind = 'direct', id"
        ))?
        .query_map([reader], channel_row)?
        .collect::<Result<_, _>>()?;
    for channel in &mut channels {
        fill_members(connection, channel)?;
    }
    Ok(channels)
}

/// Whether `reader` may see a channel's messages.
pub fn can_read(channel: &Channel, reader: UserId) -> bool {
    channel.kind != ChannelKind::Direct || channel.members.contains(&reader)
}

pub const MEDIA_COLUMNS: &str = "id, kind, mime, name, size, width, height";

/// Maps [`MEDIA_COLUMNS`], optionally prefixed by `offset` other columns.
pub fn media_row_at(row: &Row<'_>, offset: usize) -> rusqlite::Result<Attachment> {
    Ok(Attachment {
        id: row.get(offset)?,
        kind: match row.get::<_, String>(offset + 1)?.as_str() {
            "animation" => MediaKind::Animation,
            _ => MediaKind::Image,
        },
        mime: row.get(offset + 2)?,
        name: row.get(offset + 3)?,
        size: row.get(offset + 4)?,
        width: row.get(offset + 5)?,
        height: row.get(offset + 6)?,
    })
}

const EXCERPT_CHARS: usize = 120;

/// Load messages by a query selecting message ids, newest first, with their
/// reply previews, reactions, and attachments.
pub fn messages_by(
    connection: &Connection,
    id_query: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<Vec<Message>> {
    let mut messages: Vec<Message> = connection
        .prepare_cached(&format!(
            "SELECT m.id, m.channel_id, m.author_id, m.body, m.created_at, m.edited_at,
                    r.id, r.author_id, substr(r.body, 1, {EXCERPT_CHARS})
             FROM messages m LEFT JOIN messages r ON r.id = m.reply_to
             WHERE m.id IN ({id_query}) ORDER BY m.id DESC"
        ))?
        .query_map(params, |row| {
            let reply = match row.get::<_, Option<MessageId>>(6)? {
                Some(id) => Some(ReplyPreview {
                    id,
                    author: row.get(7)?,
                    excerpt: row.get(8)?,
                }),
                None => None,
            };
            Ok(Message {
                id: row.get(0)?,
                channel: row.get(1)?,
                author: row.get(2)?,
                body: row.get(3)?,
                created_at: row.get(4)?,
                edited_at: row.get(5)?,
                reply,
                reactions: Vec::new(),
                attachments: Vec::new(),
            })
        })?
        .collect::<Result<_, _>>()?;
    if messages.is_empty() {
        return Ok(messages);
    }
    let ids: Vec<MessageId> = messages.iter().map(|m| m.id).collect();
    let placeholders = vec!["?"; ids.len()].join(",");
    let index: HashMap<MessageId, usize> =
        ids.iter().enumerate().map(|(at, id)| (*id, at)).collect();

    let mut reactions = connection.prepare(&format!(
        "SELECT message_id, emoji, user_id FROM reactions WHERE message_id IN ({placeholders})
         ORDER BY message_id, created_at, emoji"
    ))?;
    let mut rows = reactions.query(params_from_iter(&ids))?;
    while let Some(row) = rows.next()? {
        let message = &mut messages[index[&row.get::<_, MessageId>(0)?]];
        let emoji: String = row.get(1)?;
        let user: UserId = row.get(2)?;
        match message.reactions.iter_mut().find(|r| r.emoji == emoji) {
            Some(reaction) => reaction.users.push(user),
            None => message.reactions.push(Reaction {
                emoji,
                users: vec![user],
            }),
        }
    }

    let mut attachments = connection.prepare(&format!(
        "SELECT a.message_id, {} FROM attachments a JOIN media md ON md.id = a.media_id
         WHERE a.message_id IN ({placeholders}) ORDER BY a.message_id, a.position",
        prefixed("md", MEDIA_COLUMNS)
    ))?;
    let mut rows = attachments.query(params_from_iter(&ids))?;
    while let Some(row) = rows.next()? {
        let message = &mut messages[index[&row.get::<_, MessageId>(0)?]];
        message.attachments.push(media_row_at(row, 1)?);
    }
    Ok(messages)
}

pub fn message(connection: &Connection, id: MessageId) -> rusqlite::Result<Option<Message>> {
    Ok(messages_by(connection, "?1", [id])?.pop())
}

pub fn prefixed(table: &str, columns: &str) -> String {
    columns
        .split(", ")
        .map(|column| format!("{table}.{column}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn meta(connection: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    connection
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()
}

pub fn set_meta(connection: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO meta(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [key, value],
    )?;
    Ok(())
}

fn meta_number(connection: &Connection, key: &str, default: u64) -> rusqlite::Result<u64> {
    Ok(meta(connection, key)?
        .and_then(|value| value.parse().ok())
        .unwrap_or(default))
}

pub fn settings(connection: &Connection) -> rusqlite::Result<ServerSettings> {
    Ok(ServerSettings {
        message_retention_days: meta_number(connection, "message_retention_days", 0)? as u32,
        media_retention_days: meta_number(connection, "media_retention_days", 0)? as u32,
        storage_limit_bytes: meta_number(connection, "storage_limit_bytes", DEFAULT_STORAGE_LIMIT)?,
    })
}

pub fn storage_used(connection: &Connection) -> rusqlite::Result<u64> {
    connection.query_row(
        "SELECT coalesce(sum(size + thumb_size), 0) FROM media",
        [],
        |row| row.get(0),
    )
}

pub fn server_info(connection: &Connection) -> rusqlite::Result<ServerInfo> {
    Ok(ServerInfo {
        name: meta(connection, "server_name")?.unwrap_or_else(|| "Campfire".into()),
        settings: settings(connection)?,
        storage_used_bytes: storage_used(connection)?,
    })
}

/// The active member behind a live session, if it exists and has not expired.
pub fn session_user(
    connection: &Connection,
    token_hash: &[u8; 32],
    now: i64,
) -> rusqlite::Result<Option<User>> {
    connection
        .query_row(
            &format!(
                "SELECT {} FROM sessions s JOIN users u ON u.id = s.user_id
                 WHERE s.token_hash = ?1 AND s.expires_at > ?2 AND u.status = 'active'",
                prefixed("u", USER_COLUMNS)
            ),
            params![token_hash.as_slice(), now],
            user_row,
        )
        .optional()
}

pub fn insert_session(
    connection: &Connection,
    token: &str,
    user: UserId,
    label: &str,
    now: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO sessions(token_hash, user_id, label, created_at, last_used, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?4, ?5)",
        params![
            auth::digest(token).as_slice(),
            user,
            label,
            now,
            now + auth::SESSION_SECONDS
        ],
    )?;
    Ok(())
}

/// While the server has no active owner, replace any earlier owner invite
/// with a fresh one-use code and return it. Only the digest is stored, so the
/// code can be shown exactly once, which is why a restart issues a new one.
pub fn prepare_owner_invite(
    connection: &mut Connection,
    now: i64,
) -> rusqlite::Result<Option<String>> {
    let transaction = connection.transaction()?;
    transaction.execute("DELETE FROM invites WHERE role = 'owner'", [])?;
    let owners: i64 = transaction.query_row(
        "SELECT count(*) FROM users WHERE role = 'owner' AND status = 'active'",
        [],
        |row| row.get(0),
    )?;
    let code = if owners == 0 {
        let code = auth::random_code();
        transaction.execute(
            "INSERT INTO invites(code_hash, role, created_at, expires_at, max_uses)
             VALUES (?1, 'owner', ?2, NULL, 1)",
            params![auth::digest(&code).as_slice(), now],
        )?;
        Some(code)
    } else {
        None
    };
    transaction.commit()?;
    Ok(code)
}

/// Create a member invite and return its code and expiry. Only the digest of
/// the code is stored.
pub fn insert_invite(
    connection: &Connection,
    created_by: Option<UserId>,
    max_uses: u32,
    ttl_secs: u64,
    now: i64,
) -> rusqlite::Result<(String, i64)> {
    let code = auth::random_code();
    let expires_at = now + ttl_secs as i64;
    connection.execute(
        "INSERT INTO invites(code_hash, role, created_by, created_at, expires_at, max_uses)
         VALUES (?1, 'member', ?2, ?3, ?4, ?5)",
        params![
            auth::digest(&code).as_slice(),
            created_by,
            now,
            expires_at,
            max_uses
        ],
    )?;
    Ok((code, expires_at))
}

/// Delete sessions past their expiry and invites that are expired or used up.
/// Owner invites never expire and are replaced at startup instead.
pub fn delete_expired(connection: &Connection, now: i64) -> rusqlite::Result<()> {
    connection.execute("DELETE FROM sessions WHERE expires_at <= ?1", [now])?;
    connection.execute(
        "DELETE FROM invites WHERE uses >= max_uses OR (expires_at IS NOT NULL AND expires_at <= ?1)",
        [now],
    )?;
    Ok(())
}

/// Delete the given media rows that nothing refers to any more and return
/// their ids, so the caller can remove the files.
pub fn delete_unreferenced_media(
    connection: &Connection,
    candidates: &[MediaId],
) -> rusqlite::Result<Vec<MediaId>> {
    let mut deleted = Vec::new();
    for id in candidates {
        let removed = connection.execute(
            "DELETE FROM media WHERE id = ?1
             AND NOT EXISTS (SELECT 1 FROM attachments WHERE media_id = ?1)
             AND NOT EXISTS (SELECT 1 FROM gifs WHERE media_id = ?1)",
            [id],
        )?;
        if removed > 0 {
            deleted.push(*id);
        }
    }
    Ok(deleted)
}

/// Media ids attached to the messages selected by `message_query`.
pub fn attached_media(
    connection: &Connection,
    message_query: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<Vec<MediaId>> {
    connection
        .prepare(&format!(
            "SELECT DISTINCT media_id FROM attachments WHERE message_id IN ({message_query})"
        ))?
        .query_map(params, |row| row.get(0))?
        .collect()
}

/// Apply retention and drop abandoned uploads. Returns media ids whose files
/// should be removed.
pub fn purge(connection: &mut Connection, now: i64) -> rusqlite::Result<Vec<MediaId>> {
    const DAY: i64 = 24 * 60 * 60;
    const ABANDONED_UPLOAD_SECS: i64 = 60 * 60;
    let settings = settings(connection)?;
    let transaction = connection.transaction()?;
    let mut candidates = Vec::new();
    if settings.message_retention_days > 0 {
        let cutoff = now - i64::from(settings.message_retention_days) * DAY;
        candidates.extend(attached_media(
            &transaction,
            "SELECT id FROM messages WHERE created_at < ?1",
            [cutoff],
        )?);
        transaction.execute("DELETE FROM messages WHERE created_at < ?1", [cutoff])?;
    }
    if settings.media_retention_days > 0 {
        let cutoff = now - i64::from(settings.media_retention_days) * DAY;
        let old: Vec<MediaId> = transaction
            .prepare(
                "SELECT id FROM media WHERE created_at < ?1
                 AND id NOT IN (SELECT media_id FROM gifs)",
            )?
            .query_map([cutoff], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        for id in &old {
            transaction.execute("DELETE FROM attachments WHERE media_id = ?1", [id])?;
        }
        candidates.extend(old);
    }
    candidates.extend(
        transaction
            .prepare(
                "SELECT id FROM media WHERE created_at < ?1
                 AND id NOT IN (SELECT media_id FROM attachments)
                 AND id NOT IN (SELECT media_id FROM gifs)",
            )?
            .query_map([now - ABANDONED_UPLOAD_SECS], |row| row.get(0))?
            .collect::<Result<Vec<MediaId>, _>>()?,
    );
    candidates.sort_unstable();
    candidates.dedup();
    let deleted = delete_unreferenced_media(&transaction, &candidates)?;
    transaction.commit()?;
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(connection: &Connection, table: &str) -> i64 {
        connection
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    #[test]
    fn expired_sessions_and_spent_invites_are_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("test.db"), "Test").unwrap();
        let connection = db.lock();
        connection
            .execute(
                "INSERT INTO users(username, password_hash, role, created_at) VALUES ('a', 'x', 'owner', 0)",
                [],
            )
            .unwrap();
        for (hash, expires) in [(1u8, 99i64), (2, 101)] {
            connection
                .execute(
                    "INSERT INTO sessions(token_hash, user_id, label, created_at, last_used, expires_at)
                     VALUES (?1, 1, '', 0, 0, ?2)",
                    params![[hash; 32].as_slice(), expires],
                )
                .unwrap();
        }
        for (hash, expires, uses) in [
            (1u8, Some(99i64), 0),
            (2, Some(101), 1),
            (3, Some(101), 0),
            (4, None, 0),
        ] {
            connection
                .execute(
                    "INSERT INTO invites(code_hash, role, created_at, expires_at, max_uses, uses)
                     VALUES (?1, 'member', 0, ?2, 1, ?3)",
                    params![[hash; 32].as_slice(), expires, uses],
                )
                .unwrap();
        }
        delete_expired(&connection, 100).unwrap();
        assert_eq!(
            count(&connection, "sessions"),
            1,
            "only the unexpired session remains"
        );
        assert_eq!(
            count(&connection, "invites"),
            2,
            "unexpired unused invites remain"
        );
    }

    #[test]
    fn version_one_databases_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let connection = Connection::open(&path).unwrap();
            connection.execute_batch(MIGRATIONS[0]).unwrap();
            connection.pragma_update(None, "user_version", 1).unwrap();
            connection
                .execute_batch(
                    "INSERT INTO users(username, password_hash, role, created_at) VALUES ('ann', 'x', 'owner', 5);
                     INSERT INTO messages(channel_id, author_id, body, created_at) VALUES (1, 1, 'hello there', 6);",
                )
                .unwrap();
        }
        let db = Db::open(&path, "Test").unwrap();
        let connection = db.lock();
        let ann = user(&connection, 1).unwrap().unwrap();
        assert_eq!((ann.role, ann.status), (Role::Owner, MemberStatus::Active));
        let hits: i64 = connection
            .query_row(
                "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'hello'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(hits, 1, "existing messages are searchable");
        let general = channel(&connection, 1).unwrap().unwrap();
        assert_eq!(
            (general.name.as_str(), general.kind),
            ("general", ChannelKind::Text)
        );
    }
}
