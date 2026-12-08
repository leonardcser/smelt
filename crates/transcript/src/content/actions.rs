//! What opens when a span or a word of text is activated: URLs, email
//! addresses and existing files, with optional `:line:col` locations.

use crate::buffer::SpanAction;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileReference {
    pub path: PathBuf,
    pub line: Option<u32>,
    pub col: Option<u32>,
}

pub(crate) fn inline_file_reference(text: &str, base_dir: Option<&Path>) -> Option<FileReference> {
    if smelt_buffer::text::trim_whitespace(text) != text || text.contains("://") {
        return None;
    }
    file_reference(text, base_dir)
}

/// The action that opens a URL, email address or existing file named by
/// plain `text`, such as a word under the cursor. Drops enclosing brackets
/// and trailing punctuation first, and tries the value of a `key=value`
/// word when the whole word names nothing.
pub fn text_action(text: &str, base_dir: Option<&Path>) -> Option<SpanAction> {
    let text = trim_enclosing(text);
    if text.is_empty() {
        return None;
    }
    action_for_destination(text, base_dir).or_else(|| {
        let (_, value) = text.split_once('=')?;
        let value = trim_enclosing(value);
        (!value.is_empty())
            .then(|| action_for_destination(value, base_dir))
            .flatten()
    })
}

fn trim_enclosing(text: &str) -> &str {
    let mut text = text.trim_start_matches(['(', '[', '{']);
    loop {
        let trimmed =
            crate::content::selection::trim_sentence_punctuation(text).trim_end_matches([']', '}']);
        if trimmed.len() == text.len() {
            return text;
        }
        text = trimmed;
    }
}

pub(crate) fn action_for_destination(text: &str, base_dir: Option<&Path>) -> Option<SpanAction> {
    if let Some(url) = url_action(text) {
        return Some(url);
    }
    if let Some(file) = file_url_reference(text) {
        return Some(SpanAction::OpenFile {
            path: file.path,
            line: file.line,
            col: file.col,
        });
    }
    file_reference(text, base_dir).map(|file| SpanAction::OpenFile {
        path: file.path,
        line: file.line,
        col: file.col,
    })
}

pub(crate) fn url_action(text: &str) -> Option<SpanAction> {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
    {
        return Some(SpanAction::OpenUrl(text.to_string()));
    }
    email_url(text).map(SpanAction::OpenUrl)
}

fn file_reference(text: &str, base_dir: Option<&Path>) -> Option<FileReference> {
    let candidate = crate::content::selection::trim_sentence_punctuation(text);
    let (path_text, line, col) = strip_location_suffix(candidate);
    if path_text.is_empty() {
        return None;
    }
    let path = Path::new(path_text);
    if path.is_absolute() {
        return path.is_file().then(|| FileReference {
            path: path.to_path_buf(),
            line,
            col,
        });
    }
    let cwd = base_dir?;
    for base in cwd.ancestors() {
        let absolute = base.join(path);
        if absolute.is_file() {
            return Some(FileReference {
                path: absolute,
                line,
                col,
            });
        }
    }
    None
}

fn file_url_reference(text: &str) -> Option<FileReference> {
    let (url_text, line, col) = strip_location_suffix(text);
    let url = url::Url::parse(url_text).ok()?;
    if url.scheme() != "file" {
        return None;
    }
    let path = url.to_file_path().ok()?;
    path.is_file().then_some(FileReference { path, line, col })
}

fn strip_location_suffix(text: &str) -> (&str, Option<u32>, Option<u32>) {
    let Some((path, last_text)) = text.rsplit_once(':') else {
        return (text, None, None);
    };
    let Some(last) = parse_location_number_or_range_start(last_text) else {
        return (text, None, None);
    };
    if let Some((path, line_text)) = path.rsplit_once(':') {
        if let Some(line) = parse_location_number(line_text) {
            return (path, Some(line), Some(last));
        }
    }
    (path, Some(last), None)
}

fn parse_location_number_or_range_start(text: &str) -> Option<u32> {
    let Some((line, end)) = text.split_once('-') else {
        return parse_location_number(text);
    };
    parse_location_number(end)?;
    parse_location_number(line)
}

fn parse_location_number(text: &str) -> Option<u32> {
    (!text.is_empty() && text.chars().all(|c| c.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

fn email_url(text: &str) -> Option<String> {
    if text.contains(char::is_whitespace) || text.starts_with('@') || text.ends_with('@') {
        return None;
    }
    let (local, domain) = text.split_once('@')?;
    if local.is_empty()
        || domain.is_empty()
        || domain.contains([':', '/'])
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
    {
        return None;
    }
    Some(format!("mailto:{text}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_for_destination_recognizes_url_email_and_mailto() {
        let options = None;
        assert_eq!(
            action_for_destination("https://example.test", options),
            Some(SpanAction::OpenUrl("https://example.test".into()))
        );
        assert_eq!(
            action_for_destination("dev@example.test", options),
            Some(SpanAction::OpenUrl("mailto:dev@example.test".into()))
        );
        assert_eq!(
            action_for_destination("mailto:dev@example.test", options),
            Some(SpanAction::OpenUrl("mailto:dev@example.test".into()))
        );
    }

    #[test]
    fn action_for_destination_resolves_relative_file_locations() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        let file = dir.path().join("src/lib.rs");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let options = Some(nested.as_path());

        assert_eq!(
            action_for_destination("src/lib.rs:12:3", options),
            Some(SpanAction::OpenFile {
                path: file,
                line: Some(12),
                col: Some(3),
            })
        );
    }

    #[test]
    fn action_for_destination_resolves_relative_file_line_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("src/lib.rs");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let options = Some(dir.path());

        assert_eq!(
            action_for_destination("src/lib.rs:226-240", options),
            Some(SpanAction::OpenFile {
                path: file,
                line: Some(226),
                col: None,
            })
        );
    }

    #[test]
    fn action_for_destination_decodes_file_urls_with_locations() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("has space.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let url = url::Url::from_file_path(&file).unwrap();

        assert_eq!(
            action_for_destination(&format!("{url}:8"), None),
            Some(SpanAction::OpenFile {
                path: file,
                line: Some(8),
                col: None,
            })
        );
    }

    #[test]
    fn text_action_reads_paths_and_links_out_of_plain_words() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("src/lib.rs");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let base = Some(dir.path());
        let open = |line| SpanAction::OpenFile {
            path: file.clone(),
            line,
            col: None,
        };

        assert_eq!(text_action("src/lib.rs", base), Some(open(None)));
        assert_eq!(text_action("(src/lib.rs:4).", base), Some(open(Some(4))));
        assert_eq!(text_action("--path=src/lib.rs", base), Some(open(None)));
        assert_eq!(
            text_action("[https://example.test/a].", base),
            Some(SpanAction::OpenUrl("https://example.test/a".into()))
        );
        assert_eq!(text_action("src/missing.rs", base), None);
        assert_eq!(text_action("git@github.com:owner/repo.git", base), None);
        assert_eq!(text_action("...", base), None);
    }
}
