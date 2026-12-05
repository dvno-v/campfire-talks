//! One QUIC connection: request streams in, one event stream out.

use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use campfire_proto::{
    ApiError, ErrorCode, Event, MAX_MESSAGE_BYTES, Request, Response, UPLOAD_MAX_BYTES, UserId,
    close, read_frame, write_frame,
};
use quinn::VarInt;
use tokio::sync::broadcast::{self, error::RecvError};

use crate::handlers::{Payload, Reply};
use crate::{Broadcast, SessionTarget, State, handlers};

/// How long a fresh connection may stay open without logging in.
const AUTH_DEADLINE: Duration = Duration::from_secs(30);

enum Phase {
    Fresh,
    Authenticating,
    Authed {
        session_hash: [u8; 32],
        user: UserId,
    },
    Ended,
}

pub(crate) struct Conn {
    state: Arc<State>,
    /// Unique among this server's connections.
    pub id: u64,
    pub connection: quinn::Connection,
    pub remote: IpAddr,
    phase: Mutex<Phase>,
}

impl Conn {
    fn phase(&self) -> MutexGuard<'_, Phase> {
        self.phase
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Claim the connection for one authentication attempt.
    pub fn begin_auth(&self) -> bool {
        let mut phase = self.phase();
        if matches!(*phase, Phase::Fresh) {
            *phase = Phase::Authenticating;
            true
        } else {
            false
        }
    }

    pub fn abort_auth(&self) {
        let mut phase = self.phase();
        if matches!(*phase, Phase::Authenticating) {
            *phase = Phase::Fresh;
        }
    }

    /// Bind the connection to a session and start pushing events. The
    /// subscription is taken before this returns, so nothing published after
    /// the client receives its session is missed.
    ///
    /// Presence is announced before subscribing: the connection's own snapshot
    /// already lists it as online, so it gets no event about itself.
    pub fn finish_auth(self: &Arc<Self>, session_hash: [u8; 32], user: UserId) {
        *self.phase() = Phase::Authed { session_hash, user };
        self.state.came_online(user);
        tokio::spawn(pump_events(
            self.clone(),
            self.state.hub.subscribe(),
            session_hash,
        ));
        tokio::spawn(forward_media(self.clone()));
    }

    pub fn session_hash(&self) -> Option<[u8; 32]> {
        match *self.phase() {
            Phase::Authed { session_hash, .. } => Some(session_hash),
            _ => None,
        }
    }

    fn user(&self) -> Option<UserId> {
        match *self.phase() {
            Phase::Authed { user, .. } => Some(user),
            _ => None,
        }
    }

    /// Stop treating this connection as logged in. It cannot log in again.
    pub fn end(&self) {
        let previous = std::mem::replace(&mut *self.phase(), Phase::Ended);
        if let Phase::Authed { user, .. } = previous {
            if let Some(changed) = self.state.calls.leave(self.id) {
                self.state.call_changed(changed);
            }
            self.state.went_offline(user);
        }
    }

    fn is_fresh(&self) -> bool {
        matches!(*self.phase(), Phase::Fresh | Phase::Authenticating)
    }
}

pub(crate) async fn serve(state: Arc<State>, connection: quinn::Connection) {
    let conn = Arc::new(Conn {
        id: state.connection_id(),
        state: state.clone(),
        remote: connection.remote_address().ip().to_canonical(),
        connection: connection.clone(),
        phase: Mutex::new(Phase::Fresh),
    });
    let watchdog = {
        let conn = conn.clone();
        tokio::spawn(async move {
            tokio::time::sleep(AUTH_DEADLINE).await;
            if conn.is_fresh() {
                conn.connection
                    .close(VarInt::from_u32(close::AUTH_TIMEOUT), b"log in sooner");
            }
        })
    };
    while let Ok((send, recv)) = connection.accept_bi().await {
        tokio::spawn(handle_stream(state.clone(), conn.clone(), send, recv));
    }
    watchdog.abort();
    conn.end();
}

