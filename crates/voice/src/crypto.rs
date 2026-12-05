//! End-to-end encryption of call media.
//!
//! See `docs/CALLS.md` for the design. In short: each device in a call has
//! an X25519 key pair made for that call, and a random media key. It seals
//! its media key to every other member with a key derived from their X25519
//! agreement, and the server only relays the sealed result. Media is
//! encrypted with ChaCha20-Poly1305 under the sender's media key, with the
//! datagram header as associated data. When someone joins or leaves,
//! everyone makes a new media key, so a newcomer can't read what came before
//! and a leaver can't follow what comes after.

use std::time::{Duration, Instant};

use aws_lc_rs::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use aws_lc_rs::agreement::{self, PrivateKey, UnparsedPublicKey, X25519};
use aws_lc_rs::hkdf::{HKDF_SHA256, KeyType, Salt};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};

use campfire_proto::{ChannelId, MEDIA_VERSION, media};

const KEY_LABEL: &[u8] = b"campfire call key v1";
const TAG_LEN: usize = 16;
/// Bytes a sealed media key takes: nonce, epoch, key, tag.
pub const SEALED_LEN: usize = NONCE_LEN + 1 + 32 + TAG_LEN;
/// Bytes encryption adds to a media payload: the epoch and the tag.
pub const OVERHEAD: usize = 1 + TAG_LEN;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CryptoError {
    #[error("the system's random source failed")]
    Random,
    #[error("that key or packet didn't check out")]
    Rejected,
}

fn random<const N: usize>() -> Result<[u8; N], CryptoError> {
    let mut bytes = [0u8; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| CryptoError::Random)?;
    Ok(bytes)
}

/// A media key: 32 bytes and the epoch counter that names it.
#[derive(Clone, PartialEq, Eq)]
pub struct MediaKey {
    pub epoch: u8,
    bytes: [u8; 32],
}

impl std::fmt::Debug for MediaKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MediaKey(epoch {})", self.epoch)
    }
}

impl MediaKey {
    pub fn random(epoch: u8) -> Result<Self, CryptoError> {
        Ok(Self {
            epoch,
            bytes: random()?,
        })
    }

    /// The next key, for after someone joins or leaves.
    pub fn next(&self) -> Result<Self, CryptoError> {
        Self::random(self.epoch.wrapping_add(1))
    }

    fn aead(&self) -> LessSafeKey {
        LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &self.bytes).expect("32-byte key"))
    }
}

/// What the server forwards alongside a payload, authenticated so it can't
/// be changed on the way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub channel: ChannelId,
    pub kind: u8,
    pub slot: u16,
    pub sequence: u32,
}

impl Header {
    fn aad(&self) -> [u8; 16] {
        let mut aad = [0u8; 16];
        aad[0] = MEDIA_VERSION;
        aad[1] = self.kind;
        aad[2..4].copy_from_slice(&self.slot.to_be_bytes());
        aad[4..8].copy_from_slice(&self.sequence.to_be_bytes());
        aad[8..16].copy_from_slice(&self.channel.to_be_bytes());
        aad
    }

    /// Each sender numbers its datagrams; with the kind this never repeats
    /// under one key.
    fn nonce(&self) -> Nonce {
        let mut nonce = [0u8; NONCE_LEN];
        nonce[..4].copy_from_slice(&self.sequence.to_be_bytes());
        nonce[4] = self.kind;
        Nonce::assume_unique_for_key(nonce)
    }
}

/// Encrypt a media payload: `[epoch, ciphertext…, tag]`.
pub fn encrypt(key: &MediaKey, header: &Header, plaintext: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(plaintext.len() + OVERHEAD);
    out.push(key.epoch);
    let mut body = plaintext.to_vec();
    key.aead()
        .seal_in_place_append_tag(header.nonce(), Aad::from(header.aad()), &mut body)
        .expect("sealing with a valid key");
    out.extend_from_slice(&body);
    out
}

/// The epoch a payload was encrypted under, to pick the key.
pub fn epoch_of(payload: &[u8]) -> Option<u8> {
    payload.first().copied()
}

