//! Sharing a screen in a call and watching someone else's.
//!
//! [`Sharer`] and [`Viewer`] turn pictures into encrypted datagrams and back;
//! [`Sharing`] and [`Watching`] run them on their own threads, with the
//! sender paced to its [`Quality`]'s rate so a share never floods anyone's
//! upload. A share can carry the computer's sound too ([`SoundSharer`]),
//! which the call's audio engine plays for those watching.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use campfire_proto::{ChannelId, media};
use image::RgbaImage;
use mousiki::{Application, Bitrate, Channels, Signal};

use crate::core::RATE;
use crate::crypto::{self, Header, Keyring, MediaKey};
use crate::screen::{Decoder, Encoder};
use crate::video::{VideoDecoder, VideoEncoder};

/// How often a watcher without a picture asks again.
const ASK_AGAIN: Duration = Duration::from_millis(1500);
/// A watcher asks for a keyframe at most this often.
const ASK_GAP: Duration = Duration::from_millis(500);

/// How a screen is shared, chosen by the sharer for each share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quality {
    /// Still pictures in lossless tiles, up to 10 a second: sharpest for
    /// documents and code, and the least data.
    #[default]
    Text,
    /// Video fitting 1280×720, 30 pictures a second.
    Hd720,
    /// Video fitting 1920×1080, 30 pictures a second.
    Hd1080,
}

impl Quality {
    /// The largest picture sent; bigger screens are scaled down to fit.
    pub fn max_size(self) -> (u32, u32) {
        match self {
            Quality::Text => (crate::screen::MAX_WIDTH, crate::screen::MAX_HEIGHT),
            Quality::Hd720 => (1280, 720),
            Quality::Hd1080 => (1920, 1080),
        }
    }

    /// How often a picture is taken.
    pub fn interval(self) -> Duration {
        match self {
            Quality::Text => Duration::from_millis(100),
            Quality::Hd720 | Quality::Hd1080 => Duration::from_micros(33_333),
        }
    }

    /// What the video encoder aims at, in bits a second.
    fn bitrate(self) -> u32 {
        match self {
            Quality::Text => 0,
            Quality::Hd720 => 3_000_000,
            Quality::Hd1080 => 6_000_000,
        }
    }

    /// Bytes a second the share's pictures may send. Video gets room above
    /// its aim for keyframes, which are several times a normal picture.
    pub fn send_rate(self) -> u32 {
        match self {
            // 2 Mbit/s.
            Quality::Text => 250_000,
            other => other.bitrate() / 8 * 7 / 5,
        }
    }

