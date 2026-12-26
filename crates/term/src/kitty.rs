//! Kitty graphics protocol: a process-wide registry of live raster images,
//! Unicode placeholder rows, and tmux passthrough for control sequences.

use smelt_style::image::RasterImage;
use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

/// Asks whether the terminal shows images at [`PLACEHOLDER`]s. It answers
/// `ESC _ G i=16777214 ; OK ESC \\` if it does. `U` says that placeholders are
/// all it takes, which terminals that show images in other ways too ignore.
pub const PROBE: &[u8] = b"\x1b_Gi=16777214,a=q,t=d,f=24,s=1,v=1,U=1;AAAA\x1b\\";

/// The character of a cell that shows a part of an image. Its foreground color
/// is the ID of the image, and marks on it name the part.
pub const PLACEHOLDER: char = '\u{10eeee}';

// Zero means the cell size in pixels is unknown.
static CELL_PIXELS: AtomicU64 = AtomicU64::new(0);
static DETECTED: AtomicBool = AtomicBool::new(false);
static SUPPORT: AtomicU8 = AtomicU8::new(Support::Auto as u8);

/// Whether the terminal shows images: as detected, or as its user says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Support {
    Auto,
    On,
    Off,
}

impl Support {
    /// Reads `on` or `off`. Anything else trusts detection.
    pub fn from_setting(value: &str) -> Self {
        match value {
            "on" => Self::On,
            "off" => Self::Off,
            _ => Self::Auto,
        }
    }
}

pub fn set_support(support: Support) {
    SUPPORT.store(support as u8, Ordering::Relaxed);
}

/// Records the answer to [`PROBE`].
pub fn set_detected(shows_images: bool) {
    DETECTED.store(shows_images, Ordering::Relaxed);
}

/// Records the width and height of a cell in pixels.
pub fn set_cell_pixels(size: Option<(u32, u32)>) {
    let packed = size.map_or(0, |(w, h)| (u64::from(w) << 32) | u64::from(h));
    CELL_PIXELS.store(packed, Ordering::Relaxed);
}

/// Records the size of a cell, where the terminal tells its own in pixels.
pub fn measure_cells() {
    // tmux may report zero or synthesized pixel dimensions via ioctl. There
    // only its answer to the cell-size query is authoritative.
    if std::env::var_os("TMUX").is_some() {
        return;
    }
    if let Some(cell) = crate::window_size()
        .ok()
        .and_then(|size| cell_size(size.columns, size.rows, size.width, size.height))
    {
        set_cell_pixels(Some(cell));
    }
}

fn cell_size(columns: u16, rows: u16, width: u16, height: u16) -> Option<(u32, u32)> {
    if columns == 0 || rows == 0 || width == 0 || height == 0 {
        return None;
    }
    let w = u32::from(width) / u32::from(columns);
    let h = u32::from(height) / u32::from(rows);
    (w > 0 && h > 0).then_some((w, h))
}

/// Whether the terminal was detected to show images, and the size of a cell in
/// pixels if it is known.
pub fn detection() -> (bool, Option<(u32, u32)>) {
    let packed = CELL_PIXELS.load(Ordering::Relaxed);
    let cell = (packed != 0).then_some(((packed >> 32) as u32, packed as u32));
    (DETECTED.load(Ordering::Relaxed), cell)
}

/// The size of a cell in pixels, if the terminal shows images and it is known.
pub fn cell_pixels() -> Option<(u32, u32)> {
    let (detected, cell) = detection();
    let shows_images = match SUPPORT.load(Ordering::Relaxed) {
        support if support == Support::On as u8 => true,
        support if support == Support::Off as u8 => false,
        _ => detected,
    };
    cell.filter(|_| shows_images)
}

/// Maximum base64 payload per registered PNG, in bytes.
pub const MAX_PNG_BASE64: usize = 2 * 1024 * 1024;

