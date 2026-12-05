//! Request handling: validation, authorization, and persistence.

use std::sync::Arc;

use campfire_proto::{
    ApiError, CHANNEL_NAME_MAX, Channel, ChannelId, ErrorCode, Event, HISTORY_PAGE_MAX,
    INVITE_MAX_USES, INVITE_TTL_MAX_SECS, INVITE_TTL_MIN_SECS, MESSAGE_MAX_CHARS, Message,
    PASSWORD_MAX, PASSWORD_MIN, Request, Response, Role, Snapshot, USERNAME_MAX, USERNAME_MIN,
    User,
};
use rusqlite::{Connection, OptionalExtension, params};

use crate::connection::Conn;
use crate::{Broadcast, State, auth, db, now};

pub(crate) enum Failure {
    Api(ApiError),
    Internal(anyhow::Error),
}

impl From<ApiError> for Failure {
    fn from(error: ApiError) -> Self {
        Failure::Api(error)
    }
}

impl From<rusqlite::Error> for Failure {
    fn from(error: rusqlite::Error) -> Self {
        Failure::Internal(error.into())
    }
}

impl Failure {
    fn into_api(self) -> ApiError {
        match self {
            Failure::Api(error) => error,
            Failure::Internal(error) => {
                tracing::error!("request failed: {error:#}");
                ApiError::new(ErrorCode::Internal, "internal server error")
            }
        }
    }
}

fn fail(code: ErrorCode, message: &str) -> Failure {
    Failure::Api(ApiError::new(code, message))
}

type Outcome<T = Response> = Result<T, Failure>;

pub(crate) async fn dispatch(state: &State, conn: &Arc<Conn>, request: Request) -> Response {
    run(state, conn, request)
        .await
        .unwrap_or_else(|failure| Response::Error(failure.into_api()))
}

async fn run(state: &State, conn: &Arc<Conn>, request: Request) -> Outcome {
    match request {
        Request::Register {
            invite,
            username,
            password,
        } => authenticate(state, conn, register(state, invite, username, password)).await,
        Request::Login { username, password } => {
            authenticate(state, conn, login(state, username, password)).await
        }
        Request::Resume { token } => authenticate(state, conn, resume(state, token)).await,
        Request::Logout => logout(state, conn).await,
        Request::Snapshot => snapshot(state, authed(state, conn).await?).await,
        Request::CreateChannel { name } => {
            create_channel(state, authed(state, conn).await?, name).await
        }
        Request::History {
            channel,
            before,
            limit,
        } => {
            authed(state, conn).await?;
            history(state, channel, before, limit).await
        }
        Request::SendMessage { channel, body } => {
            send_message(state, authed(state, conn).await?, channel, body).await
        }
        Request::CreateInvite { max_uses, ttl_secs } => {
            create_invite(state, authed(state, conn).await?, max_uses, ttl_secs).await
        }
    }
}

/// The connection's user, re-read from the database on every request so a
/// revoked session or a changed role takes effect immediately.
async fn authed(state: &State, conn: &Conn) -> Outcome<User> {
    let Some(hash) = conn.session_hash() else {
        return Err(fail(ErrorCode::Unauthenticated, "log in first"));
    };
    let user = state
        .db
        .call(move |db| db::session_user(db, &hash, now()))
        .await?;
    user.ok_or_else(|| {
        conn.end();
        fail(
            ErrorCode::InvalidCredentials,
            "your session has ended; log in again",
        )
    })
}

async fn authenticate(
    state: &State,
    conn: &Arc<Conn>,
    attempt: impl Future<Output = Outcome<(String, User)>>,
) -> Outcome {
    if !state.auth_limiter.allow(conn.remote) {
        return Err(fail(
            ErrorCode::RateLimited,
            "too many attempts; wait a minute",
        ));
    }
    if !conn.begin_auth() {
        return Err(fail(
            ErrorCode::Conflict,
            "this connection has already logged in",
        ));
    }
    match attempt.await {
        Ok((token, user)) => {
            conn.finish_auth(state, auth::digest(&token));
            Ok(Response::Session { token, user })
        }
        Err(failure) => {
            conn.abort_auth();
            Err(failure)
        }
    }
}

