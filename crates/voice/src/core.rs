//! The device-independent heart of a call: microphone audio in, encrypted
//! datagrams out; datagrams in, mixed speaker audio out. Everything is 48 kHz
//! `f32` in 10 ms (capture) and 20 ms (playout) frames: mono for voices,
//! stereo for the sound of a screen being watched.

use std::collections::{BTreeMap, HashMap};

use aec3::nodes::audio::AudioFormat;
use aec3::pipelines::linear;
use campfire_proto::{ChannelId, media};
use mousiki::{Application, Bandwidth, Bitrate, Channels, Decoder, Encoder, Signal};

use crate::crypto::{self, Header, Keyring, MediaKey};

pub const RATE: u32 = 48_000;
/// Samples in 10 ms, the echo canceller's step.
pub const STEP: usize = 480;
/// Samples in 20 ms, one Opus frame.
pub const FRAME: usize = 960;
const BITRATE: i32 = 24_000;
const MAX_PACKET: usize = 1000;
/// Packets buffered before a speaker starts playing.
const START_DEPTH: usize = 3;
/// More than this and the buffer skips ahead to catch up.
const MAX_DEPTH: usize = 12;
/// How quickly a speaking indicator fades.
const LEVEL_DECAY: f32 = 0.85;

/// One speaker's incoming audio: reordering, loss concealment, decoding.
struct Jitter {
    channels: Channels,
    decoder: Decoder,
    packets: BTreeMap<u32, Vec<u8>>,
    next: Option<u32>,
    /// The last packet played. Kept when the buffer runs dry, so nothing from
    /// before it is taken in again.
    played: Option<u32>,
    playing: bool,
    level: f32,
}

impl Jitter {
    fn new() -> Self {
        Self::with_channels(Channels::Mono)
    }

    fn with_channels(channels: Channels) -> Self {
        Self {
            channels,
            decoder: Decoder::new(RATE, channels).expect("valid decoder settings"),
            packets: BTreeMap::new(),
            next: None,
            played: None,
            playing: false,
            level: 0.0,
        }
    }

    /// Decode one packet (or rebuild a lost one from the next's redundancy).
    /// The packets come from other people's devices, so a decoder bug that
    /// panics on a malformed one costs that packet and a fresh decoder, not
    /// the call.
    fn decode(&mut self, packet: &[u8], out: &mut [f32], redundancy: bool) -> bool {
        let decoder = &mut self.decoder;
        let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            decoder.decode_float(packet, out, redundancy).is_ok()
        }));
        decoded.unwrap_or_else(|_| {
            self.decoder = Decoder::new(RATE, self.channels).expect("valid decoder settings");
            false
        })
    }

    fn push(&mut self, sequence: u32, packet: Vec<u8>) {
        if self.next.is_some_and(|next| sequence < next)
            || self.played.is_some_and(|played| sequence <= played)
        {
            return;
        }
        self.packets.insert(sequence, packet);
        if self.packets.len() > MAX_DEPTH {
            // Fell behind: jump to a little before the newest packet.
            let newest = *self.packets.keys().next_back().expect("not empty");
            let resume = newest.saturating_sub(START_DEPTH as u32 - 1);
            self.packets = self.packets.split_off(&resume);
            self.next = Some(resume);
        }
    }

    /// The next 20 ms (`FRAME` samples per channel, interleaved), or false
    /// while waiting for enough audio.
    fn pop(&mut self, out: &mut [f32]) -> bool {
        if !self.playing {
            if self.packets.len() < START_DEPTH {
                return false;
            }
            self.playing = true;
            self.next = self.packets.keys().next().copied();
        }
        let Some(next) = self.next else {
            return false;
        };
        let decoded = match self.packets.remove(&next) {
            Some(packet) => self.decode(&packet, out, false),
            None if !self.packets.is_empty() => {
                // Lost: recover from the next packet's redundancy if it has
                // some, otherwise conceal.
                let after = self.packets.get(&(next + 1)).cloned();
                match after {
                    Some(packet) => self.decode(&packet, out, true),
                    None => self.conceal(out),
                }
            }
            None => {
                // Ran dry: wait to refill, as if starting again.
                self.playing = false;
                self.next = None;
                return false;
            }
        };
        self.next = Some(next.wrapping_add(1));
        self.played = Some(next);
        if !decoded {
            out.fill(0.0);
        }
        let rms = (out.iter().map(|s| s * s).sum::<f32>() / out.len() as f32).sqrt();
        self.level = self.level.max(rms).max(self.level * LEVEL_DECAY);
        true
    }

    fn conceal(&mut self, out: &mut [f32]) -> bool {
        let mut pcm = vec![0i16; out.len()];
        let decoder = &mut self.decoder;
        let concealed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            decoder.conceal(&mut pcm).is_ok()
        }));
        match concealed {
            Ok(true) => {
                for (sample, value) in out.iter_mut().zip(pcm) {
                    *sample = f32::from(value) / 32768.0;
                }
                true
            }
            Ok(false) => false,
            Err(_) => {
                self.decoder = Decoder::new(RATE, self.channels).expect("valid decoder settings");
                false
            }
        }
    }
}

