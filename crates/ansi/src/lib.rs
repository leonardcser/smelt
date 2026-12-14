//! ANSI SGR parser for transcript-style terminal output.
//!
//! Only SGR (Select Graphic Rendition) sequences are interpreted. Cursor
//! movement, screen clearing, charset designations, OSC titles, device control
//! strings, and every other escape sequence are dropped whole because they are
//! meaningless in a captured transcript. This is not a terminal emulator; it
//! maps ANSI style escapes onto Smelt's native [`Style`] values.

use smelt_style::style::{Color, Style};

/// One contiguous run of plain text with a resolved Smelt style.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnsiSpan {
    pub text: String,
    pub style: Style,
}

/// ANSI style state at a resumable logical-line boundary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnsiState {
    style: Style,
}

/// Parse `text` into styled spans, stripping all non-SGR ANSI escapes and
/// control characters except tab.
pub fn parse_ansi(text: &str) -> Vec<AnsiSpan> {
    let mut state = AnsiState::default();
    parse_ansi_with_state(text, &mut state)
}

/// Parse one complete logical line, preserving SGR state for the next line.
pub fn parse_ansi_with_state(text: &str, state: &mut AnsiState) -> Vec<AnsiSpan> {
    let mut parser = Parser {
        style: state.style,
        ..Parser::default()
    };
    parser.parse(text, false, |_| {});
    state.style = parser.style;
    parser.finish()
}

/// Advance only the resumable SGR state without constructing rendered spans.
///
/// This is the indexing path for completed transcript lines. It deliberately
/// ignores text and non-SGR control sequences, matching [`parse_ansi_with_state`]
/// while performing no allocation.
pub fn advance_ansi_state(text: &str, state: &mut AnsiState) {
    let mut offset = 0usize;
    while let Some(relative) = text.as_bytes()[offset..].iter().position(|&b| b == ESC) {
        let escape = scan_escape(&text[offset + relative..]);
        if let Some(params) = escape.sgr {
            state.style = apply_sgr(params, state.style);
        }
        offset += relative + escape.len;
    }
}

/// Parse newline-delimited ANSI transcript text into styled lines.
///
/// SGR state is preserved across line breaks, matching terminal transcripts
/// where a style can start on one row and continue on the next. Explicit
/// trailing line breaks produce trailing empty lines; callers that want trimmed
/// display output should trim input before parsing.
pub fn parse_ansi_lines(text: &str) -> Vec<Vec<AnsiSpan>> {
    if text.is_empty() {
        return Vec::new();
    }

    let mut parser = Parser::default();
    let mut lines = Vec::new();
    parser.parse(text, true, |parser| lines.push(parser.take_line()));
    lines.push(parser.finish());
    lines
}

#[derive(Default)]
struct Parser {
    spans: Vec<AnsiSpan>,
    current: String,
    style: Style,
}

impl Parser {
    fn parse(&mut self, text: &str, crlf_is_newline: bool, mut newline: impl FnMut(&mut Self)) {
        let mut rest = text;
        while let Some(ch) = rest.chars().next() {
            if ch == '\x1b' {
                let escape = scan_escape(rest);
                if let Some(params) = escape.sgr {
                    self.flush_current();
                    self.style = apply_sgr(params, self.style);
                }
                rest = &rest[escape.len..];
                continue;
            }
            rest = &rest[ch.len_utf8()..];
            match ch {
                '\n' => newline(self),
                '\r' if crlf_is_newline && rest.starts_with('\n') => {
                    rest = &rest[1..];
                    newline(self);
                }
                '\r' => {
                    self.current.clear();
                    self.spans.clear();
                }
                '\x08' => self.backspace(),
                ch if ch == '\t' || !ch.is_control() => self.current.push(ch),
                _ => {}
            }
        }
    }

    fn finish(mut self) -> Vec<AnsiSpan> {
        self.flush_current();
        self.spans
    }

    fn take_line(&mut self) -> Vec<AnsiSpan> {
        self.flush_current();
        std::mem::take(&mut self.spans)
    }

    fn flush_current(&mut self) {
        if self.current.is_empty() {
            return;
        }
        if let Some(last) = self.spans.last_mut() {
            if last.style == self.style {
                last.text.push_str(&self.current);
                self.current.clear();
                return;
            }
        }
        self.spans.push(AnsiSpan {
            text: std::mem::take(&mut self.current),
            style: self.style,
        });
    }

