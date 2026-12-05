//! Joining and leaving calls, passing media keys between their members, and
//! the call code's commitments.

use std::sync::Arc;

use campfire_proto::{
    Channel, ChannelId, ChannelKind, CodeStep, ErrorCode, Event, Response, SealedKey, User, UserId,
    VOICE_MAX_PARTICIPANTS, VoiceParticipant,
};

use super::{Outcome, fail, readable};
use crate::connection::Conn;
use crate::{Audience, State};

/// Longest sealed key accepted: a 32-byte key plus nonce, tag, and epoch.
const SEALED_MAX: usize = 128;

/// Every call request publishes events that every logged-in connection has
/// to take in; hold each person to a pace that can't drown the others.
fn limit(state: &State, user: Option<UserId>, events: usize) -> Result<(), super::Failure> {
    match user {
        Some(user) if !state.calls.allow(user, events) => Err(fail(
            ErrorCode::RateLimited,
            "too much at once in the call; try again in a moment",
        )),
        _ => Ok(()),
    }
}

/// How many events telling sharers their watcher count will take.
fn sharers(participants: &[VoiceParticipant]) -> usize {
    participants.iter().filter(|p| p.sharing_screen).count()
}

pub(super) async fn join(
    state: &State,
    conn: &Arc<Conn>,
    user: User,
    channel: ChannelId,
    public_key: [u8; 32],
) -> Outcome {
    limit(state, Some(user.id), 2)?;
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
    // Leaving is never refused: joining is what's held back, and leaving
    // without a join publishes nothing.
    if let Some(user) = state.calls.user_of(conn.id) {
        state.calls.allow(user, 1);
    }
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
    let user = state
        .calls
        .user_of(conn.id)
        .ok_or_else(|| fail(ErrorCode::InvalidInput, "you're not in a call"))?;
    limit(state, Some(user), 1)?;
    let changed = state
        .calls
        .set_state(conn.id, muted, deafened, sharing)
        .ok_or_else(|| fail(ErrorCode::InvalidInput, "you're not in a call"))?;
    // Watcher counts go to sharers too; charge for them afterwards, when
    // it's known how many there are.
    state.calls.allow(user, sharers(&changed.participants));
    state.call_changed(changed);
    Ok(Response::Ok)
}

pub(super) fn watch(state: &State, conn: &Conn, slot: Option<u16>) -> Outcome {
    let user = state
        .calls
        .user_of(conn.id)
        .ok_or_else(|| fail(ErrorCode::InvalidInput, "you're not in a call"))?;
    limit(state, Some(user), 1)?;
    let watchers = state
        .calls
        .watch(conn.id, slot)
        .ok_or_else(|| fail(ErrorCode::InvalidInput, "you're not in a call"))?;
    state.calls.allow(user, watchers.len().saturating_sub(1));
    state.tell_sharers(watchers);
    Ok(Response::Ok)
}

pub(super) fn share_keys(state: &State, conn: &Conn, keys: Vec<SealedKey>) -> Outcome {
    if keys.len() > VOICE_MAX_PARTICIPANTS {
        return Err(fail(ErrorCode::InvalidInput, "too many keys"));
    }
    if keys.iter().any(|key| key.sealed.len() > SEALED_MAX) {
        return Err(fail(ErrorCode::InvalidInput, "that key is too long"));
    }
    limit(state, state.calls.user_of(conn.id), keys.len())?;
    for key in keys {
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

pub(super) fn code(state: &State, conn: &Conn, round: u32, step: CodeStep) -> Outcome {
    let user = state
        .calls
        .user_of(conn.id)
        .ok_or_else(|| fail(ErrorCode::InvalidInput, "you're not in a call"))?;
    limit(state, Some(user), 1)?;
    let changed = state
        .calls
        .code(conn.id, round, step)
        .map_err(|error| fail(ErrorCode::Conflict, error))?;
    if let Some(changed) = changed {
        state.call_changed(changed);
    }
    Ok(Response::Ok)
}

/// `user` left `channel` (now without them): take their devices out of its
/// call, and tell those devices, since they no longer hear about it.
pub(super) fn left_channel(state: &State, channel: &Channel, user: UserId) {
    let Some((changed, gone)) = state
        .calls
        .remove_user(channel.id, user, Audience::of(channel))
    else {
        return;
    };
    for conn in gone {
        state.publish_to(
            Audience::Connection(conn),
            Event::CallChanged {
                channel: channel.id,
                participants: changed.participants.clone(),
            },
        );
    }
    state.call_changed(changed);
}