/// Short sounds that tell people something happened in the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cue {
    /// Someone joined, or you did: two notes going up.
    Joined,
    /// Someone left: the same notes going down.
    Left,
}

impl Cue {
    /// The cue as samples at [`RATE`].
    fn samples(self) -> Vec<f32> {
        let (low, high) = (659.25, 880.0);
        let notes = match self {
            Cue::Joined => [(low, 0.09), (high, 0.13)],
            Cue::Left => [(high, 0.09), (low, 0.13)],
        };
        let mut out = Vec::new();
        for (frequency, seconds) in notes {
            let count = (RATE as f32 * seconds) as usize;
            for i in 0..count {
                let t = i as f32 / RATE as f32;
                // Soft start and end, so it doesn't click.
                let envelope = (i as f32 / 240.0).min(1.0) * ((count - i) as f32 / 960.0).min(1.0);
                out.push(0.16 * envelope * (t * frequency * std::f32::consts::TAU).sin());
            }
        }
        out
    }
}

pub struct Core {
    channel: ChannelId,
    slot: u16,
    key: MediaKey,
    keys: Keyring,
    encoder: Encoder,
    echo: linear::LinearPipeline,
    pending: Vec<f32>,
    sequence: u32,
    speakers: HashMap<u16, Jitter>,
    /// The screen being watched, and its sound.
    watching: Option<(u16, Jitter)>,
    /// What a watched screen's sound is multiplied by.
    share_gain: f32,
    pub muted: bool,
    pub deafened: bool,
    level: f32,
    /// Cue sounds waiting to play.
    cues: std::collections::VecDeque<f32>,
}

impl Core {
    pub fn new(channel: ChannelId, slot: u16, key: MediaKey) -> Self {
        // Wideband speech keeps Opus in its SILK speech mode: clear voices
        // ("HD voice") at a low bitrate, and none of the music-mode code.
        let mut encoder = Encoder::builder(RATE, Channels::Mono, Application::Voip)
            .bitrate(Bitrate::Bits(BITRATE))
            .max_bandwidth(Bandwidth::Wideband)
            .signal(Signal::Voice)
            .build()
            .expect("valid encoder settings");
        // Redundancy so one lost packet can be rebuilt from the next.
        let _ = encoder.set_inband_fec(true);
        let _ = encoder.set_packet_loss_perc(10);
        let format = AudioFormat::ten_ms(RATE, 1);
        let echo = linear::builder(format, format)
            .build()
            .expect("valid echo canceller settings");
        Self {
            channel,
            slot,
            key,
            keys: Keyring::default(),
            encoder,
            echo,
            pending: Vec::with_capacity(FRAME),
            sequence: 0,
            speakers: HashMap::new(),
            watching: None,
            share_gain: 1.0,
            muted: false,
            deafened: false,
            level: 0.0,
            cues: std::collections::VecDeque::new(),
        }
    }

    /// Play a cue over the call.
    pub fn cue(&mut self, cue: Cue) {
        // Don't let cues pile up if many people come and go at once.
        if self.cues.len() < RATE as usize {
            self.cues.extend(cue.samples());
        }
    }

