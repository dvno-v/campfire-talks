//! Screen sharing as video: H.264 (OpenH264) at up to 30 pictures a second.
//!
//! Each encoded picture is split into pieces that fit a datagram. A viewer
//! puts the pieces back together and decodes pictures in order. Pictures
//! depend on the ones before them, so when pieces go missing the viewer
//! asks the sharer to send them again, holding back later pictures
//! meanwhile. If they still don't come, it keeps showing the last good
//! picture and asks for a keyframe (a picture that stands alone), which the
//! sharer sends at once. Viewers who arrive ask for one too.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use image::RgbaImage;
use openh264::OpenH264API;
use openh264::decoder::Decoder;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod,
    RateControlMode, UsageType,
};
use openh264::formats::{RgbaSliceU8, YUVBuffer, YUVSource};

/// Bytes of picture per datagram, leaving room for headers and encryption.
pub(crate) const PIECE: usize = 1100;
/// Picture number (u32), piece index and count (u16 each), flags (u8).
const HEADER: usize = 9;
const KEYFRAME: u8 = 1;
/// No picture is bigger than this many pieces (about 4.5 MB).
const MAX_PIECES: usize = 4096;
/// The widest or tallest picture a watcher accepts.
const LARGEST: usize = 4096;
/// Pictures held while waiting for missing pieces, at most: about two
/// seconds' worth.
const KEEP: usize = 64;
/// Bytes held for unfinished pictures, at most.
const MAX_HELD: usize = 24 * 1024 * 1024;
/// How long the newest picture may sit unfinished, with nothing after it,
/// before its missing pieces are asked for.
const TAIL_WAIT: Duration = Duration::from_millis(60);
/// How long to wait for pieces asked for before asking again.
const RESEND_GAP: Duration = Duration::from_millis(150);
/// How often missing pieces are asked for before giving up on them.
const MAX_ASKS: u8 = 4;
/// How long a picture may stay unfinished before it's given up on, and the
/// viewer waits for a keyframe instead.
const GIVE_UP: Duration = Duration::from_millis(1000);
/// Pieces asked for in one request, at most.
pub const MAX_RESEND: usize = 256;
/// A sharer makes at most one keyframe this often, however many ask.
const KEYFRAME_GAP: Duration = Duration::from_millis(300);

/// The number of the picture a piece belongs to.
pub fn picture_number(piece: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(piece.get(0..4)?.try_into().ok()?))
}

/// Turns screen pictures into H.264 pieces, each a datagram's payload.
pub struct VideoEncoder {
    encoder: Encoder,
    yuv: Option<YUVBuffer>,
    frame: u32,
    started: Instant,
    keyframe_wanted: bool,
    last_keyframe: Option<Instant>,
}