pub fn decrypt(key: &MediaKey, header: &Header, payload: &[u8]) -> Result<Vec<u8>, CryptoError> {
    let (&epoch, body) = payload.split_first().ok_or(CryptoError::Rejected)?;
    if epoch != key.epoch {
        return Err(CryptoError::Rejected);
    }
    let mut body = body.to_vec();
    let plain = key
        .aead()
        .open_in_place(header.nonce(), Aad::from(header.aad()), &mut body)
        .map_err(|_| CryptoError::Rejected)?;
    Ok(plain.to_vec())
}

/// How long a sender's previous key still opens packets once a newer one
/// has arrived: long enough for packets in flight during the change.
pub const PREVIOUS_KEY_GRACE: Duration = Duration::from_secs(3);
/// Bits in a replay window.
const WINDOW_BITS: u32 = 1024;
const WINDOW_WORDS: usize = (WINDOW_BITS / 64) as usize;
/// How far behind the newest packet an audio packet may still arrive: about
/// 1.3 seconds. Late audio is useless, and a short window leaves the server
/// little held-back audio to slip in later.
const AUDIO_WINDOW: u32 = 64;

/// Which sequence numbers have arrived under one key for one kind of media,
/// so each packet is accepted once.
#[derive(Clone)]
struct Window {
    /// How far behind the newest a packet may be.
    size: u32,
    newest: Option<u32>,
    /// Bit `sequence % WINDOW_BITS` is set once that packet has arrived.
    seen: [u64; WINDOW_WORDS],
}

impl Window {
    fn new(kind: u8) -> Self {
        let size = if matches!(kind, media::AUDIO | media::SCREEN_AUDIO) {
            AUDIO_WINDOW
        } else {
            WINDOW_BITS
        };
        Self {
            size,
            newest: None,
            seen: [0; WINDOW_WORDS],
        }
    }

    fn bit(sequence: u32) -> (usize, u64) {
        let at = sequence % WINDOW_BITS;
        ((at / 64) as usize, 1 << (at % 64))
    }

    /// Whether `sequence` is new: not seen, and not too far behind.
    fn fresh(&self, sequence: u32) -> bool {
        let Some(newest) = self.newest else {
            return true;
        };
        if sequence > newest {
            return true;
        }
        if newest - sequence >= self.size {
            return false;
        }
        let (word, mask) = Self::bit(sequence);
        self.seen[word] & mask == 0
    }

    /// Note that `sequence` arrived; check it with [`Window::fresh`] first.
    fn record(&mut self, sequence: u32) {
        match self.newest {
            Some(newest) if sequence <= newest => {}
            Some(newest) => {
                // Forget what the window slid past.
                let gap = sequence - newest;
                if gap >= WINDOW_BITS {
                    self.seen = [0; WINDOW_WORDS];
                } else {
                    for passed in 1..=gap {
                        let (word, mask) = Self::bit(newest.wrapping_add(passed));
                        self.seen[word] &= !mask;
                    }
                }
                self.newest = Some(sequence);
            }
            None => self.newest = Some(sequence),
        }
        let (word, mask) = Self::bit(sequence);
        self.seen[word] |= mask;
    }
}

/// One of a sender's keys, with what has arrived under it.
struct Held {
    key: MediaKey,
    /// When it stops opening packets, once a newer key has replaced it.
    until: Option<Instant>,
    windows: Vec<(u8, Window)>,
}

impl Held {
    fn new(key: MediaKey) -> Self {
        Self {
            key,
            until: None,
            windows: Vec::new(),
        }
    }
}

/// Everyone else's media keys: each sender's current one and, for a few
/// seconds after a change, the one before it, so packets in flight during
/// the change still open. Each packet opens at most once, and the windows
/// that check this outlast any jitter buffer.
#[derive(Default)]
pub struct Keyring(std::collections::HashMap<u16, Vec<Held>>);

impl Keyring {
    /// Accept a sender's key; false if refused. A key numbered before the
    /// sender's current one is refused, so an old key handed over again
    /// can't bring back what was sent under it; so is a different key under
    /// the current number.
    pub fn add(&mut self, slot: u16, key: MediaKey) -> bool {
        self.add_at(slot, key, Instant::now())
    }

