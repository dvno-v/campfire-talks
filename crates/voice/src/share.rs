//! Sharing a screen in a call and watching someone else's.
//!
//! [`Sharer`] and [`Viewer`] turn pictures into encrypted datagrams and back;
//! [`Sharing`] and [`Watching`] run them on their own threads, with the
//! sender paced to its [`Quality`]'s rate so a share never floods anyone's
//! upload. A share can carry the computer's sound too ([`SoundSharer`]),
//! which the call's audio engine plays for those watching.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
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
const ASK_AGAIN: Duration = Duration::from_millis(1000);
/// A watcher asks for a keyframe at most this often.
const ASK_GAP: Duration = Duration::from_millis(500);
/// Video pictures a sharer keeps for sending again: about two seconds.
const HISTORY: usize = 64;
/// Bytes of video a sharer keeps for sending again, at most.
const HISTORY_BYTES: usize = 16 * 1024 * 1024;
/// A piece goes again at most this often, however many viewers ask.
const RESEND_EVERY: Duration = Duration::from_millis(50);
/// Viewers' requests waiting for a sharer, at most; more are dropped.
const REQUESTS_QUEUED: usize = 64;
/// One viewer may ask for a whole picture at most this often.
const REFRESH_EVERY: Duration = Duration::from_millis(250);
/// Forwarded datagrams waiting to be decoded, at most: about a second of
/// 1080p video. A watcher that falls further behind drops what comes, and
/// asks for what it then misses, rather than falling behind for good.
const WATCH_QUEUE: usize = 1024;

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

