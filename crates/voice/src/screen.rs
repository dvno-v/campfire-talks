//! Screen sharing's picture format.
//!
//! The screen is cut into 64-pixel tiles. Each frame, only tiles that changed
//! are sent, split into pieces that fit a datagram, along with a few
//! unchanged ones in turn so every tile is sent again every few seconds;
//! when a viewer asks, every tile goes out at once. A tile is one colour, or
//! lossless QOI (sharp text and interfaces), or JPEG when that's much
//! smaller (photos). Tiles don't depend on each other or on earlier frames,
//! so a lost datagram leaves one tile stale until it's next sent rather than
//! breaking the picture. This suits documents, code, and apps; fast motion
//! looks choppy.

use std::collections::HashMap;
use std::io::Cursor;

use image::codecs::jpeg::{JpegDecoder, JpegEncoder};
use image::{ImageDecoder, ImageEncoder, RgbaImage};

pub const TILE: u32 = 64;
/// Bytes of tile per datagram, leaving room for headers and encryption.
const PIECE: usize = 1100;
const HEADER: usize = 15;
/// Largest picture sent; bigger screens are scaled down to fit.
pub const MAX_WIDTH: u32 = 1920;
pub const MAX_HEIGHT: u32 = 1200;

const SOLID: u8 = 0;
const QOI: u8 = 1;
const JPEG: u8 = 2;
const QUALITY: u8 = 70;
/// Every tile goes out again over this many frames, so anything lost heals.
const ROLL_FRAMES: usize = 50;
/// Pieces of tiles from frames older than this many are given up.
const KEEP_FRAMES: u32 = 4;
/// Bytes held for unfinished tiles, at most: a whole screen of the least
/// compressible tiles is about 10 MB.
const MAX_HELD: usize = 16 * 1024 * 1024;

/// Scale an RGBA screenshot to fit the size limits, keeping its shape.
pub fn fit(width: u32, height: u32, rgba: Vec<u8>) -> Option<RgbaImage> {
    let image = RgbaImage::from_raw(width, height, rgba)?;
    if width <= MAX_WIDTH && height <= MAX_HEIGHT {
        return Some(image);
    }
    let frame = Frame {
        bytes: image.as_raw(),
        width,
        height,
        stride: width as usize * 4,
        layout: Layout::Rgba,
    };
    frame.fit((MAX_WIDTH, MAX_HEIGHT))
}

/// How a captured frame's pixels are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Red, green, blue, and a fourth byte (alpha or padding).
    Rgba,
    /// Blue, green, red, and a fourth byte.
    Bgra,
    Rgb,
    Bgr,
}

impl Layout {
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            Layout::Rgba | Layout::Bgra => 4,
            Layout::Rgb | Layout::Bgr => 3,
        }
    }

    fn swapped(self) -> bool {
        matches!(self, Layout::Bgra | Layout::Bgr)
    }
}

/// A frame as a capture API hands it over: rows of `stride` bytes.
pub struct Frame<'a> {
    pub bytes: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub layout: Layout,
}