    pub fn key(&self) -> &MediaKey {
        &self.key
    }

    pub fn set_key(&mut self, key: MediaKey) {
        self.key = key;
    }

    /// Accept a sender's key, keeping the one before it for a moment; false
    /// if refused (see [`Keyring::add`]).
    pub fn add_key(&mut self, slot: u16, key: MediaKey) -> bool {
        self.keys.add(slot, key)
    }

    /// Forget someone who left.
    pub fn forget(&mut self, slot: u16) {
        self.keys.forget(slot);
        self.speakers.remove(&slot);
        if self.watching.as_ref().is_some_and(|(s, _)| *s == slot) {
            self.watching = None;
        }
    }

    /// Play the sound of the screen shared from `slot`, or of none.
    pub fn watch(&mut self, slot: Option<u16>) {
        if self.watching.as_ref().map(|(s, _)| *s) != slot {
            self.watching = slot.map(|slot| (slot, Jitter::with_channels(Channels::Stereo)));
        }
    }

    /// How loud a watched screen's sound plays, from 0 (silent) to 1 (as
    /// sent). Loudness is heard roughly as the square of the gain, so the
    /// gain follows the volume's square to make the steps feel even.
    pub fn set_share_volume(&mut self, volume: f32) {
        let volume = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.share_gain = volume * volume;
    }

    /// Feed 10 ms of microphone audio; returns a datagram every 20 ms.
    pub fn capture(&mut self, frame: &[f32]) -> Option<Vec<u8>> {
        debug_assert_eq!(frame.len(), STEP);
        let mut cleaned = [0.0f32; STEP];
        let produced = self
            .echo
            .process_capture_frame(frame, &mut cleaned)
            .unwrap_or(false);
        let cleaned: &[f32] = if produced { &cleaned } else { frame };
        let rms = (cleaned.iter().map(|s| s * s).sum::<f32>() / STEP as f32).sqrt();
        self.level = if self.muted {
            0.0
        } else {
            self.level.max(rms).max(self.level * LEVEL_DECAY)
        };
        self.pending.extend_from_slice(cleaned);
        if self.pending.len() < FRAME {
            return None;
        }
        let samples: Vec<f32> = self.pending.drain(..FRAME).collect();
        if self.muted {
            return None;
        }
        let mut packet = [0u8; MAX_PACKET];
        let size = self.encoder.encode_float(&samples, &mut packet).ok()?;
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        let header = Header {
            channel: self.channel,
            kind: media::AUDIO,
            slot: self.slot,
            sequence,
        };
        let mut datagram = media::sent(media::AUDIO, sequence).to_vec();
        datagram.extend_from_slice(&crypto::encrypt(&self.key, &header, &packet[..size]));
        Some(datagram)
    }

    /// Take in a forwarded datagram.
    pub fn receive(&mut self, datagram: &[u8]) {
        let Some((kind, slot, sequence, payload)) = media::parse_forwarded(datagram) else {
            return;
        };
        if slot == self.slot {
            return;
        }
        let header = Header {
            channel: self.channel,
            kind,
            slot,
            sequence,
        };
        let wanted = match kind {
            media::AUDIO => true,
            media::SCREEN_AUDIO => self.watching.as_ref().is_some_and(|(s, _)| *s == slot),
            _ => false,
        };
        if !wanted {
            return;
        }
        // Each packet opens once, however often it's sent.
        let Some(packet) = self.keys.open(&header, payload) else {
            return;
        };
        let jitter = match &mut self.watching {
            Some((_, jitter)) if kind == media::SCREEN_AUDIO => jitter,
            _ => self.speakers.entry(slot).or_insert_with(Jitter::new),
        };
        jitter.push(sequence, packet);
    }

    /// The next 20 ms of everyone else mixed, in mono.
    pub fn playout(&mut self) -> [f32; FRAME] {
        let stereo = self.playout_stereo();
        let mut mono = [0.0f32; FRAME];
        for (out, pair) in mono.iter_mut().zip(stereo.as_chunks::<2>().0) {
            *out = (pair[0] + pair[1]) / 2.0;
        }
        mono
    }

