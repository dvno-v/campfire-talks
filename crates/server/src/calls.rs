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
    ChannelId, CodeStep, MEDIA_MAX_BYTES, UserId, VOICE_MAX_PARTICIPANTS, VoiceParticipant, media,
};

use crate::Audience;

/// Bytes per second one connection may send, with a burst of one second's
/// worth: 10 Mbit/s, enough for audio and a 1080p screen share with its
/// sound.
const SEND_RATE: f64 = 1_250_000.0;
/// Bytes per second of voice one member may send: real speech is about
/// 4.2 kB/s, and voice goes to everyone in the call.
const AUDIO_RATE: f64 = 16_000.0;
/// Bytes per second of one member's media the server passes on, counting
/// every copy: 50 Mbit/s, a 720p share to a dozen people.
const FORWARD_RATE: f64 = 6_250_000.0;
/// Bytes per second of requests for pictures one member may send: a
/// watcher asking for every lost piece of a 1080p share needs a few kB/s.
const ASK_RATE: f64 = 32_000.0;
/// Events per second one person's call requests may cause, and how many at
/// once: plenty for handing keys around a full call as people come and go,
/// far below what would make others miss events.
const REQUEST_RATE: f64 = 128.0;
const REQUEST_BURST: f64 = 512.0;
/// People whose request allowance is kept before forgetting full ones.
const LIMITS_KEPT: usize = 64;

pub(crate) struct Member {
    pub conn: u64,
    pub connection: quinn::Connection,
    pub participant: VoiceParticipant,
    /// Whose screen this member is watching.
    pub watching: Option<u16>,
    /// What this member's voice may still send.
    audio: Budget,
    /// What may still be passed on from this member, every copy counted.
    forwarded: Budget,
    /// What this member's requests for pictures may still send.
    asks: Budget,
}

struct Call {
    audience: Audience,
    members: Vec<Member>,
    /// The call code's round, new whenever someone joins or leaves.
    round: u32,
}

impl Call {
    /// Someone joined or left: start a new round of the call code.
    fn new_round(&mut self) {
        self.round = self.round.wrapping_add(1);
        for member in &mut self.members {
            member.participant.round = self.round;
            member.participant.commitment = None;
            member.participant.reveal = None;
        }
    }
}