impl VideoEncoder {
    /// An encoder aiming at `bitrate` bits a second and `fps` pictures a
    /// second.
    pub fn new(bitrate: u32, fps: f32) -> Result<Self, String> {
        let config = EncoderConfig::new()
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(bitrate))
            .max_frame_rate(FrameRate::from_hz(fps))
            // Skip a picture rather than overshoot the rate.
            .skip_frames(true)
            .complexity(Complexity::Low)
            // Neither works for screen content; OpenH264 warns if they're on.
            .adaptive_quantization(false)
            .background_detection(false)
            // Keyframes only when a viewer asks or the size changes.
            .intra_frame_period(IntraFramePeriod::from_num_frames(0));
        let encoder = Encoder::with_api_config(OpenH264API::from_source(), config)
            .map_err(|e| e.to_string())?;
        Ok(Self {
            encoder,
            yuv: None,
            frame: 0,
            started: Instant::now(),
            keyframe_wanted: true,
            last_keyframe: None,
        })
    }

    /// Make the next picture a keyframe, for a viewer who arrived or lost
    /// one.
    pub fn refresh(&mut self) {
        self.keyframe_wanted = true;
    }

    /// Whether a keyframe is waiting to be made, so a still screen should be
    /// encoded again.
    pub fn due(&self) -> bool {
        self.keyframe_wanted && self.keyframe_allowed()
    }

    fn keyframe_allowed(&self) -> bool {
        self.last_keyframe
            .is_none_or(|last| last.elapsed() >= KEYFRAME_GAP)
    }

    /// The pieces for one picture; none when the encoder skips it to keep to
    /// the rate.
    pub fn encode(&mut self, image: &RgbaImage) -> Vec<Vec<u8>> {
        // H.264 wants even sizes: drop a last odd row or column.
        let (width, height) = (image.width() & !1, image.height() & !1);
        if width == 0 || height == 0 {
            return Vec::new();
        }
        let cropped;
        let image = if (width, height) == image.dimensions() {
            image
        } else {
            cropped = image::imageops::crop_imm(image, 0, 0, width, height).to_image();
            &cropped
        };
        // The request stands until a keyframe comes out: the encoder may
        // skip this picture to keep to its rate.
        if self.keyframe_wanted && self.keyframe_allowed() {
            self.encoder.force_intra_frame();
        }
        let (w, h) = (width as usize, height as usize);
        let yuv = match &mut self.yuv {
            Some(yuv) if yuv.dimensions() == (w, h) => yuv,
            slot => slot.insert(YUVBuffer::new(w, h)),
        };
        yuv.read_rgba8(RgbaSliceU8::new(image.as_raw(), (w, h)));
        let timestamp = openh264::Timestamp::from_millis(self.started.elapsed().as_millis() as u64);
        let Ok(stream) = self.encoder.encode_at(&*yuv, timestamp) else {
            // Start over cleanly with the next picture.
            self.keyframe_wanted = true;
            return Vec::new();
        };
        let keyframe = matches!(stream.frame_type(), FrameType::IDR | FrameType::I);
        let bytes = stream.to_vec();
        if bytes.is_empty() {
            return Vec::new();
        }
        let count = bytes.len().div_ceil(PIECE);
        if count > MAX_PIECES {
            self.keyframe_wanted = true;
            return Vec::new();
        }
        if keyframe {
            self.keyframe_wanted = false;
            self.last_keyframe = Some(Instant::now());
        }
        let frame = self.frame;
        self.frame = self.frame.wrapping_add(1);
        bytes
            .chunks(PIECE)
            .enumerate()
            .map(|(index, chunk)| {
                let mut piece = Vec::with_capacity(HEADER + chunk.len());
                piece.extend_from_slice(&frame.to_be_bytes());
                piece.extend_from_slice(&(index as u16).to_be_bytes());
                piece.extend_from_slice(&(count as u16).to_be_bytes());
                piece.push(if keyframe { KEYFRAME } else { 0 });
                piece.extend_from_slice(chunk);
                piece
            })
            .collect()
    }
}

/// A picture whose pieces are arriving, or one known to be missing.
struct Partial {
    /// Empty until a piece says how many there are.
    pieces: Vec<Option<Vec<u8>>>,
    have: usize,
    bytes: usize,
    keyframe: bool,
    /// When it was first seen, or found missing.
    noticed: Instant,
    /// When its missing pieces were last asked for, and how often.
    asked: Option<Instant>,
    asks: u8,
}

impl Partial {
    fn new(now: Instant) -> Self {
        Self {
            pieces: Vec::new(),
            have: 0,
            bytes: 0,
            keyframe: false,
            noticed: now,
            asked: None,
            asks: 0,
        }
    }

    fn complete(&self) -> bool {
        !self.pieces.is_empty() && self.have == self.pieces.len()
    }

    /// Whether asking for its missing pieces may still bring them.
    fn repairable(&self, now: Instant) -> bool {
        !self.complete()
            && now.duration_since(self.noticed) < GIVE_UP
            && (self.asks < MAX_ASKS
                || self
                    .asked
                    .is_none_or(|at| now.duration_since(at) < RESEND_GAP))
    }