    /// The next 20 ms of everyone else, mixed in stereo (interleaved) with
    /// the sound of the screen being watched. It is also what the echo
    /// canceller learns to remove from the microphone.
    pub fn playout_stereo(&mut self) -> [f32; FRAME * 2] {
        let mut voices = [0.0f32; FRAME];
        let mut frame = [0.0f32; FRAME];
        for speaker in self.speakers.values_mut() {
            if speaker.pop(&mut frame) {
                for (out, sample) in voices.iter_mut().zip(frame) {
                    *out += sample;
                }
            } else {
                speaker.level *= LEVEL_DECAY;
            }
        }
        let mut mixed = [0.0f32; FRAME * 2];
        for (pair, voice) in mixed.as_chunks_mut::<2>().0.iter_mut().zip(voices) {
            *pair = [voice, voice];
        }
        if let Some((_, sound)) = &mut self.watching {
            let mut shared = [0.0f32; FRAME * 2];
            if sound.pop(&mut shared) {
                for (out, sample) in mixed.iter_mut().zip(shared) {
                    *out += sample * self.share_gain;
                }
            }
        }
        for sample in &mut mixed {
            *sample = sample.clamp(-1.0, 1.0);
        }
        if self.deafened {
            mixed.fill(0.0);
        }
        // Cues play even when deafened, and go through the echo canceller
        // like everything else, so others don't hear them.
        for pair in mixed.as_chunks_mut::<2>().0 {
            if let Some(cue) = self.cues.pop_front() {
                *pair = pair.map(|s| (s + cue).clamp(-1.0, 1.0));
            }
        }
        let mut mono = [0.0f32; FRAME];
        for (out, pair) in mono.iter_mut().zip(mixed.as_chunks::<2>().0) {
            *out = (pair[0] + pair[1]) / 2.0;
        }
        for step in mono.as_chunks::<STEP>().0 {
            let _ = self.echo.handle_render_frame(step);
        }
        mixed
    }

