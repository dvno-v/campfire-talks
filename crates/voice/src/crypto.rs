//! End-to-end encryption of call media.
//!
//! See `docs/CALLS.md` for the design. In short: each device in a call has
//! an X25519 key pair made for that call, and a random media key. It seals
//! its media key to every other member with a key derived from their X25519
//! agreement, and the server only relays the sealed result. Media is
//! encrypted with ChaCha20-Poly1305 under the sender's media key, with the
//! datagram header as associated data. When someone leaves, everyone makes
//! a new media key, so the leaver can't follow what comes after.

use aws_lc_rs::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use aws_lc_rs::agreement::{self, PrivateKey, UnparsedPublicKey, X25519};
use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::hkdf::{HKDF_SHA256, KeyType, Salt};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use campfire_proto::{ChannelId, MEDIA_VERSION};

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

    /// The next key, for after someone leaves.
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

/// Everyone else's media keys: each sender's current one and the one before
/// it, so packets in flight during a change still open.
#[derive(Default)]
pub struct Keyring(std::collections::HashMap<u16, Vec<MediaKey>>);

impl Keyring {
    pub fn add(&mut self, slot: u16, key: MediaKey) {
        let keys = self.0.entry(slot).or_default();
        keys.retain(|k| k.epoch != key.epoch);
        keys.push(key);
        if keys.len() > 2 {
            keys.remove(0);
        }
    }

    pub fn forget(&mut self, slot: u16) {
        self.0.remove(&slot);
    }

    /// Open a forwarded payload from `slot`.
    pub fn open(&self, header: &Header, payload: &[u8]) -> Option<Vec<u8>> {
        let epoch = epoch_of(payload)?;
        let key = self
            .0
            .get(&header.slot)?
            .iter()
            .find(|k| k.epoch == epoch)?;
        decrypt(key, header, payload).ok()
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

/// Four words everyone in a call sees alike exactly when they all see the
/// same people. Comparing it out loud catches a server that slipped in a
/// listener or swapped someone's key.
pub fn call_code(public_keys: &[[u8; 32]]) -> String {
    let mut keys = public_keys.to_vec();
    keys.sort_unstable();
    keys.dedup();
    let mut input = b"campfire call code v1".to_vec();
    for key in &keys {
        input.extend_from_slice(key);
    }
    let hash = digest(&SHA256, &input);
    hash.as_ref()[..4]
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
    fn call_codes_match_only_for_the_same_people() {
        let (a, b, c) = ([1u8; 32], [2u8; 32], [3u8; 32]);
        assert_eq!(call_code(&[a, b]), call_code(&[b, a]));
        assert_ne!(call_code(&[a, b]), call_code(&[a, b, c]));
        assert_eq!(call_code(&[a, b]).split(' ').count(), 4);
        let unique: std::collections::HashSet<_> = WORDS.iter().collect();
        assert_eq!(unique.len(), 256);
    }
}