    /// The pieces still missing; none listed means all of them.
    fn missing(&self) -> Vec<u16> {
        self.pieces
            .iter()
            .enumerate()
            .filter(|(_, piece)| piece.is_none())
            .map(|(index, _)| index as u16)
            .take(MAX_RESEND)
            .collect()
    }

    fn into_bytes(self) -> Vec<u8> {
        self.pieces.into_iter().flatten().flatten().collect()
    }
}

/// Puts pictures back together from pieces and decodes them. A gap is first
/// asked for again ([`VideoDecoder::take_resends`]); only when that fails
/// does the viewer need a keyframe ([`VideoDecoder::take_keyframe_wanted`]).
pub struct VideoDecoder {
    decoder: Option<Decoder>,
    partial: BTreeMap<u32, Partial>,
    /// Bytes held in `partial`.
    held: usize,
    /// The newest picture number seen.
    newest: Option<u32>,
    /// The next picture to decode, once a keyframe has started things.
    next: Option<u32>,
    picture: Option<RgbaImage>,
    keyframe_wanted: bool,
    resends: Vec<(u32, Vec<u16>)>,
}

impl Default for VideoDecoder {
    fn default() -> Self {
        Self {
            decoder: Decoder::new().ok(),
            partial: BTreeMap::new(),
            held: 0,
            newest: None,
            next: None,
            picture: None,
            keyframe_wanted: false,
            resends: Vec::new(),
        }
    }
}

impl VideoDecoder {
    pub fn picture(&self) -> Option<&RgbaImage> {
        self.picture.as_ref()
    }

    /// Whether a picture was lost for good, or none can start yet, so the
    /// sharer should be asked for a keyframe. Asking clears it.
    pub fn take_keyframe_wanted(&mut self) -> bool {
        std::mem::take(&mut self.keyframe_wanted)
    }

    /// Pieces to ask the sharer for again: a picture's number and which of
    /// its pieces (none listed: all of them).
    pub fn take_resends(&mut self) -> Vec<(u32, Vec<u16>)> {
        std::mem::take(&mut self.resends)
    }

    /// Whether pictures are flowing; false while waiting for a keyframe.
    pub fn in_step(&self) -> bool {
        self.next.is_some()
    }

    /// Take a piece; true when the picture changed.
    pub fn push(&mut self, piece: &[u8]) -> bool {
        self.push_at(piece, Instant::now())
    }

    pub fn push_at(&mut self, piece: &[u8], now: Instant) -> bool {
        if piece.len() <= HEADER {
            return false;
        }
        let frame = u32::from_be_bytes(piece[0..4].try_into().expect("4 bytes"));
        let index = usize::from(u16::from_be_bytes([piece[4], piece[5]]));
        let count = usize::from(u16::from_be_bytes([piece[6], piece[7]]));
        let keyframe = piece[8] & KEYFRAME != 0;
        if count == 0 || count > MAX_PIECES || index >= count {
            return false;
        }
        if self.next.is_some_and(|next| frame < next) {
            return false;
        }
        let partial = self
            .partial
            .entry(frame)
            .or_insert_with(|| Partial::new(now));
        if partial.pieces.is_empty() {
            partial.pieces = vec![None; count];
            partial.keyframe = keyframe;
        }
        if partial.pieces.len() != count {
            return false;
        }
        if partial.pieces[index].is_none() {
            let body = piece[HEADER..].to_vec();
            partial.bytes += body.len();
            self.held += body.len();
            partial.pieces[index] = Some(body);
            partial.have += 1;
        }
        self.newest = Some(self.newest.map_or(frame, |newest| newest.max(frame)));
        self.trim();
        let changed = self.advance();
        self.tick(now);
        changed
    }