#[derive(Default)]
struct ImageRegistry {
    images: HashMap<u32, Weak<RasterImage>>,
    generation: u64,
}

impl ImageRegistry {
    fn register(
        &mut self,
        id: u32,
        png_base64: Arc<str>,
        cols: u16,
        rows: u16,
    ) -> Option<Arc<RasterImage>> {
        if id == 0
            || id > 0x00ff_ffff
            || cols == 0
            || rows == 0
            || png_base64.len() > MAX_PNG_BASE64
        {
            return None;
        }
        if let Some(image) = self.images.get(&id).and_then(Weak::upgrade) {
            return Some(image);
        }
        let bytes = self.live_bytes();
        if self.images.len() >= 256 || bytes.saturating_add(png_base64.len()) > 32 * 1024 * 1024 {
            return None;
        }
        let image = Arc::new(RasterImage {
            id,
            png_base64,
            cols,
            rows,
        });
        self.images.insert(id, Arc::downgrade(&image));
        self.generation = self.generation.wrapping_add(1);
        Some(image)
    }

    fn live_bytes(&mut self) -> usize {
        let count = self.images.len();
        let mut bytes = 0;
        self.images.retain(|_, weak| {
            if let Some(image) = weak.upgrade() {
                bytes += image.png_base64.len();
                true
            } else {
                false
            }
        });
        if self.images.len() != count {
            self.generation = self.generation.wrapping_add(1);
        }
        bytes
    }
}

fn registry() -> &'static Mutex<ImageRegistry> {
    static IMAGES: OnceLock<Mutex<ImageRegistry>> = OnceLock::new();
    IMAGES.get_or_init(|| Mutex::new(ImageRegistry::default()))
}

/// Changes when live image ownership changes, including after released handles are reclaimed.
pub fn image_generation() -> u64 {
    let mut registry = registry().lock().unwrap_or_else(|e| e.into_inner());
    registry.live_bytes();
    registry.generation
}

/// Whether a terminal change could invalidate any cached raster images.
pub fn has_live_images() -> bool {
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .images
        .values()
        .any(|image| image.strong_count() != 0)
}

pub fn image_exists(id: u32) -> bool {
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .images
        .get(&id)
        .and_then(Weak::upgrade)
        .is_some()
}

/// Admit an image into the live-asset budget. The registry holds only weak
/// references; cached rows and painted cells retain the actual image data.
pub fn register_image(
    id: u32,
    png_base64: Arc<str>,
    cols: u16,
    rows: u16,
) -> Option<Arc<RasterImage>> {
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .register(id, png_base64, cols, rows)
}

/// Allocate an id for a new image. Ids are 24-bit because the placeholder
/// foreground color carries them. Start at a random offset because processes
/// behind the same multiplexer share the terminal's image and deletion IDs.
pub fn next_image_id() -> u32 {
    use std::hash::{BuildHasher, RandomState};
    static NEXT: OnceLock<AtomicU32> = OnceLock::new();
    let next =
        NEXT.get_or_init(|| AtomicU32::new((RandomState::new().hash_one(()) % 0x00ff_ffff) as u32));
    next.fetch_add(1, Ordering::Relaxed) % 0x00ff_ffff + 1
}

