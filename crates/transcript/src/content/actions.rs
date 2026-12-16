//! What opens when a span or a word of text is activated: URLs, email
//! addresses and existing files, with optional `:line:col` locations.

use super::references::{
    assignment_value, link_kind, strip_location_suffix, trim_enclosing, LinkKind,
};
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
    action_for_destination(text, base_dir)
        .or_else(|| action_for_destination(assignment_value(text)?, base_dir))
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
    Some(SpanAction::OpenUrl(match link_kind(text)? {
        LinkKind::Http | LinkKind::Mailto => text.to_owned(),
        LinkKind::Email => format!("mailto:{text}"),
    }))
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
