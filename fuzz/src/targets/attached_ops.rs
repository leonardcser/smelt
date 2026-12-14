//! Differential fuzzing of `smelt_buffer::attached`, the lockstep
//! `(source, attachments)` carrier. Its edits must keep one attachment per
//! `ATTACHMENT_MARKER`, at the marker's ordinal, however stale the offsets.
//!
//! The model is a list of chars where each marker char holds its own
//! attachment, so it never counts markers: every edit splices chars, and the
//! source and attachment list are read off the list afterwards. Fuzz inputs
//! name attachments by number; one shared `Attachment` per number keeps
//! identity comparisons meaningful.

use crate::arb;
use crate::text_model;
use arbitrary::{Arbitrary, Unstructured};
use serde::{Deserialize, Serialize};
use smelt_buffer::attached::{AttachedText, AttachedTextMut};
use smelt_buffer::attachment::{Attachment, ATTACHMENT_MARKER};
use std::collections::HashMap;
use std::ops::Range;

fn text(u: &mut Unstructured<'_>) -> arbitrary::Result<String> {
    arb::text(u, 16)
}

/// Offsets index the source modulo its length plus a few bytes past the end.
#[derive(Arbitrary, Debug, Serialize, Deserialize)]
enum AttachedOp {
    /// `replace_range`. With `keep_markers` the replacement carries exactly
    /// as many markers as the range removes, as a case change does: excess
    /// markers are dropped and missing ones appended. Otherwise it carries
    /// none.
    Replace {
        start: u32,
        end: u32,
        #[arbitrary(with = text)]
        with: String,
        keep_markers: bool,
    },
    /// `insert_str` of marker-free text.
    InsertStr {
        pos: u32,
        #[arbitrary(with = text)]
        s: String,
    },
    /// `insert` of a non-marker char.
    Insert {
        pos: u32,
        #[arbitrary(with = arb::char)]
        ch: char,
    },
    InsertMarker {
        pos: u32,
        id: u8,
    },
    /// `slice` then `insert_attached`.
    CopyPaste {
        start: u32,
        end: u32,
        pos: u32,
    },
    /// `slice` of `from` then `replace_attached` over `start..end`.
    ReplaceAttached {
        from_start: u32,
        from_end: u32,
        start: u32,
        end: u32,
    },
    /// `labelled` of a slice, and `from_labelled` back.
    Labelled {
        start: u32,
        end: u32,
    },
    Strip,
    Clear,
    /// `install` of `text`, its markers paired with `ids` in turn.
    Install {
        #[arbitrary(with = text)]
        text: String,
        ids: Vec<u8>,
    },
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct Input {
    /// Initial source; its markers hold attachments 0, 1, 2, ...
    #[arbitrary(with = text)]
    initial: String,
    ops: Vec<AttachedOp>,
}

const MAX_OPS: usize = 64;
const MAX_SOURCE_BYTES: usize = 4096;

/// One shared `Attachment` per fuzz-chosen number.
#[derive(Default)]
struct Pool(HashMap<u8, Attachment>);

impl Pool {
    fn get(&mut self, n: u8) -> Attachment {
        self.0
            .entry(n)
            .or_insert_with(|| Attachment::image(format!("{n}.png"), format!("data:{n}")))
            .clone()
    }

    /// `text` with its markers paired with `ids` in turn; markers are
    /// dropped when there are no ids.
    fn paired(&mut self, text: &str, ids: &[u8]) -> (String, Vec<Attachment>) {
        if ids.is_empty() {
            return (text.replace(ATTACHMENT_MARKER, ""), Vec::new());
        }
        let count = text.matches(ATTACHMENT_MARKER).count();
        let attachments = (0..count).map(|i| self.get(ids[i % ids.len()])).collect();
        (text.to_owned(), attachments)
    }
}

#[derive(Clone, Debug)]
struct Atom {
    ch: char,
    attachment: Option<Attachment>,
}

#[derive(Default)]
struct Model(Vec<Atom>);

impl Model {
    fn new(source: &str, attachments: &[Attachment]) -> Self {
        let mut attachments = attachments.iter().cloned();
        Self(
            source
                .chars()
                .map(|ch| Atom {
                    ch,
                    attachment: if ch == ATTACHMENT_MARKER {
                        Some(attachments.next().expect("one attachment per marker"))
                    } else {
                        None
                    },
                })
                .collect(),
        )
    }