    /// How loud each speaker is right now, 0 to 1, with this device's own
    /// slot included.
    pub fn levels(&self) -> Vec<(u16, f32)> {
        let mut levels: Vec<(u16, f32)> = self
            .speakers
            .iter()
            .map(|(slot, speaker)| (*slot, speaker.level))
            .collect();
        levels.push((self.slot, self.level));
        levels
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(step: usize) -> Vec<f32> {
        (0..STEP)
            .map(|i| {
                let t = (step * STEP + i) as f32 / RATE as f32;
                0.3 * (t * 440.0 * std::f32::consts::TAU).sin()
            })
            .collect()
    }

    fn energy(frame: &[f32]) -> f32 {
        frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32
    }

    #[test]
    fn a_tone_crosses_the_call() {
        let alice_key = MediaKey::random(0).unwrap();
        let mut alice = Core::new(5, 0, alice_key.clone());
        let mut bob = Core::new(5, 1, MediaKey::random(0).unwrap());
        let mut heard = 0.0;
        for step in 0..100 {
            if let Some(datagram) = alice.capture(&tone(step)) {
                if step == 10 {
                    // Before bob has the key: dropped, not played.
                    bob.receive(&media::forward(&datagram, 0).unwrap());
                    continue;
                }
                if step == 11 {
                    bob.add_key(0, alice_key.clone());
                }
                bob.receive(&media::forward(&datagram, 0).unwrap());
            }
            if step % 2 == 1 {
                heard += energy(&bob.playout());
            }
        }
        assert!(heard > 0.5, "bob hears alice (energy {heard})");
        let level = bob
            .levels()
            .into_iter()
            .find(|(slot, _)| *slot == 0)
            .unwrap()
            .1;
        assert!(level > 0.05, "alice shows as speaking ({level})");
    }

    #[test]
    fn muted_and_deafened() {
        let key = MediaKey::random(0).unwrap();
        let mut alice = Core::new(5, 0, key.clone());
        alice.muted = true;
        assert!((0..10).all(|step| alice.capture(&tone(step)).is_none()));
        let mut bob = Core::new(5, 1, MediaKey::random(0).unwrap());
        bob.add_key(0, key.clone());
        let mut talker = Core::new(5, 0, key);
        bob.deafened = true;
        for step in 0..40 {
            if let Some(datagram) = talker.capture(&tone(step)) {
                bob.receive(&media::forward(&datagram, 0).unwrap());
            }
            if step % 2 == 1 {
                assert_eq!(energy(&bob.playout()), 0.0);
            }
        }
    }

    #[test]
    fn old_audio_isnt_played_again_after_a_pause() {
        let key = MediaKey::random(0).unwrap();
        let mut alice = Core::new(5, 0, key.clone());
        let mut bob = Core::new(5, 1, MediaKey::random(0).unwrap());
        bob.add_key(0, key);
        let datagrams: Vec<Vec<u8>> = (0..40)
            .filter_map(|step| alice.capture(&tone(step)))
            .map(|d| media::forward(&d, 0).unwrap())
            .collect();
        let mut heard = 0.0;
        for datagram in &datagrams {
            bob.receive(datagram);
            heard += energy(&bob.playout());
        }
        assert!(heard > 0.5, "it plays the first time ({heard})");
        // Alice mutes: Bob's buffer runs dry and starts over.
        for _ in 0..10 {
            bob.playout();
        }
        // The server sends her old packets again: nothing plays.
        let mut replayed = 0.0;
        for datagram in &datagrams {
            bob.receive(datagram);
            replayed += energy(&bob.playout());
        }
        assert_eq!(replayed, 0.0);
    }

    #[test]
    fn lost_and_reordered_packets_still_play() {
        let key = MediaKey::random(0).unwrap();
        let mut alice = Core::new(5, 0, key.clone());
        let mut bob = Core::new(5, 1, MediaKey::random(0).unwrap());
        bob.add_key(0, key);
        let mut datagrams = Vec::new();
        for step in 0..60 {
            if let Some(datagram) = alice.capture(&tone(step)) {
                datagrams.push(media::forward(&datagram, 0).unwrap());
            }
        }
        // Drop every fifth packet and swap neighbours.
        let mut shuffled: Vec<Vec<u8>> = datagrams
            .into_iter()
            .enumerate()
            .filter(|(i, _)| i % 5 != 4)
            .map(|(_, d)| d)
            .collect();
        for pair in shuffled.chunks_mut(2) {
            pair.reverse();
        }
        let mut frames = 0;
        for datagram in &shuffled {
            bob.receive(datagram);
            if energy(&bob.playout()) > 0.001 {
                frames += 1;
            }
        }
        assert!(frames > 15, "most of it plays ({frames} frames)");
    }
}

#[cfg(test)]
mod watching {
    use super::*;
    use crate::share::{SOUND_FRAME, SoundSharer};

    fn music(step: usize) -> Vec<f32> {
        (0..SOUND_FRAME / 2)
            .flat_map(|i| {
                let t = (step * SOUND_FRAME / 2 + i) as f32 / RATE as f32;
                // A different note on each side.
                [
                    0.3 * (t * 440.0 * std::f32::consts::TAU).sin(),
                    0.3 * (t * 660.0 * std::f32::consts::TAU).sin(),
                ]
            })
            .collect()
    }

    fn sides(frame: &[f32]) -> (f32, f32) {
        let (mut left, mut right) = (0.0, 0.0);
        for pair in frame.as_chunks::<2>().0 {
            left += pair[0] * pair[0];
            right += pair[1] * pair[1];
        }
        (left, right)
    }