    fn add_at(&mut self, slot: u16, key: MediaKey, now: Instant) -> bool {
        let held = self.0.entry(slot).or_default();
        held.retain(|h| h.until.is_none_or(|until| now < until));
        let Some(current) = held.last() else {
            held.push(Held::new(key));
            return true;
        };
        // Epochs count up by one per change and wrap at 256.
        let ahead = key.epoch.wrapping_sub(current.key.epoch) as i8;
        if ahead == 0 {
            return current.key == key;
        }
        if ahead < 0 {
            return false;
        }
        // Keep only the key being replaced, and only for a moment.
        let mut previous = held.pop().expect("a current key");
        previous.until = Some(now + PREVIOUS_KEY_GRACE);
        held.clear();
        held.push(previous);
        held.push(Held::new(key));
        true
    }

    pub fn forget(&mut self, slot: u16) {
        self.0.remove(&slot);
    }

    /// Open a forwarded payload from `header.slot`, at most once.
    pub fn open(&mut self, header: &Header, payload: &[u8]) -> Option<Vec<u8>> {
        self.open_at(header, payload, Instant::now())
    }

    fn open_at(&mut self, header: &Header, payload: &[u8], now: Instant) -> Option<Vec<u8>> {
        let epoch = epoch_of(payload)?;
        let held = self
            .0
            .get_mut(&header.slot)?
            .iter_mut()
            .find(|h| h.key.epoch == epoch)?;
        if held.until.is_some_and(|until| now >= until) {
            return None;
        }
        let at = match held.windows.iter().position(|(k, _)| *k == header.kind) {
            Some(at) => at,
            None => {
                held.windows.push((header.kind, Window::new(header.kind)));
                held.windows.len() - 1
            }
        };
        if !held.windows[at].1.fresh(header.sequence) {
            return None;
        }
        let plain = decrypt(&held.key, header, payload).ok()?;
        held.windows[at].1.record(header.sequence);
        Some(plain)
    }
}

/// This device's identity in one call.
pub struct CallIdentity {
    private: PrivateKey,
    public: [u8; 32],
}

struct Len32;
impl KeyType for Len32 {
    fn len(&self) -> usize {
        32
    }
}

/// Who is sealing to whom, bound into the sealing key.
#[derive(Debug, Clone, Copy)]
pub struct Route {
    pub channel: ChannelId,
    pub from_slot: u16,
    pub to_slot: u16,
}

impl CallIdentity {
    pub fn new() -> Result<Self, CryptoError> {
        let private = PrivateKey::generate(&X25519).map_err(|_| CryptoError::Random)?;
        let public: [u8; 32] = private
            .compute_public_key()
            .map_err(|_| CryptoError::Random)?
            .as_ref()
            .try_into()
            .map_err(|_| CryptoError::Random)?;
        Ok(Self { private, public })
    }

    pub fn public(&self) -> [u8; 32] {
        self.public
    }

    /// The key both ends of `route` derive from their X25519 agreement.
    fn pairwise(
        &self,
        theirs: &[u8; 32],
        route: Route,
        sender_public: &[u8; 32],
        receiver_public: &[u8; 32],
    ) -> Result<LessSafeKey, CryptoError> {
        let mut info = Vec::with_capacity(8 + 2 + 2 + 64);
        info.extend_from_slice(&route.channel.to_be_bytes());
        info.extend_from_slice(&route.from_slot.to_be_bytes());
        info.extend_from_slice(&route.to_slot.to_be_bytes());
        info.extend_from_slice(sender_public);
        info.extend_from_slice(receiver_public);
        let mut key = [0u8; 32];
        agreement::agree(
            &self.private,
            UnparsedPublicKey::new(&X25519, theirs),
            CryptoError::Rejected,
            |shared| {
                Salt::new(HKDF_SHA256, KEY_LABEL)
                    .extract(shared)
                    .expand(&[&info], Len32)
                    .and_then(|okm| okm.fill(&mut key))
                    .map_err(|_| CryptoError::Rejected)
            },
        )?;
        Ok(LessSafeKey::new(
            UnboundKey::new(&CHACHA20_POLY1305, &key).expect("32-byte key"),
        ))
    }