fn insert_session(db: &Connection, token: &str, user_id: i64, now: i64) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO sessions(token_hash, user_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
        params![
            auth::digest(token).as_slice(),
            user_id,
            now,
            now + auth::SESSION_SECONDS
        ],
    )?;
    Ok(())
}

fn is_unique_violation(error: &rusqlite::Error) -> bool {
    matches!(error, rusqlite::Error::SqliteFailure(failure, _)
        if failure.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE)
}

fn validate_username(raw: &str) -> Outcome<String> {
    let name = raw.trim();
    let valid = (USERNAME_MIN..=USERNAME_MAX).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if valid {
        Ok(name.to_owned())
    } else {
        Err(fail(
            ErrorCode::InvalidInput,
            "usernames are 2–32 characters: letters, digits, '_', '-' or '.'",
        ))
    }
}

async fn register(
    state: &State,
    invite: String,
    username: String,
    password: String,
) -> Outcome<(String, User)> {
    let username = validate_username(&username)?;
    if !(PASSWORD_MIN..=PASSWORD_MAX).contains(&password.chars().count()) {
        return Err(fail(
            ErrorCode::InvalidInput,
            "passwords must be at least 12 characters",
        ));
    }
    let password_hash = tokio::task::spawn_blocking(move || auth::hash_password(&password))
        .await
        .expect("password hashing panicked");
    let token = auth::new_token();
    let invite_hash = auth::digest(&invite);
    let session_token = token.clone();
    let user = state
        .db
        .call(move |db| -> Outcome<User> {
            let now = now();
            let transaction = db.transaction()?;
            let role: Option<String> = transaction
                .query_row(
                    "SELECT role FROM invites WHERE code_hash = ?1 AND uses < max_uses
                     AND (expires_at IS NULL OR expires_at > ?2)",
                    params![invite_hash.as_slice(), now],
                    |row| row.get(0),
                )
                .optional()?;
            let role = role.ok_or_else(|| {
                fail(ErrorCode::InvalidCredentials, "that invite is invalid, used up, or expired")
            })?;
            let role = db::parse_role(&role)?;
            let inserted = transaction.execute(
                "INSERT INTO users(username, password_hash, role, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![username, password_hash, db::role_name(role), now],
            );
            match inserted {
                Err(error) if is_unique_violation(&error) => {
                    return Err(fail(ErrorCode::Conflict, "that username is taken"));
                }
                other => other?,
            };
            let id = transaction.last_insert_rowid();
            transaction.execute(
                "UPDATE invites SET uses = uses + 1 WHERE code_hash = ?1",
                [invite_hash.as_slice()],
            )?;
            insert_session(&transaction, &session_token, id, now)?;
            transaction.commit()?;
            Ok(User { id, username, role })
        })
        .await?;
    state.publish(Event::MemberJoined(user.clone()));
    Ok((token, user))
}

async fn login(state: &State, username: String, password: String) -> Outcome<(String, User)> {
    let found = state
        .db
        .call(move |db| {
            db.query_row(
                "SELECT id, username, role, password_hash FROM users WHERE username = ?1",
                [username.trim()],
                |row| Ok((db::user_row(row)?, row.get::<_, String>(3)?)),
            )
            .optional()
        })
        .await?;
    let too_long = password.chars().count() > PASSWORD_MAX;
    let (matched, found) = tokio::task::spawn_blocking(move || {
        let stored = found
            .as_ref()
            .map(|(_, hash)| hash.as_str())
            .filter(|_| !too_long);
        (auth::verify_password(&password, stored), found)
    })
    .await
    .expect("password verification panicked");
    let user = match (matched, found) {
        (true, Some((user, _))) => user,
        _ => {
            return Err(fail(
                ErrorCode::InvalidCredentials,
                "wrong username or password",
            ));
        }
    };
    let token = auth::new_token();
    let session_token = token.clone();
    let user_id = user.id;
    state
        .db
        .call(move |db| insert_session(db, &session_token, user_id, now()))
        .await?;
    Ok((token, user))
}

