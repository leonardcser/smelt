//! Display copies of images, which a transcript keeps showing after the
//! source file changes.

use base64::Engine;

/// Most pixels of a file drawn inline as it is. A larger one takes too long to
/// decode while laying out a transcript.
const MAX_INLINE_PIXELS: u64 = 4 * 1024 * 1024;
/// Longest edge of the copy drawn inline instead of a larger file: enough for
/// its cell box on a HiDPI screen.
const SNAPSHOT_EDGE: u32 = 2048;
/// Largest file kept whole, so sessions stay compact.
const MAX_ORIGINAL_BYTES: usize = 8 * 1024 * 1024;
const MAX_SNAPSHOT_SOURCE_BYTES: u64 = 64 * 1024 * 1024;

/// A display copy of an image, so a transcript keeps showing what the user saw
/// even after the file changes. `width` and `height` are the source dimensions.
pub struct DisplaySnapshot {
    /// The image to draw inline, in base64 or as a data URL.
    pub data: String,
    /// The whole file as a data URL, to inspect at full resolution. `None` when
    /// `data` has the full resolution or the file is too large to keep.
    pub original: Option<String>,
    pub width: u32,
    pub height: u32,
}

/// Keep the image file at `path` as it is, or re-encode one with too many
/// pixels or bytes at most `SNAPSHOT_EDGE` on the long side, as JPEG when fully
/// opaque and PNG otherwise.
pub fn display_snapshot(path: &str) -> Result<DisplaySnapshot, String> {
    use image::codecs::{jpeg::JpegEncoder, png::PngEncoder};
    use image::{imageops::FilterType, ImageEncoder, ImageReader};
    use std::io::Cursor;

    let len = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if len > MAX_SNAPSHOT_SOURCE_BYTES {
        return Err("image file is larger than 64 MB".into());
    }
    let source = std::fs::read(path).map_err(|e| e.to_string())?;
    let mut reader = ImageReader::new(Cursor::new(&source))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let Some(format) = reader
        .format()
        .or_else(|| image::ImageFormat::from_path(path).ok())
    else {
        return Err(
            "unsupported image format: supported formats are png, jpg/jpeg, gif, webp, and bmp"
                .into(),
        );
    };
    reader.set_format(format);
    let image = reader
        .decode()
        .map_err(|e| format!("could not decode image: {e}"))?;
    let (width, height) = (image.width(), image.height());
    let file = (source.len() <= MAX_ORIGINAL_BYTES)
        .then(|| protocol::image::data_url_from_bytes(&source, format.to_mime_type()));
    let inline = u64::from(width) * u64::from(height) <= MAX_INLINE_PIXELS;
    let original = match file {
        Some(data) if inline => {
            return Ok(DisplaySnapshot {
                data,
                original: None,
                width,
                height,
            })
        }
        file => file,
    };
    let downscaled = width.max(height) > SNAPSHOT_EDGE;
    let image = if downscaled {
        image.resize(SNAPSHOT_EDGE, SNAPSHOT_EDGE, FilterType::Triangle)
    } else {
        image
    };
    let rgba = image.to_rgba8();
    let mut bytes = Vec::new();
    let encoded = if rgba.pixels().all(|pixel| pixel.0[3] == u8::MAX) {
        let rgb = image::DynamicImage::ImageRgba8(rgba).to_rgb8();
        JpegEncoder::new_with_quality(&mut bytes, 90).encode_image(&rgb)
    } else {
        PngEncoder::new(&mut bytes).write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            image::ExtendedColorType::Rgba8,
        )
    };
    encoded.map_err(|e| format!("could not encode image: {e}"))?;
    Ok(DisplaySnapshot {
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
        original,
        width,
        height,
    })
}

/// Decode a base64 image, bare or as a `data:<mime>;base64,<payload>` URL.
pub fn decode_base64_image(data: &str) -> Option<image::RgbaImage> {
    let data = protocol::image::split_data_url(data).map_or(data, |(_, payload)| payload);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .ok()?;
    Some(image::load_from_memory(&bytes).ok()?.to_rgba8())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn display_snapshot_of_a_large_image_downscales_and_keeps_the_original() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("big.png");
        image::RgbaImage::from_pixel(4096, 2048, image::Rgba([1, 2, 3, 255]))
            .save(&path)
            .unwrap();
        let snapshot = display_snapshot(path.to_str().unwrap()).unwrap();
        assert_eq!((snapshot.width, snapshot.height), (4096, 2048));
        let decoded = decode_base64_image(&snapshot.data).unwrap();
        assert_eq!(decoded.dimensions(), (2048, 1024));
        let original = decode_base64_image(&snapshot.original.unwrap()).unwrap();
        assert_eq!(original.dimensions(), (4096, 2048));
    }

    #[test]
    fn display_snapshot_of_a_large_image_keeps_transparency() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("clear.png");
        image::RgbaImage::from_pixel(4096, 2048, image::Rgba([0, 0, 0, 0]))
            .save(&path)
            .unwrap();
        let snapshot = display_snapshot(path.to_str().unwrap()).unwrap();
        let decoded = decode_base64_image(&snapshot.data).unwrap();
        assert_eq!(decoded.dimensions(), (2048, 1024));
        assert_eq!(decoded.get_pixel(0, 0).0[3], 0);
    }

    #[test]
    fn display_snapshot_of_a_small_image_is_the_file_itself() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("clear.png");
        image::RgbaImage::from_pixel(4, 4, image::Rgba([0, 0, 0, 0]))
            .save(&path)
            .unwrap();
        let snapshot = display_snapshot(path.to_str().unwrap()).unwrap();
        let decoded = decode_base64_image(&snapshot.data).unwrap();
        assert_eq!(decoded.get_pixel(0, 0).0[3], 0);
        let file = std::fs::read(&path).unwrap();
        assert_eq!(
            snapshot.data,
            protocol::image::data_url_from_bytes(&file, "image/png")
        );
        assert!(snapshot.original.is_none());
    }

    #[test]
    fn display_snapshot_rejects_files_it_cannot_decode() {
        let dir = tempdir().unwrap();
        let svg = dir.path().join("vector.svg");
        std::fs::write(&svg, r#"<svg><text>relay</text></svg>"#).unwrap();
        let err = display_snapshot(svg.to_str().unwrap()).err().unwrap();
        assert!(err.starts_with("unsupported image format"), "{err}");
        let corrupt = dir.path().join("bad.png");
        std::fs::write(&corrupt, b"\x89PNG\r\n\x1a\nbroken").unwrap();
        let err = display_snapshot(corrupt.to_str().unwrap()).err().unwrap();
        assert!(err.starts_with("could not decode image"), "{err}");
        assert!(display_snapshot("/does/not/exist.png").is_err());
    }
}
