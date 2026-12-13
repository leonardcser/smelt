//! HTML tokenizer: splits markup into text, start tags, end tags and CDATA
//! sections. Comments, doctypes and processing instructions are consumed
//! and dropped. Text and attribute values come back with character
//! references decoded. Every step moves forward, so input is read once.

use super::entities;
use smelt_text as text;

/// Attributes kept per tag; the rest are dropped.
const MAX_ATTRIBUTES: usize = 256;

#[derive(Debug, PartialEq)]
pub(super) enum Token {
    Text(String),
    StartTag(Tag),
    EndTag(String),
    Cdata(String),
}

#[derive(Debug, PartialEq)]
pub(super) struct Tag {
    /// ASCII-lowercased.
    pub(super) name: String,
    /// ASCII-lowercased names; the first of duplicate names wins.
    pub(super) attrs: Vec<(String, String)>,
    pub(super) self_closing: bool,
}

impl Tag {
    pub(super) fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            attrs: Vec::new(),
            self_closing: false,
        }
    }
}

/// How the content after a start tag is read, as chosen by the tree builder.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum RawText {
    /// Script-like content: no markup, no character references.
    Raw,
    /// `title` and `textarea`: no markup, character references decoded.
    Escapable,
    /// `plaintext`: everything up to the end of input is text.
    Plaintext,
}

pub(super) struct Tokenizer<'a> {
    src: &'a str,
    pos: usize,
    raw: Option<(String, RawText)>,
}

impl<'a> Tokenizer<'a> {
    pub(super) fn new(src: &'a str) -> Self {
        Self {
            src,
            pos: 0,
            raw: None,
        }
    }

    /// Read what follows as the content of `tag` until its end tag.
    pub(super) fn enter_raw_text(&mut self, tag: &str, kind: RawText) {
        self.raw = Some((tag.to_owned(), kind));
    }

