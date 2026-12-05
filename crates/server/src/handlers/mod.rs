//! Request handling: validation, authorization, and persistence.

mod account;
mod calls;
mod channels;
mod media;
mod members;
mod messages;
mod server;

use std::path::PathBuf;
use std::sync::Arc;

use campfire_proto::validate::Invalid;
use campfire_proto::{ApiError, Channel, ChannelId, ErrorCode, Request, Response, User, UserId};
use rusqlite::Connection;

use crate::connection::Conn;
use crate::{State, db, now};

pub(crate) use server::apply_server_changes;

pub(crate) enum Failure {
    Api(ApiError),
    Internal(anyhow::Error),
}

impl From<ApiError> for Failure {
    fn from(error: ApiError) -> Self {
        Failure::Api(error)
    }
}

impl From<Invalid> for Failure {
    fn from(error: Invalid) -> Self {
        Failure::Api(ApiError::new(ErrorCode::InvalidInput, error.0))
    }
}

impl From<rusqlite::Error> for Failure {
    fn from(error: rusqlite::Error) -> Self {
        Failure::Internal(error.into())
    }
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Self {
        Failure::Internal(error.into())
    }
}

impl Failure {
    pub(crate) fn into_api(self) -> ApiError {
        match self {
            Failure::Api(error) => error,
            Failure::Internal(error) => {
                tracing::error!("request failed: {error:#}");
                ApiError::new(ErrorCode::Internal, "internal server error")
            }
        }
    }
}

pub(crate) fn fail(code: ErrorCode, message: impl Into<String>) -> Failure {
    Failure::Api(ApiError::new(code, message))
}

type Outcome<T = Response> = Result<T, Failure>;

/// Bytes that follow a response on its stream.
pub(crate) enum Payload {
    Bytes(Vec<u8>),
    File(PathBuf),
}

pub(crate) struct Reply {
    pub response: Response,
    pub payload: Option<Payload>,
}

impl From<Response> for Reply {
    fn from(response: Response) -> Self {
        Reply {
            response,
            payload: None,
        }
    }
}

pub(crate) async fn dispatch(
    state: &State,
    conn: &Arc<Conn>,
    request: Request,
    upload: Option<Vec<u8>>,
) -> Reply {
    run(state, conn, request, upload)
        .await
        .unwrap_or_else(|failure| Response::Error(failure.into_api()).into())
}

async fn run(
    state: &State,
    conn: &Arc<Conn>,
    request: Request,
    upload: Option<Vec<u8>>,
) -> Outcome<Reply> {
    use Request as R;
    let response = match request {
        R::Register {
            invite,
            username,
            password,
            device,
        } => {
            let attempt = account::register(state, invite, username, password, device);
            account::authenticate(state, conn, &state.auth_limiter, attempt).await?
        }
        R::Login {
            username,
            password,
            device,
        } => {
            let attempt = account::login(state, username, password, device);
            account::authenticate(state, conn, &state.auth_limiter, attempt).await?
        }
        R::Resume { token } => {
            let attempt = account::resume(state, token);
            account::authenticate(state, conn, &state.resume_limiter, attempt).await?
        }
        R::Logout => account::logout(state, conn).await?,
        other => {
            let user = authed(state, conn).await?;
            return authed_request(state, conn, user, other, upload).await;
        }
    };
    Ok(response.into())
}

