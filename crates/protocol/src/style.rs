//! Styled-text payloads carried between the engine, the TUI, and Lua.
//!
//! `StyledLines` is the canonical representation for "rich text the user
//! sees" - tool summary headers, transcript layout runs, anywhere a tool
//! wants to attach color/syntax/emphasis. The shape matches Lua
//! `smelt.Span` lists: a list of lines, each a list of styled spans.

use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

fn is_true(v: &bool) -> bool {
    *v
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// A text style that names theme groups instead of resolved colors, so it
/// follows theme changes. Mirrors Lua `smelt.Style`: `hl_group` is the base
/// group; `fg`/`bg` name groups whose fg/bg axis is extracted; the flags
/// stack on top.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanStyle {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hl_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub bold: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub dim: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub italic: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub underline: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub crossedout: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub reverse: bool,
}

impl SpanStyle {
    /// A style that only names a theme group.
    pub fn group(name: impl Into<String>) -> Self {
        Self {
            hl_group: Some(name.into()),
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn dynamic_retained_bytes(&self) -> usize {
        [&self.hl_group, &self.fg, &self.bg]
            .into_iter()
            .map(|name| name.as_ref().map_or(0, String::capacity))
            .sum()
    }
}

/// One styled run of characters. `text` is the only required field.
///
/// `syntax` highlights `text` as a line of that language and overrides
/// per-character fg; `style` flags stack on top. `selectable = false` marks
/// chrome text that renders but is omitted from selection/copy.
/// `title_suffix = true` marks summary metadata that renders after the live
/// tool timer rather than as part of the primary title. `image` marks the
/// label of an image in a user message, by its index in the message's labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledSpan {
    pub text: String,
    pub syntax: Option<String>,
    pub style: SpanStyle,
    pub selectable: bool,
    pub title_suffix: bool,
    pub image: Option<usize>,
}

impl StyledSpan {
    pub fn dynamic_retained_bytes(&self) -> usize {
        self.text
            .capacity()
            .saturating_add(self.syntax.as_ref().map_or(0, String::capacity))
            .saturating_add(self.style.dynamic_retained_bytes())
    }

    pub fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(self.dynamic_retained_bytes())
    }
}

impl Default for StyledSpan {
    fn default() -> Self {
        Self {
            text: String::new(),
            syntax: None,
            style: SpanStyle::default(),
            selectable: true,
            title_suffix: false,
            image: None,
        }
    }
}

/// Wire and session form of [`StyledSpan`]: style fields sit flat beside the
/// text, with the base group under `hl`.
#[derive(Serialize)]
struct StyledSpanRef<'a> {
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    syntax: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hl: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fg: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bg: Option<&'a str>,
    #[serde(skip_serializing_if = "is_false")]
    dim: bool,
    #[serde(skip_serializing_if = "is_false")]
    bold: bool,
    #[serde(skip_serializing_if = "is_false")]
    italic: bool,
    #[serde(skip_serializing_if = "is_false")]
    underline: bool,
    #[serde(skip_serializing_if = "is_false")]
    crossedout: bool,
    #[serde(skip_serializing_if = "is_false")]
    reverse: bool,
    #[serde(skip_serializing_if = "is_true")]
    selectable: bool,
    #[serde(skip_serializing_if = "is_false")]
    title_suffix: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<usize>,
}

#[derive(Deserialize)]
struct StyledSpanOwned {
    text: String,
    #[serde(default)]
    syntax: Option<String>,
    #[serde(default)]
    hl: Option<String>,
    #[serde(default)]
    fg: Option<String>,
    #[serde(default)]
    bg: Option<String>,
    #[serde(default)]
    dim: bool,
    #[serde(default)]
    bold: bool,
    #[serde(default)]
    italic: bool,
    #[serde(default)]
    underline: bool,
    #[serde(default)]
    crossedout: bool,
    #[serde(default)]
    reverse: bool,
    #[serde(default = "default_true")]
    selectable: bool,
    #[serde(default)]
    title_suffix: bool,
    #[serde(default)]
    image: Option<usize>,
}

impl Serialize for StyledSpan {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let style = &self.style;
        StyledSpanRef {
            text: &self.text,
            syntax: self.syntax.as_deref(),
            hl: style.hl_group.as_deref(),
            fg: style.fg.as_deref(),
            bg: style.bg.as_deref(),
            dim: style.dim,
            bold: style.bold,
            italic: style.italic,
            underline: style.underline,
            crossedout: style.crossedout,
            reverse: style.reverse,
            selectable: self.selectable,
            title_suffix: self.title_suffix,
            image: self.image,
        }
        .serialize(s)
    }
}

impl<'de> Deserialize<'de> for StyledSpan {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let span = StyledSpanOwned::deserialize(d)?;
        Ok(Self {
            text: span.text,
            syntax: span.syntax,
            style: SpanStyle {
                hl_group: span.hl,
                fg: span.fg,
                bg: span.bg,
                bold: span.bold,
                dim: span.dim,
                italic: span.italic,
                underline: span.underline,
                crossedout: span.crossedout,
                reverse: span.reverse,
            },
            selectable: span.selectable,
            title_suffix: span.title_suffix,
            image: span.image,
        })
    }
}

/// A multi-line styled payload. Each inner `Vec<StyledSpan>` is one
/// rendered row; an empty inner vec emits a blank line.
///
/// Serializes as a 2D array. Deserialization additionally accepts a
/// plain string (treated as one or more lines, each a single
/// unstyled span) for compatibility with older session JSON and for
/// Lua tools that return a plain `string` from `summary(args)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StyledLines(pub Vec<Vec<StyledSpan>>);

