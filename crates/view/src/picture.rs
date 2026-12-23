//! Pictures fitted to a cell grid, as full-resolution Kitty graphics or
//! colored half-blocks. Both cover the same cells, so a layout does not change
//! when graphics support is detected or lost.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine;
use image::{
    codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder},
    imageops::{self, FilterType},
    ImageEncoder, RgbaImage,
};
use smelt_buffer::attachment::Attachment;
use smelt_buffer::buffer::{AtomicObject, AtomicSpan, Buffer, SpanMeta};
use smelt_core::style::{Color, Style};
use smelt_term::kitty;
use smelt_transcript::content::display_safe_text;
use smelt_transcript::transcript_content::TranscriptContent;

const CACHE_CAPACITY: usize = 32;
const RETAINED_PNG_BYTES: usize = 16 * 1024 * 1024;
/// Half-block pixels below this alpha show the terminal background.
const ALPHA_CUTOFF: u8 = 128;
/// Nominal cell size in pixels that sizes the grid for both pictures, so the
/// layout does not depend on the terminal's real cell size.
const NOMINAL_CELL: (u32, u32) = (8, 16);

/// An image laid out as rows of styled cell runs. With Kitty graphics the rows
/// are placeholders for one uploaded image, which `object` owns.
pub struct Picture {
    rows: Vec<Vec<(String, Style)>>,
    object: Option<Arc<AtomicObject>>,
}

impl Picture {
    pub fn rows(&self) -> &[Vec<(String, Style)>] {
        &self.rows
    }

    /// Width in cells.
    pub fn cols(&self) -> u16 {
        self.rows.first().map_or(0, |runs| {
            runs.iter()
                .map(|(text, _)| smelt_buffer::cell_width::text_width_u16(text))
                .sum()
        })
    }

    /// The span metadata for picture row `row`: Kitty rows carry the image.
    pub fn row_meta(&self, row: usize) -> SpanMeta {
        SpanMeta {
            atomic: self.object.as_ref().map(|object| AtomicSpan {
                object: Arc::clone(object),
                row: row as u16,
            }),
            ..SpanMeta::default()
        }
    }

    /// Replace `buf`'s lines with the picture.
    pub fn write_to(&self, buf: &mut Buffer) {
        buf.set_all_lines(
            self.rows
                .iter()
                .map(|runs| runs.iter().map(|(text, _)| text.as_str()).collect())
                .collect(),
        );
        for (row, runs) in self.rows.iter().enumerate() {
            let meta = self.row_meta(row);
            let mut col = 0u16;
            for (text, style) in runs {
                let end = col.saturating_add(smelt_buffer::cell_width::text_width_u16(text));
                buf.add_highlight_with_meta(row, col, end, *style, meta.clone());
                col = end;
            }
        }
    }
}

/// Where an image rests in its cells when it does not fill the last row. A
/// picture pinned by its bottom edge rests on the bottom, so no gap shows
/// under it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Align {
    #[default]
    Top,
    Bottom,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    source: u64,
    cols: u16,
    rows: u16,
    align: Align,
    /// The cell size in pixels with Kitty graphics, `None` for half-blocks.
    graphics_cell: Option<(u32, u32)>,
}

/// A cached fit, filled once by whichever caller builds it first. Later
/// callers wait for that build instead of repeating it.
type Slot = Arc<OnceLock<Option<Arc<Picture>>>>;

/// Recently fitted pictures, including sources that failed to decode so they
/// are not decoded again every frame.
#[derive(Default)]
struct Cache {
    // Front is least recently used.
    entries: VecDeque<(Key, Slot)>,
}

impl Cache {
    fn slot(&mut self, key: Key) -> Slot {
        if let Some(index) = self.entries.iter().position(|(cached, _)| *cached == key) {
            let entry = self.entries.remove(index).expect("cached entry");
            let slot = Arc::clone(&entry.1);
            self.entries.push_back(entry);
            return slot;
        }
        let slot = Slot::default();
        self.entries.push_back((key, Arc::clone(&slot)));
        while self.entries.len() > CACHE_CAPACITY
            || (self.entries.len() > 1 && self.retained_png_bytes() > RETAINED_PNG_BYTES)
        {
            self.entries.pop_front();
        }
        slot
    }

