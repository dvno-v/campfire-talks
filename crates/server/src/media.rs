//! Uploaded images: decode, strip metadata by re-encoding, cap the size, and
//! make a small preview. Everything here is CPU-bound and runs on a blocking
//! thread.

use std::io::Cursor;
use std::num::NonZeroU64;

use campfire_proto::MediaKind;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};

/// Longest side kept for still images; bigger photos are scaled down.
const MAX_SIDE: u32 = 4096;
/// Longest side of an image accepted at all.
const MAX_SIDE_ACCEPTED: u32 = 12_000;
/// Most pixels a still image may have, checked before decoding it: enough
/// for 48- and 50-megapixel phone photos, which take about 150 MB decoded.
const MAX_PIXELS: u64 = 50_000_000;
/// Most memory one decoded image may take.
const MAX_DECODED_BYTES: u64 = 256 * 1024 * 1024;
/// Longest side of an animated GIF, which is never rescaled.
const MAX_ANIMATION_SIDE: u32 = 2048;
const MAX_FRAMES: u64 = 1000;
/// Frames apps keep of an animation, each at the GIF's full size.
const APP_FRAMES: u64 = 300;
/// Most pixels an animation's kept frames may cover together, counting each
/// at the GIF's full size and at most [`APP_FRAMES`] of them. Apps hold
/// them all in memory at four bytes a pixel, so one GIF stays under 64 MiB
/// in an app, and the server's own work is bounded too.
const MAX_ANIMATION_PIXELS: u64 = 64 * 1024 * 1024 / 4;
/// Longest side of a preview.
pub const THUMB_SIDE: u32 = 480;
const JPEG_QUALITY: u8 = 88;
const THUMB_QUALITY: u8 = 80;

pub struct Processed {
    pub kind: MediaKind,
    pub mime: &'static str,
    pub data: Vec<u8>,
    pub thumb: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("only PNG, JPEG, GIF, and WebP images can be shared")]
    Unsupported,
    #[error("that image is too large; keep it under 50 megapixels")]
    TooLarge,
    #[error(
        "that GIF is too large or too long: keep it under {MAX_ANIMATION_SIDE} pixels a side, \
         and the bigger it is, the fewer frames it can have (480×270 allows about 130)"
    )]
    AnimationTooLarge,
    #[error("the image could not be read: {0}")]
    Broken(String),
}

impl From<image::ImageError> for MediaError {
    fn from(error: image::ImageError) -> Self {
        match error {
            image::ImageError::Limits(_) => MediaError::TooLarge,
            image::ImageError::Unsupported(_) => MediaError::Unsupported,
            other => MediaError::Broken(other.to_string()),
        }
    }
}

impl From<gif::DecodingError> for MediaError {
    fn from(error: gif::DecodingError) -> Self {
        MediaError::Broken(error.to_string())
    }
}

impl From<gif::EncodingError> for MediaError {
    fn from(error: gif::EncodingError) -> Self {
        MediaError::Broken(error.to_string())
    }
}

fn limits() -> Limits {
    let mut limits = Limits::default();
    // Phone cameras reach about 8000 pixels on the long side; anything far
    // beyond is more likely a decompression bomb than a photo.
    limits.max_image_width = Some(MAX_SIDE_ACCEPTED);
    limits.max_image_height = Some(MAX_SIDE_ACCEPTED);
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    limits
}

pub fn process(bytes: &[u8]) -> Result<Processed, MediaError> {
    let format = image::guess_format(bytes).map_err(|_| MediaError::Unsupported)?;
    match format {
        ImageFormat::Gif => process_gif(bytes),
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP => process_still(bytes, format),
        _ => Err(MediaError::Unsupported),
    }
}

/// Decode an image no bigger than [`MAX_PIXELS`], scaled down to fit
/// [`MAX_SIDE`] and turned the right way up.
fn decode(bytes: &[u8], format: ImageFormat) -> Result<DynamicImage, MediaError> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits());
    let mut decoder = reader.into_decoder()?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(MediaError::TooLarge);
    }
    // Photos are often stored sideways with an EXIF note saying how to turn
    // them. Re-encoding drops EXIF, so apply the turn.
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    if image.width() > MAX_SIDE || image.height() > MAX_SIDE {
        // Averaging areas needs no memory beyond the result. A filtered
        // resize would first build a 16-byte-per-pixel copy as wide as the
        // original and as tall as the result: over 500 MB for a big photo.
        // The box is square, so shrinking before turning comes out the same.
        image = image.thumbnail(MAX_SIDE, MAX_SIDE);
    }
    image.apply_orientation(orientation);
    Ok(image)
}