    fn bytes(&self) -> &'a [u8] {
        self.src.as_bytes()
    }

    fn span(&self, start: usize, end: usize) -> &'a str {
        text::slice(self.src, start..end)
    }

    fn raw_text(&mut self, tag: &str, kind: RawText) -> Option<Token> {
        let start = self.pos;
        let end = match kind {
            RawText::Plaintext => self.src.len(),
            RawText::Raw | RawText::Escapable => self.find_end_tag(tag),
        };
        self.pos = end;
        let content = self.span(start, end);
        if content.is_empty() {
            return None;
        }
        Some(Token::Text(match kind {
            RawText::Escapable => entities::decode(content, false),
            RawText::Raw | RawText::Plaintext => content.to_owned(),
        }))
    }

    /// Offset of the `</tag` that closes raw text, or the end of input.
    fn find_end_tag(&self, tag: &str) -> usize {
        let bytes = self.bytes();
        let mut from = self.pos;
        while let Some(at) = find(bytes, from, b"</") {
            let name_end = at + 2 + tag.len();
            let name_matches = bytes
                .get(at + 2..name_end)
                .is_some_and(|name| name.eq_ignore_ascii_case(tag.as_bytes()));
            let delimited = bytes
                .get(name_end)
                .is_some_and(|b| is_space(*b) || *b == b'/' || *b == b'>');
            if name_matches && delimited {
                return at;
            }
            from = at + 2;
        }
        bytes.len()
    }

    /// Offset of the next `<` that opens markup, or the end of input. A `<`
    /// followed by anything else is plain text.
    fn next_markup(&self, from: usize) -> usize {
        let bytes = self.bytes();
        let mut from = from;
        while let Some(at) = find(bytes, from, b"<") {
            match bytes.get(at + 1) {
                Some(b) if b.is_ascii_alphabetic() || *b == b'!' || *b == b'?' => return at,
                Some(b'/') if at + 2 < bytes.len() => return at,
                _ => from = at + 1,
            }
        }
        bytes.len()
    }

    /// Consume the markup at `self.pos`, which `next_markup` vetted.
    fn markup(&mut self) -> Option<Token> {
        let bytes = self.bytes();
        let at = self.pos;
        match bytes.get(at + 1) {
            Some(b'!') => self.declaration(at + 2),
            Some(b'?') => {
                self.skip_past_gt(at + 2);
                None
            }
            Some(b'/') => match bytes.get(at + 2) {
                Some(b) if b.is_ascii_alphabetic() => self.tag(at + 2, true),
                Some(b'>') => {
                    self.pos = at + 3;
                    None
                }
                _ => {
                    self.skip_past_gt(at + 2);
                    None
                }
            },
            _ => self.tag(at + 1, false),
        }
    }

    /// `<!` constructs: comments, CDATA sections, doctypes and bogus comments.
    fn declaration(&mut self, start: usize) -> Option<Token> {
        let rest = self.bytes().get(start..).unwrap_or_default();
        if rest.starts_with(b"--") {
            self.comment(start + 2);
            return None;
        }
        if rest.starts_with(b"[CDATA[") {
            let content = start + 7;
            let end = find(self.bytes(), content, b"]]>");
            self.pos = end.map_or(self.src.len(), |end| end + 3);
            let end = end.unwrap_or(self.src.len());
            return Some(Token::Cdata(self.span(content, end).to_owned()));
        }
        self.skip_past_gt(start);
        None
    }

    fn comment(&mut self, start: usize) {
        let bytes = self.bytes();
        if bytes.get(start) == Some(&b'>') {
            self.pos = start + 1;
            return;
        }
        if bytes.get(start..start + 2) == Some(b"->") {
            self.pos = start + 2;
            return;
        }
        let mut from = start;
        while let Some(dashes) = find(bytes, from, b"--") {
            match bytes.get(dashes + 2) {
                Some(b'>') => {
                    self.pos = dashes + 3;
                    return;
                }
                Some(b'!') if bytes.get(dashes + 3) == Some(&b'>') => {
                    self.pos = dashes + 4;
                    return;
                }
                _ => from = dashes + 1,
            }
        }
        self.pos = bytes.len();
    }

    fn skip_past_gt(&mut self, from: usize) {
        self.pos = find(self.bytes(), from, b">").map_or(self.src.len(), |gt| gt + 1);
    }

    /// Read a tag whose name starts at `name_start`. A tag cut off by the
    /// end of input is dropped.
    fn tag(&mut self, name_start: usize, end: bool) -> Option<Token> {
        let bytes = self.bytes();
        let mut i = name_start;
        while bytes
            .get(i)
            .is_some_and(|b| !is_space(*b) && *b != b'/' && *b != b'>')
        {
            i += 1;
        }
        let name = self.span(name_start, i).to_ascii_lowercase();
        let mut attrs: Vec<(String, String)> = Vec::new();
        let mut self_closing = false;
        loop {
            match bytes.get(i) {
                None => {
                    self.pos = bytes.len();
                    return None;
                }
                Some(b'>') => {
                    i += 1;
                    break;
                }
                Some(b'/') if bytes.get(i + 1) == Some(&b'>') => {
                    self_closing = true;
                    i += 2;
                    break;
                }
                Some(b) if is_space(*b) || *b == b'/' => {
                    i += 1;
                    continue;
                }
                Some(_) => {}
            }

            // The first character of a name may be anything, even `=`.
            let attr_start = i;
            i += 1;
            while bytes
                .get(i)
                .is_some_and(|b| !is_space(*b) && !matches!(b, b'/' | b'>' | b'='))
            {
                i += 1;
            }
            let attr_name = self.span(attr_start, i).to_ascii_lowercase();
            i = skip_spaces(bytes, i);

            let mut value = String::new();
            if bytes.get(i) == Some(&b'=') {
                i = skip_spaces(bytes, i + 1);
                match bytes.get(i) {
                    Some(quote @ (b'"' | b'\'')) => {
                        let start = i + 1;
                        let Some(close) = find(bytes, start, &[*quote]) else {
                            self.pos = bytes.len();
                            return None;
                        };
                        value = entities::decode(self.span(start, close), true);
                        i = close + 1;
                    }
                    _ => {
                        let start = i;
                        while bytes.get(i).is_some_and(|b| !is_space(*b) && *b != b'>') {
                            i += 1;
                        }
                        value = entities::decode(self.span(start, i), true);
                    }
                }
            }
            if attrs.len() < MAX_ATTRIBUTES && !attrs.iter().any(|(n, _)| *n == attr_name) {
                attrs.push((attr_name, value));
            }
        }
        self.pos = i;
        Some(if end {
            Token::EndTag(name)
        } else {
            Token::StartTag(Tag {
                name,
                attrs,
                self_closing,
            })
        })
    }
}

impl Iterator for Tokenizer<'_> {
    type Item = Token;

    fn next(&mut self) -> Option<Token> {
        if let Some((tag, kind)) = self.raw.take() {
            if let Some(token) = self.raw_text(&tag, kind) {
                return Some(token);
            }
        }
        while self.pos < self.src.len() {
            let start = self.pos;
            let markup = self.next_markup(start);
            if markup > start {
                self.pos = markup;
                let text = entities::decode(self.span(start, markup), false);
                return Some(Token::Text(text));
            }
            if let Some(token) = self.markup() {
                return Some(token);
            }
        }
        None
    }
}

pub(super) fn is_space(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | b'\x0C' | b'\r' | b' ')
}

fn skip_spaces(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).is_some_and(|b| is_space(*b)) {
        i += 1;
    }
    i
}

