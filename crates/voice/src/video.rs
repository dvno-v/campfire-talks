//! Screen sharing as video: H.264 (OpenH264) at up to 30 pictures a second.
//!
//! Each encoded picture is split into pieces that fit a datagram. A viewer
//! puts the pieces back together and decodes pictures in order. Pictures
//! depend on the ones before them, so when one is lost the viewer keeps
//! showing the last good picture and asks for a keyframe (a picture that
//! stands alone), which the sharer sends at once. Viewers who arrive ask for
//! one too.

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
const PIECE: usize = 1100;
/// Picture number (u32), piece index and count (u16 each), flags (u8).
const HEADER: usize = 9;
const KEYFRAME: u8 = 1;
/// No picture is bigger than this many pieces (about 4.5 MB).
const MAX_PIECES: usize = 4096;
/// The widest or tallest picture a watcher accepts.
const LARGEST: usize = 4096;
/// Pictures waiting for their missing pieces, at most.
const KEEP: usize = 8;
/// When this many later pictures are complete, a missing one is lost.
const PATIENCE: u32 = 3;
/// A sharer makes at most one keyframe this often, however many ask.
const KEYFRAME_GAP: Duration = Duration::from_millis(300);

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
        if self.keyframe_wanted && self.keyframe_allowed() {
            self.encoder.force_intra_frame();
            self.keyframe_wanted = false;
            self.last_keyframe = Some(Instant::now());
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

/// A picture whose pieces are arriving.
struct Partial {
    pieces: Vec<Option<Vec<u8>>>,
    have: usize,
    keyframe: bool,
}

impl Partial {
    fn complete(&self) -> bool {
        self.have == self.pieces.len()
    }

    fn bytes(self) -> Vec<u8> {
        self.pieces.into_iter().flatten().flatten().collect()
    }
}

/// Puts pictures back together from pieces and decodes them.
pub struct VideoDecoder {
    decoder: Option<Decoder>,
    partial: BTreeMap<u32, Partial>,
    /// The next picture to decode, once a keyframe has started things.
    next: Option<u32>,
    picture: Option<RgbaImage>,
    keyframe_wanted: bool,
}

impl Default for VideoDecoder {
    fn default() -> Self {
        Self {
            decoder: Decoder::new().ok(),
            partial: BTreeMap::new(),
            next: None,
            picture: None,
            keyframe_wanted: false,
        }
    }
}

impl VideoDecoder {
    pub fn picture(&self) -> Option<&RgbaImage> {
        self.picture.as_ref()
    }

    /// Whether a picture was lost, or none can start yet, so the sharer
    /// should be asked for a keyframe. Asking clears it.
    pub fn take_keyframe_wanted(&mut self) -> bool {
        std::mem::take(&mut self.keyframe_wanted)
    }

    /// Whether pictures are flowing; false while waiting for a keyframe.
    pub fn in_step(&self) -> bool {
        self.next.is_some()
    }

    /// Take a piece; true when the picture changed.
    pub fn push(&mut self, piece: &[u8]) -> bool {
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
        let partial = self.partial.entry(frame).or_insert_with(|| Partial {
            pieces: vec![None; count],
            have: 0,
            keyframe,
        });
        if partial.pieces.len() != count {
            return false;
        }
        if partial.pieces[index].is_none() {
            partial.pieces[index] = Some(piece[HEADER..].to_vec());
            partial.have += 1;
        }
        while self.partial.len() > KEEP {
            self.partial.pop_first();
        }
        self.advance()
    }

    /// Decode whatever is ready, in order.
    fn advance(&mut self) -> bool {
        let mut changed = false;
        loop {
            // The picture that's due, if it's whole.
            if let Some(next) = self.next
                && self.partial.get(&next).is_some_and(Partial::complete)
            {
                let partial = self.partial.remove(&next).expect("present");
                self.next = Some(next.wrapping_add(1));
                changed |= self.decode(&partial.bytes());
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
                self.partial = self.partial.split_off(&number);
                self.next = Some(number);
                continue;
            }
            break;
        }
        // A picture that's still missing pieces while later ones are whole
        // won't come: wait for a keyframe.
        if let Some(next) = self.next {
            let later_complete = self
                .partial
                .iter()
                .filter(|(number, p)| **number > next && p.complete())
                .count();
            if later_complete >= PATIENCE as usize {
                self.next = None;
                self.keyframe_wanted = true;
            }
        } else if self.partial.values().any(Partial::complete) {
            // Pictures are arriving but none can start the stream.
            self.keyframe_wanted = true;
        }
        changed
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

    #[test]
    fn a_lost_piece_freezes_the_picture_until_a_keyframe() {
        let mut encoder = VideoEncoder::new(3_000_000, 30.0).unwrap();
        let mut decoder = VideoDecoder::default();
        for piece in encoder.encode(&screen(320, 240, 0)) {
            decoder.push(&piece);
        }
        let first = decoder.picture().unwrap().clone();
        // Picture 1 loses its first piece; the ones after can't be shown.
        let mut lost = encoder.encode(&screen(320, 240, 1));
        lost.remove(0);
        for piece in &lost {
            decoder.push(piece);
        }
        for t in 2..6 {
            for piece in encoder.encode(&screen(320, 240, t)) {
                decoder.push(&piece);
            }
        }
        assert_eq!(decoder.picture(), Some(&first), "frozen, not broken");
        assert!(decoder.take_keyframe_wanted(), "asks for a keyframe");
        assert!(!decoder.in_step());

        // The sharer answers with a keyframe; things move again.
        std::thread::sleep(KEYFRAME_GAP);
        encoder.refresh();
        let picture = screen(320, 240, 9);
        for piece in encoder.encode(&picture) {
            decoder.push(&piece);
        }
        assert!(decoder.in_step());
        assert!(close(decoder.picture().unwrap(), &picture));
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