fn process_still(bytes: &[u8], format: ImageFormat) -> Result<Processed, MediaError> {
    let image = decode(bytes, format)?;
    let alpha = image.color().has_alpha();
    // Screenshots arrive as PNG and stay sharp as PNG; photos become JPEG.
    let (mime, data) = if format == ImageFormat::Png || alpha {
        ("image/png", encode_png(&image)?)
    } else {
        ("image/jpeg", encode_jpeg(&image, JPEG_QUALITY)?)
    };
    Ok(Processed {
        kind: MediaKind::Image,
        mime,
        thumb: thumbnail(&image)?,
        width: image.width(),
        height: image.height(),
        data,
    })
}

/// Rewrite a GIF frame by frame without decoding colours, which is lossless
/// and leaves out comments and application data other than looping.
fn process_gif(bytes: &[u8]) -> Result<Processed, MediaError> {
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::Indexed);
    // Every frame must lie inside the GIF's own size, so a tiny GIF can't
    // carry huge frames.
    options.check_frame_consistency(true);
    options.set_memory_limit(gif::MemoryLimit::Bytes(
        NonZeroU64::new(64 * 1024 * 1024).expect("non-zero"),
    ));
    let mut decoder = options.read_info(Cursor::new(bytes))?;
    let (width, height) = (decoder.width(), decoder.height());
    if u32::from(width.max(height)) > MAX_ANIMATION_SIDE || width == 0 || height == 0 {
        return Err(MediaError::AnimationTooLarge);
    }
    let palette = decoder.global_palette().unwrap_or(&[]).to_vec();
    let canvas = u64::from(width) * u64::from(height);
    let mut data = Vec::with_capacity(bytes.len());
    let mut frames = 0;
    {
        let mut encoder = gif::Encoder::new(&mut data, width, height, &palette)?;
        encoder.set_repeat(decoder.repeat())?;
        while let Some(frame) = decoder.read_next_frame()? {
            frames += 1;
            if frames > MAX_FRAMES || canvas * frames.min(APP_FRAMES) > MAX_ANIMATION_PIXELS {
                return Err(MediaError::AnimationTooLarge);
            }
            encoder.write_frame(frame)?;
        }
    }
    if frames == 0 {
        return Err(MediaError::Broken("the GIF has no frames".into()));
    }
    let first = decode(bytes, ImageFormat::Gif)?;
    Ok(Processed {
        kind: if frames > 1 {
            MediaKind::Animation
        } else {
            MediaKind::Image
        },
        mime: "image/gif",
        thumb: thumbnail(&first)?,
        width: u32::from(width),
        height: u32::from(height),
        data,
    })
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, MediaError> {
    let mut out = Vec::new();
    image.write_with_encoder(image::codecs::png::PngEncoder::new(&mut out))?;
    Ok(out)
}

fn encode_jpeg(image: &DynamicImage, quality: u8) -> Result<Vec<u8>, MediaError> {
    let mut out = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    DynamicImage::ImageRgb8(image.to_rgb8()).write_with_encoder(encoder)?;
    Ok(out)
}

fn thumbnail(image: &DynamicImage) -> Result<Vec<u8>, MediaError> {
    let small = if image.width() > THUMB_SIDE || image.height() > THUMB_SIDE {
        image.resize(
            THUMB_SIDE,
            THUMB_SIDE,
            image::imageops::FilterType::Triangle,
        )
    } else {
        image.clone()
    };
    if small.color().has_alpha() {
        encode_png(&small)
    } else {
        encode_jpeg(&small, THUMB_QUALITY)
    }
}