    /// The name kept in preferences.
    pub fn name(self) -> &'static str {
        match self {
            Quality::Text => "text",
            Quality::Hd720 => "720p",
            Quality::Hd1080 => "1080p",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [Quality::Text, Quality::Hd720, Quality::Hd1080]
            .into_iter()
            .find(|q| q.name() == name)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

enum Pictures {
    Tiles(Encoder),
    Video(Box<VideoEncoder>),
}

/// Turns pictures of this device's screen into encrypted datagrams.
pub struct Sharer {
    channel: ChannelId,
    slot: u16,
    key: MediaKey,
    /// Shared with any earlier share in the same call, so a sequence number
    /// is never used twice under one key.
    sequence: Arc<AtomicU32>,
    quality: Quality,
    pictures: Pictures,
}

impl Sharer {
    pub fn new(
        channel: ChannelId,
        slot: u16,
        key: MediaKey,
        sequence: Arc<AtomicU32>,
        quality: Quality,
    ) -> Result<Self, String> {
        let pictures = match quality {
            Quality::Text => Pictures::Tiles(Encoder::new()),
            video => {
                let fps = 1.0 / video.interval().as_secs_f32();
                Pictures::Video(Box::new(VideoEncoder::new(video.bitrate(), fps)?))
            }
        };
        Ok(Self {
            channel,
            slot,
            key,
            sequence,
            quality,
            pictures,
        })
    }

    pub fn quality(&self) -> Quality {
        self.quality
    }

    pub fn set_key(&mut self, key: MediaKey) {
        self.key = key;
    }

    /// Send the whole picture next time, for a viewer who just arrived or
    /// lost some of it.
    pub fn refresh(&mut self) {
        match &mut self.pictures {
            Pictures::Tiles(encoder) => encoder.refresh(),
            Pictures::Video(encoder) => encoder.refresh(),
        }
    }

    /// Whether a still screen should be encoded again.
    pub fn due(&self) -> bool {
        match &self.pictures {
            Pictures::Tiles(encoder) => encoder.due(),
            Pictures::Video(encoder) => encoder.due(),
        }
    }

    /// The datagrams for one picture.
    pub fn frame(&mut self, image: &RgbaImage) -> Vec<Vec<u8>> {
        let (kind, pieces) = match &mut self.pictures {
            Pictures::Tiles(encoder) => (media::VIDEO, encoder.encode(image)),
            Pictures::Video(encoder) => (media::SCREEN_VIDEO, encoder.encode(image)),
        };
        pieces
            .into_iter()
            .map(|piece| {
                let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
                seal(&self.key, self.channel, self.slot, kind, sequence, &piece)
            })
            .collect()
    }
}

fn seal(
    key: &MediaKey,
    channel: ChannelId,
    slot: u16,
    kind: u8,
    sequence: u32,
    plaintext: &[u8],
) -> Vec<u8> {
    let header = Header {
        channel,
        kind,
        slot,
        sequence,
    };
    let mut datagram = media::sent(kind, sequence).to_vec();
    datagram.extend_from_slice(&crypto::encrypt(key, &header, plaintext));
    datagram
}

/// Samples in 20 ms of stereo, one Opus frame of a share's sound.
pub const SOUND_FRAME: usize = 960 * 2;
const SOUND_BITRATE: i32 = 128_000;
const SOUND_MAX_PACKET: usize = 1100;
/// Quieter than this is silence, and isn't sent.
const SILENCE: f32 = 1.0 / 32768.0;

/// Turns the sound of a shared screen (48 kHz stereo, interleaved) into
/// encrypted datagrams, one per 20 ms.
pub struct SoundSharer {
    channel: ChannelId,
    slot: u16,
    key: MediaKey,
    /// Numbers this call's sound datagrams across shares; with their own
    /// kind, they never repeat a nonce.
    sequence: Arc<AtomicU32>,
    encoder: mousiki::Encoder,
    pending: Vec<f32>,
}

impl SoundSharer {
    pub fn new(channel: ChannelId, slot: u16, key: MediaKey, sequence: Arc<AtomicU32>) -> Self {
        // Music mode, full band, stereo: films, games, and music sound as
        // they should.
        let encoder = mousiki::Encoder::builder(RATE, Channels::Stereo, Application::Audio)
            .bitrate(Bitrate::Bits(SOUND_BITRATE))
            .signal(Signal::Music)
            .build()
            .expect("valid encoder settings");
        Self {
            channel,
            slot,
            key,
            sequence,
            encoder,
            pending: Vec::with_capacity(SOUND_FRAME * 2),
        }
    }

    pub fn set_key(&mut self, key: MediaKey) {
        self.key = key;
    }

    /// Take 48 kHz interleaved stereo; returns the datagrams for every
    /// complete 20 ms. Silence isn't sent.
    pub fn push(&mut self, samples: &[f32]) -> Vec<Vec<u8>> {
        self.pending.extend_from_slice(samples);
        let mut out = Vec::new();
        while self.pending.len() >= SOUND_FRAME {
            let frame: Vec<f32> = self.pending.drain(..SOUND_FRAME).collect();
            if frame.iter().all(|s| s.abs() < SILENCE) {
                continue;
            }
            let mut packet = [0u8; SOUND_MAX_PACKET];
            let Ok(size) = self.encoder.encode_float(&frame, &mut packet) else {
                continue;
            };
            let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
            out.push(seal(
                &self.key,
                self.channel,
                self.slot,
                media::SCREEN_AUDIO,
                sequence,
                &packet[..size],
            ));
        }
        out
    }

    /// Forget sound not yet sent, after a pause with nobody watching.
    pub fn clear(&mut self) {
        self.pending.clear();
    }
}

/// Ask `slot` to send its whole screen.
pub fn keyframe_request(slot: u16) -> Vec<u8> {
    let mut datagram = media::sent(media::KEYFRAME_REQUEST, 0).to_vec();
    datagram.extend_from_slice(&slot.to_be_bytes());
    datagram
}

/// Rebuilds the screen being watched from forwarded datagrams.
pub struct Viewer {
    channel: ChannelId,
    keys: Keyring,
    watching: Option<u16>,
    tiles: Decoder,
    video: VideoDecoder,
    /// Whether the share is video rather than tiles, going by what came
    /// last.
    is_video: bool,
}

impl Viewer {
    pub fn new(channel: ChannelId) -> Self {
        Self {
            channel,
            keys: Keyring::default(),
            watching: None,
            tiles: Decoder::default(),
            video: VideoDecoder::default(),
            is_video: false,
        }
    }

    pub fn add_key(&mut self, slot: u16, key: MediaKey) {
        self.keys.add(slot, key);
    }

    pub fn forget(&mut self, slot: u16) {
        self.keys.forget(slot);
        if self.watching == Some(slot) {
            self.watch(None);
        }
    }

    pub fn watch(&mut self, slot: Option<u16>) {
        if self.watching != slot {
            self.watching = slot;
            self.tiles = Decoder::default();
            self.video = VideoDecoder::default();
            self.is_video = false;
        }
    }

    /// Take a forwarded datagram; true when the picture changed.
    pub fn receive(&mut self, datagram: &[u8]) -> bool {
        let Some((kind, slot, sequence, payload)) = media::parse_forwarded(datagram) else {
            return false;
        };
        if !matches!(kind, media::VIDEO | media::SCREEN_VIDEO) || Some(slot) != self.watching {
            return false;
        }
        let header = Header {
            channel: self.channel,
            kind,
            slot,
            sequence,
        };
        let Some(piece) = self.keys.open(&header, payload) else {
            return false;
        };
        let video = kind == media::SCREEN_VIDEO;
        let switched = video != self.is_video;
        self.is_video = video;
        let changed = if video {
            self.video.push(&piece)
        } else {
            self.tiles.push(&piece)
        };
        changed || (switched && self.picture().is_some())
    }

    pub fn picture(&self) -> Option<&RgbaImage> {
        if self.is_video {
            self.video.picture()
        } else {
            self.tiles.picture()
        }
    }

    /// Whether the sharer should be asked for a whole picture: nothing has
    /// arrived yet, or video lost a picture and is frozen.
    fn stuck(&self) -> bool {
        self.watching.is_some()
            && (self.picture().is_none() || (self.is_video && !self.video.in_step()))
    }

    /// Whether video just lost a picture; asking clears it.
    fn take_keyframe_wanted(&mut self) -> bool {
        self.is_video && self.video.take_keyframe_wanted()
    }
}

/// A token bucket: `rate` bytes a second, up to a tenth of a second's worth
/// at once.
struct Pace {
    rate: f64,
    tokens: f64,
    last: Instant,
}

impl Pace {
    fn new(rate: u32) -> Self {
        Self {
            rate: f64::from(rate),
            tokens: f64::from(rate) / 10.0,
            last: Instant::now(),
        }
    }

    /// Wait until `bytes` may go; false if told to stop meanwhile.
    fn wait(&mut self, bytes: usize, stop: &AtomicBool) -> bool {
        loop {
            let now = Instant::now();
            self.tokens = (self.tokens + now.duration_since(self.last).as_secs_f64() * self.rate)
                .min(self.rate / 10.0);
            self.last = now;
            if self.tokens >= bytes as f64 {
                self.tokens -= bytes as f64;
                return true;
            }
            if stop.load(Ordering::Relaxed) {
                return false;
            }
            let short = (bytes as f64 - self.tokens) / self.rate;
            std::thread::sleep(Duration::from_secs_f64(short.min(0.05)));
        }
    }
}

pub enum ShareControl {
    SetKey(MediaKey),
    /// A viewer wants the whole picture.
    Refresh,
    /// How many are watching; with nobody, nothing is sent.
    Watchers(u16),
}

/// Where a share's sound comes from: each call returns what was captured
/// since the last, as 48 kHz interleaved stereo.
pub type SoundSource = Box<dyn FnMut() -> Vec<f32> + Send>;

enum SoundControl {
    SetKey(MediaKey),
    Watched(bool),
}

/// Send a share's sound on its own thread, so a big picture waiting for its
/// turn never holds it up.
fn sound_thread(
    mut sharer: SoundSharer,
    mut source: SoundSource,
    controls: mpsc::Receiver<SoundControl>,
    stop: Arc<AtomicBool>,
    send: Arc<dyn Fn(Vec<u8>) + Send + Sync>,
) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("campfire-share-sound".into())
        .spawn(move || {
            let mut watched = true;
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
                while let Ok(control) = controls.try_recv() {
                    match control {
                        SoundControl::SetKey(key) => sharer.set_key(key),
                        SoundControl::Watched(now) => {
                            if !now {
                                sharer.clear();
                            }
                            watched = now;
                        }
                    }
                }
                let samples = source();
                if !watched {
                    continue;
                }
                for datagram in sharer.push(&samples) {
                    send(datagram);
                }
            }
        })
        .ok()
}