    fn retained_png_bytes(&self) -> usize {
        self.entries
            .iter()
            .filter_map(|(_, slot)| slot.get()?.as_ref()?.object.as_ref())
            .map(|object| object.image.png_base64.len())
            .sum()
    }
}

/// The picture of the image identified by `source`, fitted within
/// `max_cols` x `max_rows` cells without enlarging it and resting in them
/// by `align`. `decode` runs only when
/// no fitted copy is cached or being built. `None` when the image cannot be
/// decoded.
pub fn fitted(
    source: u64,
    max_cols: u16,
    max_rows: u16,
    align: Align,
    decode: impl FnOnce() -> Option<RgbaImage>,
) -> Option<Arc<Picture>> {
    cached(source, max_cols, max_rows, align, |key| {
        decode().map(|pixels| build(&pixels, key))
    })
}

/// An image to place at any size, wherever it comes from. Clones share it.
#[derive(Clone)]
pub struct Image(Arc<ImageData>);

struct ImageData {
    label: String,
    source: ImageSource,
    /// Decoded by the first [`Image::viewport`] and kept while the image is
    /// open, since zooming and panning crop it over and over.
    pixels: OnceLock<Option<RgbaImage>>,
}

enum ImageSource {
    Attachment(Attachment),
    /// A base64 display snapshot, retained across transcript eviction.
    Snapshot(TranscriptContent),
}

impl Image {
    pub fn attachment(attachment: Attachment) -> Self {
        Self::new(
            attachment.label().to_owned(),
            ImageSource::Attachment(attachment),
        )
    }

    pub fn snapshot(label: String, content: TranscriptContent) -> Self {
        Self::new(label, ImageSource::Snapshot(content))
    }

    fn new(label: String, source: ImageSource) -> Self {
        Self(Arc::new(ImageData {
            label: display_safe_text(&label),
            source,
            pixels: OnceLock::new(),
        }))
    }

    pub fn label(&self) -> &str {
        &self.0.label
    }

    /// A key for caches of derived data, equal for equal content.
    pub fn key(&self) -> u64 {
        match &self.0.source {
            ImageSource::Attachment(attachment) => attachment.content_key(),
            ImageSource::Snapshot(content) => content.content_hash(),
        }
    }

    fn decode(&self) -> Option<RgbaImage> {
        match &self.0.source {
            ImageSource::Attachment(attachment) => {
                smelt_transcript::image::decode_base64_image(attachment.data_url())
            }
            ImageSource::Snapshot(content) => decode_snapshot(content),
        }
    }

    /// The image [`fitted`] to a cell box.
    pub fn fit(&self, max_cols: u16, max_rows: u16, align: Align) -> Option<Arc<Picture>> {
        fitted(self.key(), max_cols, max_rows, align, || self.decode())
    }

    /// The part of the image a viewport shows, with the size in cells of the
    /// whole image at 100% zoom.
    pub fn viewport(
        &self,
        cols: u16,
        rows: u16,
        zoom: u16,
        x: f64,
        y: f64,
    ) -> Option<(Arc<Picture>, f64, f64)> {
        let pixels = self.0.pixels.get_or_init(|| self.decode()).as_ref()?;
        viewport(self.key(), pixels, cols, rows, zoom, x, y)
    }
}

/// Decode the base64 image in `content`.
pub(crate) fn decode_snapshot(content: &TranscriptContent) -> Option<RgbaImage> {
    let read = content.read();
    match read.chunks() {
        [chunk] => smelt_transcript::image::decode_base64_image(chunk.as_str()),
        _ => smelt_transcript::image::decode_base64_image(&read.to_string()),
    }
}