async fn resume(state: &State, token: String) -> Outcome<(String, User)> {
    let hash = auth::digest(&token);
    let user = state
        .db
        .call(move |db| -> rusqlite::Result<Option<User>> {
            let now = now();
            let user = db::session_user(db, &hash, now)?;
            if user.is_some() {
                db.execute(
                    "UPDATE sessions SET expires_at = ?2 WHERE token_hash = ?1",
                    params![hash.as_slice(), now + auth::SESSION_SECONDS],
                )?;
            }
            Ok(user)
        })
        .await?;
    let user = user.ok_or_else(|| {
        fail(
            ErrorCode::InvalidCredentials,
            "your session has ended; log in again",
        )
    })?;
    Ok((token, user))
}

async fn logout(state: &State, conn: &Conn) -> Outcome {
    let hash = conn
        .session_hash()
        .ok_or_else(|| fail(ErrorCode::Unauthenticated, "not logged in"))?;
    conn.end();
    state
        .db
        .call(move |db| {
            db.execute(
                "DELETE FROM sessions WHERE token_hash = ?1",
                [hash.as_slice()],
            )
        })
        .await?;
    let _ = state.hub.send(Arc::new(Broadcast::SessionEnded(hash)));
    Ok(Response::Ok)
}

async fn snapshot(state: &State, me: User) -> Outcome {
    let snapshot = state
        .db
        .call(move |db| -> rusqlite::Result<Snapshot> {
            let members = db
                .prepare_cached(
                    "SELECT id, username, role FROM users ORDER BY username COLLATE NOCASE",
                )?
                .query_map([], db::user_row)?
                .collect::<Result<_, _>>()?;
            let channels = db
                .prepare_cached("SELECT id, name FROM channels ORDER BY id")?
                .query_map([], db::channel_row)?
                .collect::<Result<_, _>>()?;
            Ok(Snapshot {
                server_name: db::server_name(db)?,
                me,
                members,
                channels,
            })
        })
        .await?;
    Ok(Response::Snapshot(snapshot))
}

fn normalize_channel_name(raw: &str) -> Outcome<String> {
    let name = raw
        .trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-");
    let valid = (1..=CHANNEL_NAME_MAX).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'));
    if valid {
        Ok(name)
    } else {
        Err(fail(
            ErrorCode::InvalidInput,
            "channel names are 1–32 characters: letters, digits, '-' or '_'",
        ))
    }
}

async fn create_channel(state: &State, user: User, name: String) -> Outcome {
    if !user.role.can_manage_channels() {
        return Err(fail(
            ErrorCode::Forbidden,
            "only admins can create channels",
        ));
    }
    let name = normalize_channel_name(&name)?;
    let channel = state
        .db
        .call(move |db| -> Outcome<Channel> {
            match db.execute(
                "INSERT INTO channels(name, created_at) VALUES (?1, ?2)",
                params![name, now()],
            ) {
                Err(error) if is_unique_violation(&error) => {
                    Err(fail(ErrorCode::Conflict, "a channel with that name exists"))
                }
                Err(error) => Err(error.into()),
                Ok(_) => Ok(Channel {
                    id: db.last_insert_rowid(),
                    name,
                }),
            }
        })
        .await?;
    state.publish(Event::ChannelCreated(channel.clone()));
    Ok(Response::Channel(channel))
}

