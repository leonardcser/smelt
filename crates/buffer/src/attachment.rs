//! Attachments: content a prompt carries alongside its text.
//!
//! A buffer marks each attachment with one `ATTACHMENT_MARKER` char and keeps
//! the [`Attachment`] at the same ordinal in its attachment list. Attachments
//! are values: undo snapshots, the kill ring and the stash hold them directly,
//! so they outlive the buffer they came from.

use sha2::{Digest, Sha256};
use std::sync::Arc;

pub use smelt_text::ATTACHMENT_MARKER;

/// An attached image. Clones share the content; equality is identity, so two
/// pastes of the same picture are two attachments. Use [`content_key`] where
/// equal bytes must count as one image, such as caches and the request
/// payload.
///
/// [`content_key`]: Attachment::content_key
#[derive(Clone, Debug)]
pub struct Attachment(Arc<Image>);

#[derive(Debug)]
struct Image {
    label: String,
    data_url: String,
    content_key: u64,
}

impl Attachment {
    pub fn image(label: String, data_url: String) -> Self {
        let digest = Sha256::new()
            .chain_update(b"image:")
            .chain_update(data_url.as_bytes())
            .finalize();
        let content_key = u64::from_le_bytes(digest[..8].try_into().expect("8 digest bytes"));
        Self(Arc::new(Image {
            label,
            data_url,
            content_key,
        }))
    }

    pub fn label(&self) -> &str {
        &self.0.label
    }

    pub fn data_url(&self) -> &str {
        &self.0.data_url
    }

    /// A key for caches of derived data, equal for equal content.
    pub fn content_key(&self) -> u64 {
        self.0.content_key
    }

    /// The `[label]` the prompt shows.
    pub fn display_label(&self) -> String {
        display_label(&self.0.label)
    }
}

/// `[label]` with control chars made visible.
pub fn display_label(label: &str) -> String {
    let label: String = label
        .chars()
        .map(|ch| if ch.is_control() { '\u{FFFD}' } else { ch })
        .collect();
    format!("[{label}]")
}

/// `source` without its attachment markers: the text plugins see.
pub fn visible_text(source: &str) -> String {
    source.replace(ATTACHMENT_MARKER, "")
}

/// The offset in [`visible_text`] of byte `pos` of `source`.
pub fn visible_offset(source: &str, pos: usize) -> usize {
    let pos = smelt_text::snap(source, pos);
    pos - source[..pos].matches(ATTACHMENT_MARKER).count() * ATTACHMENT_MARKER.len_utf8()
}

/// The byte of `source` at offset `pos` of [`visible_text`], clamped to its
/// length. Markers at that offset come before the byte with `after_markers`,
/// after it otherwise.
pub fn source_offset(source: &str, pos: usize, after_markers: bool) -> usize {
    let mut offset = pos;
    for (index, marker) in source.match_indices(ATTACHMENT_MARKER) {
        if index > offset || (index == offset && !after_markers) {
            break;
        }
        offset = offset.saturating_add(marker.len());
    }
    let limit = if after_markers {
        source
    } else {
        source.trim_end_matches(ATTACHMENT_MARKER)
    };
    smelt_text::snap(limit, offset)
}

impl PartialEq for Attachment {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Attachment {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_content_shares_a_content_key_but_not_identity() {
        let a = Attachment::image("a.png".into(), "data:image/png;base64,AAA".into());
        let b = Attachment::image("b.png".into(), "data:image/png;base64,AAA".into());
        let c = Attachment::image("a.png".into(), "data:image/png;base64,CCC".into());
        assert_eq!(a.content_key(), b.content_key());
        assert_ne!(a.content_key(), c.content_key());
        assert_ne!(a, b);
        assert_eq!(a, a.clone());
    }

    #[test]
    fn display_label_brackets_the_label_and_hides_control_chars() {
        let a = Attachment::image("shot\n1.png".into(), "data:".into());
        assert_eq!(a.display_label(), "[shot\u{FFFD}1.png]");
    }

    #[test]
    fn offsets_map_between_source_and_visible_text() {
        let m = ATTACHMENT_MARKER.len_utf8();
        // "ab" marker "é" marker marker
        let source = format!("ab{ATTACHMENT_MARKER}é{ATTACHMENT_MARKER}{ATTACHMENT_MARKER}");
        assert_eq!(visible_text(&source), "abé");

        assert_eq!(visible_offset(&source, 2), 2);
        assert_eq!(visible_offset(&source, 2 + m), 2);
        assert_eq!(visible_offset(&source, 2 + m + 2), 4);
        assert_eq!(visible_offset(&source, source.len()), 4);

        assert_eq!(source_offset(&source, 1, true), 1);
        assert_eq!(source_offset(&source, 2, false), 2);
        assert_eq!(source_offset(&source, 2, true), 2 + m);
        assert_eq!(source_offset(&source, 3, true), 2 + m); // inside é
        assert_eq!(source_offset(&source, 4, false), 2 + m + 2);
        assert_eq!(source_offset(&source, 4, true), source.len());
        assert_eq!(source_offset(&source, 99, false), 2 + m + 2);
        assert_eq!(source_offset("", 3, true), 0);
    }
}
