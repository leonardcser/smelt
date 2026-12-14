//! Small `arbitrary` generators shared by the fuzz targets.

use arbitrary::Unstructured;
use smelt_style::style::{Color, Style};

/// Mix syntax tokens with whitespace, graphemes and arbitrary strings.
pub fn compose(
    u: &mut Unstructured<'_>,
    tokens: &[&str],
    max_parts: usize,
) -> arbitrary::Result<String> {
    let mut out = String::new();
    for _ in 0..u.int_in_range(0..=max_parts)? {
        match u.int_in_range(0u8..=9)? {
            0..=4 => out.push_str(u.choose(tokens)?),
            5 => out.push('\n'),
            6 => out.push(' '),
            7 | 8 => out.push_str(&text(u, 4)?),
            _ => out.push_str(u.arbitrary::<&str>()?),
        }
    }
    Ok(out)
}

/// Expand single-character `$` holes without interpreting generated text again.
pub fn expand_template(
    template: &str,
    mut fill: impl FnMut(char, &mut String) -> arbitrary::Result<()>,
) -> arbitrary::Result<String> {
    let mut out = String::with_capacity(template.len());
    let mut chars = template.chars();
    while let Some(ch) = chars.next() {
        if ch == '$' {
            if let Some(hole) = chars.next() {
                fill(hole, &mut out)?;
                continue;
            }
        }
        out.push(ch);
    }
    Ok(out)
}

/// Up to `max` arbitrary bytes.
pub fn short_bytes(u: &mut Unstructured<'_>, max: usize) -> arbitrary::Result<Vec<u8>> {
    let len = u.int_in_range(0..=max)?;
    (0..len).map(|_| u.arbitrary::<u8>()).collect()
}

/// Up to `max` arbitrary bytes, lossily decoded as UTF-8.
pub fn short_string(u: &mut Unstructured<'_>, max: usize) -> arbitrary::Result<String> {
    Ok(String::from_utf8_lossy(&short_bytes(u, max)?).into_owned())
}

/// Text fragments that stress cell width, grapheme segmentation and line
/// handling: combining marks, zero-width joiners, variation selectors, wide
/// and ambiguous characters, regional-indicator flags, controls, and the
/// attachment placeholder.
pub const FRAGMENTS: &[&str] = &[
    "a",
    "Z",
    " ",
    "\t",
    "\n",
    "\r\n",
    "\r",
    "é",
    "e\u{301}",
    "\u{301}",
    "中",
    "ｱ",
    "한",
    "😀",
    "👍🏽",
    "👨‍👩‍👧",
    "\u{200d}",
    "❤\u{fe0f}",
    "\u{fe0f}",
    "🇫🇷",
    "🇫",
    "\u{fffc}",
    "\u{feff}",
    "\u{200b}",
    "\u{7f}",
    "\u{1b}",
    "\u{0}",
    "ß",
    "İ",
    "→",
    "`",
    "*",
    "#",
    "-",
    "|",
];

/// One character: usually printable ASCII, otherwise one of the scalar values
/// that stress width and segmentation, otherwise any valid scalar value.
pub fn char(u: &mut Unstructured<'_>) -> arbitrary::Result<char> {
    Ok(match u.int_in_range(0u8..=7)? {
        0..=3 => char::from(u.int_in_range(0x20u8..=0x7e)?),
        4..=6 => {
            let fragment = *u.choose(FRAGMENTS)?;
            fragment.chars().next().unwrap_or(' ')
        }
        _ => u.arbitrary()?,
    })
}

/// Up to `max_parts` pieces of text mixing ASCII runs, [`FRAGMENTS`] and
/// arbitrary characters, so inputs reach grapheme and width edge cases that
/// uniformly random UTF-8 almost never produces.
pub fn text(u: &mut Unstructured<'_>, max_parts: usize) -> arbitrary::Result<String> {
    let parts = u.int_in_range(0..=max_parts)?;
    let mut text = String::new();
    for _ in 0..parts {
        match u.int_in_range(0u8..=3)? {
            0 => {
                let len = u.int_in_range(1u8..=8)?;
                for _ in 0..len {
                    text.push(char::from(u.int_in_range(0x20u8..=0x7e)?));
                }
            }
            1 | 2 => text.push_str(u.choose(FRAGMENTS)?),
            _ => text.push(self::char(u)?),
        }
    }
    Ok(text)
}

/// Graphemes that each paint one grid cell or two: narrow, wide, decomposed,
/// variation-selector, ZWJ and regional-indicator clusters, so writes change
/// cell widths often.
pub const GRAPHEMES: &[&str] = &[
    " ",
    ".",
    "a",
    "#",
    "~",
    "é",
    "e\u{301}",
    "a\u{308}",
    "€",
    "漢",
    "界",
    "🌟",
    "🙂",
    "👩\u{200d}💻",
    "9\u{fe0f}",
    "🇨🇦",
];

/// One of [`GRAPHEMES`].
pub fn grapheme(u: &mut Unstructured<'_>) -> arbitrary::Result<&'static str> {
    u.choose(GRAPHEMES).copied()
}

const NAMED_COLORS: &[Color] = &[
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

/// No color, or a named, palette or RGB one: every kind renderers encode.
pub fn color(u: &mut Unstructured<'_>) -> arbitrary::Result<Option<Color>> {
    Ok(match u.int_in_range(0u8..=5)? {
        0 | 1 => None,
        2 | 3 => Some(*u.choose(NAMED_COLORS)?),
        4 => Some(Color::AnsiValue(u.arbitrary()?)),
        _ => Some(Color::Rgb {
            r: u.arbitrary()?,
            g: u.arbitrary()?,
            b: u.arbitrary()?,
        }),
    })
}

/// A style with arbitrary colors and attributes.
pub fn style(u: &mut Unstructured<'_>) -> arbitrary::Result<Style> {
    Ok(Style {
        fg: color(u)?,
        bg: color(u)?,
        bold: u.arbitrary()?,
        dim: u.arbitrary()?,
        italic: u.arbitrary()?,
        underline: u.arbitrary()?,
        crossedout: u.arbitrary()?,
        reverse: u.arbitrary()?,
    })
}
