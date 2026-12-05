//! Registering, logging in, sessions, passwords, notification choices,
//! export, and deleting an account.

use std::sync::Arc;

use campfire_proto::{
    ChannelId, DeletionPlan, ErrorCode, Event, GifId, MediaId, MemberStatus, NotifyMode,
    PASSWORD_MAX, Response, Role, SessionInfo, User, UserId, close, validate,
};
use rusqlite::{OptionalExtension, params};

use super::{Failure, Outcome, Payload, Reply, fail, hashing, is_unique_violation};
use crate::connection::Conn;
use crate::{Audience, SessionTarget, State, auth, db, now};

pub(super) async fn authenticate(
    state: &State,
    conn: &Arc<Conn>,
    limiter: &auth::RateLimiter<std::net::IpAddr>,
    attempt: impl Future<Output = Outcome<(String, User)>>,
) -> Outcome {
    if !limiter.allow(conn.address) {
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
            let hash = auth::digest(&token);
            if !conn.finish_auth(hash, user.id) {
                return Err(fail(ErrorCode::Unauthenticated, "the connection closed"));
            }
            // A removal, ban, or logout between saving the session and the
            // line above could not find this connection to close it.
            let current = state
                .db
                .call(move |db| db::session_user(db, &hash, now()))
                .await;
            if let Ok(None) = current {
                conn.end();
                conn.connection.close(
                    quinn::VarInt::from_u32(close::SESSION_ENDED),
                    b"session ended",
                );
                return Err(fail(
                    ErrorCode::InvalidCredentials,
                    "your session has ended; log in again",
                ));
            }
            Ok(Response::Session { token, user })
        }
        Err(failure) => {
            conn.abort_auth();
            Err(failure)
        }
    }
}

fn status_refusal(status: MemberStatus) -> Option<Failure> {
    match status {
        MemberStatus::Active => None,
        MemberStatus::Removed => Some(fail(
            ErrorCode::Forbidden,
            "You were removed from this server. Ask a member for a new invite to come back.",
        )),
        MemberStatus::Banned => Some(fail(
            ErrorCode::Forbidden,
            "You are banned from this server.",
        )),
    }
}

struct Account {
    user: User,
    password_hash: String,
}

fn find_account(db: &rusqlite::Connection, username: &str) -> rusqlite::Result<Option<Account>> {
    db.query_row(
        &format!(
            "SELECT {}, password_hash FROM users WHERE username = ?1",
            db::USER_COLUMNS
        ),
        [username.trim()],
        |row| {
            Ok(Account {
                user: db::user_row(row)?,
                password_hash: row.get(5)?,
            })
        },
    )
    .optional()
}

/// The role a usable invite grants, if the invite is usable.
fn invite_role(
    db: &rusqlite::Connection,
    invite_hash: &[u8; 32],
    now: i64,
) -> rusqlite::Result<Option<String>> {
    db.query_row(
        "SELECT role FROM invites WHERE code_hash = ?1 AND uses < max_uses
         AND (expires_at IS NULL OR expires_at > ?2)",
        params![invite_hash.as_slice(), now],
        |row| row.get(0),
    )
    .optional()
}

fn unusable_invite() -> Failure {
    fail(
        ErrorCode::InvalidCredentials,
        "that invite is invalid, used up, or expired",
    )
}