/// Fit an image to a viewport, enlarging small images. Crop before scaling so
/// the raster allocation stays bounded by the viewport even at maximum zoom.
fn viewport(
    source: u64,
    pixels: &RgbaImage,
    cols: u16,
    rows: u16,
    zoom: u16,
    x: f64,
    y: f64,
) -> Option<(Arc<Picture>, f64, f64)> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    ("viewport", source).hash(&mut hash);
    if cols == 0 || rows == 0 {
        return None;
    }
    let (cw, ch) = crate::display_layout::kitty_cell_pixels().unwrap_or(NOMINAL_CELL);
    let (w, h) = pixels.dimensions();
    let fit = fit_scale((w, h), (u32::from(cols) * cw, u32::from(rows) * ch));
    let scale = fit * f64::from(zoom.clamp(100, 1600)) / 100.0;
    let axis = |size: u32, cell: u32, limit: u16, position: f64| {
        let cells = f64::from(size) * scale / f64::from(cell);
        let visible = (f64::from(limit) * f64::from(cell) / scale).round() as u32;
        let visible = visible.clamp(1, size);
        let offset =
            (f64::from(size - visible) * position.clamp(0.0, 100.0) / 100.0).round() as u32;
        (offset, visible, (cells.ceil() as u16).clamp(1, limit))
    };
    let (left, width, cols) = axis(w, cw, cols, x);
    let (top, height, rows) = axis(h, ch, rows, y);
    (left, top, width, height).hash(&mut hash);
    let picture = cached(hash.finish(), cols, rows, Align::Top, |key| {
        let crop;
        let visible = if (width, height) == (w, h) {
            pixels
        } else {
            crop = imageops::crop_imm(pixels, left, top, width, height).to_image();
            &crop
        };
        // More pixels than the screen shows only slow the upload down.
        let (screen_w, screen_h) = (u32::from(cols) * cw, u32::from(rows) * ch);
        let shrunk;
        let visible = if width > screen_w && height > screen_h {
            shrunk = imageops::thumbnail(visible, screen_w, screen_h);
            &shrunk
        } else {
            visible
        };
        Some(
            key.graphics_cell
                .and_then(|_| upload(visible, cols, rows))
                .unwrap_or_else(|| half_blocks(visible, (cols, rows))),
        )
    })?;
    Some((
        picture,
        f64::from(w) * fit / f64::from(cw),
        f64::from(h) * fit / f64::from(ch),
    ))
}

fn cached(
    source: u64,
    cols: u16,
    rows: u16,
    align: Align,
    make: impl FnOnce(&Key) -> Option<Picture>,
) -> Option<Arc<Picture>> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    if cols == 0 || rows == 0 {
        return None;
    }
    let key = Key {
        source,
        cols,
        rows,
        align,
        graphics_cell: crate::display_layout::kitty_cell_pixels(),
    };
    // Built outside the cache lock, so other images stay available meanwhile.
    let slot = CACHE
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .slot(key);
    slot.get_or_init(|| make(&key).map(Arc::new)).clone()
}

fn build(pixels: &RgbaImage, key: &Key) -> Picture {
    let grid = cell_grid(pixels.width(), pixels.height(), key.cols, key.rows);
    key.graphics_cell
        .and_then(|cell| graphics(pixels, grid, cell, key.align))
        .unwrap_or_else(|| half_blocks(pixels, grid))
}

fn fit_scale((w, h): (u32, u32), (max_w, max_h): (u32, u32)) -> f64 {
    (f64::from(max_w) / f64::from(w)).min(f64::from(max_h) / f64::from(h))
}

fn scaled((w, h): (u32, u32), scale: f64) -> (u32, u32) {
    (
        ((f64::from(w) * scale).round() as u32).max(1),
        ((f64::from(h) * scale).round() as u32).max(1),
    )
}

/// The cells an image of `w` x `h` pixels covers at the nominal cell size,
/// within `max_cols` x `max_rows`.
fn cell_grid(w: u32, h: u32, max_cols: u16, max_rows: u16) -> (u16, u16) {
    let (cell_w, cell_h) = NOMINAL_CELL;
    let bounds = (u32::from(max_cols) * cell_w, u32::from(max_rows) * cell_h);
    let (fit_w, fit_h) = scaled((w, h), fit_scale((w, h), bounds).min(1.0));
    (fit_w.div_ceil(cell_w) as u16, fit_h.div_ceil(cell_h) as u16)
}

fn graphics(
    pixels: &RgbaImage,
    (cols, rows): (u16, u16),
    (cell_w, cell_h): (u32, u32),
    align: Align,
) -> Option<Picture> {
    let placement = (u32::from(cols) * cell_w, u32::from(rows) * cell_h);
    let scale = fit_scale(pixels.dimensions(), placement);
    // Kitty stretches the upload to the placement. Shrink large images here,
    // but for small images shrink the padding canvas instead of enlarging pixels.
    let thumbnail;
    let (pixels, (w, h)) = if scale < 1.0 {
        let (w, h) = scaled(pixels.dimensions(), scale);
        thumbnail = imageops::thumbnail(pixels, w, h);
        (&thumbnail, placement)
    } else {
        (pixels, scaled(placement, scale.recip()))
    };
    if pixels.dimensions() == (w, h) {
        return upload(pixels, cols, rows);
    }
    let mut canvas = RgbaImage::new(w, h);
    let y = match align {
        Align::Top => 0,
        Align::Bottom => h - pixels.height(),
    };
    imageops::replace(&mut canvas, pixels, 0, i64::from(y));
    upload(&canvas, cols, rows)
}

