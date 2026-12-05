//! Decoding images for display. Decoding runs on worker threads and yields
//! pixel buffers; only the UI thread turns them into `slint::Image`s.
//!
//! Pictures come from the server, so decoding is bounded: a picture's sides,
//! the memory a decoder may ask for, how much an animation keeps, and how
//! many pictures decode at once.

use std::cell::Cell;
use std::collections::HashMap;
use std::hash::Hash;
use std::io::Cursor;
use std::time::Duration;

use image::codecs::gif::GifDecoder;
use image::{
    AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits,
    imageops::FilterType,
};
use slint::{Rgba8Pixel, SharedPixelBuffer};
use tokio::sync::Semaphore;

/// Widest a picture is drawn in the chat.
pub const MAX_WIDTH: f32 = 400.0;
pub const MAX_HEIGHT: f32 = 300.0;
const MAX_FRAMES: usize = 300;
/// Animation frames are scaled down to fit a square this big.
const FRAME_BOX: u32 = 400;
/// Pictures with a longer side aren't decoded at all.
const MAX_SIDE: u32 = 8192;
/// The most memory a decoder may ask for.
const MAX_ALLOC: u64 = 128 * 1024 * 1024;
/// The most memory one animation's frames may take; frames past it are
/// left out.
const ANIMATION_BUDGET: usize = 64 * 1024 * 1024;

/// Pictures decoding at once, so a channel full of them can't take every
/// core and all the memory together.
static DECODING: Semaphore = Semaphore::const_new(2);

/// Run picture work (decoding, encoding) on a blocking thread, a few at a
/// time.
pub async fn in_background<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let _permit = DECODING.acquire().await.ok()?;
    tokio::task::spawn_blocking(work).await.ok()
}

fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_ALLOC);
    limits
}

pub type Pixels = SharedPixelBuffer<Rgba8Pixel>;

/// A decoded picture, still or animated.
pub enum Decoded {
    Still(Pixels),
    Animated(Vec<(Pixels, Duration)>),
}

fn pixels(image: &DynamicImage) -> Pixels {
    let rgba = image.to_rgba8();
    SharedPixelBuffer::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height())
}

/// Decode a still image, shrinking it to fit `max_side` if given.
pub fn decode_still(bytes: &[u8], max_side: Option<u32>) -> Option<Pixels> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    reader.limits(limits());
    let mut image = reader.decode().ok()?;
    if let Some(side) = max_side
        && (image.width() > side || image.height() > side)
    {
        image = image.resize(side, side, FilterType::Triangle);
    }
    Some(pixels(&image))
}

/// Decode a GIF's frames, or its only frame as a still.
pub fn decode_animation(bytes: &[u8]) -> Option<Decoded> {
    decode_animation_within(bytes, ANIMATION_BUDGET)
}

/// Decode a GIF's frames, scaled to fit [`FRAME_BOX`], keeping as many as
/// fit in `budget` bytes.
fn decode_animation_within(bytes: &[u8], budget: usize) -> Option<Decoded> {
    if image::guess_format(bytes).ok()? != ImageFormat::Gif {
        return decode_still(bytes, Some(FRAME_BOX)).map(Decoded::Still);
    }
    let mut decoder = GifDecoder::new(Cursor::new(bytes)).ok()?;
    decoder.set_limits(limits()).ok()?;
    let (width, height) = decoder.dimensions();
    let (width, height) = (width.max(1), height.max(1));
    let scale = (FRAME_BOX as f32 / width.max(height) as f32).min(1.0);
    let fit = |side: u32| ((side as f32 * scale).round() as u32).max(1);
    let (frame_width, frame_height) = (fit(width), fit(height));
    let frame_bytes = frame_width as usize * frame_height as usize * 4;
    let most = (budget / frame_bytes).clamp(1, MAX_FRAMES);
    let mut frames = Vec::new();
    for frame in decoder.into_frames().take(most) {
        let frame = frame.ok()?;
        let (numerator, denominator) = frame.delay().numer_denom_ms();
        let millis = numerator / denominator.max(1);
        // Browsers treat delays of 10 ms or less as 100 ms; so do we.
        let delay = Duration::from_millis(u64::from(if millis <= 10 { 100 } else { millis }));
        let mut image = DynamicImage::ImageRgba8(frame.into_buffer());
        if (image.width(), image.height()) != (frame_width, frame_height) {
            image = image.resize_exact(frame_width, frame_height, FilterType::Triangle);
        }
        frames.push((pixels(&image), delay));
    }
    match frames.len() {
        0 => None,
        1 => frames.pop().map(|(still, _)| Decoded::Still(still)),
        _ => Some(Decoded::Animated(frames)),
    }
}

/// Decoded pictures kept for drawing, up to a number of bytes. When full,
/// the pictures used longest ago go first, but never one used since the last
/// [`Cache::next_pass`], so whatever is on screen stays.
pub struct Cache<K, V> {
    entries: HashMap<K, Entry<V>>,
    bytes: usize,
    capacity: usize,
    pass: u64,
}

struct Entry<V> {
    value: V,
    bytes: usize,
    used: Cell<u64>,
}