/// Kitty's row and column diacritics (`gen/rowcolumn-diacritics.txt` in the
/// kitty repository). The n-th mark encodes row or column n, so an image can
/// span at most this many placeholder rows.
const DIACRITICS: [char; 297] = [
    '\u{0305}',
    '\u{030d}',
    '\u{030e}',
    '\u{0310}',
    '\u{0312}',
    '\u{033d}',
    '\u{033e}',
    '\u{033f}',
    '\u{0346}',
    '\u{034a}',
    '\u{034b}',
    '\u{034c}',
    '\u{0350}',
    '\u{0351}',
    '\u{0352}',
    '\u{0357}',
    '\u{035b}',
    '\u{0363}',
    '\u{0364}',
    '\u{0365}',
    '\u{0366}',
    '\u{0367}',
    '\u{0368}',
    '\u{0369}',
    '\u{036a}',
    '\u{036b}',
    '\u{036c}',
    '\u{036d}',
    '\u{036e}',
    '\u{036f}',
    '\u{0483}',
    '\u{0484}',
    '\u{0485}',
    '\u{0486}',
    '\u{0487}',
    '\u{0592}',
    '\u{0593}',
    '\u{0594}',
    '\u{0595}',
    '\u{0597}',
    '\u{0598}',
    '\u{0599}',
    '\u{059c}',
    '\u{059d}',
    '\u{059e}',
    '\u{059f}',
    '\u{05a0}',
    '\u{05a1}',
    '\u{05a8}',
    '\u{05a9}',
    '\u{05ab}',
    '\u{05ac}',
    '\u{05af}',
    '\u{05c4}',
    '\u{0610}',
    '\u{0611}',
    '\u{0612}',
    '\u{0613}',
    '\u{0614}',
    '\u{0615}',
    '\u{0616}',
    '\u{0617}',
    '\u{0657}',
    '\u{0658}',
    '\u{0659}',
    '\u{065a}',
    '\u{065b}',
    '\u{065d}',
    '\u{065e}',
    '\u{06d6}',
    '\u{06d7}',
    '\u{06d8}',
    '\u{06d9}',
    '\u{06da}',
    '\u{06db}',
    '\u{06dc}',
    '\u{06df}',
    '\u{06e0}',
    '\u{06e1}',
    '\u{06e2}',
    '\u{06e4}',
    '\u{06e7}',
    '\u{06e8}',
    '\u{06eb}',
    '\u{06ec}',
    '\u{0730}',
    '\u{0732}',
    '\u{0733}',
    '\u{0735}',
    '\u{0736}',
    '\u{073a}',
    '\u{073d}',
    '\u{073f}',
    '\u{0740}',
    '\u{0741}',
    '\u{0743}',
    '\u{0745}',
    '\u{0747}',
    '\u{0749}',
    '\u{074a}',
    '\u{07eb}',
    '\u{07ec}',
    '\u{07ed}',
    '\u{07ee}',
    '\u{07ef}',
    '\u{07f0}',
    '\u{07f1}',
    '\u{07f3}',
    '\u{0816}',
    '\u{0817}',
    '\u{0818}',
    '\u{0819}',
    '\u{081b}',
    '\u{081c}',
    '\u{081d}',
    '\u{081e}',
    '\u{081f}',
    '\u{0820}',
    '\u{0821}',
    '\u{0822}',
    '\u{0823}',
    '\u{0825}',
    '\u{0826}',
    '\u{0827}',
    '\u{0829}',
    '\u{082a}',
    '\u{082b}',
    '\u{082c}',
    '\u{082d}',
    '\u{0951}',
    '\u{0953}',
    '\u{0954}',
    '\u{0f82}',
    '\u{0f83}',
    '\u{0f86}',
    '\u{0f87}',
    '\u{135d}',
    '\u{135e}',
    '\u{135f}',
    '\u{17dd}',
    '\u{193a}',
    '\u{1a17}',
    '\u{1a75}',
    '\u{1a76}',
    '\u{1a77}',
    '\u{1a78}',
    '\u{1a79}',
    '\u{1a7a}',
    '\u{1a7b}',
    '\u{1a7c}',
    '\u{1b6b}',
    '\u{1b6d}',
    '\u{1b6e}',
    '\u{1b6f}',
    '\u{1b70}',
    '\u{1b71}',
    '\u{1b72}',
    '\u{1b73}',
    '\u{1cd0}',
    '\u{1cd1}',
    '\u{1cd2}',
    '\u{1cda}',
    '\u{1cdb}',
    '\u{1ce0}',
    '\u{1dc0}',
    '\u{1dc1}',
    '\u{1dc3}',
    '\u{1dc4}',
    '\u{1dc5}',
    '\u{1dc6}',
    '\u{1dc7}',
    '\u{1dc8}',
    '\u{1dc9}',
    '\u{1dcb}',
    '\u{1dcc}',
    '\u{1dd1}',
    '\u{1dd2}',
    '\u{1dd3}',
    '\u{1dd4}',
    '\u{1dd5}',
    '\u{1dd6}',
    '\u{1dd7}',
    '\u{1dd8}',
    '\u{1dd9}',
    '\u{1dda}',
    '\u{1ddb}',
    '\u{1ddc}',
    '\u{1ddd}',
    '\u{1dde}',
    '\u{1ddf}',
    '\u{1de0}',
    '\u{1de1}',
    '\u{1de2}',
    '\u{1de3}',
    '\u{1de4}',
    '\u{1de5}',
    '\u{1de6}',
    '\u{1dfe}',
    '\u{20d0}',
    '\u{20d1}',
    '\u{20d4}',
    '\u{20d5}',
    '\u{20d6}',
    '\u{20d7}',
    '\u{20db}',
    '\u{20dc}',
    '\u{20e1}',
    '\u{20e7}',
    '\u{20e9}',
    '\u{20f0}',
    '\u{2cef}',
    '\u{2cf0}',
    '\u{2cf1}',
    '\u{2de0}',
    '\u{2de1}',
    '\u{2de2}',
    '\u{2de3}',
    '\u{2de4}',
    '\u{2de5}',
    '\u{2de6}',
    '\u{2de7}',
    '\u{2de8}',
    '\u{2de9}',
    '\u{2dea}',
    '\u{2deb}',
    '\u{2dec}',
    '\u{2ded}',
    '\u{2dee}',
    '\u{2def}',
    '\u{2df0}',
    '\u{2df1}',
    '\u{2df2}',
    '\u{2df3}',
    '\u{2df4}',
    '\u{2df5}',
    '\u{2df6}',
    '\u{2df7}',
    '\u{2df8}',
    '\u{2df9}',
    '\u{2dfa}',
    '\u{2dfb}',
    '\u{2dfc}',
    '\u{2dfd}',
    '\u{2dfe}',
    '\u{2dff}',
    '\u{a66f}',
    '\u{a67c}',
    '\u{a67d}',
    '\u{a6f0}',
    '\u{a6f1}',
    '\u{a8e0}',
    '\u{a8e1}',
    '\u{a8e2}',
    '\u{a8e3}',
    '\u{a8e4}',
    '\u{a8e5}',
    '\u{a8e6}',
    '\u{a8e7}',
    '\u{a8e8}',
    '\u{a8e9}',
    '\u{a8ea}',
    '\u{a8eb}',
    '\u{a8ec}',
    '\u{a8ed}',
    '\u{a8ee}',
    '\u{a8ef}',
    '\u{a8f0}',
    '\u{a8f1}',
    '\u{aab0}',
    '\u{aab2}',
    '\u{aab3}',
    '\u{aab7}',
    '\u{aab8}',
    '\u{aabe}',
    '\u{aabf}',
    '\u{aac1}',
    '\u{fe20}',
    '\u{fe21}',
    '\u{fe22}',
    '\u{fe23}',
    '\u{fe24}',
    '\u{fe25}',
    '\u{fe26}',
    '\u{10a0f}',
    '\u{10a38}',
    '\u{1d185}',
    '\u{1d186}',
    '\u{1d187}',
    '\u{1d188}',
    '\u{1d189}',
    '\u{1d1aa}',
    '\u{1d1ab}',
    '\u{1d1ac}',
    '\u{1d1ad}',
    '\u{1d242}',
    '\u{1d243}',
    '\u{1d244}',
];

