//! Recognize references in source text without resolving them against a workspace.
//! Opening a target is a separate operation in `actions`.

pub mod recent;

use super::selection::trim_sentence_punctuation;
use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use smelt_buffer::text::slice;
use std::ops::Range;

pub(super) fn trim_enclosing(text: &str) -> &str {
    let mut text = text.trim_start_matches(['(', '[', '{']);
    loop {
        let trimmed = trim_sentence_punctuation(text).trim_end_matches([']', '}']);
        if trimmed.len() == text.len() {
            return text;
        }
        text = trimmed;
    }
}

pub(super) fn assignment_value(text: &str) -> Option<&str> {
    let (_, value) = text.split_once('=')?;
    let value = trim_enclosing(value);
    (!value.is_empty()).then_some(value)
}

pub(super) fn strip_location_suffix(text: &str) -> (&str, Option<u32>, Option<u32>) {
    fn number(s: &str) -> Option<u32> {
        s.chars()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse().ok())
            .flatten()
    }
    fn location(s: &str) -> Option<u32> {
        if let Some((start, end)) = s.split_once('-') {
            number(end)?;
            number(start)
        } else {
            number(s)
        }
    }
    let Some((path, last)) = text
        .rsplit_once(':')
        .and_then(|(p, n)| Some((p, location(n)?)))
    else {
        return (text, None, None);
    };
    match path
        .rsplit_once(':')
        .and_then(|(p, n)| Some((p, number(n)?)))
    {
        Some((path, line)) => (path, Some(line), Some(last)),
        None => (path, Some(last), None),
    }
}

#[derive(PartialEq)]
pub(super) enum LinkKind {
    Http,
    Mailto,
    Email,
}

pub(super) fn link_kind(text: &str) -> Option<LinkKind> {
    if let Some((scheme, rest)) = text.split_once(':') {
        if rest.starts_with("//")
            && (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        {
            return Some(LinkKind::Http);
        }
        if scheme.eq_ignore_ascii_case("mailto") {
            return Some(LinkKind::Mailto);
        }
    }
    let (local, domain) = text.split_once('@')?;
    (!local.is_empty()
        && !text.contains(char::is_whitespace)
        && !domain.contains([':', '/'])
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.ends_with('@'))
    .then_some(LinkKind::Email)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Path {
        path: String,
        line: Option<u32>,
        column: Option<u32>,
    },
    Url {
        host: String,
        has_query: bool,
        has_fragment: bool,
    },
    Email,
    /// A bare filename or domain; without context they are indistinguishable.
    Name,
    Code,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Path,
    Url,
    Email,
    Name,
    Code,
}

impl Target {
    pub fn kind(&self) -> Kind {
        match self {
            Self::Path { .. } => Kind::Path,
            Self::Url { .. } => Kind::Url,
            Self::Email => Kind::Email,
            Self::Name => Kind::Name,
            Self::Code => Kind::Code,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    pub text: String,
    pub range: Range<usize>,
    pub inline_code: bool,
    pub target: Target,
}

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-')
}

fn recognize(text: &str, code: bool) -> Option<Target> {
    match link_kind(text) {
        Some(LinkKind::Http) => {
            let url = url::Url::parse(text).ok()?;
            // Never expose credentials to reference consumers.
            if !url.username().is_empty() || url.password().is_some() {
                return None;
            }
            return Some(Target::Url {
                host: url.host_str()?.to_owned(),
                has_query: url.query().is_some(),
                has_fragment: url.fragment().is_some(),
            });
        }
        Some(LinkKind::Email) => {
            let (local, domain) = text.split_once('@')?;
            return (local
                .chars()
                .all(|c| word_char(c) || matches!(c, '+' | '.'))
                && domain.chars().all(|c| word_char(c) || c == '.'))
            .then_some(Target::Email);
        }
        Some(LinkKind::Mailto) => return None,
        None => {}
    }
    let (path, line, column) = strip_location_suffix(text);
    let (path, line) = match path.rsplit_once("#L") {
        Some((p, n)) if line.is_none() => (p, Some(n.parse().ok()?)),
        _ => (path, line),
    };
    if !path
        .chars()
        .all(|c| word_char(c) || matches!(c, '.' | '/' | '~' | '+'))
    {
        return None;
    }
    let name = path.rsplit('/').next()?;
    let dotted = name.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty() && ext.starts_with(char::is_alphabetic) && ext.chars().all(word_char)
    });
    if path.contains('/') || (line.is_some() && dotted) {
        if path.is_empty()
            || path == "/"
            || path.contains("//")
            || (!code
                && !dotted
                && line.is_none()
                && !path.starts_with(['.', '~', '/'])
                && path.matches('/').count() < 2)
        {
            return None;
        }
        return Some(Target::Path {
            path: path.to_owned(),
            line,
            column,
        });
    }
    if dotted {
        return Some(Target::Name);
    }
    (code
        && text.starts_with(|c: char| c.is_alphabetic() || c == '_')
        && text.chars().all(word_char))
    .then_some(Target::Code)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    Plain,
    Markdown,
    /// A structured file argument, not a fragment of prose.
    Path,
}