impl Frame<'_> {
    /// An RGBA copy that fits inside `max`, keeping its shape. Scaling is
    /// bilinear, which at up to half size is the average of the pixels
    /// covered: fast enough for 30 pictures a second, and a little soft.
    pub fn fit(&self, max: (u32, u32)) -> Option<RgbaImage> {
        let (width, height) = (self.width, self.height);
        let bpp = self.layout.bytes_per_pixel();
        if width == 0
            || height == 0
            || self.stride < width as usize * bpp
            || self.bytes.len() < self.stride * (height as usize - 1) + width as usize * bpp
        {
            return None;
        }
        let scale = (f64::from(max.0) / f64::from(width))
            .min(f64::from(max.1) / f64::from(height))
            .min(1.0);
        let (out_w, out_h) = (
            ((f64::from(width) * scale) as u32).max(1),
            ((f64::from(height) * scale) as u32).max(1),
        );
        let swap = self.layout.swapped();
        let mut out = Vec::with_capacity(out_w as usize * out_h as usize * 4);
        if (out_w, out_h) == (width, height) {
            for row in 0..height as usize {
                let line = &self.bytes[row * self.stride..][..width as usize * bpp];
                for p in line.chunks_exact(bpp) {
                    let (r, b) = if swap { (p[2], p[0]) } else { (p[0], p[2]) };
                    out.extend_from_slice(&[r, p[1], b, 255]);
                }
            }
            return RgbaImage::from_raw(width, height, out);
        }
        // Where each output column and row samples from: the two source
        // pixels either side of its centre, and how much of the second (of
        // 256).
        let taps = |from: u32, to: u32| -> Vec<(usize, usize, u32)> {
            let step = f64::from(from) / f64::from(to);
            (0..to)
                .map(|i| {
                    let at = ((f64::from(i) + 0.5) * step - 0.5).max(0.0);
                    let first = (at as usize).min(from as usize - 1);
                    let second = (first + 1).min(from as usize - 1);
                    let weight = ((at - first as f64) * 256.0) as u32;
                    (first, second, weight.min(256))
                })
                .collect()
        };
        let columns = taps(width, out_w);
        let (red, blue) = if swap { (2, 0) } else { (0, 2) };
        // Blend the two source rows first, then across: [r, g, b] per source
        // pixel, scaled by 256.
        let mut blended = vec![[0u32; 3]; width as usize];
        for (top, bottom, down) in taps(height, out_h) {
            let upper = &self.bytes[top * self.stride..][..width as usize * bpp];
            let lower = &self.bytes[bottom * self.stride..][..width as usize * bpp];
            for ((cell, a), b) in blended
                .iter_mut()
                .zip(upper.chunks_exact(bpp))
                .zip(lower.chunks_exact(bpp))
            {
                let mix = |c: usize| u32::from(a[c]) * (256 - down) + u32::from(b[c]) * down;
                *cell = [mix(red), mix(1), mix(blue)];
            }
            for &(left, right, across) in &columns {
                let (a, b) = (blended[left], blended[right]);
                let mix =
                    |c: usize| ((a[c] * (256 - across) + b[c] * across + (1 << 15)) >> 16) as u8;
                out.extend_from_slice(&[mix(0), mix(1), mix(2), 255]);
            }
        }
        RgbaImage::from_raw(out_w, out_h, out)
    }
}

pub struct Encoder {
    previous: Option<RgbaImage>,
    frame: u32,
    /// Where the rolling refresh is up to, as a tile number.
    roll: usize,
    full_wanted: bool,
}

impl Default for Encoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Encoder {
    pub fn new() -> Self {
        Self {
            previous: None,
            frame: 0,
            roll: 0,
            full_wanted: true,
        }
    }

    /// Send every tile with the next frame, for a viewer who just arrived.
    pub fn refresh(&mut self) {
        self.full_wanted = true;
    }

    /// Whether a still picture should be encoded again: always, once there
    /// is one, for the rolling refresh.
    pub fn due(&self) -> bool {
        self.full_wanted || self.previous.is_some()
    }

    /// The pieces to send for this frame, each a datagram's payload.
    pub fn encode(&mut self, image: &RgbaImage) -> Vec<Vec<u8>> {
        let (width, height) = image.dimensions();
        let full = std::mem::take(&mut self.full_wanted)
            || self
                .previous
                .as_ref()
                .is_none_or(|previous| previous.dimensions() != (width, height));
        let frame = self.frame;
        self.frame = self.frame.wrapping_add(1);
        let columns = width.div_ceil(TILE) as usize;
        let tiles = columns * height.div_ceil(TILE) as usize;
        let per_frame = tiles.div_ceil(ROLL_FRAMES);
        let roll = self.roll % tiles;
        self.roll = (roll + per_frame) % tiles;
        let mut pieces = Vec::new();
        for ty in 0..height.div_ceil(TILE) {
            for tx in 0..width.div_ceil(TILE) {
                let (x, y) = (tx * TILE, ty * TILE);
                let (w, h) = (TILE.min(width - x), TILE.min(height - y));
                let number = ty as usize * columns + tx as usize;
                let rolling = (number + tiles - roll) % tiles < per_frame;
                let changed = full
                    || rolling
                    || self
                        .previous
                        .as_ref()
                        .is_none_or(|previous| tile_differs(previous, image, x, y, w, h));
                if !changed {
                    continue;
                }
                let Some((format, bytes)) = encode_tile(image, x, y, w, h) else {
                    continue;
                };
                let count = bytes.len().div_ceil(PIECE);
                if count > usize::from(u8::MAX) {
                    continue;
                }
                for (index, chunk) in bytes.chunks(PIECE).enumerate() {
                    let mut piece = Vec::with_capacity(HEADER + chunk.len());
                    piece.extend_from_slice(&frame.to_be_bytes());
                    piece.extend_from_slice(&(width as u16).to_be_bytes());
                    piece.extend_from_slice(&(height as u16).to_be_bytes());
                    piece.extend_from_slice(&(tx as u16).to_be_bytes());
                    piece.extend_from_slice(&(ty as u16).to_be_bytes());
                    piece.push(index as u8);
                    piece.push(count as u8);
                    piece.push(format);
                    piece.extend_from_slice(chunk);
                    pieces.push(piece);
                }
            }
        }
        self.previous = Some(image.clone());
        pieces
    }
}