pub const IMAGE_ROWS: usize = DIACRITICS.len();

/// One placeholder row. Every placeholder carries its row and column
/// diacritics, so each cell names its own image tile even when an overlay
/// splits the run or a viewport clips its left side. Columns past the last
/// diacritic stay bare, and the terminal infers them from the cell to the left.
pub fn placeholder_row(row: usize, cols: u16) -> String {
    let Some(&row_mark) = DIACRITICS.get(row) else {
        return String::new();
    };
    let mut text = String::with_capacity(cols as usize * 12);
    for col in 0..usize::from(cols) {
        text.push(PLACEHOLDER);
        if let Some(&col_mark) = DIACRITICS.get(col) {
            text.push(row_mark);
            text.push(col_mark);
        }
    }
    text
}

/// How many tmux servers stand between smelt and the terminal, as with tmux
/// attached from a pane of another tmux. Unset means one inside tmux, else none.
static TMUX_LAYERS: AtomicU8 = AtomicU8::new(u8::MAX);

/// Records how many tmux servers graphics pass through to reach the terminal,
/// and returns whether that changed. Images sent before a change never arrived.
pub fn set_tmux_layers(layers: u8) -> bool {
    let changed = tmux_layers() != layers;
    TMUX_LAYERS.store(layers, Ordering::Relaxed);
    changed
}

