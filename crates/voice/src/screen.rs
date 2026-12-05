//! Screen sharing's picture format.
//!
//! The screen is cut into 64-pixel tiles. Each frame, only tiles that changed
//! are sent, as JPEG, split into pieces that fit a datagram; every few
//! seconds, or when a viewer asks, every tile goes out again. Tiles don't
//! depend on each other or on earlier frames, so a lost datagram leaves one
//! tile stale until it's next sent rather than breaking the picture. This
//! suits documents, code, and apps; fast motion looks choppy.

use std::collections::HashMap;
use std::io::Cursor;
use std::time::{Duration, Instant};

use image::codecs::jpeg::JpegEncoder;
use image::{ImageBuffer, Rgb, RgbaImage};

pub const TILE: u32 = 64;
/// Bytes of JPEG per datagram, leaving room for headers and encryption.
const PIECE: usize = 1100;
const HEADER: usize = 14;
/// Largest picture sent; bigger screens are scaled down to fit.
pub const MAX_WIDTH: u32 = 1600;
pub const MAX_HEIGHT: u32 = 1000;
const QUALITY: u8 = 70;
const REFRESH: Duration = Duration::from_secs(4);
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
    last_full: Instant,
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
            last_full: Instant::now(),
            full_wanted: true,
        }
    }

    /// Send every tile with the next frame, for a viewer who just arrived.
    pub fn refresh(&mut self) {
        self.full_wanted = true;
    }

    /// The pieces to send for this frame, each a datagram's payload.
    pub fn encode(&mut self, image: &RgbaImage) -> Vec<Vec<u8>> {
        let (width, height) = image.dimensions();
        let full = self.full_wanted
            || self.last_full.elapsed() >= REFRESH
            || self
                .previous
                .as_ref()
                .is_none_or(|previous| previous.dimensions() != (width, height));
        if full {
            self.full_wanted = false;
            self.last_full = Instant::now();
        }
        let frame = self.frame;
        self.frame = self.frame.wrapping_add(1);
        let mut pieces = Vec::new();
        for ty in 0..height.div_ceil(TILE) {
            for tx in 0..width.div_ceil(TILE) {
                let (x, y) = (tx * TILE, ty * TILE);
                let (w, h) = (TILE.min(width - x), TILE.min(height - y));
                let changed = full
                    || self
                        .previous
                        .as_ref()
                        .is_none_or(|previous| tile_differs(previous, image, x, y, w, h));
                if !changed {
                    continue;
                }
                let tile: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_fn(w, h, |px, py| {
                    let p = image.get_pixel(x + px, y + py);
                    Rgb([p[0], p[1], p[2]])
                });
                let mut jpeg = Cursor::new(Vec::new());
                if JpegEncoder::new_with_quality(&mut jpeg, QUALITY)
                    .encode_image(&tile)
                    .is_err()
                {
                    continue;
                }
                let jpeg = jpeg.into_inner();
                let count = jpeg.len().div_ceil(PIECE);
                if count > usize::from(u8::MAX) {
                    continue;
                }
                for (index, chunk) in jpeg.chunks(PIECE).enumerate() {
                    let mut piece = Vec::with_capacity(HEADER + chunk.len());
                    piece.extend_from_slice(&frame.to_be_bytes());
                    piece.extend_from_slice(&(width as u16).to_be_bytes());
                    piece.extend_from_slice(&(height as u16).to_be_bytes());
                    piece.extend_from_slice(&(tx as u16).to_be_bytes());
                    piece.extend_from_slice(&(ty as u16).to_be_bytes());
                    piece.push(index as u8);
                    piece.push(count as u8);
                    piece.extend_from_slice(chunk);
                    pieces.push(piece);
                }
            }
        }
        self.previous = Some(image.clone());
        pieces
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
        let jpeg: Vec<u8> = self
            .partial
            .remove(&(frame, tx, ty))
            .expect("just filled")
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        let Ok(tile) = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg) else {
            return false;
        };
        let tile = tile.to_rgba8();
        let canvas = match &mut self.canvas {
            Some(canvas) if canvas.dimensions() == (width, height) => canvas,
            slot => slot.insert(RgbaImage::from_pixel(
                width,
                height,
                image::Rgba([24, 20, 16, 255]),
            )),
        };
        image::imageops::overlay(
            canvas,
            &tile,
            i64::from(tx) * i64::from(TILE),
            i64::from(ty) * i64::from(TILE),
        );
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
        assert!(encoder.encode(&screen(10)).is_empty(), "nothing changed");
        let mut changed = screen(10);
        changed.put_pixel(130, 70, image::Rgba([255, 0, 0, 255]));
        let pieces = encoder.encode(&changed);
        let distinct: std::collections::HashSet<_> =
            pieces.iter().map(|p| (p[8], p[9], p[10], p[11])).collect();
        assert_eq!(distinct.len(), 1, "one tile");
        encoder.refresh();
        assert!(encoder.encode(&changed).len() >= tiles, "everything again");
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
        let fitted = fit(3200, 2000, vec![0; 3200 * 2000 * 4]).unwrap();
        assert_eq!(fitted.dimensions(), (1600, 1000));
    }
}