pub(super) async fn register(
    state: &State,
    invite: String,
    username: String,
    password: String,
    device: String,
) -> Outcome<(String, User)> {
    let username = validate::username(&username)?;
    validate::password(&password)?;
    // The invite comes first: without a usable one, nobody learns anything
    // about existing accounts, and no password is hashed.
    let invite_hash = auth::digest(&invite);
    state
        .db
        .call(move |db| invite_role(db, &invite_hash, now()))
        .await?
        .ok_or_else(unusable_invite)?;
    let lookup = username.clone();
    let existing = state.db.call(move |db| find_account(db, &lookup)).await?;

    // A removed member comes back with their old account by proving it is
    // theirs; anyone else needs a username nobody has. Like a login, only
    // the right password learns that an account is banned.
    let rejoining = match existing {
        Some(account) => {
            let stored = account.password_hash;
            let candidate = password.clone();
            let theirs = account.user.status != MemberStatus::Active
                && hashing(state, move || {
                    auth::verify_password(&candidate, Some(&stored))
                })
                .await?;
            if !theirs {
                return Err(fail(ErrorCode::Conflict, "that username is taken"));
            }
            if account.user.status == MemberStatus::Banned {
                return Err(fail(
                    ErrorCode::Forbidden,
                    "You are banned from this server.",
                ));
            }
            Some(account.user.id)
        }
        None => None,
    };
    let password_hash = match rejoining {
        Some(_) => None,
        None => Some(hashing(state, move || auth::hash_password(&password)).await?),
    };

    let token = auth::new_token();
    let session_token = token.clone();
    let label = validate::device_label(&device);
    let user = state
        .db
        .call(move |db| -> Outcome<User> {
            let now = now();
            let transaction = db.transaction()?;
            // Checked again: it may have been used up in the meantime.
            let role = invite_role(&transaction, &invite_hash, now)?.ok_or_else(unusable_invite)?;
            let role = db::parse_role(&role)?;
            let id = match rejoining {
                Some(id) => {
                    let reactivated = transaction.execute(
                        "UPDATE users SET status = 'active', role = ?2 WHERE id = ?1 AND status = 'removed'",
                        params![id, db::role_name(role)],
                    )?;
                    // Banned or deleted since the password was checked.
                    if reactivated == 0 {
                        return Err(fail(
                            ErrorCode::Conflict,
                            "your account changed while you were joining; try again",
                        ));
                    }
                    id
                }
                None => {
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
                    // A newcomer starts with everything so far marked read.
                    transaction.execute(
                        "INSERT INTO channel_reads(user_id, channel_id, last_read)
                         SELECT ?1, c.id, coalesce((SELECT max(id) FROM messages WHERE channel_id = c.id), 0)
                         FROM channels c WHERE c.kind = 'text'",
                        [id],
                    )?;
                    id
                }
            };
            transaction.execute(
                "UPDATE invites SET uses = uses + 1 WHERE code_hash = ?1",
                [invite_hash.as_slice()],
            )?;
            db::insert_session(&transaction, &session_token, id, &label, now)?;
            let user = db::user(&transaction, id)?.ok_or_else(|| fail(ErrorCode::Internal, "lost"))?;
            transaction.commit()?;
            Ok(user)
        })
        .await?;
    if user.role == Role::Owner && rejoining.is_none() {
        tracing::info!("the owner account was created; the owner link no longer works");
    }
    state.publish(if rejoining.is_some() {
        Event::MemberUpdated(user.clone())
    } else {
        Event::MemberJoined(user.clone())
    });
    Ok((token, user))
}

pub(super) async fn login(
    state: &State,
    username: String,
    password: String,
    device: String,
) -> Outcome<(String, User)> {
    let found = state.db.call(move |db| find_account(db, &username)).await?;
    let too_long = password.chars().count() > PASSWORD_MAX;
    let (matched, found) = hashing(state, move || {
        let stored = found
            .as_ref()
            .map(|account| account.password_hash.as_str())
            .filter(|_| !too_long);
        (auth::verify_password(&password, stored), found)
    })
    .await?;
    let user = match (matched, found) {
        (true, Some(account)) => account.user,
        _ => {
            return Err(fail(
                ErrorCode::InvalidCredentials,
                "wrong username or password",
            ));
        }
    };
    // Only someone who knows the password learns the account's status.
    if let Some(refusal) = status_refusal(user.status) {
        return Err(refusal);
    }
    let token = auth::new_token();
    let session_token = token.clone();
    let user_id = user.id;
    let label = validate::device_label(&device);
    state
        .db
        .call(move |db| db::insert_session(db, &session_token, user_id, &label, now()))
        .await?;
    Ok((token, user))
}

