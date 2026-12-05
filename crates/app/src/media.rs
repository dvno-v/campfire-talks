//! Decoding images for display. Decoding runs on worker threads and yields
//! pixel buffers; only the UI thread turns them into `slint::Image`s.

use std::io::Cursor;
use std::time::Duration;

use image::codecs::gif::GifDecoder;
use image::{AnimationDecoder, DynamicImage, ImageFormat, imageops::FilterType};
use slint::{Rgba8Pixel, SharedPixelBuffer};

/// Widest a picture is drawn in the chat.
pub const MAX_WIDTH: f32 = 400.0;
pub const MAX_HEIGHT: f32 = 300.0;
const MAX_FRAMES: usize = 300;
/// Frames are scaled down to this width to keep memory in check.
const FRAME_WIDTH: u32 = 400;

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
    let mut image = image::load_from_memory(bytes).ok()?;
    if let Some(side) = max_side
        && (image.width() > side || image.height() > side)
    {
        image = image.resize(side, side, FilterType::Triangle);
    }
    Some(pixels(&image))
}

/// Decode a GIF's frames, or its only frame as a still.
pub fn decode_animation(bytes: &[u8]) -> Option<Decoded> {
    if image::guess_format(bytes).ok()? != ImageFormat::Gif {
        return decode_still(bytes, Some(FRAME_WIDTH)).map(Decoded::Still);
    }
    let decoder = GifDecoder::new(Cursor::new(bytes)).ok()?;
    let mut frames = Vec::new();
    for frame in decoder.into_frames().take(MAX_FRAMES) {
        let frame = frame.ok()?;
        let (numerator, denominator) = frame.delay().numer_denom_ms();
        let millis = numerator / denominator.max(1);
        // Browsers treat delays of 10 ms or less as 100 ms; so do we.
        let delay = Duration::from_millis(u64::from(if millis <= 10 { 100 } else { millis }));
        let mut image = DynamicImage::ImageRgba8(frame.into_buffer());
        if image.width() > FRAME_WIDTH {
            image = image.resize(FRAME_WIDTH, u32::MAX, FilterType::Triangle);
        }
        frames.push((pixels(&image), delay));
    }
    match frames.len() {
        0 => None,
        1 => frames.pop().map(|(still, _)| Decoded::Still(still)),
        _ => Some(Decoded::Animated(frames)),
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

    #[test]
    fn qr_codes_are_square() {
        let code = qr("campfire://127.0.0.1:7443/abcdefgh#xyz").unwrap();
        assert_eq!(code.width(), code.height());
    }
}