fn tmux_layers() -> u8 {
    match TMUX_LAYERS.load(Ordering::Relaxed) {
        u8::MAX => u8::from(std::env::var_os("TMUX").is_some()),
        layers => layers,
    }
}

/// Wrap an escape sequence so each tmux on the way forwards it to the terminal.
pub fn control_sequence(sequence: &[u8]) -> Vec<u8> {
    wrap_for_tmux(sequence, tmux_layers())
}

fn wrap_for_tmux(sequence: &[u8], layers: u8) -> Vec<u8> {
    (0..layers).fold(sequence.to_vec(), |sequence, _| tmux_passthrough(&sequence))
}

/// tmux requires every ESC inside its DCS passthrough payload to be doubled.
fn tmux_passthrough(sequence: &[u8]) -> Vec<u8> {
    let mut wrapped = Vec::with_capacity(sequence.len() + 16);
    wrapped.extend_from_slice(b"\x1bPtmux;");
    for &byte in sequence {
        if byte == 0x1b {
            wrapped.push(0x1b);
        }
        wrapped.push(byte);
    }
    wrapped.extend_from_slice(b"\x1b\\");
    wrapped
}

pub(crate) fn transmit_image<W: Write>(
    w: &mut W,
    id: u32,
    image: &RasterImage,
) -> std::io::Result<()> {
    for command in transmission(id, (image.cols, image.rows), &image.png_base64, true) {
        w.write_all(&control_sequence(&command))?;
    }
    Ok(())
}

/// The commands that send an image of so many columns and rows. Without the
/// end, more of `png_base64` can follow in the commands after them.
pub fn transmission(
    id: u32,
    (cols, rows): (u16, u16),
    png_base64: &str,
    ends: bool,
) -> impl Iterator<Item = Vec<u8>> + '_ {
    let chunks = png_base64.len().div_ceil(4096).max(1);
    (0..chunks).map(move |at| {
        let chunk = &png_base64.as_bytes()[at * 4096..];
        let chunk = &chunk[..chunk.len().min(4096)];
        let more = u8::from(at + 1 < chunks || !ends);
        let mut command = match at {
            0 => format!("\x1b_Ga=T,f=100,q=2,U=1,i={id},c={cols},r={rows},m={more};"),
            _ => format!("\x1b_Gm={more},q=2;"),
        }
        .into_bytes();
        command.extend_from_slice(chunk);
        command.extend_from_slice(b"\x1b\\");
        command
    })
}

/// Release an uploaded image's terminal-side data.
pub(crate) fn delete_image<W: Write>(w: &mut W, id: u32) -> std::io::Result<()> {
    let command = format!("\x1b_Ga=d,d=I,i={id},q=2;\x1b\\");
    w.write_all(&control_sequence(command.as_bytes()))
}

