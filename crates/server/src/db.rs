//! SQLite storage. One connection behind a mutex is plenty for a friend-group
//! server; every call runs on the blocking thread pool so the async runtime is
//! never stalled by disk I/O.

use std::path::Path;
use std::sync::{Arc, Mutex};

use campfire_proto::{Channel, Message, Role, User};
use rusqlite::{Connection, OptionalExtension, Row};

use crate::auth;

/// Ordered schema versions. Never edit an entry once released; append a new one.
const MIGRATIONS: &[&str] = &[r#"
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
"#];

#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

impl Db {
    pub fn open(path: &Path, server_name: &str) -> anyhow::Result<Self> {
        let mut connection = Connection::open(path)?;
        connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        migrate(&mut connection)?;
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
}

fn migrate(connection: &mut Connection) -> rusqlite::Result<()> {
    let applied: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    for (index, step) in MIGRATIONS.iter().enumerate().skip(applied as usize) {
        let transaction = connection.transaction()?;
        transaction.execute_batch(step)?;
        transaction.pragma_update(None, "user_version", index as i64 + 1)?;
        transaction.commit()?;
    }
    Ok(())
}

pub fn role_name(role: Role) -> &'static str {
    match role {
        Role::Owner => "owner",
        Role::Admin => "admin",
        Role::Member => "member",
    }
}

pub fn parse_role(raw: &str) -> rusqlite::Result<Role> {
    match raw {
        "owner" => Ok(Role::Owner),
        "admin" => Ok(Role::Admin),
        "member" => Ok(Role::Member),
        other => Err(rusqlite::Error::InvalidColumnType(
            0,
            format!("unknown role {other}"),
            rusqlite::types::Type::Text,
        )),
    }
}

/// Maps `SELECT id, username, role`.
pub fn user_row(row: &Row<'_>) -> rusqlite::Result<User> {
    Ok(User {
        id: row.get(0)?,
        username: row.get(1)?,
        role: parse_role(&row.get::<_, String>(2)?)?,
    })
}

/// Maps `SELECT id, name`.
pub fn channel_row(row: &Row<'_>) -> rusqlite::Result<Channel> {
    Ok(Channel {
        id: row.get(0)?,
        name: row.get(1)?,
    })
}

pub const MESSAGE_COLUMNS: &str = "id, channel_id, author_id, body, created_at, edited_at";

pub fn message_row(row: &Row<'_>) -> rusqlite::Result<Message> {
    Ok(Message {
        id: row.get(0)?,
        channel: row.get(1)?,
        author: row.get(2)?,
        body: row.get(3)?,
        created_at: row.get(4)?,
        edited_at: row.get(5)?,
    })
}

pub fn server_name(connection: &Connection) -> rusqlite::Result<String> {
    connection.query_row(
        "SELECT value FROM meta WHERE key = 'server_name'",
        [],
        |row| row.get(0),
    )
}

/// The user behind a live session, if it exists and has not expired.
pub fn session_user(
    connection: &Connection,
    token_hash: &[u8; 32],
    now: i64,
) -> rusqlite::Result<Option<User>> {
    connection
        .query_row(
            "SELECT u.id, u.username, u.role FROM sessions s JOIN users u ON u.id = s.user_id
             WHERE s.token_hash = ?1 AND s.expires_at > ?2",
            rusqlite::params![token_hash.as_slice(), now],
            user_row,
        )
        .optional()
}

/// While nobody has registered, replace any earlier owner invite with a fresh
/// one-use code and return it. Only the digest is stored, so the code can be
/// shown exactly once, which is why a restart issues a new one.
pub fn prepare_owner_invite(
    connection: &mut Connection,
    now: i64,
) -> rusqlite::Result<Option<String>> {
    let transaction = connection.transaction()?;
    transaction.execute("DELETE FROM invites WHERE role = 'owner'", [])?;
    let users: i64 = transaction.query_row("SELECT count(*) FROM users", [], |row| row.get(0))?;
    let code = if users == 0 {
        let code = auth::random_code();
        transaction.execute(
            "INSERT INTO invites(code_hash, role, created_at, expires_at, max_uses)
             VALUES (?1, 'owner', ?2, NULL, 1)",
            rusqlite::params![auth::digest(&code).as_slice(), now],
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
    created_by: Option<i64>,
    max_uses: u32,
    ttl_secs: u64,
    now: i64,
) -> rusqlite::Result<(String, i64)> {
    let code = auth::random_code();
    let expires_at = now + ttl_secs as i64;
    connection.execute(
        "INSERT INTO invites(code_hash, role, created_by, created_at, expires_at, max_uses)
         VALUES (?1, 'member', ?2, ?3, ?4, ?5)",
        rusqlite::params![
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_sessions_and_spent_invites_are_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("test.db"), "Test").unwrap();
        let connection = db.0.lock().unwrap();
        connection
            .execute(
                "INSERT INTO users(username, password_hash, role, created_at) VALUES ('a', 'x', 'owner', 0)",
                [],
            )
            .unwrap();
        for (hash, expires) in [(1u8, 99i64), (2, 101)] {
            connection
                .execute(
                    "INSERT INTO sessions(token_hash, user_id, created_at, expires_at) VALUES (?1, 1, 0, ?2)",
                    rusqlite::params![[hash; 32].as_slice(), expires],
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
                    rusqlite::params![[hash; 32].as_slice(), expires, uses],
                )
                .unwrap();
        }
        delete_expired(&connection, 100).unwrap();
        let count = |table: &str| -> i64 {
            connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap()
        };
        assert_eq!(count("sessions"), 1, "only the unexpired session remains");
        assert_eq!(count("invites"), 2, "unexpired unused invites remain");
    }
}