async fn handle_stream(
    state: Arc<State>,
    conn: Arc<Conn>,
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
) {
    let reply = match read_request(&conn, &mut recv).await {
        Ok((request, upload)) => handlers::dispatch(&state, &conn, request, upload).await,
        Err(error) => Reply::from(Response::Error(error)),
    };
    let _ = write_reply(&mut send, reply).await;
}

/// One request frame, plus the file that follows an upload request.
async fn read_request(
    conn: &Conn,
    recv: &mut quinn::RecvStream,
) -> Result<(Request, Option<Vec<u8>>), ApiError> {
    let malformed = || ApiError::new(ErrorCode::InvalidInput, "malformed request");
    let request: Request = read_frame(recv, MAX_MESSAGE_BYTES)
        .await
        .map_err(|_| malformed())?
        .ok_or_else(malformed)?;
    let Request::Upload { size, .. } = &request else {
        return Ok((request, None));
    };
    // Read nothing big for a connection that has not logged in.
    if conn.session_hash().is_none() {
        return Err(ApiError::new(ErrorCode::Unauthenticated, "log in first"));
    }
    if *size == 0 || *size > UPLOAD_MAX_BYTES {
        return Err(ApiError::new(
            ErrorCode::InvalidInput,
            "images can be at most 16 MB",
        ));
    }
    let mut body = vec![0u8; *size as usize];
    recv.read_exact(&mut body).await.map_err(|_| malformed())?;
    Ok((request, Some(body)))
}

async fn write_reply(send: &mut quinn::SendStream, reply: Reply) -> anyhow::Result<()> {
    write_frame(send, &reply.response).await?;
    match reply.payload {
        None => {}
        Some(Payload::Bytes(bytes)) => send.write_all(&bytes).await?,
        Some(Payload::File(path)) => {
            let mut file = tokio::fs::File::open(path).await?;
            tokio::io::copy(&mut file, send).await?;
        }
    }
    send.finish()?;
    Ok(())
}

async fn pump_events(
    conn: Arc<Conn>,
    mut hub: broadcast::Receiver<Arc<Broadcast>>,
    session_hash: [u8; 32],
) {
    let Ok(mut stream) = conn.connection.open_uni().await else {
        return;
    };
    loop {
        let received = tokio::select! {
            received = hub.recv() => received,
            _ = conn.connection.closed() => return,
        };
        if conn.session_hash() != Some(session_hash) {
            let _ = stream.finish();
            return;
        }
        let Some(user) = conn.user() else { return };
        let event = match received {
            Ok(item) => match &*item {
                Broadcast::Event { event, audience } if audience.includes(user, conn.id) => {
                    event.clone()
                }
                Broadcast::Event { .. } => continue,
                Broadcast::EndSessions { target, code } => {
                    let ends = match target {
                        SessionTarget::One(hash) => *hash == session_hash,
                        SessionTarget::User {
                            user: ended,
                            except,
                        } => *ended == user && *except != Some(session_hash),
                    };
                    if ends {
                        conn.end();
                        conn.connection
                            .close(VarInt::from_u32(*code), b"session ended");
                        return;
                    }
                    continue;
                }
            },
            Err(RecvError::Lagged(_)) => Event::Resync,
            Err(RecvError::Closed) => return,
        };
        if write_frame(&mut stream, &event).await.is_err() {
            return;
        }
    }
}

/// Pass this connection's call media on to the others in its call, within a
/// per-connection byte budget. Datagrams outside a call are dropped.
async fn forward_media(conn: Arc<Conn>) {
    let mut budget = crate::calls::Budget::new();
    loop {
        let datagram = tokio::select! {
            datagram = conn.connection.read_datagram() => match datagram {
                Ok(datagram) => datagram,
                Err(_) => return,
            },
            _ = conn.connection.closed() => return,
        };
        if conn.session_hash().is_none() {
            return;
        }
        if !budget.spend(datagram.len()) {
            continue;
        }
        let Some((targets, forwarded)) = conn.state.calls.route(conn.id, &datagram) else {
            continue;
        };
        let forwarded = bytes::Bytes::from(forwarded);
        for target in targets {
            // A full send buffer means that member is behind; drop rather
            // than queue, since late audio is useless.
            let _ = target.send_datagram(forwarded.clone());
        }
    }
}