/// The images the terminal holds. An image stays uploaded after it leaves the
/// screen, so scrolling it back in shows it at once instead of sending and
/// decoding it again. Offscreen images are released once nothing retains
/// them, or when they no longer fit the offscreen budget.
#[derive(Clone, Default)]
pub(crate) struct ResidentImages {
    images: HashMap<u32, Resident>,
    frame: u64,
    /// A pane that starts hidden may get no focus-lost event. Until focus
    /// is confirmed, tmux uploads need the same retry as hidden uploads.
    focus_confirmed: bool,
}

#[derive(Clone)]
struct Resident {
    image: Weak<RasterImage>,
    /// tmux can drop graphics passthrough from hidden panes. Retry just these
    /// uploads once visible in a focused pane, even if scrolled away meanwhile.
    retry_on_focus: bool,
    /// The last frame that showed the image.
    shown: u64,
}

/// The terminal commands that bring [`ResidentImages`] to the next frame.
pub(crate) struct ImageChanges {
    pub uploads: Vec<Arc<RasterImage>>,
    pub deletes: Vec<u32>,
}

impl ResidentImages {
    /// Returns whether any image on the last frame needs another upload.
    pub fn set_focus(&mut self, focused: bool) -> bool {
        self.focus_confirmed = focused;
        focused
            && self
                .images
                .values()
                .any(|r| r.retry_on_focus && r.shown == self.frame)
    }

    /// The changes that make the terminal hold every image in `visible`.
    /// `reset` means the terminal may have lost what it held, so visible images
    /// are sent again and offscreen ones released. Offscreen images keep at
    /// most `offscreen_cells` cells, the most recently shown first.
    pub fn changes(
        &self,
        visible: &HashMap<u32, Arc<RasterImage>>,
        reset: bool,
        offscreen_cells: usize,
    ) -> ImageChanges {
        let mut uploads: Vec<Arc<RasterImage>> = visible
            .iter()
            .filter(|(id, image)| {
                reset
                    || self.images.get(id).is_none_or(|r| {
                        (r.retry_on_focus && self.focus_confirmed)
                            || !std::ptr::eq(r.image.as_ptr(), Arc::as_ptr(image))
                    })
            })
            .map(|(_, image)| Arc::clone(image))
            .collect();
        uploads.sort_unstable_by_key(|image| image.id);
        let mut offscreen: Vec<(u32, u64, usize)> = Vec::new();
        let mut deletes = Vec::new();
        for (&id, resident) in &self.images {
            if visible.contains_key(&id) {
                continue;
            }
            match resident.image.upgrade() {
                Some(image) if !reset => offscreen.push((
                    id,
                    resident.shown,
                    usize::from(image.cols) * usize::from(image.rows),
                )),
                _ => deletes.push(id),
            }
        }
        offscreen.sort_unstable_by_key(|&(id, shown, _)| (std::cmp::Reverse(shown), id));
        let mut kept = 0usize;
        for (id, _, cells) in offscreen {
            kept = kept.saturating_add(cells);
            if kept > offscreen_cells {
                deletes.push(id);
            }
        }
        deletes.sort_unstable();
        ImageChanges { uploads, deletes }
    }

    /// Record that the terminal applied `changes` and now shows `visible`.
    pub fn commit(&mut self, visible: &HashMap<u32, Arc<RasterImage>>, changes: &ImageChanges) {
        self.frame += 1;
        for id in &changes.deletes {
            self.images.remove(id);
        }
        for image in &changes.uploads {
            self.images.insert(
                image.id,
                Resident {
                    image: Arc::downgrade(image),
                    retry_on_focus: !self.focus_confirmed && tmux_layers() > 0,
                    shown: self.frame,
                },
            );
        }
        for id in visible.keys() {
            self.images.get_mut(id).unwrap().shown = self.frame;
        }
    }

