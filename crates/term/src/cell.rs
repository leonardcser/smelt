//! One grid cell in 16 bytes without pointers, so grids copy, clear and
//! compare as plain memory.

use super::color_depth::ColorDepth;
use smelt_style::cell_width;
use smelt_style::style::{Color, Style};
use std::collections::HashMap;
use std::sync::{LazyLock, RwLock};

/// The text one cell shows. Up to four bytes of UTF-8 are stored in place,
/// zero padded, which covers every single character. Longer clusters, such as
/// joined emoji, are entries of one process-wide table.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct CellSymbol([u8; 4]);

/// Starts a [`CellSymbol`] that is a table index. Never occurs in UTF-8.
const CLUSTER: u8 = 0xff;

/// Clusters the table holds before new ones show only their first character,
/// so hostile text cannot grow it without end.
const MAX_CLUSTERS: usize = 1 << 17;
const MAX_CLUSTER_BYTES: usize = 256;

#[derive(Default)]
struct Clusters {
    texts: Vec<&'static str>,
    indices: HashMap<&'static str, u32>,
}

static CLUSTERS: LazyLock<RwLock<Clusters>> = LazyLock::new(RwLock::default);

impl CellSymbol {
    /// The right half of the wide glyph in the cell before.
    pub(crate) const CONTINUATION: Self = Self([0; 4]);
    const SPACE: Self = Self([b' ', 0, 0, 0]);

    pub fn new(symbol: &str) -> Self {
        let bytes = symbol.as_bytes();
        match *bytes {
            [] => Self::SPACE,
            [a] => Self([a, 0, 0, 0]),
            [a, b] => Self([a, b, 0, 0]),
            [a, b, c] => Self([a, b, c, 0]),
            [a, b, c, d] => Self([a, b, c, d]),
            _ => Self::cluster(symbol),
        }
    }

    pub fn space() -> Self {
        Self::SPACE
    }

    /// Equal for equal symbols.
    pub(crate) fn bits(self) -> u32 {
        u32::from_ne_bytes(self.0)
    }

    #[cold]
    fn cluster(symbol: &str) -> Self {
        let known = |clusters: &Clusters| clusters.indices.get(symbol).copied();
        let read = CLUSTERS.read().unwrap_or_else(|error| error.into_inner());
        let index = known(&read);
        drop(read);
        let index = index.or_else(|| {
            let mut clusters = CLUSTERS.write().unwrap_or_else(|error| error.into_inner());
            if let Some(index) = known(&clusters) {
                return Some(index);
            }
            if clusters.texts.len() >= MAX_CLUSTERS || symbol.len() > MAX_CLUSTER_BYTES {
                return None;
            }
            let index = clusters.texts.len() as u32;
            let text: &'static str = Box::leak(symbol.into());
            clusters.texts.push(text);
            clusters.indices.insert(text, index);
            Some(index)
        });
        match index {
            Some(index) => {
                let [low, mid, high, _] = index.to_le_bytes();
                Self([CLUSTER, low, mid, high])
            }
            None => {
                let first = symbol.chars().next().unwrap_or(' ');
                Self::new(first.encode_utf8(&mut [0; 4]))
            }
        }
    }

    pub fn as_str(&self) -> &str {
        let [first, low, mid, high] = self.0;
        if first == CLUSTER {
            let index = u32::from_le_bytes([low, mid, high, 0]);
            let clusters = CLUSTERS.read().unwrap_or_else(|error| error.into_inner());
            return clusters.texts[index as usize];
        }
        let len = self
            .0
            .iter()
            .rposition(|&byte| byte != 0)
            .map_or(1, |last| last + 1);
        // SAFETY: the bytes are a whole `&str` of this length, and a
        // continuation is the one-byte text "\0".
        unsafe { std::str::from_utf8_unchecked(&self.0[..len]) }
    }

    /// Whether the symbol is one printable ASCII character.
    #[inline]
    pub(crate) fn is_ascii(&self) -> bool {
        matches!(self.0, [b' '..=b'~', 0, ..])
    }

    pub fn is_continuation(&self) -> bool {
        *self == Self::CONTINUATION
    }

