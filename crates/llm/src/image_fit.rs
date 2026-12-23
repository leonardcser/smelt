//! Makes images fit an API that rejects large ones. A rejected image stays in
//! the history, so it would fail every later request too.

use base64::{engine::general_purpose::STANDARD, Engine};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader, Rgba, RgbaImage};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::Cursor;
use std::sync::{Arc, Mutex, MutexGuard};

/// The largest image an API takes.
#[derive(Clone, Copy)]
pub(crate) struct ImageLimits {
    /// Pixels on the longer side.
    pub(crate) side: u32,
    /// Bytes of base64.
    pub(crate) base64_bytes: usize,
}

/// Base64 that is enough to find an image's size. Metadata may come first.
const HEADER_BASE64: usize = 256 * 1024;
/// Resized images kept for the next request, which sends them again.
const CACHE_BYTES: usize = 32 * 1024 * 1024;
const JPEG_QUALITY: u8 = 90;

/// An image that was made to fit.
#[derive(Debug, PartialEq)]
pub(crate) struct Fitted {
    pub(crate) mime: &'static str,
    pub(crate) base64: String,
}

/// Makes images fit and remembers them, since each request sends the images
/// of the ones before it again. Clones share what they remember.
#[derive(Clone, Default)]
pub(crate) struct ImageFitter {
    cache: Arc<Mutex<Cache>>,
}

impl ImageFitter {
    /// `data` scaled down or compressed to fit `limits`. `None` when it fits
    /// already, or when smelt cannot decode it and leaves it for the API to
    /// judge.
    pub(crate) fn fit(&self, data: &str, limits: ImageLimits) -> Option<Arc<Fitted>> {
        let too_wide = dimensions(data).is_some_and(|(w, h)| w.max(h) > limits.side);
        if !too_wide && data.len() <= limits.base64_bytes {
            return None;
        }
        let key = Sha256::digest(data.as_bytes()).into();
        if let Some(fitted) = self.cache().get(key) {
            return Some(fitted);
        }
        let fitted = Arc::new(shrink(data, limits)?);
        self.cache().insert(key, Arc::clone(&fitted));
        Some(fitted)
    }

    fn cache(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn dimensions(data: &str) -> Option<(u32, u32)> {
    // Base64 decodes in groups of four characters.
    let header = &data.as_bytes()[..data.len().min(HEADER_BASE64)];
    size_of(header).or_else(|| size_of(data.as_bytes()))
}

fn size_of(base64: &[u8]) -> Option<(u32, u32)> {
    reader(STANDARD.decode(base64).ok()?)?
        .into_dimensions()
        .ok()
}

fn reader(bytes: Vec<u8>) -> Option<ImageReader<Cursor<Vec<u8>>>> {
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()
}

fn shrink(data: &str, limits: ImageLimits) -> Option<Fitted> {
    let mut image = reader(STANDARD.decode(data).ok()?)?.decode().ok()?;
    if image.width().max(image.height()) > limits.side {
        image = image.resize(limits.side, limits.side, FilterType::CatmullRom);
    }
    let mut side = image.width().max(image.height());
    loop {
        // PNG keeps text sharp; JPEG is for images too large without loss.
        for encode in [png, jpeg] {
            let fitted = encode(&image)?;
            if fitted.base64.len() <= limits.base64_bytes {
                return Some(fitted);
            }
        }
        side /= 2;
        if side == 0 {
            return None;
        }
        image = image.resize(side, side, FilterType::CatmullRom);
    }
}

fn png(image: &DynamicImage) -> Option<Fitted> {
    let mut bytes = Cursor::new(Vec::new());
    image.write_to(&mut bytes, ImageFormat::Png).ok()?;
    Some(Fitted {
        mime: "image/png",
        base64: STANDARD.encode(bytes.into_inner()),
    })
}

fn jpeg(image: &DynamicImage) -> Option<Fitted> {
    // JPEG has no transparency, so show the image on white.
    let mut opaque = RgbaImage::from_pixel(image.width(), image.height(), Rgba([255; 4]));
    image::imageops::overlay(&mut opaque, &image.to_rgba8(), 0, 0);
    let mut bytes = Vec::new();
    DynamicImage::from(opaque)
        .to_rgb8()
        .write_with_encoder(JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY))
        .ok()?;
    Some(Fitted {
        mime: "image/jpeg",
        base64: STANDARD.encode(bytes),
    })
}

/// Fitted images by the hash of their original, oldest first.
#[derive(Default)]
struct Cache {
    images: VecDeque<([u8; 32], Arc<Fitted>)>,
}

impl Cache {
    fn get(&self, key: [u8; 32]) -> Option<Arc<Fitted>> {
        let (_, fitted) = self.images.iter().find(|(cached, _)| *cached == key)?;
        Some(Arc::clone(fitted))
    }

    fn insert(&mut self, key: [u8; 32], fitted: Arc<Fitted>) {
        self.images.push_back((key, fitted));
        let mut bytes: usize = self.images.iter().map(|(_, i)| i.base64.len()).sum();
        while bytes > CACHE_BYTES {
            let Some((_, oldest)) = self.images.pop_front() else {
                return;
            };
            bytes -= oldest.base64.len();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const LIMITS: ImageLimits = ImageLimits {
        side: 64,
        base64_bytes: 15_000,
    };

    /// A PNG that does not compress.
    fn noise(width: u32, height: u32) -> String {
        let mut state = 1u32;
        let image = RgbaImage::from_fn(width, height, |_, _| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let [r, g, b, _] = state.to_be_bytes();
            Rgba([r, g, b, 255])
        });
        png(&image.into()).unwrap().base64
    }

    /// A PNG of one color.
    pub(crate) fn flat(width: u32, height: u32) -> String {
        png(&RgbaImage::new(width, height).into()).unwrap().base64
    }

    fn fit(data: &str) -> Option<Arc<Fitted>> {
        ImageFitter::default().fit(data, LIMITS)
    }

    #[test]
    fn an_image_within_the_limits_is_unchanged() {
        assert_eq!(fit(&flat(64, 8)), None);
    }

    #[test]
    fn an_image_over_the_side_limit_keeps_its_proportions() {
        let fitted = fit(&flat(256, 32)).unwrap();
        assert_eq!(fitted.mime, "image/png");
        assert_eq!(dimensions(&fitted.base64), Some((64, 8)));
    }

    #[test]
    fn an_image_is_fitted_once() {
        let fitter = ImageFitter::default();
        let data = flat(256, 32);
        let first = fitter.fit(&data, LIMITS).unwrap();
        let second = fitter.clone().fit(&data, LIMITS).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn an_image_over_the_byte_limit_is_compressed() {
        let data = noise(64, 64);
        assert!(data.len() > LIMITS.base64_bytes);
        let fitted = fit(&data).unwrap();
        assert_eq!(fitted.mime, "image/jpeg");
        assert!(fitted.base64.len() <= LIMITS.base64_bytes);
        assert!(dimensions(&fitted.base64).is_some());
    }

    #[test]
    fn data_that_is_not_an_image_is_unchanged() {
        assert_eq!(fit(&"A".repeat(LIMITS.base64_bytes + 4)), None);
    }
}
