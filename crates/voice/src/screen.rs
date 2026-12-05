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

/// Scale an RGBA screenshot to fit the size limits, keeping its shape.
pub fn fit(width: u32, height: u32, rgba: Vec<u8>) -> Option<RgbaImage> {
    let image = RgbaImage::from_raw(width, height, rgba)?;
    if width <= MAX_WIDTH && height <= MAX_HEIGHT {
        return Some(image);
    }
    let scale =
        (f64::from(MAX_WIDTH) / f64::from(width)).min(f64::from(MAX_HEIGHT) / f64::from(height));
    let (w, h) = (
        ((f64::from(width) * scale) as u32).max(1),
        ((f64::from(height) * scale) as u32).max(1),
    );
    Some(image::imageops::resize(
        &image,
        w,
        h,
        image::imageops::FilterType::Triangle,
    ))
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

/// A tile's pieces so far, by frame and tile position.
type Partial = HashMap<(u32, u16, u16), Vec<Option<Vec<u8>>>>;

/// Rebuilds a shared screen from pieces as they arrive.
#[derive(Default)]
pub struct Decoder {
    canvas: Option<RgbaImage>,
    partial: Partial,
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
        }
        let newest = self.newest;
        self.partial
            .retain(|(f, _, _), _| newest.wrapping_sub(*f) < KEEP_FRAMES);
        let slots = self
            .partial
            .entry((frame, tx, ty))
            .or_insert_with(|| vec![None; count]);
        if slots.len() != count {
            return false;
        }
        slots[index] = Some(piece[HEADER..].to_vec());
        if slots.iter().any(Option::is_none) {
            return false;
        }
        let bytes: Vec<u8> = self
            .partial
            .remove(&(frame, tx, ty))
            .expect("just filled")
            .into_iter()
            .flatten()
            .flatten()
            .collect();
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
    fn big_screens_are_scaled_down() {
        let fitted = fit(3840, 2400, vec![0; 3840 * 2400 * 4]).unwrap();
        assert_eq!(fitted.dimensions(), (1920, 1200));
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