/// A screen share running on its own thread.
pub struct Sharing {
    controls: mpsc::Sender<ShareControl>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    sound: Option<JoinHandle<()>>,
}

impl Sharing {
    /// Start sending pictures, and sound if there's a `sound` source.
    /// `frames` returns the newest picture of the screen when there is a new
    /// one; `send` sends a datagram.
    pub fn start(
        mut sharer: Sharer,
        mut frames: impl FnMut() -> Option<RgbaImage> + Send + 'static,
        sound: Option<(SoundSharer, SoundSource)>,
        send: impl Fn(Vec<u8>) + Send + Sync + 'static,
    ) -> Self {
        let (controls, receiver) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let send: Arc<dyn Fn(Vec<u8>) + Send + Sync> = Arc::new(send);
        let (sound, sound_controls) = match sound {
            Some((sound_sharer, source)) => {
                let (sender, receiver) = mpsc::channel();
                let thread =
                    sound_thread(sound_sharer, source, receiver, stop.clone(), send.clone());
                (thread, Some(sender))
            }
            None => (None, None),
        };
        let worker = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("campfire-share".into())
                .spawn(move || {
                    let interval = sharer.quality().interval();
                    let mut pace = Pace::new(sharer.quality().send_rate());
                    let mut last: Option<RgbaImage> = None;
                    // Until told otherwise, assume someone is watching.
                    let mut watched = true;
                    let tell_sound = |control: SoundControl| {
                        if let Some(sound) = &sound_controls {
                            let _ = sound.send(control);
                        }
                    };
                    while !stop.load(Ordering::Relaxed) {
                        let started = Instant::now();
                        while let Ok(control) = receiver.try_recv() {
                            match control {
                                ShareControl::SetKey(key) => {
                                    tell_sound(SoundControl::SetKey(key.clone()));
                                    sharer.set_key(key);
                                }
                                ShareControl::Refresh => sharer.refresh(),
                                ShareControl::Watchers(count) => {
                                    if count > 0 && !watched {
                                        sharer.refresh();
                                    }
                                    watched = count > 0;
                                    tell_sound(SoundControl::Watched(watched));
                                }
                            }
                        }
                        let fresh = frames();
                        if !watched {
                            if fresh.is_some() {
                                last = fresh;
                            }
                            std::thread::sleep(interval);
                            continue;
                        }
                        let picture = match (&fresh, &last) {
                            (Some(fresh), _) => Some(fresh),
                            // A still screen only goes out again when due.
                            (None, Some(last)) if sharer.due() => Some(last),
                            _ => None,
                        };
                        if let Some(picture) = picture {
                            for datagram in sharer.frame(picture) {
                                if !pace.wait(datagram.len(), &stop) {
                                    return;
                                }
                                send(datagram);
                            }
                        }
                        if fresh.is_some() {
                            last = fresh;
                        }
                        if let Some(rest) = interval.checked_sub(started.elapsed()) {
                            std::thread::sleep(rest);
                        }
                    }
                })
                .ok()
        };
        Self {
            controls,
            stop,
            worker,
            sound,
        }
    }

    pub fn control(&self, control: ShareControl) {
        let _ = self.controls.send(control);
    }

    pub fn controls(&self) -> mpsc::Sender<ShareControl> {
        self.controls.clone()
    }
}