async fn authed_request(
    state: &State,
    conn: &Arc<Conn>,
    user: User,
    request: Request,
    upload: Option<Vec<u8>>,
) -> Outcome<Reply> {
    use Request as R;
    let session = conn.session_hash().unwrap_or_default();
    let response = match request {
        R::Register { .. } | R::Login { .. } | R::Resume { .. } | R::Logout => {
            unreachable!("handled before authentication")
        }
        R::Snapshot => server::snapshot(state, user).await?,
        R::UpdateServer { changes } => server::update_server(state, user, changes).await?,

        R::CreateChannel { name, voice } => channels::create(state, user, name, voice).await?,
        R::UpdateChannel { channel, changes } => {
            channels::update(state, user, channel, changes).await?
        }
        R::DeleteChannel { channel } => channels::delete(state, user, channel).await?,
        R::OpenDirect { members } => channels::open_direct(state, user, members).await?,
        R::LeaveDirect { channel } => channels::leave_direct(state, user, channel).await?,

        R::History {
            channel,
            before,
            limit,
        } => messages::history(state, user, channel, before, limit).await?,
        R::SendMessage {
            channel,
            body,
            reply_to,
            attachments,
        } => messages::send(state, user, channel, body, reply_to, attachments).await?,
        R::EditMessage { message, body } => messages::edit(state, user, message, body).await?,
        R::DeleteMessage { message } => messages::delete(state, user, message).await?,
        R::React {
            message,
            emoji,
            add,
        } => messages::react(state, user, message, emoji, add).await?,
        R::Typing { channel } => messages::typing(state, user, channel).await?,
        R::MarkRead { channel, message } => {
            messages::mark_read(state, user, channel, message).await?
        }
        R::Search {
            query,
            channel,
            before,
        } => messages::search(state, user, query, channel, before).await?,

        R::SetRole { user: target, role } => members::set_role(state, user, target, role).await?,
        R::RemoveMember { user: target, ban } => members::remove(state, user, target, ban).await?,
        R::Unban { user: target } => members::unban(state, user, target).await?,
        R::CreateInvite { max_uses, ttl_secs } => {
            members::create_invite(state, user, max_uses, ttl_secs).await?
        }
        R::ListInvites => members::list_invites(state, user).await?,
        R::RevokeInvite { id } => members::revoke_invite(state, user, id).await?,

        R::ChangePassword { current, new } => {
            account::change_password(state, user, session, current, new).await?
        }
        R::ListSessions => account::list_sessions(state, user, session).await?,
        R::RevokeSession { id } => account::revoke_session(state, conn, user, id).await?,
        R::SetNotify { channel, mode } => account::set_notify(state, user, channel, mode).await?,
        R::ExportAccount => return account::export(state, user).await,
        R::DeletionPlan => account::deletion_plan(state, user).await?,
        R::DeleteAccount { password } => account::delete(state, conn, user, password).await?,

        R::Upload { name, .. } => {
            let bytes = upload.ok_or_else(|| fail(ErrorCode::InvalidInput, "no file sent"))?;
            media::upload(state, user, name, bytes).await?
        }
        R::Download { media, thumbnail } => {
            return media::download(state, user, media, thumbnail).await;
        }
        R::JoinCall {
            channel,
            public_key,
        } => calls::join(state, conn, user, channel, public_key).await?,
        R::LeaveCall => calls::leave(state, conn)?,
        R::CallState {
            muted,
            deafened,
            sharing_screen,
        } => calls::set_state(state, conn, muted, deafened, sharing_screen)?,
        R::ShareKeys { keys } => calls::share_keys(state, conn, keys)?,
        R::WatchScreen { slot } => calls::watch(state, conn, slot)?,
        R::CallCode { round, step } => calls::code(state, conn, round, step)?,
        R::SearchGifs { query } => media::search_gifs(state, query).await?,
        R::AddGif { media, tags } => media::add_gif(state, user, media, tags).await?,
        R::RemoveGif { id } => media::remove_gif(state, user, id).await?,
    };
    Ok(response.into())
}

/// The connection's user, re-read from the database on every request so a
/// revoked session, a changed role, or a removal takes effect immediately.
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

/// A channel `reader` may read. Channels they cannot see look missing.
fn readable(db: &Connection, channel: ChannelId, reader: UserId) -> Outcome<Channel> {
    match db::channel(db, channel)? {
        Some(channel) if db::can_read(&channel, reader) => Ok(channel),
        _ => Err(fail(ErrorCode::NotFound, "no such channel")),
    }
}

/// A readable channel that holds messages (not a voice channel).
fn with_messages(db: &Connection, channel: ChannelId, reader: UserId) -> Outcome<Channel> {
    let channel = readable(db, channel, reader)?;
    if channel.kind == campfire_proto::ChannelKind::Voice {
        return Err(fail(
            ErrorCode::InvalidInput,
            "voice channels have no messages",
        ));
    }
    Ok(channel)
}

fn is_unique_violation(error: &rusqlite::Error) -> bool {
    matches!(error, rusqlite::Error::SqliteFailure(failure, _)
        if failure.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE)
}

/// Refuse a member who makes changes faster than any person would.
fn pace(limiter: &crate::auth::RateLimiter<UserId>, user: UserId) -> Outcome<()> {
    if limiter.allow(user) {
        Ok(())
    } else {
        Err(fail(
            ErrorCode::RateLimited,
            "you're doing that very fast; wait a few seconds",
        ))
    }
}

/// Run CPU-heavy work off the async threads.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work)
        .await
        .expect("blocking work panicked")
}

/// Hash or check a password off the async threads, a few at a time however
/// many arrive at once.
async fn hashing<T: Send + 'static>(
    state: &State,
    work: impl FnOnce() -> T + Send + 'static,
) -> Outcome<T> {
    let _permit = state
        .password_jobs
        .acquire()
        .await
        .map_err(|error| Failure::Internal(error.into()))?;
    Ok(blocking(work).await)
}