/// One tile in the smallest form that keeps it looking right.
fn encode_tile(image: &RgbaImage, x: u32, y: u32, w: u32, h: u32) -> Option<(u8, Vec<u8>)> {
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for row in y..y + h {
        for column in x..x + w {
            let p = image.get_pixel(column, row);
            rgb.extend_from_slice(&[p[0], p[1], p[2]]);
        }
    }
    let (pixels, _) = rgb.as_chunks::<3>();
    if pixels.iter().all(|p| *p == pixels[0]) {
        return Some((SOLID, rgb[..3].to_vec()));
    }
    let lossless = qoi::encode_to_vec(&rgb, w, h).ok()?;
    // Small enough already: no need to try JPEG.
    if lossless.len() <= PIECE {
        return Some((QOI, lossless));
    }
    let mut jpeg = Cursor::new(Vec::new());
    JpegEncoder::new_with_quality(&mut jpeg, QUALITY)
        .write_image(&rgb, w, h, image::ExtendedColorType::Rgb8)
        .ok()?;
    let jpeg = jpeg.into_inner();
    // Sharp is worth half as much again; beyond that, it's a photo.
    Some(if lossless.len() <= jpeg.len() * 3 / 2 {
        (QOI, lossless)
    } else {
        (JPEG, jpeg)
    })
}

/// A tile back to pixels, refusing anything not tile-sized.
fn decode_tile(format: u8, bytes: &[u8], w: u32, h: u32) -> Option<RgbaImage> {
    let rgba = |rgb: &[u8]| -> Option<RgbaImage> {
        let pixels = rgb
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect();
        RgbaImage::from_raw(w, h, pixels)
    };
    match format {
        SOLID => {
            let [r, g, b] = bytes.try_into().ok()?;
            Some(RgbaImage::from_pixel(w, h, image::Rgba([r, g, b, 255])))
        }
        QOI => {
            let header = qoi::decode_header(bytes).ok()?;
            if (header.width, header.height) != (w, h) {
                return None;
            }
            let (_, pixels) = qoi::decode_to_vec(bytes).ok()?;
            match header.channels {
                qoi::Channels::Rgb => rgba(&pixels),
                qoi::Channels::Rgba => RgbaImage::from_raw(w, h, pixels),
            }
        }
        JPEG => {
            let decoder = JpegDecoder::new(Cursor::new(bytes)).ok()?;
            if decoder.dimensions() != (w, h) || decoder.color_type() != image::ColorType::Rgb8 {
                return None;
            }
            let mut pixels = vec![0; decoder.total_bytes() as usize];
            decoder.read_image(&mut pixels).ok()?;
            rgba(&pixels)
        }
        _ => None,
    }
}

fn tile_differs(a: &RgbaImage, b: &RgbaImage, x: u32, y: u32, w: u32, h: u32) -> bool {
    let stride = a.width() as usize * 4;
    let (a, b) = (a.as_raw(), b.as_raw());
    (y..y + h).any(|row| {
        let start = row as usize * stride + x as usize * 4;
        let end = start + w as usize * 4;
        a[start..end] != b[start..end]
    })
}

/// A tile's pieces so far.
struct Partial {
    pieces: Vec<Option<Vec<u8>>>,
    bytes: usize,
}

/// Rebuilds a shared screen from pieces as they arrive.
#[derive(Default)]
pub struct Decoder {
    canvas: Option<RgbaImage>,
    /// Unfinished tiles by frame and tile position.
    partial: HashMap<(u32, u16, u16), Partial>,
    /// Bytes held in `partial`.
    held: usize,
    newest: u32,
}