    /// Seal `key` for the member with public key `theirs`.
    pub fn seal(
        &self,
        key: &MediaKey,
        theirs: &[u8; 32],
        route: Route,
    ) -> Result<Vec<u8>, CryptoError> {
        let pairwise = self.pairwise(theirs, route, &self.public, theirs)?;
        let nonce: [u8; NONCE_LEN] = random()?;
        let mut body = Vec::with_capacity(33 + TAG_LEN);
        body.push(key.epoch);
        body.extend_from_slice(&key.bytes);
        pairwise
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(KEY_LABEL),
                &mut body,
            )
            .map_err(|_| CryptoError::Rejected)?;
        let mut sealed = nonce.to_vec();
        sealed.extend_from_slice(&body);
        Ok(sealed)
    }

    /// Open a key sealed to us by the member with public key `theirs`.
    pub fn open(
        &self,
        sealed: &[u8],
        theirs: &[u8; 32],
        route: Route,
    ) -> Result<MediaKey, CryptoError> {
        if sealed.len() != SEALED_LEN {
            return Err(CryptoError::Rejected);
        }
        let pairwise = self.pairwise(theirs, route, theirs, &self.public)?;
        let nonce: [u8; NONCE_LEN] = sealed[..NONCE_LEN].try_into().expect("length checked");
        let mut body = sealed[NONCE_LEN..].to_vec();
        let plain = pairwise
            .open_in_place(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(KEY_LABEL),
                &mut body,
            )
            .map_err(|_| CryptoError::Rejected)?;
        Ok(MediaKey {
            epoch: plain[0],
            bytes: plain[1..33].try_into().expect("33 bytes"),
        })
    }
}

const WORDS: [&str; 256] = [
    "acorn",
    "amber",
    "anchor",
    "apple",
    "arrow",
    "aspen",
    "autumn",
    "badger",
    "bamboo",
    "banjo",
    "barley",
    "beacon",
    "beaver",
    "berry",
    "birch",
    "bison",
    "blossom",
    "bonfire",
    "breeze",
    "brook",
    "bubble",
    "buffalo",
    "butter",
    "cabin",
    "cactus",
    "camel",
    "canoe",
    "canyon",
    "caramel",
    "carrot",
    "castle",
    "cedar",
    "cello",
    "cherry",
    "chestnut",
    "cinder",
    "citrus",
    "clover",
    "cobalt",
    "comet",
    "copper",
    "coral",
    "cotton",
    "coyote",
    "cricket",
    "crystal",
    "cypress",
    "daisy",
    "delta",
    "denim",
    "desert",
    "dolphin",
    "dragon",
    "dune",
    "eagle",
    "ember",
    "falcon",
    "feather",
    "fennel",
    "fern",
    "fiddle",
    "finch",
    "fjord",
    "flame",
    "flint",
    "forest",
    "fossil",
    "fox",
    "galaxy",
    "garden",
    "garnet",
    "gazelle",
    "geyser",
    "ginger",
    "glacier",
    "granite",
    "grape",
    "gravel",
    "guitar",
    "harbor",
    "harvest",
    "hazel",
    "heron",
    "hickory",
    "honey",
    "horizon",
    "husky",
    "iceberg",
    "indigo",
    "iris",
    "island",
    "ivory",
    "jade",
    "jaguar",
    "jasmine",
    "jelly",
    "juniper",
    "kayak",
    "kettle",
    "kiwi",
    "koala",
    "lagoon",
    "lantern",
    "lava",
    "lemon",
    "lily",
    "linen",
    "lizard",
    "llama",
    "lotus",
    "lynx",
    "magnet",
    "mango",
    "maple",
    "marble",
    "meadow",
    "melon",
    "meteor",
    "mint",
    "mirror",
    "mist",
    "moose",
    "moss",
    "mountain",
    "mustard",
    "nectar",
    "nest",
    "nickel",
    "nutmeg",
    "oak",
    "oasis",
    "ocean",
    "olive",
    "onyx",
    "orbit",
    "orchid",
    "otter",
    "owl",
    "paddle",
    "panda",
    "papaya",
    "parrot",
    "pebble",
    "pecan",
    "pepper",
    "pine",
    "planet",
    "plum",
    "pollen",
    "pony",
    "poppy",
    "prairie",
    "puffin",
    "pumpkin",
    "quartz",
    "quill",
    "rabbit",
    "radish",
    "raven",
    "reef",
    "ribbon",
    "river",
    "robin",
    "rocket",
    "rose",
    "ruby",
    "saddle",
    "saffron",
    "sage",
    "salmon",
    "sapphire",
    "satin",
    "seal",
    "sequoia",
    "shadow",
    "shell",
    "sierra",
    "silver",
    "sky",
    "slate",
    "sparrow",
    "spruce",
    "squid",
    "star",
    "stone",
    "storm",
    "summit",
    "sunset",
    "swan",
    "tangerine",
    "thistle",
    "thunder",
    "tiger",
    "timber",
    "topaz",
    "trail",
    "tulip",
    "tundra",
    "turtle",
    "valley",
    "velvet",
    "violet",
    "volcano",
    "walnut",
    "walrus",
    "willow",
    "wind",
    "winter",
    "wolf",
    "yarrow",
    "zebra",
    "zephyr",
    "acacia",
    "alpine",
    "aurora",
    "basil",
    "bluebell",
    "bramble",
    "breaker",
    "cairn",
    "candle",
    "caravel",
    "cascade",
    "chalk",
    "cloud",
    "cocoa",
    "compass",
    "crane",
    "crocus",
    "dew",
    "drift",
    "elm",
    "estuary",
    "fable",
    "fig",
    "firefly",
    "frost",
    "gale",
    "gecko",
    "glade",
    "glow",
    "grove",
    "hawk",
    "heather",
    "hollow",
    "ivy",
    "kelp",
    "kindle",
    "lark",
    "lichen",
    "marsh",
    "nebula",
    "nova",
    "pearl",
    "rain",
    "snow",
];

