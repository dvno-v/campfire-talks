//! Sharing a screen in a call and watching someone else's.
//!
//! [`Sharer`] and [`Viewer`] turn pictures into encrypted datagrams and back;
//! [`Sharing`] and [`Watching`] run them on their own threads, with the
//! sender paced to [`SHARE_RATE`] so a share never floods anyone's upload.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use campfire_proto::{ChannelId, media};
use image::RgbaImage;

use crate::crypto::{self, Header, Keyring, MediaKey};
use crate::screen::{Decoder, Encoder};

/// Bytes per second a share may send: 2 Mbit/s, about a quarter of a
/// typical home upload per viewer.
pub const SHARE_RATE: u32 = 250_000;
/// At most this many pictures a second.
const FRAME_INTERVAL: Duration = Duration::from_millis(100);
/// How often a watcher without a picture asks again.
const ASK_AGAIN: Duration = Duration::from_millis(1500);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Turns pictures of this device's screen into encrypted datagrams.
pub struct Sharer {
    channel: ChannelId,
    slot: u16,
    key: MediaKey,
    /// Shared with any earlier share in the same call, so a sequence number
    /// is never used twice under one key.
    sequence: Arc<AtomicU32>,
    encoder: Encoder,
}

impl Sharer {
    pub fn new(channel: ChannelId, slot: u16, key: MediaKey, sequence: Arc<AtomicU32>) -> Self {
        Self {
            channel,
            slot,
            key,
            sequence,
            encoder: Encoder::new(),
        }
    }

    pub fn set_key(&mut self, key: MediaKey) {
        self.key = key;
    }

    /// Send the whole picture next time, for a viewer who just arrived.
    pub fn refresh(&mut self) {
        self.encoder.refresh();
    }

    pub fn due(&self) -> bool {
        self.encoder.due()
    }

    /// The datagrams for one picture.
    pub fn frame(&mut self, image: &RgbaImage) -> Vec<Vec<u8>> {
        self.encoder
            .encode(image)
            .into_iter()
            .map(|piece| {
                let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
                let header = Header {
                    channel: self.channel,
                    kind: media::VIDEO,
                    slot: self.slot,
                    sequence,
                };
                let mut datagram = media::sent(media::VIDEO, sequence).to_vec();
                datagram.extend_from_slice(&crypto::encrypt(&self.key, &header, &piece));
                datagram
            })
            .collect()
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
    decoder: Decoder,
}

impl Viewer {
    pub fn new(channel: ChannelId) -> Self {
        Self {
            channel,
            keys: Keyring::default(),
            watching: None,
            decoder: Decoder::default(),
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
            self.decoder = Decoder::default();
        }
    }

    /// Take a forwarded datagram; true when the picture changed.
    pub fn receive(&mut self, datagram: &[u8]) -> bool {
        let Some((kind, slot, sequence, payload)) = media::parse_forwarded(datagram) else {
            return false;
        };
        if kind != media::VIDEO || Some(slot) != self.watching {
            return false;
        }
        let header = Header {
            channel: self.channel,
            kind,
            slot,
            sequence,
        };
        self.keys
            .open(&header, payload)
            .is_some_and(|piece| self.decoder.push(&piece))
    }

    pub fn picture(&self) -> Option<&RgbaImage> {
        self.decoder.picture()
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

/// A screen share running on its own thread.
pub struct Sharing {
    controls: mpsc::Sender<ShareControl>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Sharing {
    /// Start sending pictures. `frames` returns the newest picture of the
    /// screen when there is a new one; `send` sends a datagram.
    pub fn start(
        mut sharer: Sharer,
        mut frames: impl FnMut() -> Option<RgbaImage> + Send + 'static,
        send: impl Fn(Vec<u8>) + Send + 'static,
    ) -> Self {
        let (controls, receiver) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("campfire-share".into())
                .spawn(move || {
                    let mut pace = Pace::new(SHARE_RATE);
                    let mut last: Option<RgbaImage> = None;
                    // Until told otherwise, assume someone is watching.
                    let mut watched = true;
                    while !stop.load(Ordering::Relaxed) {
                        let started = Instant::now();
                        while let Ok(control) = receiver.try_recv() {
                            match control {
                                ShareControl::SetKey(key) => sharer.set_key(key),
                                ShareControl::Refresh => sharer.refresh(),
                                ShareControl::Watchers(count) => {
                                    if count > 0 && !watched {
                                        sharer.refresh();
                                    }
                                    watched = count > 0;
                                }
                            }
                        }
                        let fresh = frames();
                        if !watched {
                            if fresh.is_some() {
                                last = fresh;
                            }
                            std::thread::sleep(FRAME_INTERVAL);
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
                        if let Some(rest) = FRAME_INTERVAL.checked_sub(started.elapsed()) {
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
        if let Some(worker) = self.worker.take() {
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
    picture: Option<RgbaImage>,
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
                        // Until a picture arrives, keep asking.
                        if let Some(slot) = watching
                            && viewer.picture().is_none()
                            && asked.elapsed() >= ASK_AGAIN
                        {
                            ask(keyframe_request(slot));
                            asked = Instant::now();
                        }
                        // Publish when things go quiet, or every 50 ms while
                        // pieces keep coming, not after every piece.
                        if changed && (quiet || published.elapsed() >= Duration::from_millis(50)) {
                            let mut latest = lock(&latest);
                            latest.number += 1;
                            latest.picture = viewer.picture().cloned();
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
    pub fn picture_since(&self, seen: u64) -> Option<(u64, Option<RgbaImage>)> {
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
        let mut sharer = Sharer::new(9, 2, key.clone(), Arc::default());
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
        let first = Sharer::new(1, 0, key.clone(), sequence.clone()).frame(&screen(1));
        let second = Sharer::new(1, 0, key, sequence).frame(&screen(1));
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
                Sharer::new(1, 0, MediaKey::random(0).unwrap(), Arc::default()),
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
            rate <= f64::from(SHARE_RATE) * 1.15,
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
                Sharer::new(1, 0, MediaKey::random(0).unwrap(), Arc::default()),
                move || {
                    shade = shade.wrapping_add(1);
                    Some(screen(shade))
                },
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

        let mut sharer = Sharer::new(5, 1, key, Arc::default());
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
}
