//! One QUIC connection: request streams in, one event stream out.

use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use campfire_proto::{
    ApiError, ErrorCode, Event, MAX_MESSAGE_BYTES, Request, Response, UserId, close, decode,
    encode, write_frame,
};
use quinn::VarInt;
use tokio::sync::broadcast::{self, error::RecvError};

use crate::{Broadcast, State, handlers};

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
    }

    pub fn session_hash(&self) -> Option<[u8; 32]> {
        match *self.phase() {
            Phase::Authed { session_hash, .. } => Some(session_hash),
            _ => None,
        }
    }

    /// Stop treating this connection as logged in. It cannot log in again.
    pub fn end(&self) {
        let previous = std::mem::replace(&mut *self.phase(), Phase::Ended);
        if let Phase::Authed { user, .. } = previous {
            self.state.went_offline(user);
        }
    }

    fn is_fresh(&self) -> bool {
        matches!(*self.phase(), Phase::Fresh | Phase::Authenticating)
    }
}

pub(crate) async fn serve(state: Arc<State>, connection: quinn::Connection) {
    let conn = Arc::new(Conn {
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
    let Ok(bytes) = recv.read_to_end(MAX_MESSAGE_BYTES).await else {
        let _ = send.reset(VarInt::from_u32(0));
        return;
    };
    let response = match decode::<Request>(&bytes) {
        Ok(request) => handlers::dispatch(&state, &conn, request).await,
        Err(_) => Response::Error(ApiError::new(ErrorCode::InvalidInput, "malformed request")),
    };
    let Ok(bytes) = encode(&response) else { return };
    if send.write_all(&bytes).await.is_ok() {
        let _ = send.finish();
    }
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
        let event = match received {
            Ok(item) => match &*item {
                Broadcast::Event(event) => event.clone(),
                Broadcast::SessionEnded(ended) if *ended == session_hash => {
                    conn.end();
                    conn.connection
                        .close(VarInt::from_u32(close::SESSION_ENDED), b"session ended");
                    return;
                }
                Broadcast::SessionEnded(_) => continue,
            },
            Err(RecvError::Lagged(_)) => Event::Resync,
            Err(RecvError::Closed) => return,
        };
        if write_frame(&mut stream, &event).await.is_err() {
            return;
        }
    }
}