    fn backspace(&mut self) {
        if self.current.pop().is_some() {
            return;
        }
        if let Some(last) = self.spans.last_mut() {
            last.text.pop();
            if last.text.is_empty() {
                self.spans.pop();
            }
        }
    }
}

const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const ESC: u8 = 0x1b;

/// The escape sequence at the start of a text that begins with ESC.
struct Escape<'a> {
    /// Bytes the sequence spans, ESC included.
    len: usize,
    /// The parameters of a `CSI ... m` that selects graphic rendition.
    sgr: Option<&'a str>,
}

/// Measure the escape sequence `text` starts with, following the ECMA-48
/// structure: a control sequence (CSI) runs through its final byte, a control
/// string (OSC, DCS, SOS, PM, APC) through ST, or BEL for OSC as xterm allows,
/// and any other escape through its intermediate bytes and final byte. A byte
/// that cannot continue a sequence ends it unconsumed, as ESC, CAN and SUB
/// end a control string, so a malformed escape never swallows text. A line
/// feed ends every sequence, so each transcript line parses the same on its
/// own as inside the whole text.
fn scan_escape(text: &str) -> Escape<'_> {
    let bytes = text.as_bytes();
    debug_assert_eq!(bytes.first(), Some(&ESC));
    let at = |index: usize| bytes.get(index).copied();
    let other = |len: usize| Escape { len, sgr: None };
    match at(1) {
        Some(b'[') => {
            let mut end = 2;
            while let Some(byte) = at(end) {
                match byte {
                    0x20..=0x3f => end += 1,
                    0x40..=0x7e => {
                        let params = &text[2..end];
                        let sgr = (byte == b'm'
                            && params
                                .bytes()
                                .all(|b| b.is_ascii_digit() || b == b';' || b == b':'))
                        .then_some(params);
                        return Escape { len: end + 1, sgr };
                    }
                    _ => break,
                }
            }
            other(end)
        }
        Some(kind @ (b']' | b'P' | b'X' | b'^' | b'_')) => {
            let mut end = 2;
            while let Some(byte) = at(end) {
                match byte {
                    BEL if kind == b']' => return other(end + 1),
                    ESC if at(end + 1) == Some(b'\\') => return other(end + 2),
                    ESC | b'\n' | CAN | SUB => break,
                    _ => end += 1,
                }
            }
            other(end)
        }
        Some(0x20..=0x2f) => {
            let mut end = 2;
            while let Some(0x20..=0x2f) = at(end) {
                end += 1;
            }
            if let Some(0x30..=0x7e) = at(end) {
                end += 1;
            }
            other(end)
        }
        Some(0x30..=0x7e) => other(2),
        _ => other(1),
    }
}

/// Apply SGR parameters: `;` separates parameters and `:` separates the
/// subparameters of one, as in `4:3` or `38:2::255:128:0`.
fn apply_sgr(params: &str, mut style: Style) -> Style {
    if params.is_empty() {
        return Style::default();
    }
    let mut groups = params.split(';');
    while let Some(group) = groups.next() {
        let mut subparams = group.split(':').map(sgr_number);
        match subparams.next().flatten().unwrap_or(0) {
            0 => style = Style::default(),
            1 => style.bold = true,
            2 => style.dim = true,
            3 => style.italic = true,
            4 => style.underline = subparams.next().is_none_or(|mode| mode.unwrap_or(0) != 0),
            7 => style.reverse = true,
            9 => style.crossedout = true,
            21 => style.underline = true,
            22 => {
                style.bold = false;
                style.dim = false;
            }
            23 => style.italic = false,
            24 => style.underline = false,
            27 => style.reverse = false,
            29 => style.crossedout = false,
            30 => style.fg = Some(Color::Black),
            31 => style.fg = Some(Color::DarkRed),
            32 => style.fg = Some(Color::DarkGreen),
            33 => style.fg = Some(Color::DarkYellow),
            34 => style.fg = Some(Color::DarkBlue),
            35 => style.fg = Some(Color::DarkMagenta),
            36 => style.fg = Some(Color::DarkCyan),
            37 => style.fg = Some(Color::Grey),
            38 => style.fg = extended_color(subparams, &mut groups).or(style.fg),
            39 => style.fg = None,
            40 => style.bg = Some(Color::Black),
            41 => style.bg = Some(Color::DarkRed),
            42 => style.bg = Some(Color::DarkGreen),
            43 => style.bg = Some(Color::DarkYellow),
            44 => style.bg = Some(Color::DarkBlue),
            45 => style.bg = Some(Color::DarkMagenta),
            46 => style.bg = Some(Color::DarkCyan),
            47 => style.bg = Some(Color::Grey),
            48 => style.bg = extended_color(subparams, &mut groups).or(style.bg),
            49 => style.bg = None,
            90 => style.fg = Some(Color::DarkGrey),
            91 => style.fg = Some(Color::Red),
            92 => style.fg = Some(Color::Green),
            93 => style.fg = Some(Color::Yellow),
            94 => style.fg = Some(Color::Blue),
            95 => style.fg = Some(Color::Magenta),
            96 => style.fg = Some(Color::Cyan),
            97 => style.fg = Some(Color::White),
            100 => style.bg = Some(Color::DarkGrey),
            101 => style.bg = Some(Color::Red),
            102 => style.bg = Some(Color::Green),
            103 => style.bg = Some(Color::Yellow),
            104 => style.bg = Some(Color::Blue),
            105 => style.bg = Some(Color::Magenta),
            106 => style.bg = Some(Color::Cyan),
            107 => style.bg = Some(Color::White),
            _ => {}
        }
    }
    style
}