// Each group of three PNG bytes occupies four base64 bytes.
const MAX_PNG_BYTES: usize = kitty::MAX_PNG_BASE64 / 4 * 3;

pub(crate) fn png_payload(png: &[u8]) -> Option<Arc<str>> {
    (png.len() <= MAX_PNG_BYTES)
        .then(|| base64::engine::general_purpose::STANDARD.encode(png).into())
}

fn encode_upload(source: &RgbaImage) -> Option<Arc<str>> {
    let mut png = Vec::new();
    let mut smaller = None;
    loop {
        let pixels = smaller.as_ref().unwrap_or(source);
        png.clear();
        PngEncoder::new_with_quality(&mut png, CompressionType::Fast, PngFilter::Adaptive)
            .write_image(
                pixels.as_raw(),
                pixels.width(),
                pixels.height(),
                image::ExtendedColorType::Rgba8,
            )
            .ok()?;
        if let Some(payload) = png_payload(&png) {
            return Some(payload);
        }
        // Estimate bytes from pixel area, leaving headroom for changes in compression.
        let scale = (0.9 * MAX_PNG_BYTES as f64 / png.len() as f64).sqrt();
        let (w, h) = scaled(pixels.dimensions(), scale);
        smaller = Some(imageops::thumbnail(source, w, h));
    }
}

fn upload(pixels: &RgbaImage, cols: u16, rows: u16) -> Option<Picture> {
    let payload = encode_upload(pixels)?;
    let image = kitty::register_image(kitty::next_image_id(), payload, cols, rows)?;
    Some(Picture {
        rows: (0..rows)
            .map(|row| {
                vec![(
                    kitty::placeholder_row(usize::from(row), cols),
                    Style::default(),
                )]
            })
            .collect(),
        object: Some(AtomicObject::new(image)),
    })
}

/// `pixels` resized to exactly `w` x `h`. Shrinking uses a box filter, which
/// is several times faster than Lanczos at the large ratios previews need.
fn resized(pixels: &RgbaImage, w: u32, h: u32) -> RgbaImage {
    if w <= pixels.width() && h <= pixels.height() {
        imageops::thumbnail(pixels, w, h)
    } else {
        imageops::resize(pixels, w, h, FilterType::Triangle)
    }
}

fn half_blocks(pixels: &RgbaImage, (cols, rows): (u16, u16)) -> Picture {
    // Each cell shows two vertically stacked pixels.
    let pixels = resized(pixels, u32::from(cols), u32::from(rows) * 2);
    Picture {
        rows: (0..u32::from(rows))
            .map(|row| half_block_runs(&pixels, row * 2))
            .collect(),
        object: None,
    }
}