impl<K: Eq + Hash + Clone, V> Cache<K, V> {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            bytes: 0,
            capacity,
            pass: 0,
        }
    }

    /// Start a new round of drawing: what it uses is kept.
    pub fn next_pass(&mut self) {
        self.pass += 1;
    }

    /// The value for `key`, marked as in use.
    pub fn get(&self, key: &K) -> Option<&V> {
        let entry = self.entries.get(key)?;
        entry.used.set(self.pass);
        Some(&entry.value)
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    pub fn insert(&mut self, key: K, value: V, bytes: usize) {
        if let Some(old) = self.entries.remove(&key) {
            self.bytes -= old.bytes;
        }
        self.bytes += bytes;
        self.entries.insert(
            key,
            Entry {
                value,
                bytes,
                used: Cell::new(self.pass),
            },
        );
        self.evict();
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&K, &V) -> bool) {
        let mut freed = 0;
        self.entries.retain(|key, entry| {
            let kept = keep(key, &entry.value);
            if !kept {
                freed += entry.bytes;
            }
            kept
        });
        self.bytes -= freed;
    }

    fn evict(&mut self) {
        while self.bytes > self.capacity {
            let oldest = self
                .entries
                .iter()
                .filter(|(_, entry)| entry.bytes > 0 && entry.used.get() < self.pass)
                .min_by_key(|(_, entry)| entry.used.get())
                .map(|(key, _)| key.clone());
            let Some(key) = oldest else { return };
            if let Some(entry) = self.entries.remove(&key) {
                self.bytes -= entry.bytes;
            }
        }
    }
}

/// The size to draw a picture at in the chat, keeping its shape.
pub fn display_size(width: u32, height: u32, narrow: bool) -> (f32, f32) {
    let (width, height) = (width.max(1) as f32, height.max(1) as f32);
    let max_width = if narrow { 260.0 } else { MAX_WIDTH };
    let scale = (max_width / width).min(MAX_HEIGHT / height).min(1.0);
    ((width * scale).max(48.0), (height * scale).max(48.0))
}

/// A QR code for a link, black on white with no margin (the UI adds one).
pub fn qr(text: &str) -> Option<Pixels> {
    let code = qrcode::QrCode::new(text.as_bytes()).ok()?;
    let width = code.width();
    let colors = code.to_colors();
    let scale = 4;
    let side = (width * scale) as u32;
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(side, side);
    let pixels = buffer.make_mut_slice();
    for (index, color) in colors.iter().enumerate() {
        let (x, y) = (index % width, index / width);
        let value = if *color == qrcode::Color::Dark {
            0
        } else {
            255
        };
        for dy in 0..scale {
            for dx in 0..scale {
                let at = (y * scale + dy) * side as usize + x * scale + dx;
                pixels[at] = Rgba8Pixel::new(value, value, value, 255);
            }
        }
    }
    Some(buffer)
}

/// Encode RGBA pixels from the clipboard as PNG for uploading.
pub fn encode_png(width: u32, height: u32, rgba: Vec<u8>) -> Option<Vec<u8>> {
    let image = image::RgbaImage::from_raw(width, height, rgba)?;
    let mut out = Cursor::new(Vec::new());
    image.write_to(&mut out, ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_fit_the_chat() {
        assert_eq!(display_size(4000, 3000, false), (400.0, 300.0));
        assert_eq!(display_size(100, 50, false), (100.0, 50.0));
        assert_eq!(display_size(1000, 100, true), (260.0, 48.0));
    }

    fn gif(width: u32, height: u32, frames: usize) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut out);
            for index in 0..frames {
                let shade = (index * 40) as u8;
                let buffer =
                    image::RgbaImage::from_pixel(width, height, image::Rgba([shade, 0, 0, 255]));
                encoder.encode_frame(image::Frame::new(buffer)).unwrap();
            }
        }
        out
    }

    #[test]
    fn animations_fit_a_budget() {
        let tall = gif(100, 800, 6);
        let Some(Decoded::Animated(frames)) = decode_animation(&tall) else {
            panic!("an animation");
        };
        assert_eq!(frames.len(), 6);
        assert_eq!((frames[0].0.width(), frames[0].0.height()), (50, 400));

        // Room for three frames of 50 by 400.
        let Some(Decoded::Animated(frames)) = decode_animation_within(&tall, 3 * 50 * 400 * 4)
        else {
            panic!("an animation");
        };
        assert_eq!(frames.len(), 3);
    }

    #[test]
    fn the_cache_lets_go_of_what_is_not_shown() {
        let mut cache = Cache::new(100);
        cache.insert("a", 1, 60);
        cache.next_pass();
        assert!(cache.get(&"a").is_some(), "in use this pass");
        cache.insert("b", 2, 60);
        assert!(
            cache.contains_key(&"a"),
            "what's on screen stays, even over"
        );
        cache.next_pass();
        cache.get(&"b");
        cache.insert("c", 3, 30);
        assert!(!cache.contains_key(&"a"), "the oldest goes");
        assert!(cache.contains_key(&"b") && cache.contains_key(&"c"));
        cache.retain(|_, value| *value != 3);
        assert_eq!(cache.bytes, 60);
    }

    #[test]
    fn qr_codes_are_square() {
        let code = qr("campfire://127.0.0.1:7443/abcdefgh#xyz").unwrap();
        assert_eq!(code.width(), code.height());
    }
}