/// A parameter's value; `None` when it is empty. Values saturate like a
/// terminal's, so an overlong number is an unknown code rather than a reset.
fn sgr_number(token: &str) -> Option<u16> {
    (!token.is_empty()).then(|| {
        token.bytes().fold(0u16, |value, digit| {
            value
                .saturating_mul(10)
                .saturating_add(u16::from(digit - b'0'))
        })
    })
}

/// The color of a `38` or `48` parameter: from its own subparameters
/// (`38:5:n`, `38:2:r:g:b`, `38:2:space:r:g:b`), or else from the parameters
/// that follow it (`38;5;n`, `38;2;r;g;b`), which it then consumes.
fn extended_color<'a>(
    subparams: impl Iterator<Item = Option<u16>>,
    groups: &mut (impl Iterator<Item = &'a str> + Clone),
) -> Option<Color> {
    let own: Vec<Option<u16>> = subparams.collect();
    if !own.is_empty() {
        return match own.as_slice() {
            [Some(5), index] => Some(Color::AnsiValue(color_value(*index)?)),
            [Some(2), _, r, g, b] | [Some(2), r, g, b] => rgb(*r, *g, *b),
            _ => None,
        };
    }
    let mut following = groups.clone();
    let mut next = || following.next().map(sgr_number);
    let color = match next()? {
        Some(5) => Color::AnsiValue(color_value(next()?)?),
        Some(2) => rgb(next()?, next()?, next()?)?,
        _ => return None,
    };
    *groups = following;
    Some(color)
}

fn color_value(value: Option<u16>) -> Option<u8> {
    u8::try_from(value?).ok()
}