impl Drop for Sharing {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for worker in [self.worker.take(), self.sound.take()]
            .into_iter()
            .flatten()
        {
            let _ = worker.join();
        }
    }
}

pub enum WatchControl {
    Datagram(Vec<u8>),
    AddKey(u16, MediaKey),
    Forget(u16),
    Watch(Option<u16>),
}

/// The newest picture of the watched screen, numbered so the app can tell
/// when it changed.
#[derive(Default)]
struct Latest {
    number: u64,
    picture: Option<Arc<RgbaImage>>,
}

/// Watching screens, decoded on their own thread.
pub struct Watching {
    controls: mpsc::Sender<WatchControl>,
    latest: Arc<Mutex<Latest>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Watching {
    /// `ask` sends a keyframe request to the screen being watched.
    pub fn start(channel: ChannelId, ask: impl Fn(Vec<u8>) + Send + 'static) -> Self {
        let (controls, receiver) = mpsc::channel::<WatchControl>();
        let latest = Arc::new(Mutex::new(Latest::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let (latest, stop) = (latest.clone(), stop.clone());
            std::thread::Builder::new()
                .name("campfire-watch".into())
                .spawn(move || {
                    let mut viewer = Viewer::new(channel);
                    let mut watching = None;
                    let mut asked = Instant::now();
                    let mut changed = false;
                    let mut published = Instant::now();
                    let mut ask_now = false;
                    while !stop.load(Ordering::Relaxed) {
                        let control = match receiver.recv_timeout(Duration::from_millis(50)) {
                            Ok(control) => Some(control),
                            Err(mpsc::RecvTimeoutError::Timeout) => None,
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        };
                        let quiet = control.is_none();
                        match control {
                            Some(WatchControl::Datagram(datagram)) => {
                                changed |= viewer.receive(&datagram);
                            }
                            Some(WatchControl::AddKey(slot, key)) => viewer.add_key(slot, key),
                            Some(WatchControl::Forget(slot)) => viewer.forget(slot),
                            Some(WatchControl::Watch(slot)) => {
                                viewer.watch(slot);
                                watching = slot;
                                changed = true;
                                if let Some(slot) = slot {
                                    ask(keyframe_request(slot));
                                    asked = Instant::now();
                                }
                            }
                            None => {}
                        }
                        // Ask for a whole picture when video loses one, and
                        // keep asking until a picture arrives.
                        ask_now |= viewer.take_keyframe_wanted();
                        if let Some(slot) = watching
                            && ((ask_now && asked.elapsed() >= ASK_GAP)
                                || (viewer.stuck() && asked.elapsed() >= ASK_AGAIN))
                        {
                            ask(keyframe_request(slot));
                            asked = Instant::now();
                            ask_now = false;
                        }
                        // Video pictures are whole: show each at once. Tiles
                        // come a few at a time: publish when things go quiet,
                        // or every 50 ms while pieces keep coming.
                        if changed
                            && (quiet
                                || viewer.is_video
                                || published.elapsed() >= Duration::from_millis(50))
                        {
                            let mut latest = lock(&latest);
                            latest.number += 1;
                            latest.picture = viewer.picture().cloned().map(Arc::new);
                            changed = false;
                            published = Instant::now();
                        }
                    }
                })
                .ok()
        };
        Self {
            controls,
            latest,
            stop,
            worker,
        }
    }

    pub fn control(&self, control: WatchControl) {
        let _ = self.controls.send(control);
    }

    pub fn controls(&self) -> mpsc::Sender<WatchControl> {
        self.controls.clone()
    }

    /// The picture, if it changed since `seen`, with its number.
    pub fn picture_since(&self, seen: u64) -> Option<(u64, Option<Arc<RgbaImage>>)> {
        let latest = lock(&self.latest);
        (latest.number != seen).then(|| (latest.number, latest.picture.clone()))
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(shade: u8) -> RgbaImage {
        RgbaImage::from_fn(320, 200, |x, y| {
            image::Rgba([(x % 256) as u8, (y % 256) as u8, shade, 255])
        })
    }

    /// What the server does: stamp the sender's slot.
    fn forwarded(datagram: &[u8], slot: u16) -> Vec<u8> {
        media::forward(datagram, slot).unwrap()
    }

    #[test]
    fn a_shared_screen_arrives_encrypted_and_whole() {
        let key = MediaKey::random(3).unwrap();
        let mut sharer = Sharer::new(9, 2, key.clone(), Arc::default(), Quality::Text).unwrap();
        let datagrams = sharer.frame(&screen(40));
        assert!(
            datagrams
                .iter()
                .all(|d| d.len() <= campfire_proto::MEDIA_MAX_BYTES - 2)
        );

        let mut viewer = Viewer::new(9);
        viewer.watch(Some(2));
        // Without the key, nothing.
        for datagram in &datagrams {
            assert!(!viewer.receive(&forwarded(datagram, 2)));
        }
        viewer.add_key(2, key);
        for datagram in &datagrams {
            viewer.receive(&forwarded(datagram, 2));
        }
        assert_eq!(viewer.picture().unwrap().dimensions(), (320, 200));

        // Another call's channel, or a relabelled sender, doesn't open.
        let mut elsewhere = Viewer::new(10);
        elsewhere.watch(Some(2));
        elsewhere.add_key(2, sharer.key.clone());
        let mut relabelled = Viewer::new(9);
        relabelled.watch(Some(4));
        relabelled.add_key(4, sharer.key.clone());
        for datagram in sharer.frame(&screen(90)) {
            assert!(!elsewhere.receive(&forwarded(&datagram, 2)));
            assert!(!relabelled.receive(&forwarded(&datagram, 4)));
        }
    }

    #[test]
    fn sequence_numbers_carry_over_between_shares() {
        let key = MediaKey::random(0).unwrap();
        let sequence = Arc::new(AtomicU32::new(0));
        let sharer = |key, sequence| Sharer::new(1, 0, key, sequence, Quality::Text).unwrap();
        let first = sharer(key.clone(), sequence.clone()).frame(&screen(1));
        let second = sharer(key, sequence).frame(&screen(1));
        let number = |d: &Vec<u8>| media::parse_sent(d).unwrap().1;
        let last_of_first = first.iter().map(number).max().unwrap();
        assert!(second.iter().map(number).all(|n| n > last_of_first));
    }

    #[test]
    fn sharing_is_paced() {
        let sent = Arc::new(Mutex::new(Vec::<(Instant, usize)>::new()));
        let started = Instant::now();
        let sharing = {
            let sent = sent.clone();
            let mut noise = 1u32;
            Sharing::start(
                Sharer::new(
                    1,
                    0,
                    MediaKey::random(0).unwrap(),
                    Arc::default(),
                    Quality::Text,
                )
                .unwrap(),
                move || {
                    // A new, hard-to-compress screen every time.
                    Some(RgbaImage::from_fn(640, 400, |_, _| {
                        noise ^= noise << 13;
                        noise ^= noise >> 17;
                        noise ^= noise << 5;
                        let [a, b, c, _] = noise.to_le_bytes();
                        image::Rgba([a, b, c, 255])
                    }))
                },
                None,
                move |datagram| lock(&sent).push((Instant::now(), datagram.len())),
            )
        };
        std::thread::sleep(Duration::from_millis(1500));
        drop(sharing);
        let sent = lock(&sent);
        let bytes: usize = sent.iter().map(|(_, n)| n).sum();
        let seconds = started.elapsed().as_secs_f64();
        let rate = bytes as f64 / seconds;
        assert!(bytes > 100_000, "it sent ({bytes})");
        assert!(
            rate <= f64::from(Quality::Text.send_rate()) * 1.15,
            "{rate:.0} bytes a second is over the pace"
        );
    }

    #[test]
    fn nothing_is_sent_with_nobody_watching() {
        let sent = Arc::new(Mutex::new(0usize));
        let sharing = {
            let sent = sent.clone();
            let mut shade = 0u8;
            Sharing::start(
                Sharer::new(
                    1,
                    0,
                    MediaKey::random(0).unwrap(),
                    Arc::default(),
                    Quality::Text,
                )
                .unwrap(),
                move || {
                    shade = shade.wrapping_add(1);
                    Some(screen(shade))
                },
                None,
                move |_| *lock(&sent) += 1,
            )
        };
        sharing.control(ShareControl::Watchers(0));
        std::thread::sleep(Duration::from_millis(250));
        let before = *lock(&sent);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(*lock(&sent), before, "paused");
        sharing.control(ShareControl::Watchers(2));
        std::thread::sleep(Duration::from_millis(400));
        assert!(*lock(&sent) > before, "sending again");
    }

    #[test]
    fn watching_asks_for_a_picture_and_shows_it() {
        let key = MediaKey::random(0).unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let watching = {
            let asked = asked.clone();
            Watching::start(5, move |datagram| lock(&asked).push(datagram))
        };
        watching.control(WatchControl::AddKey(1, key.clone()));
        watching.control(WatchControl::Watch(Some(1)));
        std::thread::sleep(Duration::from_millis(100));
        let request = lock(&asked).first().cloned().expect("asked for a picture");
        let (kind, _, payload) = media::parse_sent(&request).unwrap();
        assert_eq!(
            (kind, payload),
            (media::KEYFRAME_REQUEST, &1u16.to_be_bytes()[..])
        );

        let mut sharer = Sharer::new(5, 1, key, Arc::default(), Quality::Text).unwrap();
        for datagram in sharer.frame(&screen(7)) {
            watching.control(WatchControl::Datagram(forwarded(&datagram, 1)));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let picture = loop {
            if let Some((_, Some(picture))) = watching.picture_since(0) {
                break picture;
            }
            assert!(Instant::now() < deadline, "no picture");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(picture.dimensions(), (320, 200));
    }

    #[test]
    fn a_video_share_arrives_and_asks_again_after_a_loss() {
        let key = MediaKey::random(0).unwrap();
        let mut sharer = Sharer::new(9, 2, key.clone(), Arc::default(), Quality::Hd720).unwrap();
        let mut viewer = Viewer::new(9);
        viewer.watch(Some(2));
        viewer.add_key(2, key);
        let datagrams = sharer.frame(&screen(1));
        assert!(
            datagrams
                .iter()
                .all(|d| d.len() <= campfire_proto::MEDIA_MAX_BYTES - 2)
        );
        assert!(
            datagrams
                .iter()
                .all(|d| media::parse_sent(d).unwrap().0 == media::SCREEN_VIDEO)
        );
        for datagram in &datagrams {
            viewer.receive(&forwarded(datagram, 2));
        }
        assert_eq!(viewer.picture().unwrap().dimensions(), (320, 200));
        assert!(!viewer.stuck());

        // Lose a whole picture; the ones after it can't be shown.
        sharer.frame(&screen(2));
        for shade in 3..7 {
            for datagram in sharer.frame(&screen(shade)) {
                viewer.receive(&forwarded(&datagram, 2));
            }
        }
        assert!(viewer.take_keyframe_wanted());
        assert!(viewer.stuck(), "frozen until a keyframe");
    }

    #[test]
    fn video_qualities_fit_their_sizes_and_rates() {
        assert_eq!(Quality::Hd720.max_size(), (1280, 720));
        assert_eq!(Quality::Hd1080.max_size(), (1920, 1080));
        // Picture, sound, and voice together stay inside what the server
        // lets one member send (10 Mbit/s).
        assert!(Quality::Hd1080.send_rate() + 20_000 < 1_250_000);
        for quality in [Quality::Text, Quality::Hd720, Quality::Hd1080] {
            assert_eq!(Quality::from_name(quality.name()), Some(quality));
        }
    }

    fn music(step: usize) -> Vec<f32> {
        (0..SOUND_FRAME / 2)
            .flat_map(|i| {
                let t = (step * SOUND_FRAME / 2 + i) as f32 / RATE as f32;
                let left = 0.3 * (t * 440.0 * std::f32::consts::TAU).sin();
                let right = 0.3 * (t * 660.0 * std::f32::consts::TAU).sin();
                [left, right]
            })
            .collect()
    }

    #[test]
    fn sound_is_sent_in_20_ms_packets_and_silence_is_not() {
        let mut sharer = SoundSharer::new(3, 1, MediaKey::random(0).unwrap(), Arc::default());
        let half: Vec<f32> = music(0)[..SOUND_FRAME / 2].to_vec();
        assert!(sharer.push(&half).is_empty(), "waits for 20 ms");
        let datagrams = sharer.push(&music(1));
        assert_eq!(datagrams.len(), 1);
        let (kind, sequence, _) = media::parse_sent(&datagrams[0]).unwrap();
        assert_eq!((kind, sequence), (media::SCREEN_AUDIO, 0));
        assert!(
            datagrams[0].len() <= campfire_proto::MEDIA_MAX_BYTES - 2,
            "{}",
            datagrams[0].len()
        );
        sharer.clear();
        assert!(sharer.push(&vec![0.0; SOUND_FRAME * 3]).is_empty());
        let next = sharer.push(&music(2));
        assert_eq!(
            media::parse_sent(&next[0]).unwrap().1,
            1,
            "numbers carry on"
        );
    }

    #[test]
    fn sound_goes_out_only_while_watched() {
        let sent = Arc::new(Mutex::new(Vec::<u8>::new()));
        let key = MediaKey::random(0).unwrap();
        let sharing = {
            let sent = sent.clone();
            let mut step = 0;
            let mut started = Instant::now();
            Sharing::start(
                Sharer::new(1, 0, key.clone(), Arc::default(), Quality::Text).unwrap(),
                || None,
                Some((
                    SoundSharer::new(1, 0, key, Arc::default()),
                    Box::new(move || {
                        // Real time: 20 ms of sound every 20 ms.
                        let mut out = Vec::new();
                        while started.elapsed() >= Duration::from_millis(20) {
                            started += Duration::from_millis(20);
                            out.extend(music(step));
                            step += 1;
                        }
                        out
                    }),
                )),
                move |datagram| lock(&sent).push(media::parse_sent(&datagram).unwrap().0),
            )
        };
        std::thread::sleep(Duration::from_millis(300));
        let sound = |sent: &[u8]| sent.iter().filter(|k| **k == media::SCREEN_AUDIO).count();
        assert!(sound(&lock(&sent)) >= 5, "sound flows");
        sharing.control(ShareControl::Watchers(0));
        std::thread::sleep(Duration::from_millis(100));
        let paused = sound(&lock(&sent));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(sound(&lock(&sent)), paused, "nobody watching, no sound");
    }
}
