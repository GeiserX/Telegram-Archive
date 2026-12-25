//! The viewer and HTML exports use the same still-frame and WebP settings.
#![forbid(unsafe_code)]

mod failure;
mod resize;
pub mod still;
mod video;

use image::{ImageDecoder, ImageFormat, ImageReader, RgbaImage};
use std::{fs, io::Cursor, path::Path};
use turbojpeg::{Decompressor, PixelFormat, ScalingFactor};

pub use failure::Failure;
pub use video::{frame, video};

/// Decodes running at once in this process, shared by the viewer and by
/// the backup and listener stills: 8 images, 2 videos.
pub static IMAGE_DECODES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
pub static VIDEO_DECODES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

const MAX_PIXELS: u64 = 25_000_000;
const SIZE: u32 = 320;

/// Decode and encode on a blocking worker. Check the original dimensions even
/// when the decoder can produce a reduced-resolution preview.
pub fn image(source: &Path) -> Result<Vec<u8>, Failure> {
    let bytes = fs::metadata(source)?.len();
    if bytes > 50 * 1024 * 1024 {
        return Err(Failure::Bytes(bytes));
    }
    render(&fs::read(source)?)
}

fn render(bytes: &[u8]) -> Result<Vec<u8>, Failure> {
    let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let jpeg = reader.format() == Some(ImageFormat::Jpeg);
    let decoder = reader.into_decoder()?;
    let (w, h) = decoder.dimensions();
    let pixels = u64::from(w) * u64::from(h);
    if pixels == 0 {
        return Err(Failure::Other("the image has no pixels".into()));
    }
    if pixels > MAX_PIXELS {
        return Err(Failure::Pixels(pixels));
    }
    // Keep image's decoder for other formats and JPEG color spaces like CMYK
    // that TurboJPEG cannot convert directly to RGB.
    let pixels = if jpeg && let Some(pixels) = decode_jpeg(bytes) {
        pixels
    } else {
        image::DynamicImage::from_decoder(decoder)?.into_rgba8()
    };
    let thumb = resize::thumbnail(pixels);
    webpx::Encoder::new_rgba(&thumb, thumb.width(), thumb.height())
        .quality(80.0)
        .method(4)
        .encode(webpx::Unstoppable)
        .map_err(|_| Failure::Other("the WebP encoder failed".into()))
}

fn decode_jpeg(bytes: &[u8]) -> Option<RgbaImage> {
    let mut decoder = Decompressor::new().ok()?;
    let header = decoder.read_header(bytes).ok()?;
    if header.width * header.height > MAX_PIXELS as usize {
        return None;
    }
    // Pillow's draft(None, (640, 640)) uses the largest supported integer
    // reduction that still leaves both axes at least twice the target size.
    let ratio = header.width.min(header.height) / (SIZE as usize * 2);
    let divisor = [8, 4, 2, 1].into_iter().find(|d| *d <= ratio).unwrap_or(1);
    let factor = ScalingFactor::new(1, divisor);
    decoder.set_scaling_factor(factor).ok()?;
    let scaled = header.scaled(factor);
    let mut output = turbojpeg::Image {
        pixels: vec![0; scaled.width * scaled.height * 4],
        width: scaled.width,
        pitch: scaled.width * 4,
        height: scaled.height,
        format: PixelFormat::RGBA,
    };
    decoder.decompress(bytes, output.as_deref_mut()).ok()?;
    RgbaImage::from_raw(output.width as u32, output.height as u32, output.pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};
    use sha2::{Digest, Sha256};

    #[test]
    fn matches_pillow_webp_bytes() {
        // Pillow 13, libwebp 1.6.0: RGB.thumbnail((320, 320), LANCZOS),
        // then save("WEBP", quality=80). Cover no resize, a fractional
        // aspect ratio, and integer reduction with partial edge blocks.
        for (w, h, expected) in [
            (
                6,
                6,
                "914659bff090cc996414a1c11436c59422fffd600725085eac4f73e0d88a50f5",
            ),
            (
                640,
                321,
                "84b632bc76f77fd264f4517523d25fe3732f971aea6960d8d13e043bce344fda",
            ),
            (
                4000,
                200,
                "4f263b7205b4c03bf5545f719f8f81783953a86a4c302d3fb3ea2b81254429fa",
            ),
        ] {
            let pixels = RgbImage::from_fn(w, h, |x, y| {
                Rgb([
                    (3 * x + y) as u8,
                    (x + 7 * y) as u8,
                    ((x / 7) ^ (y / 11)) as u8,
                ])
            });
            let mut png = Cursor::new(Vec::new());
            pixels.write_to(&mut png, ImageFormat::Png).unwrap();
            let bytes = render(png.get_ref()).unwrap();
            assert_eq!(hex::encode(Sha256::digest(bytes)), expected, "{w}x{h}");
        }
    }

    #[test]
    fn rejects_invalid_images_and_large_files() {
        assert!(render(b"invalid").is_err());
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(50 * 1024 * 1024 + 1).unwrap();
        assert!(matches!(
            image(file.path()),
            Err(Failure::Bytes(52_428_801))
        ));
    }
}