/// Source byte ranges are half-open. For a reference-style Markdown link whose
/// destination lives elsewhere the range covers the link at its use site.
pub fn extract(source: &str, format: Format, limit: usize) -> Vec<Reference> {
    let mut out = Vec::new();
    if limit == 0 {
        return out;
    }
    if format == Format::Path {
        if !source.is_empty() && !source.contains("://") && !source.contains(char::is_control) {
            out.push(Reference {
                text: source.to_owned(),
                range: 0..source.len(),
                inline_code: false,
                target: Target::Path {
                    path: source.to_owned(),
                    line: None,
                    column: None,
                },
            });
        }
        return out;
    }
    if format == Format::Plain {
        scan(source, 0, false, limit, &mut out);
        return out;
    }
    let mut link = false;
    for (event, range) in
        Parser::new_ext(source, super::markdown_ir::markdown_options()).into_offset_iter()
    {
        let raw = slice(source, range.clone());
        match event {
            Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                link = true;
                let dest = dest_url.strip_prefix("mailto:").unwrap_or(&dest_url);
                if let Some(target) = recognize(dest, false) {
                    let span = raw
                        .rfind(dest)
                        .map(|i| range.start + i..range.start + i + dest.len())
                        .unwrap_or(range);
                    out.push(Reference {
                        text: dest.to_owned(),
                        range: span,
                        inline_code: false,
                        target,
                    });
                }
            }
            Event::End(TagEnd::Link | TagEnd::Image) => link = false,
            Event::Text(_) if !link => scan(raw, range.start, false, limit, &mut out),
            Event::Code(_) => {
                let code = raw.trim_matches('`');
                scan(
                    code,
                    range.start + raw.len() - raw.trim_start_matches('`').len(),
                    true,
                    limit,
                    &mut out,
                );
            }
            _ => {}
        }
        if out.len() >= limit {
            break;
        }
    }
    out
}

fn scan(text: &str, base: usize, code: bool, limit: usize, out: &mut Vec<Reference>) {
    let separator = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>');
    let mut offset = 0;
    for part in text.split_inclusive(separator) {
        let start = base + offset;
        offset += part.len();
        let token = part.trim_end_matches(separator);
        if token.is_empty() || (!code && !token.contains(['.', '/', '@', ':'])) {
            continue;
        }
        let mut text = trim_enclosing(token);
        if let Some((key, _)) = text.split_once('=') {
            if key.chars().all(word_char) {
                text = assignment_value(text).unwrap_or_default();
            }
        }
        if let Some(target) = recognize(text, code) {
            let start = start + token.rfind(text).expect("token contains its value");
            out.push(Reference {
                text: text.to_owned(),
                range: start..start + text.len(),
                inline_code: code,
                target,
            });
            if out.len() >= limit {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_preserve_source_offsets_and_unresolved_locations() {
        let text = "α `(missing/café.rs:42:3)` [docs](https://example.org/guide) ``readConfig`` dev@example.org";
        let refs = extract(text, Format::Markdown, 10);
        assert_eq!(refs.len(), 4, "{refs:?}");
        for r in &refs {
            assert_eq!(slice(text, r.range.clone()), r.text);
        }
        assert_eq!(
            refs[0].target,
            Target::Path {
                path: "missing/café.rs".into(),
                line: Some(42),
                column: Some(3)
            }
        );
        assert!(refs[0].inline_code);
        assert_eq!(
            refs[1].target,
            Target::Url {
                host: "example.org".into(),
                has_query: false,
                has_fragment: false,
            }
        );
        assert_eq!(refs[2].target, Target::Code);
        assert_eq!(refs[3].target, Target::Email);
    }

    #[test]
    fn plain_references_handle_flags_without_extracting_url_parameters() {
        let text = "--path=src/lib.rs:12-18 https://example.org/?next=private/test.rs 12:34";
        let refs = extract(text, Format::Plain, 10);
        assert_eq!(refs.len(), 2);
        assert_eq!(slice(text, refs[0].range.clone()), "src/lib.rs:12-18");
        assert!(matches!(
            refs[1].target,
            Target::Url {
                has_query: true,
                ..
            }
        ));
    }

    #[test]
    fn references_preserve_links_but_skip_credentials() {
        let text = "```\n`notCode` src/main.rs:7-9\n```\n\n[link](https://a:b@private.test/) https://example.org/path?q=1 https://example.org/#x `validName`";
        let refs = extract(text, Format::Markdown, 10);
        assert_eq!(
            refs.iter().map(|r| r.text.as_str()).collect::<Vec<_>>(),
            [
                "src/main.rs:7-9",
                "https://example.org/path?q=1",
                "https://example.org/#x",
                "validName"
            ]
        );
        assert_eq!(extract(text, Format::Markdown, 1), refs[..1]);
        assert!(extract("`validName`", Format::Plain, 5).is_empty());
    }
}