/// Four words from the first four bytes of `hash`, for the call code (see
/// [`crate::code`]).
pub(crate) fn words(hash: &[u8]) -> String {
    hash[..4]
        .iter()
        .map(|byte| WORDS[*byte as usize])
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(sequence: u32) -> Header {
        Header {
            channel: 9,
            kind: 1,
            slot: 2,
            sequence,
        }
    }

    #[test]
    fn media_round_trips_and_resists_tampering() {
        let key = MediaKey::random(0).unwrap();
        let sealed = encrypt(&key, &header(7), b"opus frame");
        assert_eq!(sealed.len(), 10 + OVERHEAD);
        assert_eq!(decrypt(&key, &header(7), &sealed).unwrap(), b"opus frame");
        assert!(
            decrypt(&key, &header(8), &sealed).is_err(),
            "sequence is bound"
        );
        let moved = Header {
            slot: 3,
            ..header(7)
        };
        assert!(decrypt(&key, &moved, &sealed).is_err(), "sender is bound");
        let mut flipped = sealed.clone();
        flipped[3] ^= 1;
        assert!(decrypt(&key, &header(7), &flipped).is_err());
        assert!(
            decrypt(&key.next().unwrap(), &header(7), &sealed).is_err(),
            "old key only"
        );
    }

    #[test]
    fn keys_reach_only_their_recipient() {
        let (alice, bob, eve) = (
            CallIdentity::new().unwrap(),
            CallIdentity::new().unwrap(),
            CallIdentity::new().unwrap(),
        );
        let key = MediaKey::random(4).unwrap();
        let route = Route {
            channel: 1,
            from_slot: 0,
            to_slot: 1,
        };
        let sealed = alice.seal(&key, &bob.public(), route).unwrap();
        assert_eq!(sealed.len(), SEALED_LEN);
        assert_eq!(bob.open(&sealed, &alice.public(), route).unwrap(), key);
        assert!(eve.open(&sealed, &alice.public(), route).is_err());
        let rerouted = Route {
            to_slot: 2,
            ..route
        };
        assert!(
            bob.open(&sealed, &alice.public(), rerouted).is_err(),
            "route is bound"
        );
    }

    #[test]
    fn words_are_four_of_256() {
        assert_eq!(words(&[0, 1, 255, 3]), "acorn amber snow apple");
        let unique: std::collections::HashSet<_> = WORDS.iter().collect();
        assert_eq!(unique.len(), 256);
    }

    #[test]
    fn each_packet_opens_once_even_after_the_buffer_forgets_it() {
        let key = MediaKey::random(0).unwrap();
        let mut ring = Keyring::default();
        assert!(ring.add(2, key.clone()));
        let packet = |sequence| (header(sequence), encrypt(&key, &header(sequence), b"x"));
        let (h, p) = packet(10);
        assert!(ring.open(&h, &p).is_some());
        assert!(ring.open(&h, &p).is_none(), "a replay");
        // Out of order but new: fine.
        let (h9, p9) = packet(9);
        assert!(ring.open(&h9, &p9).is_some());
        assert!(ring.open(&h9, &p9).is_none());
        // Audio far behind the newest is refused, seen or not.
        let (h, p) = packet(10 + AUDIO_WINDOW);
        assert!(ring.open(&h, &p).is_some());
        let (h, p) = packet(8);
        assert!(ring.open(&h, &p).is_none(), "too old");
        // A forged packet doesn't use up its sequence number.
        let (h, mut p) = packet(500);
        p[2] ^= 1;
        assert!(ring.open(&h, &p).is_none());
        let (h, p) = packet(500);
        assert!(ring.open(&h, &p).is_some());
        // Video gets a wider window, for pieces arriving out of order.
        let video = |sequence| Header {
            kind: media::SCREEN_VIDEO,
            ..header(sequence)
        };
        let (h, p) = (video(2000), encrypt(&key, &video(2000), b"v"));
        assert!(ring.open(&h, &p).is_some());
        let (h, p) = (video(1500), encrypt(&key, &video(1500), b"v"));
        assert!(ring.open(&h, &p).is_some());
        assert!(ring.open(&h, &p).is_none());
        // A jump far ahead clears the window rather than wrapping into it.
        let (h, p) = (video(9000), encrypt(&key, &video(9000), b"v"));
        assert!(ring.open(&h, &p).is_some());
        let (h, p) = (video(9000 - 1024), encrypt(&key, &video(9000 - 1024), b"v"));
        assert!(ring.open(&h, &p).is_none(), "just out of the window");
        let (h, p) = (video(9000 - 1023), encrypt(&key, &video(9000 - 1023), b"v"));
        assert!(ring.open(&h, &p).is_some());
    }

    #[test]
    fn old_keys_expire_and_cant_come_back() {
        let now = Instant::now();
        let first = MediaKey::random(4).unwrap();
        let second = first.next().unwrap();
        let mut ring = Keyring::default();
        assert!(ring.add_at(2, first.clone(), now));
        assert!(ring.add_at(2, first.clone(), now), "the same key again");
        assert!(
            !ring.add_at(2, MediaKey::random(4).unwrap(), now),
            "another key under the same number"
        );
        let early = header(1);
        let sealed = encrypt(&first, &early, b"before");
        assert!(ring.add_at(2, second.clone(), now));
        // Packets in flight during the change still open, for a moment.
        let late = header(2);
        let in_flight = encrypt(&first, &late, b"during");
        assert!(ring.open_at(&late, &in_flight, now).is_some());
        let later = header(3);
        let stale = encrypt(&first, &later, b"after");
        assert!(
            ring.open_at(&later, &stale, now + PREVIOUS_KEY_GRACE)
                .is_none(),
            "the old key has expired"
        );
        // Handing the old key over again doesn't bring it back.
        assert!(!ring.add_at(2, first.clone(), now + PREVIOUS_KEY_GRACE));
        assert!(
            ring.open_at(&early, &sealed, now + PREVIOUS_KEY_GRACE)
                .is_none()
        );
        let fresh = header(4);
        let current = encrypt(&second, &fresh, b"now");
        assert!(
            ring.open_at(&fresh, &current, now + PREVIOUS_KEY_GRACE)
                .is_some()
        );
        // Epochs wrap at 256 and still count as newer.
        let mut ring = Keyring::default();
        let last = MediaKey::random(255).unwrap();
        assert!(ring.add_at(1, last.clone(), now));
        assert!(ring.add_at(1, last.next().unwrap(), now));
        assert_eq!(last.next().unwrap().epoch, 0);
    }
}