/// One terminal row of `▀` and `▄` cells covering pixel rows `y` and `y + 1`.
/// Transparent pixels leave the terminal background showing.
fn half_block_runs(pixels: &RgbaImage, y: u32) -> Vec<(String, Style)> {
    let color = |x: u32, y: u32| {
        let [r, g, b, a] = pixels.get_pixel(x, y).0;
        (a >= ALPHA_CUTOFF).then_some(Color::Rgb { r, g, b })
    };
    let mut runs: Vec<(String, Style)> = Vec::new();
    for x in 0..pixels.width() {
        let (glyph, fg, bg) = match (color(x, y), color(x, y + 1)) {
            (Some(top), bottom) => ('▀', Some(top), bottom),
            (None, Some(bottom)) => ('▄', Some(bottom), None),
            (None, None) => (' ', None, None),
        };
        let style = Style {
            fg,
            bg,
            ..Style::default()
        };
        match runs.last_mut() {
            Some((text, last)) if *last == style => text.push(glyph),
            _ => runs.push((glyph.to_string(), style)),
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, rgba: [u8; 4]) -> RgbaImage {
        RgbaImage::from_pixel(w, h, image::Rgba(rgba))
    }

    fn row_width(runs: &[(String, Style)]) -> usize {
        runs.iter()
            .map(|(text, _)| smelt_buffer::cell_width::text_width(text))
            .sum()
    }

    #[test]
    fn cell_grid_keeps_aspect_and_never_enlarges() {
        assert_eq!(cell_grid(128, 64, 8, 4), (8, 2));
        assert_eq!(cell_grid(128, 256, 8, 4), (4, 4));
        assert_eq!(cell_grid(16, 16, 8, 4), (2, 1));
        assert_eq!(cell_grid(1000, 1, 8, 4), (8, 1));
    }

    #[test]
    fn oversized_pictures_keep_placement_and_detail_inline_and_in_the_viewer() {
        use crate::display_layout::{set_kitty_cell_pixels, set_kitty_detected};

        // Incompressible RGBA just over the upload limit.
        let mut seed = 12345u32;
        let noise = RgbaImage::from_fn(640, 640, |_, _| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            image::Rgba(seed.to_le_bytes())
        });
        set_kitty_detected(true);
        set_kitty_cell_pixels(Some((16, 34)));
        let (viewer, _, _) = viewport(42, &noise, 85, 40, 100, 0.0, 0.0).unwrap();
        let inline = fitted(42, 183, 24, Align::Top, || Some(noise)).unwrap();
        set_kitty_cell_pixels(None);
        set_kitty_detected(false);

        for (picture, grid) in [(inline, (48, 24)), (viewer, (85, 40))] {
            let image = &picture.object.as_ref().unwrap().image;
            assert_eq!((image.cols, image.rows), grid);
            assert!(image.png_base64.len() <= kitty::MAX_PNG_BASE64);
            let raster = smelt_transcript::image::decode_base64_image(&image.png_base64).unwrap();
            assert!(
                (576..640).contains(&raster.width()),
                "{:?}",
                raster.dimensions()
            );
        }
    }

    #[test]
    fn viewport_uploads_at_most_the_pixels_on_screen() {
        use crate::display_layout::{set_kitty_cell_pixels, set_kitty_detected};
        let pixels = solid(3200, 1600, [9, 9, 9, 255]);
        set_kitty_detected(true);
        set_kitty_cell_pixels(Some((10, 20)));
        let raster = |zoom| {
            let (picture, _, _) = viewport(43, &pixels, 80, 20, zoom, 50.0, 50.0).unwrap();
            let image = &picture.object.as_ref().unwrap().image;
            smelt_transcript::image::decode_base64_image(&image.png_base64)
                .unwrap()
                .dimensions()
        };
        let sizes = [100, 200, 800].map(raster);
        set_kitty_cell_pixels(None);
        set_kitty_detected(false);
        assert_eq!(sizes, [(800, 400), (800, 400), (400, 200)]);
    }

    #[test]
    fn viewport_pans_between_opposite_edges_without_growing_the_grid() {
        let pixels = RgbaImage::from_fn(32, 32, |x, _| {
            image::Rgba(if x < 16 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 255, 255]
            })
        });
        let (left, _, _) = viewport(1, &pixels, 40, 20, 200, 0.0, 50.0).unwrap();
        let (right, _, _) = viewport(1, &pixels, 40, 20, 200, 100.0, 50.0).unwrap();
        assert_eq!((left.cols(), left.rows().len()), (40, 20));
        assert_eq!(
            left.rows()[0][0].1.fg,
            Some(Color::Rgb { r: 255, g: 0, b: 0 })
        );
        assert_eq!(
            right.rows()[0][0].1.fg,
            Some(Color::Rgb { r: 0, g: 0, b: 255 })
        );
    }

    #[test]
    fn half_blocks_pair_pixel_rows_into_half_blocks() {
        let picture = half_blocks(&solid(64, 64, [255, 0, 0, 255]), (8, 4));
        assert_eq!(picture.rows.len(), 4);
        assert!(picture.object.is_none());
        let [(text, style)] = &picture.rows[0][..] else {
            panic!("expected one run");
        };
        assert_eq!(text, &"▀".repeat(8));
        let red = Some(Color::Rgb { r: 255, g: 0, b: 0 });
        assert_eq!((style.fg, style.bg), (red, red));
    }

    #[test]
    fn half_blocks_leave_transparent_pixels_to_the_terminal_background() {
        let picture = half_blocks(&solid(32, 16, [0, 0, 0, 0]), (4, 1));
        assert_eq!(picture.rows[0], [("    ".to_string(), Style::default())]);
    }

    #[test]
    fn fitted_pictures_respect_the_cell_box() {
        let pixels = solid(400, 400, [0, 255, 0, 255]);
        let narrow = build(
            &pixels,
            &Key {
                source: 0,
                cols: 10,
                rows: 24,
                align: Align::Top,
                graphics_cell: None,
            },
        );
        assert_eq!((row_width(&narrow.rows[0]), narrow.rows.len()), (10, 5));
        let capped = build(
            &pixels,
            &Key {
                source: 0,
                cols: 200,
                rows: 3,
                align: Align::Top,
                graphics_cell: None,
            },
        );
        assert_eq!(capped.rows.len(), 3);
        assert_eq!(capped.cols(), 6);
    }

    #[test]
    fn graphics_and_half_blocks_cover_the_same_cells_at_any_cell_size() {
        let pixels = solid(100, 50, [9, 9, 9, 255]);
        // 100x50 px at the nominal 8x16 px cell: 13 cols, 4 rows.
        let grid = cell_grid(100, 50, 40, 24);
        assert_eq!(grid, (13, 4));
        let blocks = half_blocks(&pixels, grid);
        assert_eq!((row_width(&blocks.rows[0]), blocks.rows.len()), (13, 4));
        for cell in [(10, 20), (7, 15), (12, 24)] {
            let graphics = graphics(&pixels, grid, cell, Align::Top).unwrap();
            assert_eq!(graphics.rows.len(), 4);
            let object = graphics.object.as_ref().unwrap();
            assert_eq!((object.image.cols, object.image.rows), (13, 4));
            assert!(kitty::image_exists(object.image.id));
        }
    }

    #[test]
    fn graphics_pad_the_aligned_source_without_upscaling() {
        // Kitty stretches the 100x62 upload to the 130x80 placement.
        let pixels = solid(100, 50, [9, 9, 9, 255]);
        let opaque_rows = |align| {
            let picture = graphics(&pixels, (13, 4), (10, 20), align).unwrap();
            let image = &picture.object.as_ref().unwrap().image;
            let canvas = smelt_transcript::image::decode_base64_image(&image.png_base64).unwrap();
            assert_eq!(canvas.dimensions(), (100, 62));
            let opaque: Vec<u32> = (0..canvas.height())
                .filter(|&y| canvas.get_pixel(0, y)[3] > 0)
                .collect();
            (opaque[0], opaque[opaque.len() - 1])
        };
        assert_eq!(opaque_rows(Align::Top), (0, 49));
        assert_eq!(opaque_rows(Align::Bottom), (12, 61));
    }

    #[test]
    fn tall_images_stop_at_the_row_cap() {
        assert_eq!(cell_grid(20, 4000, 80, 48).1, 48);
    }

    #[test]
    fn concurrent_callers_share_one_decode_per_source_and_box() {
        let source = 0x5eed_0001;
        let decodes = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let picture = fitted(source, 10, 4, Align::Top, || {
                        decodes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        // Keep the build in flight while the other callers arrive.
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        Some(solid(16, 16, [1, 2, 3, 255]))
                    });
                    assert!(picture.is_some());
                });
            }
        });
        assert_eq!(decodes.into_inner(), 1);
        assert!(fitted(source + 1, 10, 4, Align::Top, || None).is_none());
        assert!(fitted(source + 1, 10, 4, Align::Top, || panic!(
            "failure is cached"
        ))
        .is_none());
    }

    #[test]
    fn write_to_fills_a_buffer_with_the_picture() {
        let picture = half_blocks(&solid(16, 32, [0, 0, 255, 255]), (2, 2));
        let mut buf = Buffer::new(
            smelt_buffer::buffer::BufId(0),
            smelt_buffer::buffer::BufCreateOpts::default(),
        );
        picture.write_to(&mut buf);
        assert_eq!(buf.lines(), ["▀▀", "▀▀"]);
        let spans = buf.highlights_at(1);
        assert_eq!(
            (spans.len(), spans[0].col_start, spans[0].col_end),
            (1, 0, 2)
        );
    }
}
