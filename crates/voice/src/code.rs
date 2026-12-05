//! The call code: four words everyone in a call sees alike exactly when they
//! all see the same people with the same keys.
//!
//! A plain hash of everyone's public keys is only 32 bits, so a server in the
//! middle could try key after key until two people's words matched. Instead,
//! for every *round* (the server starts a new one whenever someone joins or
//! leaves), each device:
//!
//! 1. makes a fresh random value and sends a commitment to it: a hash of the
//!    value, its slot, and its public key;
//! 2. reveals the value only once it holds a commitment from everyone else
//!    it sees in the call;
//! 3. checks every value revealed to it against the commitment it saw first,
//!    and shows words from a hash of everyone's slot, key, and value.
//!
//! Whatever the server shows a device about the others is fixed before that
//! device's own random value is known, so a server faking two people's views
//! has one chance in 2^32 of making their words match, once per round. See
//! docs/CALLS.md.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use campfire_proto::{ChannelId, CodeStep, VoiceParticipant};

const COMMIT_LABEL: &[u8] = b"campfire call code commit v2";
const CODE_LABEL: &[u8] = b"campfire call code v2";
/// A new round starts at most this often; one arriving sooner waits.
pub const ROUND_GAP: Duration = Duration::from_secs(1);

/// What the app shows for the call code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeStatus {
    /// Still exchanging commitments and values.
    Checking,
    /// The four words.
    Ready(String),
    /// Something the server passed on didn't add up: someone's commitment
    /// changed, a value didn't match its commitment, or people appeared or
    /// vanished without a new round.
    Warning,
}

/// The hash a member commits to for `round`.
pub fn commitment(
    channel: ChannelId,
    round: u32,
    slot: u16,
    public_key: &[u8; 32],
    nonce: &[u8; 32],
) -> [u8; 32] {
    let mut input = COMMIT_LABEL.to_vec();
    input.extend_from_slice(&channel.to_be_bytes());
    input.extend_from_slice(&round.to_be_bytes());
    input.extend_from_slice(&slot.to_be_bytes());
    input.extend_from_slice(public_key);
    input.extend_from_slice(nonce);
    digest(&SHA256, &input)
        .as_ref()
        .try_into()
        .expect("SHA-256 is 32 bytes")
}

/// The words for a round, from everyone's (slot, public key, value).
pub fn words(channel: ChannelId, round: u32, members: &[(u16, [u8; 32], [u8; 32])]) -> String {
    let mut members = members.to_vec();
    members.sort_unstable();
    let mut input = CODE_LABEL.to_vec();
    input.extend_from_slice(&channel.to_be_bytes());
    input.extend_from_slice(&round.to_be_bytes());
    for (slot, public_key, nonce) in &members {
        input.extend_from_slice(&slot.to_be_bytes());
        input.extend_from_slice(public_key);
        input.extend_from_slice(nonce);
    }
    crate::crypto::words(digest(&SHA256, &input).as_ref())
}

/// One round as this device sees it.
struct Round {
    number: u32,
    nonce: [u8; 32],
    /// Everyone else in the call when the round was first seen, by slot and
    /// public key. It can't change within a round.
    view: Vec<(u16, [u8; 32])>,
    /// The first commitment seen from each slot.
    commitments: HashMap<u16, [u8; 32]>,
    /// Values revealed and checked against their commitments.
    reveals: HashMap<u16, [u8; 32]>,
    revealed: bool,
    trouble: bool,
}

/// This device's side of the call code.
pub struct CodeCheck {
    channel: ChannelId,
    slot: u16,
    public_key: [u8; 32],
    /// The newest member list with this device in it.
    latest: Vec<VoiceParticipant>,
    round: Option<Round>,
    started: Option<Instant>,
}

impl CodeCheck {
    pub fn new(channel: ChannelId, slot: u16, public_key: [u8; 32]) -> Self {
        Self {
            channel,
            slot,
            public_key,
            latest: Vec::new(),
            round: None,
            started: None,
        }
    }

    fn own_round(&self, participants: &[VoiceParticipant]) -> Option<u32> {
        participants
            .iter()
            .find(|p| p.slot == self.slot && p.public_key == self.public_key)
            .map(|p| p.round)
    }

    /// A member list arrived. Returns what to send, each for its round.
    pub fn update(&mut self, participants: &[VoiceParticipant]) -> Vec<(u32, CodeStep)> {
        self.update_at(participants, Instant::now())
    }

    pub fn update_at(
        &mut self,
        participants: &[VoiceParticipant],
        now: Instant,
    ) -> Vec<(u32, CodeStep)> {
        let Some(round) = self.own_round(participants) else {
            return Vec::new();
        };
        // A list from before the current round is old news.
        if self.round.as_ref().is_some_and(|r| round < r.number) {
            return Vec::new();
        }
        self.latest = participants.to_vec();
        self.step(now)
    }