impl StyledLines {
    /// Empty payload - no lines.
    pub fn empty() -> Self {
        Self(Vec::new())
    }

    /// Wrap a plain string: each `\n`-separated line becomes a single
    /// unstyled span. An empty input yields no lines.
    pub fn from_plain(text: impl Into<String>) -> Self {
        let text = text.into();
        if text.is_empty() {
            return Self::empty();
        }
        Self(
            text.split('\n')
                .map(|l| {
                    vec![StyledSpan {
                        text: l.to_string(),
                        ..Default::default()
                    }]
                })
                .collect(),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
            || self
                .0
                .iter()
                .all(|line| line.iter().all(|s| s.text.is_empty()))
    }

    /// Flatten to plain text, joining lines with `\n`. Drops all styling.
    pub fn as_plain_text(&self) -> String {
        let mut out = String::new();
        for (i, line) in self.0.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            for span in line {
                out.push_str(&span.text);
            }
        }
        out
    }

    /// Plain text of the title, without `title_suffix` metadata such as a
    /// timeout, joining lines with `\n`.
    pub fn title_text(&self) -> String {
        let mut out = String::new();
        for (i, line) in self.0.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            for span in line.iter().filter(|span| !span.title_suffix) {
                out.push_str(&span.text);
            }
        }
        out
    }

    /// Lines of the title, without trailing blank ones.
    pub fn title_line_count(&self) -> usize {
        self.0
            .iter()
            .rposition(|line| {
                line.iter()
                    .filter(|span| !span.title_suffix)
                    .any(|span| span.text.chars().any(|c| !c.is_ascii_whitespace()))
            })
            .map_or(0, |last| last + 1)
    }

    pub fn dynamic_retained_bytes(&self) -> usize {
        self.0
            .capacity()
            .saturating_mul(std::mem::size_of::<Vec<StyledSpan>>())
            .saturating_add(
                self.0
                    .iter()
                    .map(|line| {
                        line.capacity()
                            .saturating_mul(std::mem::size_of::<StyledSpan>())
                            .saturating_add(
                                line.iter()
                                    .map(StyledSpan::dynamic_retained_bytes)
                                    .sum::<usize>(),
                            )
                    })
                    .sum::<usize>(),
            )
    }

    pub fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(self.dynamic_retained_bytes())
    }
}

impl From<String> for StyledLines {
    fn from(s: String) -> Self {
        Self::from_plain(s)
    }
}

impl From<&str> for StyledLines {
    fn from(s: &str) -> Self {
        Self::from_plain(s)
    }
}

impl Serialize for StyledLines {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(s)
    }
}

impl<'de> Deserialize<'de> for StyledLines {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        if !d.is_human_readable() {
            return Vec::<Vec<StyledSpan>>::deserialize(d).map(StyledLines);
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Form {
            Plain(String),
            Lines(Vec<Vec<StyledSpan>>),
        }
        match Form::deserialize(d)? {
            Form::Plain(s) => Ok(StyledLines::from_plain(s)),
            Form::Lines(v) => Ok(StyledLines(v)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_plain_splits_on_newlines() {
        let s = StyledLines::from_plain("a\nb");
        assert_eq!(s.0.len(), 2);
        assert_eq!(s.0[0][0].text, "a");
        assert_eq!(s.0[1][0].text, "b");
    }

    #[test]
    fn empty_string_yields_no_lines() {
        let s = StyledLines::from_plain("");
        assert!(s.is_empty());
    }

    #[test]
    fn deserialize_accepts_lines_array() {
        let s: StyledLines = serde_json::from_str(r#"[[{"text":"ls","syntax":"bash"}]]"#).unwrap();
        assert_eq!(s.0.len(), 1);
        assert_eq!(s.0[0][0].text, "ls");
        assert_eq!(s.0[0][0].syntax.as_deref(), Some("bash"));
    }

    #[test]
    fn roundtrip_preserves_structure() {
        let s = StyledLines(vec![vec![StyledSpan {
            text: "ls".into(),
            syntax: Some("bash".into()),
            style: SpanStyle {
                hl_group: Some("Comment".into()),
                dim: true,
                ..SpanStyle::default()
            },
            ..Default::default()
        }]]);
        let j = serde_json::to_string(&s).unwrap();
        let back: StyledLines = serde_json::from_str(&j).unwrap();
        assert_eq!(s, back);
    }

    #[test]
    fn title_text_leaves_out_title_suffix_spans() {
        let s = StyledLines(vec![vec![
            StyledSpan {
                text: "cargo test".into(),
                ..Default::default()
            },
            StyledSpan {
                text: "(timeout: 2m 0s)".into(),
                title_suffix: true,
                ..Default::default()
            },
        ]]);
        assert_eq!(s.title_text(), "cargo test");
    }

    #[test]
    fn as_plain_text_joins_with_newlines() {
        let s = StyledLines(vec![
            vec![
                StyledSpan {
                    text: "a".into(),
                    ..Default::default()
                },
                StyledSpan {
                    text: "b".into(),
                    ..Default::default()
                },
            ],
            vec![StyledSpan {
                text: "c".into(),
                ..Default::default()
            }],
        ]);
        assert_eq!(s.as_plain_text(), "ab\nc");
    }
}