impl Decoder {
    /// Take one piece; returns true when the picture changed.
    pub fn push(&mut self, piece: &[u8]) -> bool {
        if piece.len() <= HEADER {
            return false;
        }
        let number = |at: usize| u16::from_be_bytes([piece[at], piece[at + 1]]);
        let frame = u32::from_be_bytes(piece[..4].try_into().expect("four bytes"));
        let (width, height) = (u32::from(number(4)), u32::from(number(6)));
        let (tx, ty) = (number(8), number(10));
        let (index, count) = (usize::from(piece[12]), usize::from(piece[13]));
        let format = piece[14];
        if width == 0
            || height == 0
            || width > MAX_WIDTH
            || height > MAX_HEIGHT
            || count == 0
            || index >= count
            || u32::from(tx) * TILE >= width
            || u32::from(ty) * TILE >= height
        {
            return false;
        }
        if frame > self.newest || self.newest - frame > u32::MAX / 2 {
            self.newest = frame;
            self.drop_tiles(|f| frame.wrapping_sub(f) < KEEP_FRAMES);
        }
        if self.newest.wrapping_sub(frame) >= KEEP_FRAMES {
            return false;
        }
        let body = &piece[HEADER..];
        if self.held + body.len() > MAX_HELD {
            // A sharer sending pieces of more than a screen's worth of
            // tiles: give up on older frames' first, then on this piece.
            self.drop_tiles(|f| f == frame);
            if self.held + body.len() > MAX_HELD {
                return false;
            }
        }
        let tile = self
            .partial
            .entry((frame, tx, ty))
            .or_insert_with(|| Partial {
                pieces: vec![None; count],
                bytes: 0,
            });
        if tile.pieces.len() != count {
            return false;
        }
        if let Some(old) = tile.pieces[index].replace(body.to_vec()) {
            tile.bytes -= old.len();
            self.held -= old.len();
        }
        tile.bytes += body.len();
        self.held += body.len();
        if tile.pieces.iter().any(Option::is_none) {
            return false;
        }
        let tile = self.partial.remove(&(frame, tx, ty)).expect("just filled");
        self.held -= tile.bytes;
        let bytes: Vec<u8> = tile.pieces.into_iter().flatten().flatten().collect();
        let (x, y) = (u32::from(tx) * TILE, u32::from(ty) * TILE);
        let Some(tile) = decode_tile(format, &bytes, TILE.min(width - x), TILE.min(height - y))
        else {
            return false;
        };
        let canvas = match &mut self.canvas {
            Some(canvas) if canvas.dimensions() == (width, height) => canvas,
            slot => slot.insert(RgbaImage::from_pixel(
                width,
                height,
                image::Rgba([24, 20, 16, 255]),
            )),
        };
        image::imageops::replace(canvas, &tile, i64::from(x), i64::from(y));
        true
    }

    /// Keep only unfinished tiles of frames that `keep`.
    fn drop_tiles(&mut self, keep: impl Fn(u32) -> bool) {
        let mut freed = 0;
        self.partial.retain(|(f, _, _), tile| {
            let kept = keep(*f);
            if !kept {
                freed += tile.bytes;
            }
            kept
        });
        self.held -= freed;
    }