    /// Keep within bounds, dropping the oldest pictures first.
    fn trim(&mut self) {
        while self.partial.len() > KEEP || self.held > MAX_HELD {
            let Some((_, oldest)) = self.partial.pop_first() else {
                break;
            };
            self.held -= oldest.bytes;
        }
    }

    fn take(&mut self, frame: u32) -> Option<Partial> {
        let partial = self.partial.remove(&frame)?;
        self.held -= partial.bytes;
        Some(partial)
    }

    /// Decode whatever is ready, in order.
    fn advance(&mut self) -> bool {
        let mut changed = false;
        loop {
            // The picture that's due, if it's whole.
            if let Some(next) = self.next
                && self.partial.get(&next).is_some_and(Partial::complete)
            {
                let partial = self.take(next).expect("present");
                self.next = Some(next.wrapping_add(1));
                changed |= self.decode(&partial.into_bytes());
                continue;
            }
            // Otherwise a whole keyframe further on starts things again.
            let keyframe = self
                .partial
                .iter()
                .find(|(number, p)| {
                    p.keyframe && p.complete() && self.next.is_none_or(|next| **number > next)
                })
                .map(|(number, _)| *number);
            if let Some(number) = keyframe {
                let kept = self.partial.split_off(&number);
                for dropped in std::mem::replace(&mut self.partial, kept).into_values() {
                    self.held -= dropped.bytes;
                }
                self.next = Some(number);
                continue;
            }
            break;
        }
        changed
    }

    /// Ask again for what's missing, and give up on what won't come. Call
    /// this now and then even when nothing arrives.
    pub fn tick(&mut self, now: Instant) {
        let Some(newest) = self.newest else {
            return;
        };
        // Where repairs matter from: the next picture to decode, or while
        // waiting, the keyframe that's arriving.
        let base = self.next.or_else(|| {
            self.partial
                .iter()
                .find(|(_, p)| p.keyframe && p.repairable(now))
                .map(|(number, _)| *number)
        });
        if let Some(base) = base.filter(|base| *base <= newest) {
            // Pictures between that went missing entirely.
            if newest > base && newest - base < KEEP as u32 {
                for number in base..newest {
                    self.partial
                        .entry(number)
                        .or_insert_with(|| Partial::new(now));
                }
            }
            for (number, partial) in self.partial.range_mut(base..=newest) {
                if partial.complete() || partial.asks >= MAX_ASKS {
                    continue;
                }
                // A gap is clear once a later picture is arriving, or once
                // the newest has been quiet for a while.
                let overdue = *number < newest || now.duration_since(partial.noticed) >= TAIL_WAIT;
                let again = partial
                    .asked
                    .is_none_or(|at| now.duration_since(at) >= RESEND_GAP);
                if overdue && again {
                    partial.asked = Some(now);
                    partial.asks += 1;
                    self.resends.push((*number, partial.missing()));
                }
            }
        }
        // The picture that's due can't be repaired: wait for a keyframe.
        if let Some(next) = self.next {
            let lost = match self.partial.get(&next) {
                Some(partial) => !partial.complete() && !partial.repairable(now),
                // Newer pictures came but this one's gone without a trace.
                None => newest > next,
            };
            if lost {
                self.next = None;
                self.keyframe_wanted = true;
            }
        } else if self.partial.values().any(Partial::complete)
            && !self
                .partial
                .values()
                .any(|p| p.keyframe && p.repairable(now))
        {
            // Pictures are arriving but none can start the stream.
            self.keyframe_wanted = true;
        }
    }