    /// When a round is waiting to start, how long until it may. Call
    /// [`CodeCheck::tick`] then.
    pub fn waiting(&self, now: Instant) -> Option<Duration> {
        let round = self.own_round(&self.latest)?;
        if self.round.as_ref().is_some_and(|r| r.number == round) {
            return None;
        }
        Some(self.started.map_or(Duration::ZERO, |at| {
            (at + ROUND_GAP).saturating_duration_since(now)
        }))
    }

    /// Start a round that was held back, if it's time. Returns what to send.
    pub fn tick(&mut self) -> Vec<(u32, CodeStep)> {
        self.tick_at(Instant::now())
    }

    pub fn tick_at(&mut self, now: Instant) -> Vec<(u32, CodeStep)> {
        self.step(now)
    }

    fn step(&mut self, now: Instant) -> Vec<(u32, CodeStep)> {
        let mut out = Vec::new();
        let Some(number) = self.own_round(&self.latest) else {
            return out;
        };
        let mut others: Vec<(u16, [u8; 32])> = self
            .latest
            .iter()
            .filter(|p| p.slot != self.slot)
            .map(|p| (p.slot, p.public_key))
            .collect();
        others.sort_unstable();
        if self.round.as_ref().is_none_or(|r| r.number != number) {
            // A new round, but not faster than one a second: each round is
            // another chance for a server to get lucky.
            if self.started.is_some_and(|at| now < at + ROUND_GAP) {
                return out;
            }
            let Ok(nonce) = random() else {
                return out;
            };
            self.started = Some(now);
            self.round = Some(Round {
                number,
                nonce,
                view: others.clone(),
                commitments: HashMap::new(),
                reveals: HashMap::new(),
                revealed: false,
                trouble: false,
            });
            out.push((
                number,
                CodeStep::Commit(commitment(
                    self.channel,
                    number,
                    self.slot,
                    &self.public_key,
                    &nonce,
                )),
            ));
        }
        let round = self.round.as_mut().expect("started above");
        if round.trouble {
            return out;
        }
        // Within a round, nobody comes or goes, keys stay put, and each slot
        // is one device.
        let mut slots: Vec<u16> = self.latest.iter().map(|p| p.slot).collect();
        slots.sort_unstable();
        slots.dedup();
        if others != round.view || slots.len() != self.latest.len() {
            round.trouble = true;
            return out;
        }
        let mine = commitment(
            self.channel,
            number,
            self.slot,
            &self.public_key,
            &round.nonce,
        );
        for p in &self.latest {
            if p.slot == self.slot {
                // The server passes back what this device sent, or nothing.
                if p.commitment.is_some_and(|c| c != mine) {
                    round.trouble = true;
                }
                continue;
            }
            if let Some(c) = p.commitment {
                let first = *round.commitments.entry(p.slot).or_insert(c);
                if first != c {
                    round.trouble = true;
                }
            }
        }
        if round.trouble {
            return out;
        }
        // Reveal only once everyone else is pinned down.
        if !round.revealed
            && round
                .view
                .iter()
                .all(|(slot, _)| round.commitments.contains_key(slot))
        {
            round.revealed = true;
            out.push((number, CodeStep::Reveal(round.nonce)));
        }
        for p in &self.latest {
            let Some(nonce) = p.reveal.filter(|_| p.slot != self.slot) else {
                continue;
            };
            let checks = round.commitments.get(&p.slot).is_some_and(|c| {
                *c == commitment(self.channel, number, p.slot, &p.public_key, &nonce)
            });
            let again = round.reveals.get(&p.slot).is_some_and(|n| *n != nonce);
            if !checks || again {
                round.trouble = true;
                return out;
            }
            round.reveals.insert(p.slot, nonce);
        }
        out
    }

    pub fn status(&self) -> CodeStatus {
        let Some(round) = &self.round else {
            return CodeStatus::Checking;
        };
        if round.trouble {
            return CodeStatus::Warning;
        }
        if self
            .own_round(&self.latest)
            .is_some_and(|number| number != round.number)
        {
            return CodeStatus::Checking;
        }
        if !round.revealed
            || !round
                .view
                .iter()
                .all(|(slot, _)| round.reveals.contains_key(slot))
        {
            return CodeStatus::Checking;
        }
        let mut members: Vec<(u16, [u8; 32], [u8; 32])> = round
            .view
            .iter()
            .map(|(slot, key)| (*slot, *key, round.reveals[slot]))
            .collect();
        members.push((self.slot, self.public_key, round.nonce));
        CodeStatus::Ready(words(self.channel, round.number, &members))
    }
}