    pub fn width(&self) -> u16 {
        match self.0 {
            [0, ..] => 0,
            _ if self.is_ascii() => 1,
            _ => cell_width::text_width_u16(self.as_str()),
        }
    }

    /// Whether the symbol is a glyph rather than a blank or the right half of
    /// a wide one.
    pub fn is_visible(&self) -> bool {
        match self.0 {
            [0 | b' ', ..] => false,
            [b'!'..=b'~', ..] => true,
            _ => !self.as_str().chars().all(char::is_whitespace),
        }
    }
}

impl std::fmt::Debug for CellSymbol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CellSymbol").field(&self.as_str()).finish()
    }
}

impl PartialEq<char> for CellSymbol {
    fn eq(&self, other: &char) -> bool {
        self.as_str() == &*other.encode_utf8(&mut [0; 4])
    }
}

impl PartialEq<&str> for CellSymbol {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

/// `Option<Color>` in four bytes: a kind, then its value.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
struct PackedColor([u8; 4]);

/// The colors with a name, in the order [`PackedColor`] numbers them.
const NAMED: [Color; 17] = [
    Color::Reset,
    Color::Black,
    Color::DarkGrey,
    Color::Red,
    Color::DarkRed,
    Color::Green,
    Color::DarkGreen,
    Color::Yellow,
    Color::DarkYellow,
    Color::Blue,
    Color::DarkBlue,
    Color::Magenta,
    Color::DarkMagenta,
    Color::Cyan,
    Color::DarkCyan,
    Color::White,
    Color::Grey,
];

impl PackedColor {
    const NAME: u8 = 1;
    const ANSI: u8 = 2;
    const RGB: u8 = 3;

    fn pack(color: Option<Color>) -> Self {
        Self(match color {
            None => [0; 4],
            Some(Color::Rgb { r, g, b }) => [Self::RGB, r, g, b],
            Some(Color::AnsiValue(value)) => [Self::ANSI, value, 0, 0],
            Some(name) => {
                let index = NAMED.iter().position(|&named| named == name);
                [Self::NAME, index.unwrap_or(0) as u8, 0, 0]
            }
        })
    }