    fn source(&self) -> String {
        self.0.iter().map(|atom| atom.ch).collect()
    }

    fn attachments(&self) -> Vec<Attachment> {
        self.0.iter().filter_map(|a| a.attachment.clone()).collect()
    }

    /// Index of the char that `pos` snaps to.
    fn index(&self, pos: usize) -> usize {
        text_model::char_pos(&self.source(), pos)
    }

    fn byte(&self, index: usize) -> usize {
        self.0[..index].iter().map(|a| a.ch.len_utf8()).sum()
    }

    /// Char indices of `range` snapped, empty at its start when inverted.
    fn range(&self, range: Range<usize>) -> Range<usize> {
        let start = self.index(range.start);
        start..self.index(range.end).max(start)
    }

    fn splice(&mut self, range: Range<usize>, atoms: Vec<Atom>) -> Range<usize> {
        let start = self.byte(range.start);
        let len: usize = atoms.iter().map(|a| a.ch.len_utf8()).sum();
        self.0.splice(range, atoms);
        start..start + len
    }

    fn plain(text: &str) -> Vec<Atom> {
        text.chars()
            .map(|ch| Atom {
                ch,
                attachment: None,
            })
            .collect()
    }
}

pub fn run(input: Input) {
    let mut pool = Pool::default();
    let ids: Vec<u8> = (0..=u8::MAX).collect();
    let (mut source, mut attachments) = pool.paired(&input.initial, &ids);
    let mut model = Model::new(&source, &attachments);

    for op in input.ops.into_iter().take(MAX_OPS) {
        // Repeated self copy-paste doubles the source; past this size an
        // input only slows the campaign.
        if source.len() > MAX_SOURCE_BYTES {
            break;
        }
        let mut text = AttachedTextMut::new(&mut source, &mut attachments);
        apply(&mut text, &mut model, &mut pool, op);
        assert_eq!(
            source.matches(ATTACHMENT_MARKER).count(),
            attachments.len(),
            "marker count differs from attachment count in {source:?}"
        );
        assert_eq!(source, model.source(), "source differs from the model");
        assert_eq!(
            attachments,
            model.attachments(),
            "attachments differ from the model for {source:?}"
        );
    }
}

fn at(text: &str, pos: u32) -> usize {
    pos as usize % (text.len() + 3)
}

fn apply(text: &mut AttachedTextMut<'_>, model: &mut Model, pool: &mut Pool, op: AttachedOp) {
    match op {
        AttachedOp::Replace {
            start,
            end,
            with,
            keep_markers,
        } => {
            let range = at(text, start)..at(text, end);
            let chars = model.range(range.clone());
            let removed: Vec<Attachment> = model.0[chars.clone()]
                .iter()
                .filter_map(|a| a.attachment.clone())
                .collect();
            let chars_of_with = if keep_markers {
                with_markers(&with, removed.len())
            } else {
                with.chars().filter(|&c| c != ATTACHMENT_MARKER).collect()
            };
            let mut kept = removed.into_iter();
            let atoms = chars_of_with
                .iter()
                .map(|&ch| Atom {
                    ch,
                    attachment: (ch == ATTACHMENT_MARKER).then(|| kept.next()).flatten(),
                })
                .collect();
            model.splice(chars, atoms);
            let with: String = chars_of_with.into_iter().collect();
            text.replace_range(range, &with);
        }
        AttachedOp::InsertStr { pos, s } => {
            let s = s.replace(ATTACHMENT_MARKER, "");
            let pos = at(text, pos);
            let index = model.index(pos);
            let inserted = model.splice(index..index, Model::plain(&s));
            assert_eq!(
                text.insert_str(pos, &s),
                inserted.start,
                "insert_str({pos})"
            );
        }
        AttachedOp::Insert { pos, ch } => {
            let ch = if ch == ATTACHMENT_MARKER { '?' } else { ch };
            let pos = at(text, pos);
            let index = model.index(pos);
            let inserted = model.splice(index..index, Model::plain(&ch.to_string()));
            assert_eq!(text.insert(pos, ch), inserted.start, "insert({pos})");
        }
        AttachedOp::InsertMarker { pos, id } => {
            let attachment = pool.get(id);
            let pos = at(text, pos);
            let index = model.index(pos);
            let atom = Atom {
                ch: ATTACHMENT_MARKER,
                attachment: Some(attachment.clone()),
            };
            let inserted = model.splice(index..index, vec![atom]);
            assert_eq!(
                text.insert_marker(pos, attachment),
                inserted.start,
                "insert_marker({pos})"
            );
        }
        AttachedOp::CopyPaste { start, end, pos } => {
            let (clip, atoms) = slice(text, model, at(text, start)..at(text, end));
            let pos = at(text, pos);
            let index = model.index(pos);
            let inserted = model.splice(index..index, atoms);
            assert_eq!(
                text.insert_attached(pos, &clip),
                inserted,
                "insert_attached({pos})"
            );
        }
        AttachedOp::ReplaceAttached {
            from_start,
            from_end,
            start,
            end,
        } => {
            let (clip, atoms) = slice(text, model, at(text, from_start)..at(text, from_end));
            let range = at(text, start)..at(text, end);
            let inserted = model.splice(model.range(range.clone()), atoms);
            assert_eq!(
                text.replace_attached(range.clone(), &clip),
                inserted,
                "replace_attached({range:?})"
            );
        }
        AttachedOp::Labelled { start, end } => {
            let (clip, atoms) = slice(text, model, at(text, start)..at(text, end));
            check_labelled(&clip, &atoms);
        }
        AttachedOp::Strip => {
            let expected = model.attachments();
            model.0.retain(|atom| atom.attachment.is_none());
            assert_eq!(
                text.strip_attachments(),
                expected,
                "strip_attachments return"
            );
        }
        AttachedOp::Clear => {
            model.0.clear();
            text.clear();
        }
        AttachedOp::Install { text: new, ids } => {
            let (new, attachments) = pool.paired(&new, &ids);
            *model = Model::new(&new, &attachments);
            text.install(new, attachments);
        }
    }
}

/// `with` holding exactly `markers` markers: excess ones dropped from the
/// end, missing ones appended.
fn with_markers(with: &str, markers: usize) -> Vec<char> {
    let mut chars: Vec<char> = with.chars().collect();
    let mut count = chars.iter().filter(|&&c| c == ATTACHMENT_MARKER).count();
    while count > markers {
        let last = chars.iter().rposition(|&c| c == ATTACHMENT_MARKER).unwrap();
        chars.remove(last);
        count -= 1;
    }
    chars.extend(std::iter::repeat_n(ATTACHMENT_MARKER, markers - count));
    chars
}

/// `text.slice(range)`, checked against the model, with its model atoms.
fn slice(
    text: &AttachedTextMut<'_>,
    model: &Model,
    range: Range<usize>,
) -> (AttachedText, Vec<Atom>) {
    let atoms = model.0[model.range(range.clone())].to_vec();
    let clip = text.slice(range.clone());
    let expected = Model(atoms.clone());
    assert_eq!(clip.text(), expected.source(), "slice({range:?}) text");
    assert_eq!(
        clip.attachments(),
        expected.attachments(),
        "slice({range:?}) attachments"
    );
    (clip, atoms)
}

/// `labelled` shows each marker as its label. `from_labelled` inverts it
/// when no label can be mistaken: the plain text holds no `[`, and every
/// label starts and ends on a grapheme boundary of the labelled text, since a
/// label takes any grapheme it shares.
fn check_labelled(clip: &AttachedText, atoms: &[Atom]) {
    let mut labelled = String::new();
    let mut edges = Vec::new();
    for atom in atoms {
        match &atom.attachment {
            Some(attachment) => {
                edges.push(labelled.len());
                labelled.push_str(&attachment.display_label());
                edges.push(labelled.len());
            }
            None => labelled.push(atom.ch),
        }
    }
    assert_eq!(clip.labelled(), labelled, "labelled");

    let (rebuilt, unbound) = AttachedText::from_labelled(&labelled, clip.attachments());
    let boundaries = text_model::grapheme_boundaries(&labelled);
    let unambiguous = !atoms.iter().any(|a| a.attachment.is_none() && a.ch == '[')
        && edges.iter().all(|edge| boundaries.contains(edge));
    if unambiguous {
        assert_eq!(rebuilt, *clip, "from_labelled({labelled:?})");
        assert!(unbound.is_empty(), "from_labelled left {unbound:?} unbound");
    }
}