    #[cfg(test)]
    pub fn contains(&self, id: u32) -> bool {
        self.images.contains_key(&id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_geometry_rejects_missing_pixels_and_tracks_font_size() {
        assert_eq!(cell_size(0, 24, 800, 480), None);
        assert_eq!(cell_size(80, 24, 0, 480), None);
        assert_eq!(cell_size(80, 24, 800, 0), None);
        assert_eq!(cell_size(80, 24, 800, 480), Some((10, 20)));
        assert_eq!(cell_size(80, 24, 960, 576), Some((12, 24)));
    }

    #[test]
    fn image_budget_reclaims_dropped_document_and_frame_handles() {
        let mut registry = ImageRegistry::default();
        let retained: Vec<_> = (1..=256)
            .map(|id| registry.register(id, "QUJDRA==".into(), 1, 1).unwrap())
            .collect();
        assert_eq!(registry.generation, 256);
        assert!(registry.register(257, "QUJDRA==".into(), 1, 1).is_none());
        drop(retained);
        let replacement = registry.register(257, "QUJDRA==".into(), 1, 1).unwrap();
        assert_eq!(registry.generation, 258);
        assert_eq!(registry.images.len(), 1);
        assert!(registry.images.get(&257).and_then(Weak::upgrade).is_some());
        drop(replacement);
        assert!(registry.images.get(&257).and_then(Weak::upgrade).is_none());
    }

    #[test]
    fn every_placeholder_cell_names_its_row_and_column() {
        use smelt_style::cell_width;
        let row = placeholder_row(2, 4);
        assert_eq!(cell_width::text_width(&row), 4);
        let cells: Vec<&str> = cell_width::graphemes(&row).collect();
        let expected: Vec<String> = (0..4)
            .map(|col| {
                ['\u{10eeee}', DIACRITICS[2], DIACRITICS[col]]
                    .iter()
                    .collect()
            })
            .collect();
        assert_eq!(cells, expected);
    }

    #[test]
    fn image_ids_stay_within_the_placeholder_color_range() {
        let first = next_image_id();
        assert!((1..=0x00ff_ffff).contains(&first));
        assert_ne!(first, next_image_id());
    }

    #[test]
    fn independent_processes_do_not_share_a_fixed_image_id_sequence() {
        const CHILD: &str = "SMELT_TEST_FIRST_KITTY_ID";
        if std::env::var_os(CHILD).is_some() {
            println!("image-id={}", next_image_id());
            return;
        }
        let first_id = || {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "independent_processes_do_not_share_a_fixed_image_id_sequence",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(output.status.success());
            let stdout = String::from_utf8(output.stdout).unwrap();
            stdout
                .split_once("image-id=")
                .unwrap()
                .1
                .split_whitespace()
                .next()
                .unwrap()
                .parse::<u32>()
                .unwrap()
        };
        let first = first_id();
        assert!(first_id() != first || first_id() != first);
    }

    #[test]
    fn tmux_passthrough_doubles_every_escape_in_graphics_commands() {
        assert_eq!(
            tmux_passthrough(b"\x1b_Gi=31,a=q;AAAA\x1b\\"),
            b"\x1bPtmux;\x1b\x1b_Gi=31,a=q;AAAA\x1b\x1b\\\x1b\\"
        );
    }

    #[test]
    fn graphics_through_nested_tmux_are_wrapped_once_per_tmux() {
        assert_eq!(
            wrap_for_tmux(b"\x1b_Ga=q\x1b\\", 2),
            b"\x1bPtmux;\x1b\x1bPtmux;\x1b\x1b\x1b\x1b_Ga=q\x1b\x1b\x1b\x1b\\\x1b\x1b\\\x1b\\"
        );
        assert_eq!(wrap_for_tmux(b"\x1b_Ga=q\x1b\\", 0), b"\x1b_Ga=q\x1b\\");
    }
}