    fn unpack(self) -> Option<Color> {
        match self.0 {
            [Self::NAME, index, ..] => Some(NAMED[usize::from(index)]),
            [Self::ANSI, value, ..] => Some(Color::AnsiValue(value)),
            [Self::RGB, r, g, b] => Some(Color::Rgb { r, g, b }),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[repr(C, align(16))]
pub struct Cell {
    pub symbol: CellSymbol,
    fg: PackedColor,
    bg: PackedColor,
    /// Text attributes, and [`IMAGE`].
    flags: u32,
}

const BOLD: u32 = 1;
const DIM: u32 = 1 << 1;
const ITALIC: u32 = 1 << 2;
const UNDERLINE: u32 = 1 << 3;
const CROSSED_OUT: u32 = 1 << 4;
const REVERSE: u32 = 1 << 5;
/// The cell is a Kitty Unicode placeholder: it shows a part of the image
/// whose id is its foreground color.
const IMAGE: u32 = 1 << 6;

impl Cell {
    pub(crate) fn new(symbol: CellSymbol, style: Style) -> Self {
        let mut cell = Self {
            symbol,
            fg: PackedColor::default(),
            bg: PackedColor::default(),
            flags: 0,
        };
        cell.set_style(style);
        cell
    }

    pub fn blank(style: Style) -> Self {
        Self::new(CellSymbol::SPACE, style)
    }

    /// A placeholder cell for the image `id`.
    pub(crate) fn image(symbol: CellSymbol, style: Style, id: u32) -> Self {
        let [_, r, g, b] = id.to_be_bytes();
        let mut cell = Self::new(symbol, style);
        cell.fg = PackedColor([PackedColor::RGB, r, g, b]);
        cell.flags = cell.flags & !REVERSE | IMAGE;
        cell
    }

    /// The id of the image this cell shows a part of.
    pub fn image_id(&self) -> Option<u32> {
        let [_, r, g, b] = self.fg.0;
        (self.flags & IMAGE != 0).then(|| u32::from_be_bytes([0, r, g, b]))
    }

    pub fn style(&self) -> Style {
        let has = |flag| self.flags & flag != 0;
        Style {
            fg: self.fg.unpack(),
            bg: self.bg.unpack(),
            bold: has(BOLD),
            dim: has(DIM),
            italic: has(ITALIC),
            underline: has(UNDERLINE),
            crossedout: has(CROSSED_OUT),
            reverse: has(REVERSE),
        }
    }

    /// Change the style and keep the text. An image keeps its foreground,
    /// which names it, and is never reversed.
    pub fn set_style(&mut self, style: Style) {
        let flag = |on, flag| if on { flag } else { 0 };
        let flags = flag(style.bold, BOLD)
            | flag(style.dim, DIM)
            | flag(style.italic, ITALIC)
            | flag(style.underline, UNDERLINE)
            | flag(style.crossedout, CROSSED_OUT);
        self.bg = PackedColor::pack(style.bg);
        if self.flags & IMAGE != 0 {
            self.flags = flags | IMAGE;
        } else {
            self.flags = flags | flag(style.reverse, REVERSE);
            self.fg = PackedColor::pack(style.fg);
        }
    }

    /// Whether the cell looks different from `old` at this color depth.
    #[inline]
    pub(crate) fn differs_at(&self, old: &Self, depth: ColorDepth) -> bool {
        // Most cells are unchanged. Only snap colors for a style-only change.
        self != old
            && (depth == ColorDepth::TrueColor
                || self.symbol != old.symbol
                || self.image_id() != old.image_id()
                || depth.style(self.style()) != depth.style(old.style()))
    }
}

impl std::fmt::Debug for Cell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cell")
            .field("symbol", &self.symbol)
            .field("style", &self.style())
            .field("image", &self.image_id())
            .finish()
    }
}

impl Default for Cell {
    fn default() -> Self {
        Self::blank(Style::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbols_keep_their_text() {
        for text in ["a", " ", "é", "語", "👩", "e\u{301}", "👩\u{200d}💻", "🇨🇭"] {
            let symbol = CellSymbol::new(text);
            assert_eq!(symbol.as_str(), text);
            assert_eq!(symbol, CellSymbol::new(text));
            assert_eq!(symbol.width(), cell_width::text_width_u16(text));
        }
        assert_eq!(CellSymbol::CONTINUATION.as_str(), "\0");
        assert_ne!(
            CellSymbol::new("👩\u{200d}💻"),
            CellSymbol::new("👩\u{200d}🔬")
        );
    }

    #[test]
    fn an_oversized_cluster_shows_its_first_character() {
        let text = format!("e{}", "\u{301}".repeat(MAX_CLUSTER_BYTES));
        assert_eq!(CellSymbol::new(&text), 'e');
    }

    #[test]
    fn styles_survive_packing() {
        let colors = NAMED.iter().copied().map(Some).chain([
            None,
            Some(Color::AnsiValue(0)),
            Some(Color::AnsiValue(255)),
            Some(Color::Rgb { r: 1, g: 2, b: 3 }),
            Some(Color::Rgb { r: 0, g: 0, b: 0 }),
        ]);
        for color in colors {
            for attribute in 0..6 {
                let on = |index| attribute == index;
                let style = Style {
                    fg: color,
                    bg: color,
                    bold: on(0),
                    dim: on(1),
                    italic: on(2),
                    underline: on(3),
                    crossedout: on(4),
                    reverse: on(5),
                };
                assert_eq!(Cell::blank(style).style(), style);
            }
        }
    }

    #[test]
    fn restyling_an_image_cell_keeps_its_image() {
        let mut cell = Cell::image(CellSymbol::SPACE, Style::default(), 0x01_02_03);
        cell.set_style(Style {
            fg: Some(Color::Red),
            bg: Some(Color::Blue),
            reverse: true,
            ..Style::default()
        });
        assert_eq!(cell.image_id(), Some(0x01_02_03));
        assert_eq!(cell.style().bg, Some(Color::Blue));
        assert!(!cell.style().reverse);
    }
}