fn random() -> Result<[u8; 32], ()> {
    let mut bytes = [0u8; 32];
    SystemRandom::new().fill(&mut bytes).map_err(|_| ())?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANNEL: ChannelId = 7;

    fn person(slot: u16, key: u8, round: u32) -> VoiceParticipant {
        VoiceParticipant {
            user: i64::from(slot) + 1,
            slot,
            muted: false,
            deafened: false,
            sharing_screen: false,
            public_key: [key; 32],
            round,
            commitment: None,
            reveal: None,
        }
    }

    /// What an honest server does: keep each member's latest step for the
    /// current round in the list it hands out.
    fn apply(list: &mut [VoiceParticipant], slot: u16, steps: &[(u32, CodeStep)]) {
        let member = list.iter_mut().find(|p| p.slot == slot).unwrap();
        for (round, step) in steps {
            if *round != member.round {
                continue;
            }
            match step {
                CodeStep::Commit(c) => member.commitment = Some(*c),
                CodeStep::Reveal(n) => member.reveal = Some(*n),
            }
        }
    }

    fn commits(steps: &[(u32, CodeStep)]) -> usize {
        steps
            .iter()
            .filter(|(_, s)| matches!(s, CodeStep::Commit(_)))
            .count()
    }

    fn reveals(steps: &[(u32, CodeStep)]) -> usize {
        steps
            .iter()
            .filter(|(_, s)| matches!(s, CodeStep::Reveal(_)))
            .count()
    }

    #[test]
    fn two_people_reach_the_same_words() {
        let now = Instant::now();
        let mut list = vec![person(0, 1, 2), person(1, 2, 2)];
        let mut alice = CodeCheck::new(CHANNEL, 0, [1; 32]);
        let mut bob = CodeCheck::new(CHANNEL, 1, [2; 32]);
        let a = alice.update_at(&list, now);
        assert_eq!((commits(&a), reveals(&a)), (1, 0), "commit, hold back");
        apply(&mut list, 0, &a);
        assert_eq!(alice.status(), CodeStatus::Checking);
        // Bob sees Alice's commitment at once, so he can reveal with his.
        let b = bob.update_at(&list, now);
        assert_eq!((commits(&b), reveals(&b)), (1, 1));
        apply(&mut list, 1, &b);
        let a = alice.update_at(&list, now);
        assert_eq!(reveals(&a), 1, "now Alice reveals");
        apply(&mut list, 0, &a);
        assert!(bob.update_at(&list, now).is_empty());
        let (CodeStatus::Ready(alice_words), CodeStatus::Ready(bob_words)) =
            (alice.status(), bob.status())
        else {
            panic!("both have words: {:?} {:?}", alice.status(), bob.status());
        };
        assert_eq!(alice_words, bob_words);
        assert_eq!(alice_words.split(' ').count(), 4);
    }

    #[test]
    fn the_value_is_withheld_until_every_commitment_is_in() {
        let now = Instant::now();
        let mut list = vec![person(0, 1, 5), person(1, 2, 5), person(2, 3, 5)];
        let mut alice = CodeCheck::new(CHANNEL, 0, [1; 32]);
        let steps = alice.update_at(&list, now);
        apply(&mut list, 0, &steps);
        let mut bob = CodeCheck::new(CHANNEL, 1, [2; 32]);
        let b = bob.update_at(&list, now);
        assert_eq!(reveals(&b), 0, "Cara hasn't committed");
        apply(&mut list, 1, &b);
        assert_eq!(reveals(&alice.update_at(&list, now)), 0);
        let mut cara = CodeCheck::new(CHANNEL, 2, [3; 32]);
        let c = cara.update_at(&list, now);
        assert_eq!(reveals(&c), 1, "Cara holds both");
        apply(&mut list, 2, &c);
        assert_eq!(reveals(&alice.update_at(&list, now)), 1);
        assert_eq!(reveals(&bob.update_at(&list, now)), 1);
    }

    #[test]
    fn a_changed_commitment_is_a_warning_and_never_words() {
        let now = Instant::now();
        let mut list = vec![person(0, 1, 1), person(1, 2, 1)];
        let mut alice = CodeCheck::new(CHANNEL, 0, [1; 32]);
        let steps = alice.update_at(&list, now);
        apply(&mut list, 0, &steps);
        list[1].commitment = Some([9; 32]);
        let a = alice.update_at(&list, now);
        assert_eq!(reveals(&a), 1);
        // The server swaps Bob's commitment for one it can open as it likes.
        list[1].commitment = Some([8; 32]);
        list[1].reveal = Some([0; 32]);
        alice.update_at(&list, now);
        assert_eq!(alice.status(), CodeStatus::Warning);
    }

    #[test]
    fn a_value_that_doesnt_match_its_commitment_is_a_warning() {
        let now = Instant::now();
        let mut list = vec![person(0, 1, 1), person(1, 2, 1)];
        let mut alice = CodeCheck::new(CHANNEL, 0, [1; 32]);
        let steps = alice.update_at(&list, now);
        apply(&mut list, 0, &steps);
        let honest = [4; 32];
        list[1].commitment = Some(commitment(CHANNEL, 1, 1, &[2; 32], &honest));
        alice.update_at(&list, now);
        list[1].reveal = Some([5; 32]);
        alice.update_at(&list, now);
        assert_eq!(alice.status(), CodeStatus::Warning);
        // With the right value it would have been words.
        let mut again = CodeCheck::new(CHANNEL, 0, [1; 32]);
        let mut list = vec![person(0, 1, 1), person(1, 2, 1)];
        let steps = again.update_at(&list, now);
        apply(&mut list, 0, &steps);
        list[1].commitment = Some(commitment(CHANNEL, 1, 1, &[2; 32], &honest));
        list[1].reveal = Some(honest);
        again.update_at(&list, now);
        assert!(matches!(again.status(), CodeStatus::Ready(_)));
    }

    #[test]
    fn someone_appearing_without_a_new_round_is_a_warning() {
        let now = Instant::now();
        let mut list = vec![person(0, 1, 3), person(1, 2, 3)];
        let mut alice = CodeCheck::new(CHANNEL, 0, [1; 32]);
        let steps = alice.update_at(&list, now);
        apply(&mut list, 0, &steps);
        list.push(person(2, 3, 3));
        alice.update_at(&list, now);
        assert_eq!(alice.status(), CodeStatus::Warning);
        // So is a key swapped in place.
        let mut list = vec![person(0, 1, 3), person(1, 2, 3)];
        let mut alice = CodeCheck::new(CHANNEL, 0, [1; 32]);
        let steps = alice.update_at(&list, now);
        apply(&mut list, 0, &steps);
        list[1].public_key = [6; 32];
        alice.update_at(&list, now);
        assert_eq!(alice.status(), CodeStatus::Warning);
        // Or a second device in someone's slot.
        let mut list = vec![person(0, 1, 3), person(1, 2, 3)];
        let mut alice = CodeCheck::new(CHANNEL, 0, [1; 32]);
        let steps = alice.update_at(&list, now);
        apply(&mut list, 0, &steps);
        list.push(person(0, 9, 3));
        alice.update_at(&list, now);
        assert_eq!(alice.status(), CodeStatus::Warning);
    }

    #[test]
    fn a_new_round_starts_over_with_a_fresh_value_but_not_too_fast() {
        let now = Instant::now();
        let mut list = vec![person(0, 1, 1)];
        let mut alice = CodeCheck::new(CHANNEL, 0, [1; 32]);
        let first = alice.update_at(&list, now);
        assert_eq!((commits(&first), reveals(&first)), (1, 1), "alone");
        assert!(matches!(alice.status(), CodeStatus::Ready(_)));
        // Bob joins: a new round, held back for a moment.
        list = vec![person(0, 1, 2), person(1, 2, 2)];
        assert!(alice.update_at(&list, now).is_empty());
        assert_eq!(alice.status(), CodeStatus::Checking);
        assert_eq!(alice.waiting(now), Some(ROUND_GAP));
        assert!(alice.tick_at(now + ROUND_GAP / 2).is_empty());
        let second = alice.tick_at(now + ROUND_GAP);
        assert_eq!(commits(&second), 1);
        assert_eq!(alice.waiting(now + ROUND_GAP), None);
        let (CodeStep::Commit(a), CodeStep::Commit(b)) = (first[0].1, second[0].1) else {
            panic!("commitments first");
        };
        assert_ne!(a, b);
        // An old list arriving late changes nothing.
        assert!(
            alice
                .update_at(&[person(0, 1, 1)], now + ROUND_GAP)
                .is_empty()
        );
        assert_eq!(alice.status(), CodeStatus::Checking);
    }

    #[test]
    fn words_depend_on_everything() {
        let base = [(0u16, [1u8; 32], [2u8; 32]), (1, [3; 32], [4; 32])];
        let code = words(CHANNEL, 1, &base);
        assert_eq!(code, words(CHANNEL, 1, &[base[1], base[0]]), "order");
        assert_ne!(code, words(CHANNEL, 2, &base), "round");
        assert_ne!(code, words(CHANNEL + 1, 1, &base), "channel");
        let mut other = base;
        other[1].2 = [5; 32];
        assert_ne!(code, words(CHANNEL, 1, &other), "values");
    }
}