    pub fn picture(&self) -> Option<&RgbaImage> {
        self.canvas.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(shade: u8) -> RgbaImage {
        RgbaImage::from_fn(300, 200, |x, y| {
            image::Rgba([(x % 256) as u8, (y % 256) as u8, shade, 255])
        })
    }

    #[test]
    fn only_changed_tiles_are_sent_again() {
        let mut encoder = Encoder::new();
        let first = encoder.encode(&screen(10));
        assert!(first.iter().all(|p| p.len() <= HEADER + PIECE));
        let tiles = 5 * 4; // 300×200 in 64-pixel tiles
        assert!(first.len() >= tiles);
        let tile_of = |p: &Vec<u8>| {
            (
                u16::from_be_bytes([p[8], p[9]]),
                u16::from_be_bytes([p[10], p[11]]),
            )
        };
        let again: std::collections::HashSet<_> =
            encoder.encode(&screen(10)).iter().map(tile_of).collect();
        assert_eq!(again.len(), 1, "nothing changed: one tile, rolling");
        let mut changed = screen(10);
        changed.put_pixel(130, 70, image::Rgba([255, 0, 0, 255]));
        let pieces = encoder.encode(&changed);
        let distinct: std::collections::HashSet<_> = pieces.iter().map(tile_of).collect();
        assert!(distinct.contains(&(2, 1)), "the changed tile");
        assert!(distinct.len() <= 2, "and at most one rolling tile");
        encoder.refresh();
        assert!(encoder.encode(&changed).len() >= tiles, "everything again");
    }

    #[test]
    fn every_tile_is_sent_again_in_turn() {
        let mut encoder = Encoder::new();
        encoder.encode(&screen(10));
        let mut seen = std::collections::HashSet::new();
        for _ in 0..ROLL_FRAMES {
            for piece in encoder.encode(&screen(10)) {
                seen.insert((piece[8], piece[9], piece[10], piece[11]));
            }
        }
        assert_eq!(seen.len(), 5 * 4, "all 20 tiles");
    }

    #[test]
    fn the_picture_survives_loss_and_heals() {
        let mut encoder = Encoder::new();
        let mut decoder = Decoder::default();
        let pieces = encoder.encode(&screen(80));
        // Lose every seventh piece.
        for (index, piece) in pieces.iter().enumerate() {
            if index % 7 != 3 {
                decoder.push(piece);
            }
        }
        let picture = decoder.picture().expect("most of it arrived");
        assert_eq!(picture.dimensions(), (300, 200));
        encoder.refresh();
        for piece in encoder.encode(&screen(80)) {
            decoder.push(&piece);
        }
        let healed = decoder.picture().unwrap();
        let pixel = healed.get_pixel(150, 100);
        let expected = screen(80).get_pixel(150, 100).0;
        for channel in 0..3 {
            assert!(
                pixel[channel].abs_diff(expected[channel]) < 24,
                "close after JPEG"
            );
        }
    }

    #[test]
    fn garbage_is_ignored() {
        let mut decoder = Decoder::default();
        assert!(!decoder.push(&[0; 10]));
        let mut piece = vec![0u8; 20];
        piece[4..6].copy_from_slice(&9999u16.to_be_bytes());
        assert!(!decoder.push(&piece), "too large");
        assert!(decoder.picture().is_none());
    }

    #[test]
    fn unfinished_tiles_cant_fill_memory() {
        let mut decoder = Decoder::default();
        // A sharer sending pieces of tiles it never finishes.
        let mut piece = vec![7u8; HEADER + PIECE];
        piece[..4].copy_from_slice(&0u32.to_be_bytes());
        piece[4..6].copy_from_slice(&1920u16.to_be_bytes());
        piece[6..8].copy_from_slice(&1200u16.to_be_bytes());
        piece[13] = 255;
        piece[14] = QOI;
        'flood: for tx in 0..30u16 {
            for ty in 0..19u16 {
                for index in 0..254u8 {
                    piece[8..10].copy_from_slice(&tx.to_be_bytes());
                    piece[10..12].copy_from_slice(&ty.to_be_bytes());
                    piece[12] = index;
                    decoder.push(&piece);
                    if decoder.held + PIECE > MAX_HELD {
                        break 'flood;
                    }
                }
            }
        }
        decoder.push(&piece);
        assert!(decoder.held <= MAX_HELD);
        assert!(decoder.held + PIECE > MAX_HELD, "it filled up");
        // A real picture after it still gets through, at the cost of the
        // unfinished tiles.
        let mut encoder = Encoder::new();
        encoder.encode(&screen(1));
        for piece in encoder.encode(&screen(2)) {
            decoder.push(&piece);
        }
        assert_eq!(decoder.picture().unwrap().dimensions(), (300, 200));
        assert!(decoder.held < MAX_HELD / 2);
    }

    #[test]
    fn big_screens_are_scaled_down() {
        let fitted = fit(3840, 2400, vec![0; 3840 * 2400 * 4]).unwrap();
        assert_eq!(fitted.dimensions(), (1920, 1200));
    }