#[derive(Default)]
struct Inner {
    calls: HashMap<ChannelId, Call>,
    by_conn: HashMap<u64, ChannelId>,
    /// What each person's call requests may still cause.
    limits: HashMap<UserId, Budget>,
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
        Self::drop_members(call, |m| m.conn == conn);
        let changed = Self::changed(channel, call);
        if call.members.is_empty() {
            inner.calls.remove(&channel);
        }
        Some(changed)
    }

    /// Take the members that `gone` picks out of a call.
    fn drop_members(call: &mut Call, gone: impl Fn(&Member) -> bool) {
        let slots: Vec<u16> = call
            .members
            .iter()
            .filter(|m| gone(m))
            .map(|m| m.participant.slot)
            .collect();
        if slots.is_empty() {
            return;
        }
        call.members.retain(|m| !gone(m));
        // Whoever takes a slot next isn't the screen they were watching.
        for member in &mut call.members {
            if member.watching.is_some_and(|slot| slots.contains(&slot)) {
                member.watching = None;
            }
        }
        call.new_round();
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
        // A full call turns people away before they leave any other.
        if inner.calls.get(&channel).is_some_and(|call| {
            call.members.iter().filter(|m| m.conn != conn).count() >= VOICE_MAX_PARTICIPANTS
        }) {
            return Err("the call is full");
        }
        let mut changes = Vec::new();
        if inner.by_conn.get(&conn) != Some(&channel)
            && let Some(left) = Self::remove(&mut inner, conn)
        {
            changes.push(left);
        }
        let call = inner.calls.entry(channel).or_insert_with(|| Call {
            audience,
            members: Vec::new(),
            round: 0,
        });
        Self::drop_members(call, |m| m.conn == conn);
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
                round: 0,
                commitment: None,
                reveal: None,
            },
            watching: None,
            audio: Budget::with_rate(AUDIO_RATE),
            forwarded: Budget::with_rate(FORWARD_RATE),
            asks: Budget::with_rate(ASK_RATE),
        });
        call.new_round();
        let changed = Self::changed(channel, call);
        let participants = changed.participants.clone();
        changes.push(changed);
        inner.by_conn.insert(conn, channel);
        Ok((slot, participants, changes))
    }

    pub fn leave(&self, conn: u64) -> Option<Changed> {
        Self::remove(&mut self.inner(), conn)
    }

    /// `user` can no longer see `channel`, such as after leaving a group
    /// conversation: take all their devices out of its call, which from now
    /// on only `audience` hears about. Returns what changed and the
    /// connections taken out.
    pub fn remove_user(
        &self,
        channel: ChannelId,
        user: UserId,
        audience: Audience,
    ) -> Option<(Changed, Vec<u64>)> {
        let mut inner = self.inner();
        let call = inner.calls.get_mut(&channel)?;
        call.audience = audience;
        let gone: Vec<u64> = call
            .members
            .iter()
            .filter(|m| m.participant.user == user)
            .map(|m| m.conn)
            .collect();
        Self::drop_members(call, |m| m.participant.user == user);
        let changed = Self::changed(channel, call);
        if call.members.is_empty() {
            inner.calls.remove(&channel);
        }
        for conn in &gone {
            inner.by_conn.remove(conn);
        }
        Some((changed, gone))
    }

    /// Who is in a call on `conn`.
    pub fn user_of(&self, conn: u64) -> Option<UserId> {
        let inner = self.inner();
        let call = inner.calls.get(inner.by_conn.get(&conn)?)?;
        Some(
            call.members
                .iter()
                .find(|m| m.conn == conn)?
                .participant
                .user,
        )
    }

    /// Whether `user`'s call requests may cause `events` more events now.
    pub fn allow(&self, user: UserId, events: usize) -> bool {
        let mut inner = self.inner();
        if inner.limits.len() > LIMITS_KEPT {
            inner.limits.retain(|_, budget| !budget.full());
        }
        inner
            .limits
            .entry(user)
            .or_insert_with(|| Budget::new_with(REQUEST_RATE, REQUEST_BURST))
            .spend(events)
    }

    /// Take a step of the call code for `round`. A step for another round is
    /// ignored (`Ok(None)`); so is one repeated.
    pub fn code(
        &self,
        conn: u64,
        round: u32,
        step: CodeStep,
    ) -> Result<Option<Changed>, &'static str> {
        let mut inner = self.inner();
        let channel = *inner.by_conn.get(&conn).ok_or("you're not in a call")?;
        let call = inner
            .calls
            .get_mut(&channel)
            .ok_or("you're not in a call")?;
        if round != call.round {
            return Ok(None);
        }
        let member = call
            .members
            .iter_mut()
            .find(|m| m.conn == conn)
            .ok_or("you're not in a call")?;
        let participant = &mut member.participant;
        match step {
            CodeStep::Commit(commitment) => match participant.commitment {
                Some(old) if old == commitment => return Ok(None),
                Some(_) => return Err("you already sent a commitment for this round"),
                None => participant.commitment = Some(commitment),
            },
            CodeStep::Reveal(nonce) => match (participant.commitment, participant.reveal) {
                (None, _) => return Err("send a commitment first"),
                (_, Some(old)) if old == nonce => return Ok(None),
                (_, Some(_)) => return Err("you already revealed for this round"),
                (Some(_), None) => participant.reveal = Some(nonce),
            },
        }
        Ok(Some(Self::changed(channel, call)))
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
    /// Voice is held to [`AUDIO_RATE`], requests for pictures to
    /// [`ASK_RATE`], and everything a member sends to [`FORWARD_RATE`]
    /// counting each copy; what's over is dropped.
    pub fn route(&self, conn: u64, datagram: &[u8]) -> Option<(Vec<quinn::Connection>, Vec<u8>)> {
        let (kind, _, payload) = media::parse_sent(datagram)?;
        if datagram.len() > MEDIA_MAX_BYTES {
            return None;
        }
        let mut inner = self.inner();
        let channel = *inner.by_conn.get(&conn)?;
        let call = inner.calls.get_mut(&channel)?;
        let at = call.members.iter().position(|m| m.conn == conn)?;
        let sender = &call.members[at];
        let slot = sender.participant.slot;
        let targets: Vec<quinn::Connection> = match kind {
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
            // Asking a sharer for pictures is for those watching them.
            kind if media::is_request(kind) => {
                let wanted = u16::from_be_bytes(payload.get(..2)?.try_into().ok()?);
                if sender.watching != Some(wanted) {
                    return None;
                }
                call.members
                    .iter()
                    .filter(|m| {
                        m.participant.slot == wanted
                            && m.conn != conn
                            && m.participant.sharing_screen
                    })
                    .map(|m| m.connection.clone())
                    .collect()
            }
            _ => return None,
        };
        if targets.is_empty() {
            return None;
        }
        let sender = &mut call.members[at];
        let own = match kind {
            media::AUDIO => Some(&mut sender.audio),
            kind if media::is_request(kind) => Some(&mut sender.asks),
            _ => None,
        };
        if own.is_some_and(|budget| !budget.spend(datagram.len())) {
            return None;
        }
        if !sender.forwarded.spend(datagram.len() * targets.len()) {
            return None;
        }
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

/// A token bucket: `rate` a second, up to `burst` at once.
pub(crate) struct Budget {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl Budget {
    /// What one connection may send, in bytes.
    pub fn new() -> Self {
        Self::with_rate(SEND_RATE)
    }

    /// `rate` a second, with a burst of one second's worth.
    fn with_rate(rate: f64) -> Self {
        Self::new_with(rate, rate)
    }

    fn new_with(rate: f64, burst: f64) -> Self {
        Self {
            rate,
            burst,
            tokens: burst,
            last: Instant::now(),
        }
    }

    fn refill(&mut self) {
        let now = Instant::now();
        self.tokens =
            (self.tokens + now.duration_since(self.last).as_secs_f64() * self.rate).min(self.burst);
        self.last = now;
    }

    pub fn spend(&mut self, amount: usize) -> bool {
        self.refill();
        if self.tokens >= amount as f64 {
            self.tokens -= amount as f64;
            true
        } else {
            false
        }
    }

    /// Whether nothing has been spent lately.
    fn full(&mut self) -> bool {
        self.refill();
        self.tokens >= self.burst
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