fn rgb(r: Option<u16>, g: Option<u16>, b: Option<u16>) -> Option<Color> {
    Some(Color::Rgb {
        r: color_value(r)?,
        g: color_value(g)?,
        b: color_value(b)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_empty() {
        assert!(parse_ansi("").is_empty());
    }

    #[test]
    fn parse_red_fg() {
        let spans = parse_ansi("a\x1b[31mb\x1b[0mc");
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].text, "a");
        assert_eq!(spans[0].style, Style::default());
        assert_eq!(spans[1].text, "b");
        assert_eq!(spans[1].style, Style::new().fg(Color::DarkRed));
        assert_eq!(spans[2].text, "c");
        assert_eq!(spans[2].style, Style::default());
    }

    #[test]
    fn resumable_state_preserves_sgr_across_lines() {
        let mut state = AnsiState::default();
        let first = parse_ansi_with_state("plain\x1b[31mred", &mut state);
        let second = parse_ansi_with_state("still red\x1b[0mplain", &mut state);

        assert_eq!(first.last().unwrap().style.fg, Some(Color::DarkRed));
        assert_eq!(second[0].style.fg, Some(Color::DarkRed));
        assert_eq!(second[1].style, Style::default());
    }

    #[test]
    fn state_only_scan_matches_render_parser_across_lines() {
        let lines = [
            "plain\x1b[1;31mbold red",
            "\x1b]0;ignored title\x07still red\x1b[38;5;208mindexed",
            "\x1b[48:2::10:20:30mtruecolor background",
            "\x1b[4:2munderline\x1b[0mplain",
            "\x1b[31mred\x1b(B\x1b[mplain\x1b[1m",
            "\x1bP\x1b[32mnot applied\x1b\\bold\x1b[>4;2m",
            "\x1b]8;;unterminated \x1b[33myellow",
            "\x1b[3\x1b[34mblue\x1b",
        ];
        let mut rendered = AnsiState::default();
        let mut indexed = AnsiState::default();

        for line in lines {
            parse_ansi_with_state(line, &mut rendered);
            advance_ansi_state(line, &mut indexed);
            assert_eq!(indexed, rendered, "state mismatch after {line:?}");
        }
    }

    #[test]
    fn parse_256_color() {
        let spans = parse_ansi("\x1b[38;5;208mhello");
        assert_eq!(spans[0].style.fg, Some(Color::AnsiValue(208)));
    }

    #[test]
    fn parse_truecolor() {
        let spans = parse_ansi("\x1b[38;2;255;128;0mhello");
        assert_eq!(
            spans[0].style.fg,
            Some(Color::Rgb {
                r: 255,
                g: 128,
                b: 0
            })
        );
    }

    #[test]
    fn parse_colon_truecolor() {
        let spans = parse_ansi("\x1b[38:2::255:128:0mhello");
        assert_eq!(
            spans[0].style.fg,
            Some(Color::Rgb {
                r: 255,
                g: 128,
                b: 0
            })
        );
    }

    #[test]
    fn parse_colon_256_color() {
        let spans = parse_ansi("\x1b[38:5:208mhello");
        assert_eq!(spans[0].style.fg, Some(Color::AnsiValue(208)));
    }

    #[test]
    fn parse_empty_sgr_params_as_reset() {
        let spans = parse_ansi("\x1b[31mred\x1b[;32mgreen");
        assert_eq!(spans[0].style.fg, Some(Color::DarkRed));
        assert_eq!(spans[1].style.fg, Some(Color::DarkGreen));
        assert!(!spans[1].style.bold);
    }

    #[test]
    fn parse_bold_and_dim() {
        let spans = parse_ansi("\x1b[1mbold\x1b[2mdim");
        assert!(spans[0].style.bold);
        assert!(spans[1].style.bold);
        assert!(spans[1].style.dim);
    }

    #[test]
    fn parse_resets_bold() {
        let spans = parse_ansi("\x1b[1ma\x1b[22mb");
        assert!(spans[0].style.bold);
        assert!(!spans[1].style.bold);
    }

    #[test]
    fn parse_reverse_and_reverse_off() {
        let spans = parse_ansi("\x1b[7ma\x1b[27mb");
        assert!(spans[0].style.reverse);
        assert!(!spans[1].style.reverse);
    }

    #[test]
    fn parse_colon_underline_style_without_dim() {
        let spans = parse_ansi("\x1b[4:2munder");
        assert!(spans[0].style.underline);
        assert!(!spans[0].style.dim);
    }

    #[test]
    fn parse_drops_cursor_sequences() {
        let spans = parse_ansi("a\x1b[1;1Hb");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].text, "ab");
    }

    #[test]
    fn parse_drops_osc() {
        let spans = parse_ansi("pre\x1b]0;title\x07post");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].text, "prepost");
    }

    #[test]
    fn parse_drops_charset_designations() {
        // `tput sgr0` emits `ESC ( B` before the reset.
        let spans = parse_ansi("\x1b[31mred\x1b(B\x1b[mplain\x1b#8\x1b%G");
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].text, "red");
        assert_eq!(spans[1].text, "plain");
        assert_eq!(spans[1].style, Style::default());
    }

    #[test]
    fn parse_drops_control_strings() {
        for text in [
            "a\x1bPq#0;2;0;0;0#0~~\x1b\\b",
            "a\x1b_Gi=1;OK\x1b\\b",
            "a\x1bXsos\x1b\\b",
            "a\x1b^pm\x1b\\b",
            "a\x1b]8;;https://example.com\x1b\\b",
        ] {
            assert_eq!(parse_ansi(text)[0].text, "ab", "{text:?}");
        }
    }

    #[test]
    fn bel_ends_only_osc() {
        assert_eq!(parse_ansi("a\x1b]0;t\x07b")[0].text, "ab");
        assert_eq!(parse_ansi("a\x1bPq\x07b\x1b\\c")[0].text, "ac");
        assert_eq!(parse_ansi("a\x1b_x\x07b\x18c")[0].text, "ac");
    }

    #[test]
    fn colon_subparameters_stay_with_their_parameter() {
        let spans = parse_ansi("\x1b[38:2:10:20:30;1;4:0;48:5:9mx");
        assert_eq!(
            spans[0].style,
            Style {
                fg: Some(Color::Rgb {
                    r: 10,
                    g: 20,
                    b: 30
                }),
                bg: Some(Color::AnsiValue(9)),
                bold: true,
                ..Style::default()
            }
        );
    }

    #[test]
    fn out_of_range_parameters_change_nothing() {
        let spans = parse_ansi("\x1b[1;31m\x1b[99999;38;5;300mx");
        assert_eq!(spans[0].style, Style::new().fg(Color::DarkRed).bold());
    }

    #[test]
    fn escape_ends_a_control_string_and_starts_the_next_sequence() {
        let spans = parse_ansi("a\x1b]0;title\x1b[31mb");
        assert_eq!(spans[0].text, "a");
        assert_eq!(spans[1].text, "b");
        assert_eq!(spans[1].style.fg, Some(Color::DarkRed));
    }

    #[test]
    fn malformed_escapes_keep_the_text_after_them() {
        let spans = parse_ansi("\x1b中\x1b\x1b[1mbold\x1b[3\u{e9}");
        assert_eq!(spans[0].text, "中");
        assert_eq!(spans[1].text, "bold\u{e9}");
        assert!(spans[1].style.bold);
    }

    #[test]
    fn line_feed_ends_an_unterminated_sequence() {
        let lines = parse_ansi_lines("a\x1b]0;title\nb\x1b[31\nc");
        let text: Vec<_> = lines
            .iter()
            .map(|spans| spans.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect();
        assert_eq!(text, ["a", "b", "c"]);
    }

    #[test]
    fn private_csi_m_is_not_sgr() {
        // xterm's modifyOtherKeys request, `CSI > 4 ; 2 m`.
        let spans = parse_ansi("\x1b[31m\x1b[>4;2mred");
        assert_eq!(spans[0].style, Style::new().fg(Color::DarkRed));
    }

    #[test]
    fn parse_preserves_tab() {
        let spans = parse_ansi("a\tb");
        assert_eq!(spans[0].text, "a\tb");
    }

    #[test]
    fn parse_drops_control_chars() {
        let spans = parse_ansi("a\x00b\x01c");
        assert_eq!(spans[0].text, "abc");
    }

    #[test]
    fn parse_coalesces_same_style() {
        let spans = parse_ansi("a\x1b[31mb\x1b[31mc");
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].text, "a");
        assert_eq!(spans[1].text, "bc");
        assert_eq!(spans[1].style.fg, Some(Color::DarkRed));
    }

    #[test]
    fn parse_carriage_return_overwrites() {
        let spans = parse_ansi("abc\rdef");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].text, "def");
    }

    #[test]
    fn parse_carriage_return_with_ansi_colors() {
        let spans = parse_ansi("\x1b[31mabc\r\x1b[32mdef");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].text, "def");
        assert_eq!(spans[0].style.fg, Some(Color::DarkGreen));
    }

    #[test]
    fn parse_backspace_removes_char() {
        let spans = parse_ansi("abc\x08d");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].text, "abd");
    }

    #[test]
    fn parse_backspace_at_start_is_noop() {
        let spans = parse_ansi("\x08abc");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].text, "abc");
    }

    #[test]
    fn parse_lines_preserves_sgr_across_newlines() {
        let lines = parse_ansi_lines("\x1b[31mred\nstill red\x1b[0m");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0][0].text, "red");
        assert_eq!(lines[0][0].style.fg, Some(Color::DarkRed));
        assert_eq!(lines[1][0].text, "still red");
        assert_eq!(lines[1][0].style.fg, Some(Color::DarkRed));
    }

    #[test]
    fn parse_lines_preserves_trailing_empty_line() {
        let lines = parse_ansi_lines("one\n");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0][0].text, "one");
        assert!(lines[1].is_empty());
    }

    #[test]
    fn parse_lines_treats_crlf_as_newline() {
        let lines = parse_ansi_lines("one\r\ntwo");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0][0].text, "one");
        assert_eq!(lines[1][0].text, "two");
    }
}
