//! Joining and leaving calls, and passing media keys between their members.

use std::sync::Arc;

use campfire_proto::{
    ChannelId, ChannelKind, ErrorCode, Event, Response, SealedKey, User, VOICE_MAX_PARTICIPANTS,
};

use super::{Outcome, fail, readable};
use crate::connection::Conn;
use crate::{Audience, State};

/// Longest sealed key accepted: a 32-byte key plus nonce, tag, and epoch.
const SEALED_MAX: usize = 128;

pub(super) async fn join(
    state: &State,
    conn: &Arc<Conn>,
    user: User,
    channel: ChannelId,
    public_key: [u8; 32],
) -> Outcome {
    let channel = state
        .db
        .call(move |db| readable(db, channel, user.id))
        .await?;
    if channel.kind == ChannelKind::Text {
        return Err(fail(
            ErrorCode::InvalidInput,
            "calls happen in voice channels and direct conversations",
        ));
    }
    let (slot, participants, changes) = state
        .calls
        .join(
            channel.id,
            Audience::of(&channel),
            conn.id,
            conn.connection.clone(),
            user.id,
            public_key,
        )
        .map_err(|error| fail(ErrorCode::Conflict, error))?;
    for changed in changes {
        state.call_changed(changed);
    }
    Ok(Response::Call { slot, participants })
}

pub(super) fn leave(state: &State, conn: &Conn) -> Outcome {
    if let Some(changed) = state.calls.leave(conn.id) {
        state.call_changed(changed);
    }
    Ok(Response::Ok)
}

pub(super) fn set_state(
    state: &State,
    conn: &Conn,
    muted: bool,
    deafened: bool,
    sharing: bool,
) -> Outcome {
    let changed = state
        .calls
        .set_state(conn.id, muted, deafened, sharing)
        .ok_or_else(|| fail(ErrorCode::InvalidInput, "you're not in a call"))?;
    state.call_changed(changed);
    Ok(Response::Ok)
}

pub(super) fn watch(state: &State, conn: &Conn, slot: Option<u16>) -> Outcome {
    let watchers = state
        .calls
        .watch(conn.id, slot)
        .ok_or_else(|| fail(ErrorCode::InvalidInput, "you're not in a call"))?;
    state.tell_sharers(watchers);
    Ok(Response::Ok)
}

pub(super) fn share_keys(state: &State, conn: &Conn, keys: Vec<SealedKey>) -> Outcome {
    if keys.len() > VOICE_MAX_PARTICIPANTS {
        return Err(fail(ErrorCode::InvalidInput, "too many keys"));
    }
    for key in keys {
        if key.sealed.len() > SEALED_MAX {
            return Err(fail(ErrorCode::InvalidInput, "that key is too long"));
        }
        // Keys for people who already left are dropped.
        if let Some((from_slot, to)) = state.calls.key_route(conn.id, key.to_slot) {
            state.publish_to(
                Audience::Connection(to),
                Event::KeyShared {
                    from_slot,
                    sealed: key.sealed,
                },
            );
        }
    }
    Ok(Response::Ok)
}