    fn decode(&mut self, bytes: &[u8]) -> bool {
        let Some(decoder) = self.decoder.as_mut() else {
            return false;
        };
        match decoder.decode(bytes) {
            Ok(Some(yuv)) => {
                let (width, height) = yuv.dimensions();
                // Shares are at most 1080p; refuse anything far bigger than
                // a share could be rather than allocate for it.
                if width == 0 || height == 0 || width > LARGEST || height > LARGEST {
                    self.next = None;
                    return false;
                }
                let mut rgba = vec![0u8; width * height * 4];
                yuv.write_rgba8(&mut rgba);
                self.picture = RgbaImage::from_raw(width as u32, height as u32, rgba);
                self.picture.is_some()
            }
            Ok(None) => false,
            Err(_) => {
                // A broken picture breaks the ones after it too.
                self.next = None;
                self.keyframe_wanted = true;
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A screen with a moving gradient on one side and sharp text-like
    /// stripes on the other.
    fn screen(width: u32, height: u32, t: u32) -> RgbaImage {
        RgbaImage::from_fn(width, height, |x, y| {
            if x < width / 2 {
                let on = (y + t * 3) % 18 < 12 && (x * 31 + y * 17) % 11 < 6;
                let v = if on { 30 } else { 240 };
                image::Rgba([v, v, v, 255])
            } else {
                let a = ((x + t * 4) % 256) as u8;
                let b = ((y + t * 2) % 256) as u8;
                image::Rgba([a, b, a / 2 + b / 2, 255])
            }
        })
    }

    fn close(a: &RgbaImage, b: &RgbaImage) -> bool {
        let diff: u64 = a
            .as_raw()
            .iter()
            .zip(b.as_raw())
            .map(|(x, y)| u64::from(x.abs_diff(*y)))
            .sum();
        diff / a.as_raw().len() as u64 <= 12
    }

    #[test]
    fn pictures_cross_in_pieces_that_fit_a_datagram() {
        let mut encoder = VideoEncoder::new(3_000_000, 30.0).unwrap();
        let mut decoder = VideoDecoder::default();
        for t in 0..10 {
            let picture = screen(320, 240, t);
            let pieces = encoder.encode(&picture);
            assert!(pieces.iter().all(|p| p.len() <= HEADER + PIECE));
            for piece in &pieces {
                decoder.push(piece);
            }
            if !pieces.is_empty() {
                let shown = decoder.picture().expect("a picture");
                assert_eq!(shown.dimensions(), (320, 240));
                assert!(close(shown, &picture), "picture {t} looks right");
            }
        }
        assert!(!decoder.take_keyframe_wanted());
    }

    #[test]
    fn odd_sizes_are_trimmed() {
        let mut encoder = VideoEncoder::new(1_000_000, 30.0).unwrap();
        let mut decoder = VideoDecoder::default();
        for piece in encoder.encode(&screen(321, 201, 0)) {
            decoder.push(&piece);
        }
        assert_eq!(decoder.picture().unwrap().dimensions(), (320, 200));
    }

    /// Big enough that every picture takes a few pieces.
    const BIG: (u32, u32) = (640, 480);

    /// The test screen with a patch of noise, so every picture takes
    /// several pieces.
    fn busy(t: u32) -> RgbaImage {
        let mut picture = screen(BIG.0, BIG.1, t);
        let mut seed = 0x9e37_79b9u32.wrapping_mul(t + 1);
        for y in 100..180 {
            for x in 200..320 {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let [r, g, b, _] = seed.to_le_bytes();
                picture.put_pixel(x, y, image::Rgba([r, g, b, 255]));
            }
        }
        picture
    }

    /// The pieces of `count` pictures. Pictures the encoder skips to keep
    /// to its rate are left out, so the numbers in the pieces run on.
    fn encoded(encoder: &mut VideoEncoder, count: usize) -> Vec<Vec<Vec<u8>>> {
        let pictures: Vec<_> = (0..)
            .map(|t| encoder.encode(&busy(t)))
            .filter(|pieces| !pieces.is_empty())
            .take(count)
            .collect();
        let counts: Vec<usize> = pictures.iter().map(Vec::len).collect();
        assert!(counts.iter().all(|n| *n >= 3), "pieces: {counts:?}");
        pictures
    }

    /// An encoder that keeps every picture of the busy screen.
    fn generous() -> VideoEncoder {
        VideoEncoder::new(40_000_000, 30.0).unwrap()
    }

    /// What a viewer that lost nothing shows after `pictures`.
    fn clean(pictures: &[Vec<Vec<u8>>]) -> RgbaImage {
        let mut decoder = VideoDecoder::default();
        for piece in pictures.iter().flatten() {
            decoder.push(piece);
        }
        decoder.picture().unwrap().clone()
    }

    #[test]
    fn a_lost_piece_is_asked_for_and_later_pictures_wait_for_it() {
        let mut encoder = generous();
        let mut decoder = VideoDecoder::default();
        let pictures = encoded(&mut encoder, 6);
        for piece in &pictures[0] {
            decoder.push(piece);
        }
        let first = decoder.picture().unwrap().clone();
        // Picture 1 loses its first piece on the way.
        for (number, pieces) in pictures.iter().enumerate().skip(1) {
            for (index, piece) in pieces.iter().enumerate() {
                if (number, index) != (1, 0) {
                    decoder.push(piece);
                }
            }
        }
        assert_eq!(decoder.take_resends(), vec![(1, vec![0])]);
        assert_eq!(decoder.picture(), Some(&first), "held back, not broken");
        assert!(decoder.in_step());
        assert!(!decoder.take_keyframe_wanted());

        // The piece comes again: every picture shows, in order.
        assert!(decoder.push(&pictures[1][0]));
        assert_eq!(decoder.picture(), Some(&clean(&pictures)));
        assert!(decoder.take_resends().is_empty());
        assert!(!decoder.take_keyframe_wanted());
    }

    #[test]
    fn a_picture_lost_whole_or_at_the_end_is_asked_for() {
        let mut encoder = generous();
        let mut decoder = VideoDecoder::default();
        let start = Instant::now();
        let pictures = encoded(&mut encoder, 4);
        for piece in &pictures[0] {
            decoder.push_at(piece, start);
        }
        // All of picture 1 goes missing: asked for whole once 2 arrives.
        for piece in &pictures[2] {
            decoder.push_at(piece, start);
        }
        assert_eq!(decoder.take_resends(), vec![(1, vec![])]);
        // Picture 3 loses its last piece, and nothing comes after it.
        let (last, rest) = pictures[3].split_last().unwrap();
        for piece in rest {
            decoder.push_at(piece, start);
        }
        decoder.tick(start + TAIL_WAIT / 2);
        assert!(decoder.take_resends().is_empty(), "it may still come");
        decoder.tick(start + TAIL_WAIT);
        assert_eq!(decoder.take_resends(), vec![(3, vec![rest.len() as u16])]);
        // Both come again.
        for piece in pictures[1].iter().chain([last]) {
            decoder.push_at(piece, start + TAIL_WAIT);
        }
        assert_eq!(decoder.picture(), Some(&clean(&pictures)));
        assert!(decoder.in_step());
    }

    #[test]
    fn a_piece_that_never_comes_freezes_the_picture_until_a_keyframe() {
        let mut encoder = generous();
        let mut decoder = VideoDecoder::default();
        let start = Instant::now();
        let pictures = encoded(&mut encoder, 6);
        for piece in &pictures[0] {
            decoder.push_at(piece, start);
        }
        let first = decoder.picture().unwrap().clone();
        for pieces in &pictures[2..] {
            for piece in pieces {
                decoder.push_at(piece, start);
            }
        }
        // Asked for a few times, a little apart, then given up on.
        let mut asks = Vec::new();
        let mut now = start;
        let given_up = loop {
            decoder.tick(now);
            if !decoder.take_resends().is_empty() {
                asks.push(now - start);
            }
            if decoder.take_keyframe_wanted() {
                break now - start;
            }
            assert!(now - start <= GIVE_UP, "gives up in time");
            now += Duration::from_millis(10);
        };
        assert_eq!(asks.len(), usize::from(MAX_ASKS));
        assert!(asks.windows(2).all(|w| w[1] - w[0] >= RESEND_GAP));
        assert!(given_up >= *asks.last().unwrap() + RESEND_GAP);
        assert!(!decoder.in_step());
        assert_eq!(decoder.picture(), Some(&first), "frozen, not broken");

        // The sharer answers with a keyframe; things move again.
        std::thread::sleep(KEYFRAME_GAP);
        encoder.refresh();
        let keyframe = encoder.encode(&busy(99));
        for piece in &keyframe {
            decoder.push(piece);
        }
        assert!(decoder.in_step());
        assert_eq!(decoder.picture(), Some(&clean(&[keyframe])));
    }

    #[test]
    fn a_keyframe_missing_pieces_is_repaired_before_asking_for_another() {
        let mut encoder = VideoEncoder::new(3_000_000, 30.0).unwrap();
        let mut decoder = VideoDecoder::default();
        let keyframe = encoder.encode(&screen(320, 240, 0));
        assert!(keyframe.len() > 1);
        for piece in &keyframe[1..] {
            decoder.push(piece);
        }
        for piece in &encoder.encode(&screen(320, 240, 1)) {
            decoder.push(piece);
        }
        assert_eq!(decoder.take_resends(), vec![(0, vec![0])]);
        assert!(
            !decoder.take_keyframe_wanted(),
            "this one can still be whole"
        );
        decoder.push(&keyframe[0]);
        assert!(close(decoder.picture().unwrap(), &screen(320, 240, 1)));
    }

    #[test]
    fn a_late_viewer_asks_for_a_keyframe() {
        let mut encoder = VideoEncoder::new(3_000_000, 30.0).unwrap();
        // The first picture (a keyframe) went before this viewer arrived.
        encoder.encode(&screen(320, 240, 0));
        let mut decoder = VideoDecoder::default();
        for piece in encoder.encode(&screen(320, 240, 1)) {
            decoder.push(&piece);
        }
        assert!(decoder.picture().is_none());
        assert!(decoder.take_keyframe_wanted());
    }

    #[test]
    fn keyframes_are_rationed() {
        let mut encoder = VideoEncoder::new(3_000_000, 30.0).unwrap();
        encoder.encode(&screen(320, 240, 0));
        encoder.refresh();
        assert!(!encoder.due(), "one was just made");
        std::thread::sleep(KEYFRAME_GAP);
        assert!(encoder.due());
    }

    /// Encoding speed and size at the real sizes. Run with
    /// `cargo test --release -p campfire-voice measured_video -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, slow in debug builds"]
    fn measured_video() {
        for (width, height, bitrate) in [(1280, 720, 3_000_000), (1920, 1080, 6_000_000)] {
            let mut encoder = VideoEncoder::new(bitrate, 30.0).unwrap();
            let mut decoder = VideoDecoder::default();
            let pictures: Vec<RgbaImage> = (0..30).map(|t| screen(width, height, t)).collect();
            let (mut bytes, mut encoding, mut decoding) = (0, Duration::ZERO, Duration::ZERO);
            for picture in pictures.iter().cycle().take(90) {
                let started = Instant::now();
                let pieces = encoder.encode(picture);
                encoding += started.elapsed();
                let started = Instant::now();
                for piece in &pieces {
                    bytes += piece.len();
                    decoder.push(piece);
                }
                decoding += started.elapsed();
            }
            println!(
                "{width}×{height}: encode {:.1} ms, decode {:.1} ms a picture, {:.2} Mbit/s",
                encoding.as_secs_f64() * 1000.0 / 90.0,
                decoding.as_secs_f64() * 1000.0 / 90.0,
                bytes as f64 * 8.0 / 3.0 / 1e6
            );
        }
    }
}