/// A video picture as sent, kept in case a viewer asks for some of it again.
struct Sent {
    number: u32,
    pieces: Vec<Vec<u8>>,
    bytes: usize,
    resent: Vec<Option<Instant>>,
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
    history: VecDeque<Sent>,
    history_bytes: usize,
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
            history: VecDeque::new(),
            history_bytes: 0,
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
        let datagrams = pieces.iter().map(|piece| self.seal(kind, piece)).collect();
        if kind == media::SCREEN_VIDEO
            && let Some(number) = pieces.first().and_then(|p| crate::video::picture_number(p))
        {
            self.keep(number, pieces);
        }
        datagrams
    }

    fn seal(&self, kind: u8, piece: &[u8]) -> Vec<u8> {
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        seal(&self.key, self.channel, self.slot, kind, sequence, piece)
    }

    fn keep(&mut self, number: u32, pieces: Vec<Vec<u8>>) {
        let bytes = pieces.iter().map(Vec::len).sum();
        self.history_bytes += bytes;
        self.history.push_back(Sent {
            number,
            resent: vec![None; pieces.len()],
            pieces,
            bytes,
        });
        while self.history.len() > HISTORY || self.history_bytes > HISTORY_BYTES {
            let Some(oldest) = self.history.pop_front() else {
                break;
            };
            self.history_bytes -= oldest.bytes;
        }
    }

    /// The datagrams to send again for a viewer missing some of video
    /// picture `number`: the pieces listed, or all of them when none are,
    /// but at most `limit`. Each goes under a new sequence number. Pieces
    /// too old to have kept, or sent again just now for someone else, are
    /// left out.
    pub fn resend(&mut self, number: u32, pieces: &[u16], limit: usize) -> Vec<Vec<u8>> {
        let now = Instant::now();
        let Some(sent) = self.history.iter_mut().find(|s| s.number == number) else {
            return Vec::new();
        };
        let wanted: Vec<usize> = if pieces.is_empty() {
            (0..sent.pieces.len()).collect()
        } else {
            pieces.iter().map(|&i| usize::from(i)).collect()
        };
        let mut chosen = Vec::new();
        for index in wanted {
            if chosen.len() >= limit {
                break;
            }
            let Some(resent) = sent.resent.get_mut(index) else {
                continue;
            };
            if resent.is_some_and(|at| now.duration_since(at) < RESEND_EVERY) {
                continue;
            }
            *resent = Some(now);
            chosen.push(index);
        }
        let pieces: Vec<Vec<u8>> = chosen
            .into_iter()
            .map(|index| sent.pieces[index].clone())
            .collect();
        pieces
            .iter()
            .map(|piece| self.seal(media::SCREEN_VIDEO, piece))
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

/// Ask the member in `slot` to send pieces of video picture `number` again
/// (none listed: all of them).
pub fn resend_request(slot: u16, number: u32, pieces: &[u16]) -> Vec<u8> {
    let mut datagram = media::sent(media::RESEND_REQUEST, 0).to_vec();
    datagram.extend_from_slice(&slot.to_be_bytes());
    datagram.extend_from_slice(&number.to_be_bytes());
    for piece in pieces.iter().take(crate::video::MAX_RESEND) {
        datagram.extend_from_slice(&piece.to_be_bytes());
    }
    datagram
}

/// Read a forwarded resend request's payload: the picture's number and the
/// pieces wanted.
pub fn parse_resend_request(payload: &[u8]) -> Option<(u32, Vec<u16>)> {
    let number = u32::from_be_bytes(payload.get(2..6)?.try_into().ok()?);
    let pieces = payload[6..]
        .as_chunks::<2>()
        .0
        .iter()
        .take(crate::video::MAX_RESEND)
        .map(|b| u16::from_be_bytes(*b))
        .collect();
    Some((number, pieces))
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

    /// Accept a sharer's key; false if refused (see [`Keyring::add`]).
    pub fn add_key(&mut self, slot: u16, key: MediaKey) -> bool {
        self.keys.add(slot, key)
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
        // The pieces come from someone else's device: a decoder bug that
        // panics on a malformed one costs the picture so far, not the call.
        let changed = if video {
            let decoder = &mut self.video;
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| decoder.push(&piece)))
                .unwrap_or_else(|_| {
                    self.video = VideoDecoder::default();
                    false
                })
        } else {
            let decoder = &mut self.tiles;
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| decoder.push(&piece)))
                .unwrap_or_else(|_| {
                    self.tiles = Decoder::default();
                    false
                })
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

    /// Video pieces to ask for again.
    pub fn take_resends(&mut self) -> Vec<(u32, Vec<u16>)> {
        if self.is_video {
            self.video.take_resends()
        } else {
            Vec::new()
        }
    }

    /// Keep track of time while nothing arrives.
    pub fn tick(&mut self) {
        if self.is_video {
            self.video.tick(Instant::now());
        }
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

/// Changes for a running share, from this device.
pub enum ShareControl {
    SetKey(MediaKey),
    /// How many are watching; with nobody, nothing is sent.
    Watchers(u16),
}

/// What a viewer asks of a share, passed on by the server.
pub enum ViewerRequest {
    /// The whole picture.
    Refresh,
    /// Pieces of a video picture: its number, and which pieces (none: all).
    Resend(u32, Vec<u16>),
}

enum Message {
    Control(ShareControl),
    /// A request and the slot of the viewer it came from.
    Request(u16, ViewerRequest),
}

/// Where to send a running share its controls and viewers' requests.
#[derive(Clone)]
pub struct ShareHandle {
    messages: mpsc::Sender<Message>,
    /// Requests sent and not yet taken up.
    queued: Arc<AtomicUsize>,
}

impl ShareHandle {
    pub fn control(&self, control: ShareControl) {
        let _ = self.messages.send(Message::Control(control));
    }

    /// Pass on a viewer's request, unless too many are waiting already:
    /// requests come from other people, who mustn't be able to bury the
    /// share under them.
    pub fn request(&self, from: u16, request: ViewerRequest) -> bool {
        if self.queued.fetch_add(1, Ordering::AcqRel) >= REQUESTS_QUEUED {
            self.queued.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        if self.messages.send(Message::Request(from, request)).is_err() {
            self.queued.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        true
    }
}

/// A token bucket counting pieces: `rate` a second, at most a second's worth.
struct Bucket {
    rate: f64,
    tokens: f64,
    last: Instant,
}

impl Bucket {
    fn new(rate: f64, now: Instant) -> Self {
        Self {
            rate,
            tokens: rate,
            last: now,
        }
    }

    fn available(&mut self, now: Instant) -> f64 {
        self.tokens =
            (self.tokens + now.duration_since(self.last).as_secs_f64() * self.rate).min(self.rate);
        self.last = now;
        self.tokens
    }
}

/// What one viewer may still ask of a share.
struct Asker {
    pieces: Bucket,
    refreshed: Option<Instant>,
}

/// How much a share sends again at viewers' request: each viewer gets a
/// quarter of the share's rate, and all of them together half, so asking
/// can't crowd out new pictures.
struct Allowances {
    /// Pieces a second for one viewer.
    each: f64,
    askers: HashMap<u16, Asker>,
    all: Bucket,
}

/// Viewers' allowances kept before forgetting those that are full again.
const ASKERS_KEPT: usize = 32;

impl Allowances {
    fn new(quality: Quality) -> Self {
        let each = (f64::from(quality.send_rate()) / crate::video::PIECE as f64 / 4.0).max(1.0);
        Self {
            each,
            askers: HashMap::new(),
            all: Bucket::new(each * 2.0, Instant::now()),
        }
    }

    fn asker(&mut self, from: u16, now: Instant) -> &mut Asker {
        if self.askers.len() > ASKERS_KEPT {
            self.askers.retain(|_, asker| {
                asker.pieces.available(now) < asker.pieces.rate
                    || asker
                        .refreshed
                        .is_some_and(|at| now.duration_since(at) < REFRESH_EVERY)
            });
        }
        let each = self.each;
        self.askers.entry(from).or_insert_with(|| Asker {
            pieces: Bucket::new(each, now),
            refreshed: None,
        })
    }

    /// How many pieces `from` may have sent again now.
    fn pieces(&mut self, from: u16, now: Instant) -> usize {
        let all = self.all.available(now);
        let own = self.asker(from, now).pieces.available(now);
        own.min(all).max(0.0) as usize
    }

    fn spend(&mut self, from: u16, pieces: usize) {
        if let Some(asker) = self.askers.get_mut(&from) {
            asker.pieces.tokens -= pieces as f64;
        }
        self.all.tokens -= pieces as f64;
    }

    /// Whether `from` may have the whole picture sent now.
    fn refresh(&mut self, from: u16, now: Instant) -> bool {
        let asker = self.asker(from, now);
        if asker
            .refreshed
            .is_some_and(|at| now.duration_since(at) < REFRESH_EVERY)
        {
            return false;
        }
        asker.refreshed = Some(now);
        true
    }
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
    handle: ShareHandle,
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
        let (messages, receiver) = mpsc::channel();
        let handle = ShareHandle {
            messages,
            queued: Arc::default(),
        };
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
            let queued = handle.queued.clone();
            std::thread::Builder::new()
                .name("campfire-share".into())
                .spawn(move || {
                    let interval = sharer.quality().interval();
                    let mut pace = Pace::new(sharer.quality().send_rate());
                    let mut allowances = Allowances::new(sharer.quality());
                    let mut last: Option<RgbaImage> = None;
                    // Until told otherwise, assume someone is watching.
                    let mut watched = true;
                    let tell_sound = |control: SoundControl| {
                        if let Some(sound) = &sound_controls {
                            let _ = sound.send(control);
                        }
                    };
                    // Send datagrams at the share's pace; false once stopped.
                    let send_paced = |datagrams: Vec<Vec<u8>>, pace: &mut Pace| {
                        for datagram in datagrams {
                            if !pace.wait(datagram.len(), &stop) {
                                return false;
                            }
                            send(datagram);
                        }
                        true
                    };
                    let handle = |message: Message,
                                  sharer: &mut Sharer,
                                  watched: &mut bool,
                                  pace: &mut Pace,
                                  allowances: &mut Allowances|
                     -> bool {
                        let now = Instant::now();
                        match message {
                            Message::Control(ShareControl::SetKey(key)) => {
                                tell_sound(SoundControl::SetKey(key.clone()));
                                sharer.set_key(key);
                            }
                            Message::Request(from, request) => {
                                queued.fetch_sub(1, Ordering::AcqRel);
                                match request {
                                    ViewerRequest::Refresh => {
                                        if allowances.refresh(from, now) {
                                            sharer.refresh();
                                        }
                                    }
                                    ViewerRequest::Resend(number, pieces) if *watched => {
                                        let limit = allowances.pieces(from, now);
                                        let again = sharer.resend(number, &pieces, limit);
                                        allowances.spend(from, again.len());
                                        return send_paced(again, pace);
                                    }
                                    ViewerRequest::Resend(..) => {}
                                }
                            }
                            Message::Control(ShareControl::Watchers(count)) => {
                                if count > 0 && !*watched {
                                    sharer.refresh();
                                }
                                *watched = count > 0;
                                tell_sound(SoundControl::Watched(*watched));
                            }
                        }
                        true
                    };
                    let mut started = Instant::now();
                    while !stop.load(Ordering::Relaxed) {
                        // Until the next picture is due, see to requests as
                        // they come, so a missing piece goes again at once.
                        let due = started + interval;
                        loop {
                            // A stream of requests mustn't hold the next
                            // picture back.
                            let wait = due.saturating_duration_since(Instant::now());
                            if wait.is_zero() {
                                break;
                            }
                            match receiver.recv_timeout(wait) {
                                Ok(message) => {
                                    if !handle(
                                        message,
                                        &mut sharer,
                                        &mut watched,
                                        &mut pace,
                                        &mut allowances,
                                    ) {
                                        return;
                                    }
                                }
                                Err(mpsc::RecvTimeoutError::Timeout) => break,
                                Err(mpsc::RecvTimeoutError::Disconnected) => {
                                    std::thread::sleep(wait);
                                    break;
                                }
                            }
                        }
                        started = Instant::now();
                        let fresh = frames();
                        if !watched {
                            if fresh.is_some() {
                                last = fresh;
                            }
                            continue;
                        }
                        let picture = match (&fresh, &last) {
                            (Some(fresh), _) => Some(fresh),
                            // A still screen only goes out again when due.
                            (None, Some(last)) if sharer.due() => Some(last),
                            _ => None,
                        };
                        if let Some(picture) = picture
                            && !send_paced(sharer.frame(picture), &mut pace)
                        {
                            return;
                        }
                        if fresh.is_some() {
                            last = fresh;
                        }
                    }
                })
                .ok()
        };
        Self {
            handle,
            stop,
            worker,
            sound,
        }
    }

    pub fn control(&self, control: ShareControl) {
        self.handle.control(control);
    }

    /// A handle for controls and viewers' requests from other threads.
    pub fn handle(&self) -> ShareHandle {
        self.handle.clone()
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
    datagrams: mpsc::SyncSender<Vec<u8>>,
    latest: Arc<Mutex<Latest>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Watching {
    /// `ask` sends a keyframe request to the screen being watched.
    pub fn start(channel: ChannelId, ask: impl Fn(Vec<u8>) + Send + 'static) -> Self {
        let (controls, receiver) = mpsc::channel::<WatchControl>();
        let (datagrams, arriving) = mpsc::sync_channel::<Vec<u8>>(WATCH_QUEUE);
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
                        while let Ok(control) = receiver.try_recv() {
                            match control {
                                WatchControl::AddKey(slot, key) => {
                                    viewer.add_key(slot, key);
                                }
                                WatchControl::Forget(slot) => viewer.forget(slot),
                                WatchControl::Watch(slot) => {
                                    viewer.watch(slot);
                                    watching = slot;
                                    changed = true;
                                    // The app asks once the server passes
                                    // the screen on; ask again if nothing
                                    // comes.
                                    asked = Instant::now();
                                }
                            }
                        }
                        let quiet = match arriving.recv_timeout(Duration::from_millis(20)) {
                            Ok(datagram) => {
                                changed |= viewer.receive(&datagram);
                                false
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => true,
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        };
                        // Ask for missing pieces again; failing that, for a
                        // whole picture, and keep asking until one arrives.
                        if quiet {
                            viewer.tick();
                        }
                        let resends = viewer.take_resends();
                        if let Some(slot) = watching {
                            for (number, pieces) in resends {
                                ask(resend_request(slot, number, &pieces));
                            }
                        }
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
            datagrams,
            latest,
            stop,
            worker,
        }
    }

    pub fn control(&self, control: WatchControl) {
        let _ = self.controls.send(control);
    }

    /// Where forwarded screen datagrams go. The queue is bounded: send with
    /// `try_send`, and drop what doesn't fit.
    pub fn datagrams(&self) -> mpsc::SyncSender<Vec<u8>> {
        self.datagrams.clone()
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
    fn watching_asks_for_a_picture_until_one_comes_and_shows_it() {
        let key = MediaKey::random(0).unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let watching = {
            let asked = asked.clone();
            Watching::start(5, move |datagram| lock(&asked).push(datagram))
        };
        watching.control(WatchControl::AddKey(1, key.clone()));
        watching.control(WatchControl::Watch(Some(1)));
        // The app asks first, once the server knows; this asks again when
        // nothing comes of that.
        std::thread::sleep(ASK_AGAIN / 2);
        assert!(lock(&asked).is_empty(), "the app asks first");
        std::thread::sleep(ASK_AGAIN);
        let request = lock(&asked).first().cloned().expect("asked for a picture");
        let (kind, _, payload) = media::parse_sent(&request).unwrap();
        assert_eq!(
            (kind, payload),
            (media::KEYFRAME_REQUEST, &1u16.to_be_bytes()[..])
        );

        let mut sharer = Sharer::new(5, 1, key, Arc::default(), Quality::Text).unwrap();
        for datagram in sharer.frame(&screen(7)) {
            watching.datagrams().send(forwarded(&datagram, 1)).unwrap();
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

        // Lose a whole picture: the viewer asks for it again, and holds the
        // ones after it back meanwhile.
        let lost = sharer.frame(&screen(2));
        assert!(!lost.is_empty());
        for shade in 3..7 {
            for datagram in sharer.frame(&screen(shade)) {
                viewer.receive(&forwarded(&datagram, 2));
            }
        }
        let resends = viewer.take_resends();
        assert_eq!(resends.len(), 1);
        assert!(!viewer.take_keyframe_wanted(), "no keyframe needed yet");
        // The request crosses the server like any other.
        let (number, pieces) = &resends[0];
        let request = resend_request(2, *number, pieces);
        let (kind, _, payload) = media::parse_sent(&request).unwrap();
        assert_eq!(kind, media::RESEND_REQUEST);
        assert_eq!(&payload[..2], &2u16.to_be_bytes());
        let (number, pieces) = parse_resend_request(payload).unwrap();
        let again = sharer.resend(number, &pieces, usize::MAX);
        assert_eq!(again.len(), lost.len(), "the whole picture");
        assert!(
            sharer.resend(number, &pieces, usize::MAX).is_empty(),
            "not twice at once for viewers asking together"
        );
        let before = viewer.picture().cloned();
        for datagram in &again {
            viewer.receive(&forwarded(datagram, 2));
        }
        assert_ne!(viewer.picture().cloned(), before, "caught up");
        assert!(!viewer.stuck());

        // A picture too old to have kept can't be sent again; the viewer
        // then gives up on it and asks for a keyframe (see video.rs).
        assert!(
            sharer
                .resend(number.wrapping_sub(1000), &[], usize::MAX)
                .is_empty()
        );
    }

    #[test]
    fn viewers_cant_bury_a_share_in_requests() {
        // At most so many wait; the rest are dropped.
        let (messages, _unread) = mpsc::channel();
        let handle = ShareHandle {
            messages,
            queued: Arc::default(),
        };
        let passed = (0..200)
            .filter(|_| handle.request(1, ViewerRequest::Refresh))
            .count();
        assert_eq!(passed, REQUESTS_QUEUED);

        // Each viewer gets a share of what's sent again, and all of them
        // together a bounded amount.
        let now = Instant::now();
        let mut allowances = Allowances::new(Quality::Hd720);
        let first = allowances.pieces(1, now);
        assert!((50..200).contains(&first), "{first}");
        allowances.spend(1, first);
        assert_eq!(allowances.pieces(1, now), 0, "used up");
        let second = allowances.pieces(2, now);
        assert!(second > 0, "another viewer still may");
        allowances.spend(2, second);
        assert_eq!(allowances.pieces(3, now), 0, "but not past the total");
        let later = now + Duration::from_secs(1);
        assert_eq!(allowances.pieces(1, later), first, "it comes back");
        assert!(allowances.refresh(1, now));
        assert!(!allowances.refresh(1, now), "not again at once");
        assert!(allowances.refresh(2, now));
        assert!(allowances.refresh(1, now + REFRESH_EVERY));

        // And a share sends no more than that, however much is asked.
        let key = MediaKey::random(0).unwrap();
        let mut sharer = Sharer::new(1, 0, key, Arc::default(), Quality::Hd720).unwrap();
        let big = RgbaImage::from_fn(1280, 720, |x, y| {
            image::Rgba([
                (x * 7 % 251) as u8,
                (y * 13 % 241) as u8,
                (x ^ y) as u8,
                255,
            ])
        });
        // The first picture, a keyframe, is number 0.
        let sent = sharer.frame(&big);
        assert!(sent.len() > 3, "{} pieces", sent.len());
        assert_eq!(sharer.resend(0, &[], 3).len(), 3);
    }

    #[test]
    fn resend_requests_list_at_most_what_fits() {
        let many: Vec<u16> = (0..1000).collect();
        let request = resend_request(3, 77, &many);
        assert!(request.len() <= campfire_proto::MEDIA_MAX_BYTES);
        let (_, _, payload) = media::parse_sent(&request).unwrap();
        let (number, pieces) = parse_resend_request(payload).unwrap();
        assert_eq!(number, 77);
        assert_eq!(pieces, many[..crate::video::MAX_RESEND]);
        assert_eq!(parse_resend_request(&[0, 3, 0, 0, 0, 9]), Some((9, vec![])));
        assert_eq!(parse_resend_request(&[0, 3, 0]), None);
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