    #[test]
    fn frames_are_converted_and_scaled_in_one_go() {
        // Blue-first with padding at the end of each row, as PipeWire may
        // hand it over: a 4×2 checkerboard of red and white blocks.
        let (width, height, stride) = (8u32, 4u32, 40usize);
        let mut bytes = vec![0u8; stride * height as usize];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let white = (x / 2 + y / 2) % 2 == 0;
                let pixel = if white {
                    [255, 255, 255, 0]
                } else {
                    [0, 0, 255, 0]
                };
                bytes[y * stride + x * 4..][..4].copy_from_slice(&pixel);
            }
        }
        let frame = Frame {
            bytes: &bytes,
            width,
            height,
            stride,
            layout: Layout::Bgra,
        };
        let same = frame.fit((100, 100)).unwrap();
        assert_eq!(same.dimensions(), (8, 4));
        assert_eq!(same.get_pixel(2, 0).0, [255, 0, 0, 255], "red, in RGBA");
        // Half size: each 2×2 block averages to its own colour exactly.
        let half = frame.fit((4, 4)).unwrap();
        assert_eq!(half.dimensions(), (4, 2));
        assert_eq!(half.get_pixel(0, 0).0, [255, 255, 255, 255]);
        assert_eq!(half.get_pixel(1, 0).0, [255, 0, 0, 255]);
        // Too short for its claimed size: refused, not a panic.
        let short = Frame {
            bytes: &bytes[..50],
            ..frame
        };
        assert!(short.fit((4, 4)).is_none());
    }

    /// Scaling speed. Run with `cargo test --release -p campfire-voice
    /// measured_scaling -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, slow in debug builds"]
    fn measured_scaling() {
        for (from, to) in [
            ((2560, 1440), (1920, 1080)),
            ((1920, 1080), (1280, 720)),
            ((3840, 2160), (1920, 1080)),
        ] {
            let bytes = vec![90u8; from.0 * from.1 * 4];
            let frame = Frame {
                bytes: &bytes,
                width: from.0 as u32,
                height: from.1 as u32,
                stride: from.0 * 4,
                layout: Layout::Bgra,
            };
            let started = std::time::Instant::now();
            for _ in 0..10 {
                frame.fit(to).unwrap();
            }
            println!(
                "{from:?} → {to:?}: {:.1} ms",
                started.elapsed().as_secs_f64() * 100.0
            );
        }
    }

    #[test]
    fn each_tile_takes_the_form_that_suits_it() {
        let flat = RgbaImage::from_pixel(64, 64, image::Rgba([30, 25, 20, 255]));
        let (format, bytes) = encode_tile(&flat, 0, 0, 64, 64).unwrap();
        assert_eq!((format, bytes.len()), (SOLID, 3));

        // Text-like: two colours in fine detail stays exact.
        let text = RgbaImage::from_fn(64, 64, |x, y| {
            if (x * 7 + y * 3) % 11 < 3 {
                image::Rgba([230, 230, 230, 255])
            } else {
                image::Rgba([20, 20, 20, 255])
            }
        });
        let (format, bytes) = encode_tile(&text, 0, 0, 64, 64).unwrap();
        assert_eq!(format, QOI);
        assert_eq!(decode_tile(format, &bytes, 64, 64).unwrap(), text);

        // Noise, like a photo, goes lossy.
        let mut seed = 7u32;
        let photo = RgbaImage::from_fn(64, 64, |_, _| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let [a, b, c, _] = seed.to_be_bytes();
            image::Rgba([a, b, c, 255])
        });
        let (format, bytes) = encode_tile(&photo, 0, 0, 64, 64).unwrap();
        assert_eq!(format, JPEG);
        assert!(decode_tile(format, &bytes, 64, 64).is_some());
    }

    #[test]
    fn oversized_tiles_are_refused() {
        let big = RgbaImage::from_pixel(64, 64, image::Rgba([1, 2, 3, 255]));
        let rgb: Vec<u8> = big.pixels().flat_map(|p| [p[0], p[1], p[2]]).collect();
        let qoi = qoi::encode_to_vec(&rgb, 64, 64).unwrap();
        assert!(
            decode_tile(QOI, &qoi, 32, 32).is_none(),
            "claims the wrong size"
        );
        assert!(decode_tile(9, &qoi, 64, 64).is_none(), "unknown format");
        assert!(decode_tile(SOLID, &[1, 2], 64, 64).is_none());
    }
}