    #[test]
    fn a_screens_sound_plays_in_stereo_only_while_watched() {
        let key = MediaKey::random(0).unwrap();
        let mut sharer = SoundSharer::new(5, 2, key.clone(), Default::default());
        let mut bob = Core::new(5, 1, MediaKey::random(0).unwrap());
        bob.add_key(2, key);
        let datagrams: Vec<Vec<u8>> = (0..40)
            .flat_map(|step| sharer.push(&music(step)))
            .map(|d| media::forward(&d, 2).unwrap())
            .collect();

        // Not watching: nothing.
        for datagram in &datagrams[..10] {
            bob.receive(datagram);
            assert_eq!(sides(&bob.playout_stereo()), (0.0, 0.0));
        }
        // Watching someone else: still nothing.
        bob.watch(Some(7));
        for datagram in &datagrams[10..20] {
            bob.receive(datagram);
            assert_eq!(sides(&bob.playout_stereo()), (0.0, 0.0));
        }
        // Watching the sharer: both sides play.
        bob.watch(Some(2));
        let (mut left, mut right) = (0.0, 0.0);
        for datagram in &datagrams[20..] {
            bob.receive(datagram);
            let (l, r) = sides(&bob.playout_stereo());
            left += l;
            right += r;
        }
        assert!(left > 1.0 && right > 1.0, "left {left}, right {right}");
        // At half volume the gain is a quarter: a sixteenth of the power.
        let mut played = |bob: &mut Core, from: usize| -> f32 {
            let mut power = 0.0;
            for step in from..from + 20 {
                for datagram in sharer.push(&music(step)) {
                    bob.receive(&media::forward(&datagram, 2).unwrap());
                }
                let (l, r) = sides(&bob.playout_stereo());
                power += l + r;
            }
            power
        };
        let full = played(&mut bob, 100);
        bob.set_share_volume(0.5);
        let half = played(&mut bob, 200);
        let ratio = half / full;
        assert!((0.04..0.09).contains(&ratio), "{ratio}");
        bob.set_share_volume(0.0);
        assert_eq!(played(&mut bob, 300), 0.0, "silent");
        bob.set_share_volume(1.0);
        // Deafened: silence.
        bob.deafened = true;
        bob.watch(None);
        bob.watch(Some(2));
        for step in 40..50 {
            for datagram in sharer.push(&music(step)) {
                bob.receive(&media::forward(&datagram, 2).unwrap());
            }
            assert_eq!(sides(&bob.playout_stereo()), (0.0, 0.0));
        }
    }
}

#[cfg(test)]
mod budget {
    use super::*;

    /// Bytes per second one speaker sends, measured on a speech-like signal
    /// (a pitched voice with syllable-rate loudness changes and breath
    /// noise). docs/CALLS.md quotes this.
    #[test]
    fn cues_play_once_and_quietly() {
        let mut core = Core::new(1, 0, MediaKey::random(0).unwrap());
        core.cue(Cue::Joined);
        let mut energy = 0.0;
        let mut loudest = 0.0f32;
        for _ in 0..20 {
            for s in core.playout() {
                energy += s * s;
                loudest = loudest.max(s.abs());
            }
        }
        assert!(energy > 1.0, "it plays");
        assert!(loudest <= 0.2, "not loud ({loudest})");
        let after: f32 = core.playout().iter().map(|s| s.abs()).sum();
        assert_eq!(after, 0.0, "and stops");
    }

    #[test]
    fn measured_bitrate() {
        let mut core = Core::new(1, 0, MediaKey::random(0).unwrap());
        let mut seed: u32 = 1;
        let mut noise = move || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) as f32 / 32768.0 - 1.0
        };
        let seconds = 10;
        let mut bytes = 0;
        let mut packets = 0;
        for step in 0..(seconds * 100) {
            let frame: Vec<f32> = (0..STEP)
                .map(|i| {
                    let t = (step * STEP + i) as f32 / RATE as f32;
                    let syllable = (0.5 + 0.5 * (t * 4.0 * std::f32::consts::TAU).sin()).powi(2);
                    let voice = (t * 140.0 * std::f32::consts::TAU).sin()
                        + 0.5 * (t * 280.0 * std::f32::consts::TAU).sin()
                        + 0.25 * (t * 420.0 * std::f32::consts::TAU).sin();
                    0.2 * syllable * voice + 0.01 * noise()
                })
                .collect();
            if let Some(datagram) = core.capture(&frame) {
                bytes += datagram.len();
                packets += 1;
            }
        }
        let per_second = bytes / seconds;
        let packet_rate = packets / seconds;
        println!("{per_second} bytes/s of datagrams, {packet_rate} packets/s");
        assert_eq!(packet_rate, 50);
        // Measured at about 4,200: Opus near 24.5 kbit/s plus 23 bytes of
        // header and authentication per packet.
        assert!((3_000..5_000).contains(&per_second), "{per_second}");
    }
}