/// Offset of the first `needle` at or after `from`.
fn find(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    bytes
        .get(from..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| from + offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(src: &str) -> Vec<Token> {
        Tokenizer::new(src).collect()
    }

    fn start(name: &str, attrs: &[(&str, &str)]) -> Token {
        Token::StartTag(Tag {
            name: name.into(),
            attrs: attrs
                .iter()
                .map(|(n, v)| ((*n).into(), (*v).into()))
                .collect(),
            self_closing: false,
        })
    }

    fn text(s: &str) -> Token {
        Token::Text(s.into())
    }

    #[test]
    fn reads_tags_and_text() {
        assert_eq!(
            tokens("<P>a<BR/>b</p >"),
            vec![
                start("p", &[]),
                text("a"),
                Token::StartTag(Tag {
                    name: "br".into(),
                    attrs: vec![],
                    self_closing: true
                }),
                text("b"),
                Token::EndTag("p".into()),
            ]
        );
    }

    #[test]
    fn reads_every_attribute_syntax() {
        assert_eq!(
            tokens(r#"<a HREF="x>y" title='it"s' data-n=1 hidden x = "spaced" href="dup">"#),
            vec![start(
                "a",
                &[
                    ("href", "x>y"),
                    ("title", "it\"s"),
                    ("data-n", "1"),
                    ("hidden", ""),
                    ("x", "spaced"),
                ]
            )]
        );
    }

    #[test]
    fn unquoted_values_keep_slashes_and_decode_references() {
        assert_eq!(
            tokens("<a href=/p/?a=1&amp;b=2&copy=3/>"),
            vec![start("a", &[("href", "/p/?a=1&b=2&copy=3/")])]
        );
    }

    #[test]
    fn stray_slashes_and_equals_become_attribute_names() {
        assert_eq!(tokens("<a/b =c>"), vec![start("a", &[("b", "c")])]);
        assert_eq!(tokens("<a =x>"), vec![start("a", &[("=x", "")])]);
    }

    #[test]
    fn drops_comments_doctypes_and_processing_instructions() {
        assert_eq!(
            tokens("<!DOCTYPE html>a<!-- <b> -- -->b<!---->c<!-->d<?xml x?>e<!x>f</ 1>g</>h"),
            vec![
                text("a"),
                text("b"),
                text("c"),
                text("d"),
                text("e"),
                text("f"),
                text("g"),
                text("h")
            ]
        );
        assert_eq!(tokens("a<!-- open"), vec![text("a")]);
        assert_eq!(tokens("a<!--x--!>b"), vec![text("a"), text("b")]);
    }

    #[test]
    fn keeps_lone_angle_brackets_as_text() {
        assert_eq!(tokens("a < b <3 c<"), vec![text("a < b <3 c<")]);
        assert_eq!(tokens("x</"), vec![text("x</")]);
    }

    #[test]
    fn reads_cdata_sections() {
        assert_eq!(
            tokens("<![CDATA[a<b>&amp;]]>c"),
            vec![Token::Cdata("a<b>&amp;".into()), text("c")]
        );
    }

    #[test]
    fn drops_tags_cut_off_by_end_of_input() {
        assert_eq!(tokens("a<div class=\"x"), vec![text("a")]);
        assert_eq!(tokens("a<div"), vec![text("a")]);
    }

    #[test]
    fn raw_text_runs_to_the_matching_end_tag() {
        let mut tokenizer = Tokenizer::new("<script>if (a</b) x='</div>'</SCRIPT >z");
        assert_eq!(tokenizer.next(), Some(start("script", &[])));
        tokenizer.enter_raw_text("script", RawText::Raw);
        assert_eq!(tokenizer.next(), Some(text("if (a</b) x='</div>'")));
        assert_eq!(tokenizer.next(), Some(Token::EndTag("script".into())));
        assert_eq!(tokenizer.next(), Some(text("z")));
    }

    #[test]
    fn escapable_raw_text_decodes_references() {
        let mut tokenizer = Tokenizer::new("<title>a &amp; <b></title>");
        tokenizer.next();
        tokenizer.enter_raw_text("title", RawText::Escapable);
        assert_eq!(tokenizer.next(), Some(text("a & <b>")));
    }

    #[test]
    fn plaintext_swallows_the_rest() {
        let mut tokenizer = Tokenizer::new("<plaintext>a</plaintext><b>");
        tokenizer.next();
        tokenizer.enter_raw_text("plaintext", RawText::Plaintext);
        assert_eq!(tokenizer.next(), Some(text("a</plaintext><b>")));
        assert_eq!(tokenizer.next(), None);
    }

    #[test]
    fn keeps_multibyte_text_intact() {
        assert_eq!(
            tokens("<p title=\"é漢\">日本<語</p>"),
            vec![
                start("p", &[("title", "é漢")]),
                text("日本<語"),
                Token::EndTag("p".into())
            ]
        );
    }
}
