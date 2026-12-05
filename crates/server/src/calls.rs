//! Calls: who is in which call, and forwarding their media.
//!
//! Media travels as QUIC datagrams on each member's existing connection. The
//! server stamps each datagram with the sender's slot and passes it to the
//! others in the call. It never sees inside: media is encrypted end to end
//! with keys the members exchange through [`Request::ShareKeys`](campfire_proto::Request).
//! Nothing about calls is stored.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

use campfire_proto::{
    ChannelId, MEDIA_MAX_BYTES, UserId, VOICE_MAX_PARTICIPANTS, VoiceParticipant, media,
};

use crate::Audience;

/// Bytes per second one member may send, with a burst of one second's worth:
/// 10 Mbit/s, enough for audio and a 1080p screen share with its sound.
const SEND_RATE: f64 = 1_250_000.0;

pub(crate) struct Member {
    pub conn: u64,
    pub connection: quinn::Connection,
    pub participant: VoiceParticipant,
    /// Whose screen this member is watching.
    pub watching: Option<u16>,
}

struct Call {
    audience: Audience,
    members: Vec<Member>,
}

#[derive(Default)]
struct Inner {
    calls: HashMap<ChannelId, Call>,
    by_conn: HashMap<u64, ChannelId>,
}

/// A change everyone who can see the channel should hear about.
pub(crate) struct Changed {
    pub channel: ChannelId,
    pub audience: Audience,
    pub participants: Vec<VoiceParticipant>,
    /// Each sharer's connection and how many are watching them.
    pub watchers: Vec<(u64, u16)>,
}

#[derive(Default)]
pub(crate) struct Calls(Mutex<Inner>);

impl Calls {
    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn changed(channel: ChannelId, call: &Call) -> Changed {
        Changed {
            channel,
            audience: call.audience.clone(),
            participants: call.members.iter().map(|m| m.participant.clone()).collect(),
            watchers: Self::watchers(call),
        }
    }

    fn watchers(call: &Call) -> Vec<(u64, u16)> {
        call.members
            .iter()
            .filter(|sharer| sharer.participant.sharing_screen)
            .map(|sharer| {
                let count = call
                    .members
                    .iter()
                    .filter(|m| {
                        m.conn != sharer.conn && m.watching == Some(sharer.participant.slot)
                    })
                    .count();
                (sharer.conn, count as u16)
            })
            .collect()
    }

    fn remove(inner: &mut Inner, conn: u64) -> Option<Changed> {
        let channel = inner.by_conn.remove(&conn)?;
        let call = inner.calls.get_mut(&channel)?;
        let slot = call
            .members
            .iter()
            .find(|m| m.conn == conn)
            .map(|m| m.participant.slot);
        call.members.retain(|m| m.conn != conn);
        // Whoever takes this slot next isn't the screen they were watching.
        for member in &mut call.members {
            if member.watching.is_some() && member.watching == slot {
                member.watching = None;
            }
        }
        let changed = Self::changed(channel, call);
        if call.members.is_empty() {
            inner.calls.remove(&channel);
        }
        Some(changed)
    }