pub(super) async fn resume(state: &State, token: String) -> Outcome<(String, User)> {
    let hash = auth::digest(&token);
    let user = state
        .db
        .call(move |db| -> rusqlite::Result<Option<User>> {
            let now = now();
            let user = db::session_user(db, &hash, now)?;
            if user.is_some() {
                db.execute(
                    "UPDATE sessions SET expires_at = ?2, last_used = ?3 WHERE token_hash = ?1",
                    params![hash.as_slice(), now + auth::SESSION_SECONDS, now],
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

pub(super) async fn logout(state: &State, conn: &Conn) -> Outcome {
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
    state.end_sessions(SessionTarget::One(hash), close::SESSION_ENDED);
    Ok(Response::Ok)
}

/// Check the member's own password, at a pace that rules out guessing it
/// with a stolen session.
async fn check_password(state: &State, user: UserId, password: String) -> Outcome<()> {
    if !state.password_limiter.allow(user) {
        return Err(fail(
            ErrorCode::RateLimited,
            "too many password attempts; wait a few minutes and try again",
        ));
    }
    let stored: String = state
        .db
        .call(move |db| {
            db.query_row(
                "SELECT password_hash FROM users WHERE id = ?1",
                [user],
                |row| row.get(0),
            )
        })
        .await?;
    let too_long = password.chars().count() > PASSWORD_MAX;
    let matched = hashing(state, move || {
        !too_long && auth::verify_password(&password, Some(&stored))
    })
    .await?;
    if matched {
        Ok(())
    } else {
        Err(fail(
            ErrorCode::InvalidCredentials,
            "that password isn't right",
        ))
    }
}

pub(super) async fn change_password(
    state: &State,
    user: User,
    session: [u8; 32],
    current: String,
    new: String,
) -> Outcome {
    validate::password(&new)?;
    check_password(state, user.id, current).await?;
    let hash = hashing(state, move || auth::hash_password(&new)).await?;
    state
        .db
        .call(move |db| -> rusqlite::Result<()> {
            let transaction = db.transaction()?;
            transaction.execute(
                "UPDATE users SET password_hash = ?2 WHERE id = ?1",
                params![user.id, hash],
            )?;
            transaction.execute(
                "DELETE FROM sessions WHERE user_id = ?1 AND token_hash != ?2",
                params![user.id, session.as_slice()],
            )?;
            transaction.commit()
        })
        .await?;
    state.end_sessions(
        SessionTarget::User {
            user: user.id,
            except: Some(session),
        },
        close::SESSION_ENDED,
    );
    Ok(Response::Ok)
}

pub(super) async fn list_sessions(state: &State, user: User, session: [u8; 32]) -> Outcome {
    let sessions = state
        .db
        .call(move |db| -> rusqlite::Result<Vec<SessionInfo>> {
            db.prepare(
                "SELECT id, label, created_at, last_used, token_hash = ?2 FROM sessions
                 WHERE user_id = ?1 AND expires_at > ?3 ORDER BY last_used DESC",
            )?
            .query_map(params![user.id, session.as_slice(), now()], |row| {
                Ok(SessionInfo {
                    id: row.get(0)?,
                    label: row.get(1)?,
                    created_at: row.get(2)?,
                    last_used: row.get(3)?,
                    current: row.get(4)?,
                })
            })?
            .collect()
        })
        .await?;
    Ok(Response::Sessions(sessions))
}

pub(super) async fn revoke_session(state: &State, conn: &Conn, user: User, id: i64) -> Outcome {
    let hash: Option<Vec<u8>> = state
        .db
        .call(move |db| -> rusqlite::Result<Option<Vec<u8>>> {
            let hash = db
                .query_row(
                    "SELECT token_hash FROM sessions WHERE id = ?1 AND user_id = ?2",
                    params![id, user.id],
                    |row| row.get(0),
                )
                .optional()?;
            db.execute(
                "DELETE FROM sessions WHERE id = ?1 AND user_id = ?2",
                params![id, user.id],
            )?;
            Ok(hash)
        })
        .await?;
    let hash: [u8; 32] = hash
        .and_then(|hash| hash.try_into().ok())
        .ok_or_else(|| fail(ErrorCode::NotFound, "no such session"))?;
    if conn.session_hash() == Some(hash) {
        conn.end();
    }
    state.end_sessions(SessionTarget::One(hash), close::SESSION_ENDED);
    Ok(Response::Ok)
}

pub(super) async fn set_notify(
    state: &State,
    user: User,
    channel: Option<ChannelId>,
    mode: Option<NotifyMode>,
) -> Outcome {
    state
        .db
        .call(move |db| -> Outcome<()> {
            match channel {
                None => {
                    let mode = mode.ok_or_else(|| {
                        fail(
                            ErrorCode::InvalidInput,
                            "choose a default notification mode",
                        )
                    })?;
                    db.execute(
                        "UPDATE users SET notify = ?2 WHERE id = ?1",
                        params![user.id, db::notify_name(mode)],
                    )?;
                }
                Some(channel) => {
                    super::readable(db, channel, user.id)?;
                    db.execute(
                        "INSERT INTO channel_reads(user_id, channel_id, notify) VALUES (?1, ?2, ?3)
                         ON CONFLICT(user_id, channel_id) DO UPDATE SET notify = excluded.notify",
                        params![user.id, channel, mode.map(db::notify_name)],
                    )?;
                }
            }
            Ok(())
        })
        .await?;
    if state.read_limiter.allow(user.id) {
        state.publish_to(
            Audience::Users(vec![user.id]),
            Event::NotifyChanged { channel, mode },
        );
    }
    Ok(Response::Ok)
}

/// Everything stored about the account, as JSON.
pub(super) async fn export(state: &State, user: User) -> Outcome<Reply> {
    let json = state
        .db
        .call(move |db| -> rusqlite::Result<serde_json::Value> {
            use serde_json::json;
            let sessions: Vec<serde_json::Value> = db
                .prepare(
                    "SELECT label, created_at, last_used, expires_at FROM sessions WHERE user_id = ?1",
                )?
                .query_map([user.id], |row| {
                    Ok(json!({
                        "device": row.get::<_, String>(0)?,
                        "created_at": row.get::<_, i64>(1)?,
                        "last_used": row.get::<_, i64>(2)?,
                        "expires_at": row.get::<_, i64>(3)?,
                    }))
                })?
                .collect::<Result<_, _>>()?;
            let messages: Vec<serde_json::Value> = db
                .prepare(
                    "SELECT m.id, c.kind, c.name, m.body, m.created_at, m.edited_at, m.reply_to,
                            (SELECT group_concat(md.name, '\n') FROM attachments a
                             JOIN media md ON md.id = a.media_id WHERE a.message_id = m.id)
                     FROM messages m JOIN channels c ON c.id = m.channel_id
                     WHERE m.author_id = ?1 ORDER BY m.id",
                )?
                .query_map([user.id], |row| {
                    Ok(json!({
                        "id": row.get::<_, i64>(0)?,
                        "channel_kind": row.get::<_, String>(1)?,
                        "channel": row.get::<_, String>(2)?,
                        "body": row.get::<_, String>(3)?,
                        "created_at": row.get::<_, i64>(4)?,
                        "edited_at": row.get::<_, Option<i64>>(5)?,
                        "reply_to": row.get::<_, Option<i64>>(6)?,
                        "images": row.get::<_, Option<String>>(7)?
                            .map(|names| names.split('\n').map(str::to_owned).collect::<Vec<_>>())
                            .unwrap_or_default(),
                    }))
                })?
                .collect::<Result<_, _>>()?;
            let reactions: Vec<serde_json::Value> = db
                .prepare("SELECT message_id, emoji, created_at FROM reactions WHERE user_id = ?1")?
                .query_map([user.id], |row| {
                    Ok(json!({
                        "message": row.get::<_, i64>(0)?,
                        "emoji": row.get::<_, String>(1)?,
                        "created_at": row.get::<_, i64>(2)?,
                    }))
                })?
                .collect::<Result<_, _>>()?;
            let uploads: Vec<serde_json::Value> = db
                .prepare(
                    "SELECT name, mime, size, width, height, created_at FROM media WHERE uploader_id = ?1",
                )?
                .query_map([user.id], |row| {
                    Ok(json!({
                        "name": row.get::<_, String>(0)?,
                        "type": row.get::<_, String>(1)?,
                        "bytes": row.get::<_, i64>(2)?,
                        "width": row.get::<_, i64>(3)?,
                        "height": row.get::<_, i64>(4)?,
                        "created_at": row.get::<_, i64>(5)?,
                    }))
                })?
                .collect::<Result<_, _>>()?;
            let reads: Vec<serde_json::Value> = db
                .prepare(
                    "SELECT c.name, c.kind, r.last_read, r.notify FROM channel_reads r
                     JOIN channels c ON c.id = r.channel_id WHERE r.user_id = ?1",
                )?
                .query_map([user.id], |row| {
                    Ok(json!({
                        "channel": row.get::<_, String>(0)?,
                        "channel_kind": row.get::<_, String>(1)?,
                        "last_read_message": row.get::<_, i64>(2)?,
                        "notifications": row.get::<_, Option<String>>(3)?,
                    }))
                })?
                .collect::<Result<_, _>>()?;
            let notify: String =
                db.query_row("SELECT notify FROM users WHERE id = ?1", [user.id], |row| {
                    row.get(0)
                })?;
            Ok(json!({
                "format": "campfire-account-export/1",
                "exported_at": now(),
                "server": db::server_info(db)?.name,
                "account": {
                    "username": user.username,
                    "role": db::role_name(user.role),
                    "joined_at": user.joined_at,
                    "default_notifications": notify,
                },
                "sessions": sessions,
                "messages": messages,
                "reactions": reactions,
                "uploads": uploads,
                "channels": reads,
            }))
        })
        .await?;
    let bytes =
        serde_json::to_vec_pretty(&json).map_err(|error| Failure::Internal(error.into()))?;
    Ok(Reply {
        response: Response::Payload {
            size: bytes.len() as u64,
            mime: "application/json".into(),
        },
        payload: Some(Payload::Bytes(bytes)),
    })
}

/// The member who would become owner: highest role, then longest here.
fn successor(db: &rusqlite::Connection, owner: UserId) -> rusqlite::Result<Option<UserId>> {
    db.query_row(
        "SELECT id FROM users WHERE id != ?1 AND status = 'active'
         ORDER BY CASE role WHEN 'admin' THEN 0 WHEN 'moderator' THEN 1 ELSE 2 END, id LIMIT 1",
        [owner],
        |row| row.get(0),
    )
    .optional()
}

fn plan(db: &rusqlite::Connection, user: &User) -> rusqlite::Result<DeletionPlan> {
    let count =
        |sql: &str| -> rusqlite::Result<u64> { db.query_row(sql, [user.id], |row| row.get(0)) };
    Ok(DeletionPlan {
        messages: count("SELECT count(*) FROM messages WHERE author_id = ?1")?,
        uploads: count("SELECT count(*) FROM media WHERE uploader_id = ?1")?,
        new_owner: if user.role == Role::Owner {
            successor(db, user.id)?
        } else {
            None
        },
    })
}

pub(super) async fn deletion_plan(state: &State, user: User) -> Outcome {
    let plan = state.db.call(move |db| plan(db, &user)).await?;
    Ok(Response::DeletionPlan(plan))
}

/// Erase the account and what it published: messages, reactions, uploads,
/// and GIFs it added. Ownership passes to the plan's successor. Other
/// people's images stay wherever else they are used, and the GIF library
/// keeps what others added.
pub(super) async fn delete(state: &State, conn: &Conn, user: User, password: String) -> Outcome {
    check_password(state, user.id, password).await?;
    let (successor, removed_media, removed_gifs, emptied) = state
        .db
        .call(move |db| -> rusqlite::Result<_> {
            let transaction = db.transaction()?;
            let successor = if user.role == Role::Owner {
                successor(&transaction, user.id)?
            } else {
                None
            };
            if let Some(next) = successor {
                transaction.execute("UPDATE users SET role = 'owner' WHERE id = ?1", [next])?;
            }
            // Their own uploads are erased everywhere, library included;
            // anything else only loses their messages and library entries,
            // and is deleted below only if nothing else uses it.
            const OWN_MEDIA: &str = "SELECT id FROM media WHERE uploader_id = ?1";
            let gifs: Vec<(GifId, MediaId)> = transaction
                .prepare(&format!(
                    "SELECT id, media_id FROM gifs WHERE added_by = ?1 OR media_id IN ({OWN_MEDIA})"
                ))?
                .query_map([user.id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<_, _>>()?;
            let mut candidates: Vec<MediaId> = transaction
                .prepare(OWN_MEDIA)?
                .query_map([user.id], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            candidates.extend(gifs.iter().map(|(_, media)| *media));
            candidates.extend(db::attached_media(
                &transaction,
                "SELECT id FROM messages WHERE author_id = ?1",
                [user.id],
            )?);
            transaction.execute(
                &format!("DELETE FROM gifs WHERE added_by = ?1 OR media_id IN ({OWN_MEDIA})"),
                [user.id],
            )?;
            transaction.execute(
                &format!("DELETE FROM attachments WHERE media_id IN ({OWN_MEDIA})"),
                [user.id],
            )?;
            transaction.execute("DELETE FROM messages WHERE author_id = ?1", [user.id])?;

            // A conversation with one person left in it is over, along with
            // its messages and images.
            let direct: Vec<ChannelId> = transaction
                .prepare("SELECT channel_id FROM channel_members WHERE user_id = ?1")?
                .query_map([user.id], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            let mut emptied = Vec::new();
            for channel in direct {
                let others: Vec<UserId> = transaction
                    .prepare(
                        "SELECT user_id FROM channel_members WHERE channel_id = ?1 AND user_id != ?2",
                    )?
                    .query_map(params![channel, user.id], |row| row.get(0))?
                    .collect::<Result<_, _>>()?;
                if others.len() < 2 {
                    candidates.extend(db::attached_media(
                        &transaction,
                        "SELECT id FROM messages WHERE channel_id = ?1",
                        [channel],
                    )?);
                    transaction.execute("DELETE FROM channels WHERE id = ?1", [channel])?;
                    emptied.push((channel, others));
                }
            }
            transaction.execute("DELETE FROM users WHERE id = ?1", [user.id])?;
            candidates.sort_unstable();
            candidates.dedup();
            let removed = db::delete_unreferenced_media(&transaction, &candidates)?;
            transaction.commit()?;
            let gifs: Vec<GifId> = gifs.into_iter().map(|(gif, _)| gif).collect();
            Ok((successor, removed, gifs, emptied))
        })
        .await?;
    state.remove_media_files(removed_media).await;
    // This connection stays open long enough to receive the answer.
    conn.end();
    state.end_sessions(
        SessionTarget::User {
            user: user.id,
            except: None,
        },
        close::ACCOUNT_DELETED,
    );
    for gif in removed_gifs {
        state.publish(Event::GifRemoved(gif));
    }
    for (channel, others) in emptied {
        // Anyone still in a call there is dropped from it.
        state.calls.end(channel);
        state.publish_to(Audience::Users(others), Event::ChannelDeleted(channel));
    }
    state.publish(Event::MemberDeleted(user.id));
    if let Some(next) = successor
        && let Some(next) = state.db.call(move |db| db::user(db, next)).await?
    {
        state.publish(Event::MemberUpdated(next));
    }
    Ok(Response::Ok)
}