fn require_channel(db: &Connection, channel: ChannelId) -> Outcome<()> {
    let exists = db
        .query_row(
            "SELECT 1 FROM channels WHERE id = ?1",
            [channel],
            |_| Ok(()),
        )
        .optional()?;
    exists.ok_or_else(|| fail(ErrorCode::NotFound, "no such channel"))
}

async fn history(state: &State, channel: ChannelId, before: Option<i64>, limit: u16) -> Outcome {
    let limit = limit.clamp(1, HISTORY_PAGE_MAX);
    let messages = state
        .db
        .call(move |db| -> Outcome<Vec<Message>> {
            require_channel(db, channel)?;
            let messages = db
                .prepare_cached(&format!(
                    "SELECT {} FROM messages WHERE channel_id = ?1 AND (?2 IS NULL OR id < ?2)
                     ORDER BY id DESC LIMIT ?3",
                    db::MESSAGE_COLUMNS
                ))?
                .query_map(params![channel, before, limit], db::message_row)?
                .collect::<Result<_, _>>()?;
            Ok(messages)
        })
        .await?;
    Ok(Response::Messages(messages))
}

async fn send_message(state: &State, user: User, channel: ChannelId, body: String) -> Outcome {
    if body.trim().is_empty() {
        return Err(fail(ErrorCode::InvalidInput, "message is empty"));
    }
    if body.chars().count() > MESSAGE_MAX_CHARS {
        return Err(fail(
            ErrorCode::InvalidInput,
            "message is longer than 4000 characters",
        ));
    }
    if body
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(fail(
            ErrorCode::InvalidInput,
            "message contains control characters",
        ));
    }
    let message = state
        .db
        .call(move |db| -> Outcome<Message> {
            require_channel(db, channel)?;
            let created_at = now();
            db.execute(
                "INSERT INTO messages(channel_id, author_id, body, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![channel, user.id, body, created_at],
            )?;
            Ok(Message {
                id: db.last_insert_rowid(),
                channel,
                author: Some(user.id),
                body,
                created_at,
                edited_at: None,
            })
        })
        .await?;
    state.publish(Event::MessageCreated(message.clone()));
    Ok(Response::Message(message))
}

async fn create_invite(state: &State, user: User, max_uses: u32, ttl_secs: u64) -> Outcome {
    if !user.role.can_invite() {
        return Err(fail(ErrorCode::Forbidden, "only admins can create invites"));
    }
    if !(1..=INVITE_MAX_USES).contains(&max_uses)
        || !(INVITE_TTL_MIN_SECS..=INVITE_TTL_MAX_SECS).contains(&ttl_secs)
    {
        return Err(fail(
            ErrorCode::InvalidInput,
            "invites allow 1–100 uses and last 5 minutes to 30 days",
        ));
    }
    let code = auth::random_code();
    let code_hash = auth::digest(&code);
    let expires_at = state
        .db
        .call(move |db| -> rusqlite::Result<i64> {
            let now = now();
            let expires_at = now + ttl_secs as i64;
            db.execute(
                "INSERT INTO invites(code_hash, role, created_by, created_at, expires_at, max_uses)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    code_hash.as_slice(),
                    db::role_name(Role::Member),
                    user.id,
                    now,
                    expires_at,
                    max_uses
                ],
            )?;
            Ok(expires_at)
        })
        .await?;
    Ok(Response::Invite { code, expires_at })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_names_are_normalized() {
        assert_eq!(
            normalize_channel_name("  Game Night ").ok(),
            Some("game-night".into())
        );
        assert!(normalize_channel_name("").is_err());
        assert!(normalize_channel_name("no/slashes").is_err());
        assert!(normalize_channel_name(&"x".repeat(33)).is_err());
    }

    #[test]
    fn usernames_are_validated() {
        assert_eq!(validate_username(" ann.e_2 ").ok(), Some("ann.e_2".into()));
        assert!(validate_username("a").is_err());
        assert!(validate_username("has space").is_err());
        assert!(validate_username("émile").is_err());
    }
}