/// The MIME type of a stored file, judged by its first bytes.
pub fn sniff_mime(bytes: &[u8]) -> &'static str {
    match image::guess_format(bytes) {
        Ok(ImageFormat::Png) => "image/png",
        Ok(ImageFormat::Gif) => "image/gif",
        _ => "image/jpeg",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            width,
            height,
            image::Rgb([200, 100, 50]),
        ));
        encode_png(&image).unwrap()
    }

    fn gif(frames: usize) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let palette = [0, 0, 0, 255, 255, 255];
            let mut encoder = gif::Encoder::new(&mut out, 4, 4, &palette).unwrap();
            encoder.set_repeat(gif::Repeat::Infinite).unwrap();
            encoder
                .write_extension(gif::ExtensionData::new_control_ext(
                    10,
                    gif::DisposalMethod::Keep,
                    false,
                    None,
                ))
                .unwrap();
            for index in 0..frames {
                let frame = gif::Frame {
                    width: 4,
                    height: 4,
                    buffer: vec![(index % 2) as u8; 16].into(),
                    ..Default::default()
                };
                encoder.write_frame(&frame).unwrap();
            }
            // A comment that must not survive.
            encoder
                .write_raw_extension(gif::Extension::Comment.into(), &[b"secret location"])
                .unwrap();
        }
        out
    }

    #[test]
    fn png_stays_png_with_a_preview() {
        let processed = process(&png(1000, 500)).unwrap();
        assert_eq!(processed.mime, "image/png");
        assert_eq!((processed.width, processed.height), (1000, 500));
        let thumb = image::load_from_memory(&processed.thumb).unwrap();
        assert_eq!((thumb.width(), thumb.height()), (480, 240));
    }

    #[test]
    fn huge_images_are_scaled_down() {
        let processed = process(&png(5000, 100)).unwrap();
        assert_eq!(processed.width, MAX_SIDE);
    }

    #[test]
    fn animated_gifs_keep_their_frames_but_not_comments() {
        let processed = process(&gif(3)).unwrap();
        assert_eq!(processed.kind, MediaKind::Animation);
        assert_eq!(processed.mime, "image/gif");
        let mut decoder = gif::DecodeOptions::new()
            .read_info(Cursor::new(&processed.data))
            .unwrap();
        let mut frames = 0;
        while decoder.read_next_frame().unwrap().is_some() {
            frames += 1;
        }
        assert_eq!(frames, 3);
        assert!(
            !processed
                .data
                .windows(15)
                .any(|window| window == b"secret location")
        );
    }

    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc = !0u32;
            for byte in bytes {
                crc ^= u32::from(*byte);
                for _ in 0..8 {
                    crc = if crc & 1 == 1 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }

    #[test]
    fn images_over_the_pixel_limit_are_refused_before_decoding() {
        // A PNG that only claims to be 8000×8000.
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut header = Vec::new();
        header.extend_from_slice(&8000u32.to_be_bytes());
        header.extend_from_slice(&8000u32.to_be_bytes());
        header.extend_from_slice(&[8, 2, 0, 0, 0]);
        chunk(&mut png, b"IHDR", &header);
        chunk(&mut png, b"IDAT", &[0x78, 0x9c, 0x03, 0x00]);
        chunk(&mut png, b"IEND", &[]);
        assert!(matches!(process(&png), Err(MediaError::TooLarge)));
    }

    fn animation(width: u16, height: u16, frames: &[(u16, u16)]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let palette = [0, 0, 0, 255, 255, 255];
            let mut encoder = gif::Encoder::new(&mut out, width, height, &palette).unwrap();
            for (index, (w, h)) in frames.iter().enumerate() {
                let frame = gif::Frame {
                    width: *w,
                    height: *h,
                    buffer: vec![(index % 2) as u8; usize::from(*w) * usize::from(*h)].into(),
                    ..Default::default()
                };
                encoder.write_frame(&frame).unwrap();
            }
        }
        out
    }

    #[test]
    fn animations_stay_within_what_apps_can_hold() {
        // 1024×1024 is a million pixels a frame: 16 frames fit, 17 don't,
        // however little each frame changes.
        assert!(process(&animation(1024, 1024, &[(1, 1); 16])).is_ok());
        assert!(matches!(
            process(&animation(1024, 1024, &[(1, 1); 17])),
            Err(MediaError::AnimationTooLarge)
        ));
        // A small GIF may have many frames.
        assert!(process(&animation(100, 100, &[(100, 100); 400])).is_ok());
    }

    #[test]
    fn frames_must_fit_inside_the_gif() {
        assert!(process(&animation(4, 4, &[(4, 4), (64, 64)])).is_err());
    }

    #[test]
    fn other_files_are_refused() {
        assert!(matches!(
            process(b"%PDF-1.7 not an image"),
            Err(MediaError::Unsupported)
        ));
        assert!(process(&png(10, 10)[..40]).is_err());
    }
}
