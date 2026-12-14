//! Reading `vt100` screens back as smelt styles, for targets that check what
//! a terminal would show.

use smelt_style::style::{Color, Style};

/// The color `vt100` reports for `color` as crossterm and SGR 30-37 and
/// 90-97 write it: named colors are palette entries 0-15.
pub fn color(color: Option<Color>) -> vt100::Color {
    let index = vt100::Color::Idx;
    match color {
        None | Some(Color::Reset) => vt100::Color::Default,
        Some(Color::Black) => index(0),
        Some(Color::DarkRed) => index(1),
        Some(Color::DarkGreen) => index(2),
        Some(Color::DarkYellow) => index(3),
        Some(Color::DarkBlue) => index(4),
        Some(Color::DarkMagenta) => index(5),
        Some(Color::DarkCyan) => index(6),
        Some(Color::Grey) => index(7),
        Some(Color::DarkGrey) => index(8),
        Some(Color::Red) => index(9),
        Some(Color::Green) => index(10),
        Some(Color::Yellow) => index(11),
        Some(Color::Blue) => index(12),
        Some(Color::Magenta) => index(13),
        Some(Color::Cyan) => index(14),
        Some(Color::White) => index(15),
        Some(Color::AnsiValue(i)) => index(i),
        Some(Color::Rgb { r, g, b }) => vt100::Color::Rgb(r, g, b),
    }
}

/// Assert that `cell` shows `style`. `vt100` tracks no crossed-out text and
/// keeps one intensity, so a style both bold and dim leaves intensity
/// unchecked.
pub fn assert_style(cell: &vt100::Cell, style: Style, at: &str) {
    assert_eq!(cell.fgcolor(), color(style.fg), "foreground at {at}");
    assert_eq!(cell.bgcolor(), color(style.bg), "background at {at}");
    if !(style.bold && style.dim) {
        assert_eq!(cell.bold(), style.bold, "bold at {at}");
        assert_eq!(cell.dim(), style.dim, "dim at {at}");
    }
    assert_eq!(cell.italic(), style.italic, "italic at {at}");
    assert_eq!(cell.underline(), style.underline, "underline at {at}");
    assert_eq!(cell.inverse(), style.reverse, "reverse at {at}");
}