    /// Put a connection in a call, taking it out of any other. Returns its
    /// slot, the call's members, and what changed (the old call first).
    pub fn join(
        &self,
        channel: ChannelId,
        audience: Audience,
        conn: u64,
        connection: quinn::Connection,
        user: UserId,
        public_key: [u8; 32],
    ) -> Result<(u16, Vec<VoiceParticipant>, Vec<Changed>), &'static str> {
        let mut inner = self.inner();
        let mut changes = Vec::new();
        if inner.by_conn.get(&conn) != Some(&channel)
            && let Some(left) = Self::remove(&mut inner, conn)
        {
            changes.push(left);
        }
        let call = inner.calls.entry(channel).or_insert_with(|| Call {
            audience,
            members: Vec::new(),
        });
        call.members.retain(|m| m.conn != conn);
        if call.members.len() >= VOICE_MAX_PARTICIPANTS {
            return Err("the call is full");
        }
        let slot = (0..=u16::MAX)
            .find(|slot| !call.members.iter().any(|m| m.participant.slot == *slot))
            .expect("fewer members than slots");
        call.members.push(Member {
            conn,
            connection,
            participant: VoiceParticipant {
                user,
                slot,
                muted: false,
                deafened: false,
                sharing_screen: false,
                public_key,
            },
            watching: None,
        });
        let changed = Self::changed(channel, call);
        let participants = changed.participants.clone();
        changes.push(changed);
        inner.by_conn.insert(conn, channel);
        Ok((slot, participants, changes))
    }

    pub fn leave(&self, conn: u64) -> Option<Changed> {
        Self::remove(&mut self.inner(), conn)
    }

    pub fn set_state(
        &self,
        conn: u64,
        muted: bool,
        deafened: bool,
        sharing: bool,
    ) -> Option<Changed> {
        let mut inner = self.inner();
        let channel = *inner.by_conn.get(&conn)?;
        let call = inner.calls.get_mut(&channel)?;
        let member = call.members.iter_mut().find(|m| m.conn == conn)?;
        member.participant.muted = muted;
        member.participant.deafened = deafened;
        member.participant.sharing_screen = sharing;
        Some(Self::changed(channel, call))
    }

    /// Watch the screen shared from `slot`, or stop watching. Returns how
    /// many now watch each sharer.
    pub fn watch(&self, conn: u64, slot: Option<u16>) -> Option<Vec<(u64, u16)>> {
        let mut inner = self.inner();
        let channel = inner.by_conn.get(&conn).copied()?;
        let call = inner.calls.get_mut(&channel)?;
        call.members.iter_mut().find(|m| m.conn == conn)?.watching = slot;
        Some(Self::watchers(call))
    }

    /// The sender's slot and the connection of the member in `to_slot`, for
    /// passing a sealed key between them.
    pub fn key_route(&self, conn: u64, to_slot: u16) -> Option<(u16, u64)> {
        let inner = self.inner();
        let call = inner.calls.get(inner.by_conn.get(&conn)?)?;
        let from = call
            .members
            .iter()
            .find(|m| m.conn == conn)?
            .participant
            .slot;
        let to = call
            .members
            .iter()
            .find(|m| m.participant.slot == to_slot && m.conn != conn)?
            .conn;
        Some((from, to))
    }

    /// Where a datagram from `conn` goes, already stamped with its slot.
    pub fn route(&self, conn: u64, datagram: &[u8]) -> Option<(Vec<quinn::Connection>, Vec<u8>)> {
        let (kind, _, payload) = media::parse_sent(datagram)?;
        if datagram.len() > MEDIA_MAX_BYTES {
            return None;
        }
        let inner = self.inner();
        let call = inner.calls.get(inner.by_conn.get(&conn)?)?;
        let sender = call.members.iter().find(|m| m.conn == conn)?;
        let slot = sender.participant.slot;
        let targets = match kind {
            media::AUDIO => call
                .members
                .iter()
                .filter(|m| m.conn != conn && !m.participant.deafened)
                .map(|m| m.connection.clone())
                .collect(),
            kind if media::is_screen(kind) && sender.participant.sharing_screen => call
                .members
                .iter()
                .filter(|m| m.conn != conn && m.watching == Some(slot))
                .map(|m| m.connection.clone())
                .collect(),
            kind if media::is_request(kind) => {
                let wanted = u16::from_be_bytes(payload.get(..2)?.try_into().ok()?);
                call.members
                    .iter()
                    .filter(|m| m.participant.slot == wanted && m.conn != conn)
                    .map(|m| m.connection.clone())
                    .collect()
            }
            _ => return None,
        };
        let forwarded = media::forward(datagram, slot)?;
        Some((targets, forwarded))
    }

    /// Every call now, for snapshots.
    pub fn all(&self) -> Vec<(ChannelId, Vec<VoiceParticipant>)> {
        let inner = self.inner();
        let mut calls: Vec<_> = inner
            .calls
            .iter()
            .map(|(channel, call)| {
                (
                    *channel,
                    call.members.iter().map(|m| m.participant.clone()).collect(),
                )
            })
            .collect();
        calls.sort_by_key(|(channel, _)| *channel);
        calls
    }

    /// End a call whose channel is gone; returns the connections that were
    /// in it.
    pub fn end(&self, channel: ChannelId) -> Vec<u64> {
        let mut inner = self.inner();
        let Some(call) = inner.calls.remove(&channel) else {
            return Vec::new();
        };
        let conns: Vec<u64> = call.members.iter().map(|m| m.conn).collect();
        for conn in &conns {
            inner.by_conn.remove(conn);
        }
        conns
    }
}

/// A token bucket over bytes, for each sender's media.
pub(crate) struct Budget {
    tokens: f64,
    last: Instant,
}

impl Budget {
    pub fn new() -> Self {
        Self {
            tokens: SEND_RATE,
            last: Instant::now(),
        }
    }

    pub fn spend(&mut self, bytes: usize) -> bool {
        let now = Instant::now();
        self.tokens =
            (self.tokens + now.duration_since(self.last).as_secs_f64() * SEND_RATE).min(SEND_RATE);
        self.last = now;
        if self.tokens >= bytes as f64 {
            self.tokens -= bytes as f64;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_allows_a_burst_then_the_rate() {
        let mut budget = Budget::new();
        let mut sent = 0;
        while budget.spend(1000) {
            sent += 1;
        }
        assert_eq!(sent, (SEND_RATE / 1000.0) as usize);
        assert!(!budget.spend(1000));
    }
}
