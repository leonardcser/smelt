//! Transcript and prompt text parsers. Each input checks one projection:
//!   - Markdown streamed in arbitrary chunks finalizes to the same blocks as
//!     streamed at once,
//!   - parsed Markdown nodes tile the source on char boundaries, and the
//!     rendered rows fit the width,
//!   - wrapped inline spans keep the text in order, drop only break spaces,
//!     and fit the width unless one segment is wider,
//!   - a well-formed `git diff` parses to its files, paths, statuses and
//!     change counts, and each file regenerated with every change kept,
//!     forward or reverse, gives back its hunks, and its view shows the same
//!     rows in another process; any other text parses and regenerates without
//!     panicking,
//!   - edit-diff highlights are ordered char-boundary ranges of their line,
//!   - `@file` references end on char boundaries and name text before them,
//!   - the prompt projection after each edit matches a full reparse and maps
//!     every display position to a char boundary of the source.

use arbitrary::{Arbitrary, Unstructured};
use serde::{Deserialize, Serialize};
use smelt_buffer::attachment::Attachment;
use smelt_buffer::buffer::{BufCreateOpts, BufId, Buffer};
use smelt_buffer::document::RowSource;
use smelt_buffer::inline_line::{InlineLine, InlineRun};
use smelt_core::theme::Theme;
use smelt_text::cell_width;
use smelt_text::ATTACHMENT_MARKER;
use smelt_transcript::content::builder::render_into;
use smelt_transcript::content::highlight::{
    parse_inline_spans, wrap_inline_spans, InlineOptions, InlineSpan,
};
use smelt_transcript::content::markdown_ir::{parse_markdown, MarkdownNode};
use smelt_transcript::content::markdown_stream::MarkdownStream;
use smelt_transcript::diff::{Diff, DiffView};
use smelt_transcript::transcript_model::BlockHistory;
use smelt_view::prompt_parser::PromptBufferParser;
use std::sync::Arc;

use crate::arb::compose;

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
#[serde(tag = "parser")]
pub enum Input {
    MarkdownStream {
        #[arbitrary(with = markdown_source)]
        text: String,
        cuts: Vec<u16>,
        thinking: bool,
    },
    Markdown {
        #[arbitrary(with = markdown_source)]
        text: String,
        width: u8,
    },
    InlineSpans {
        #[arbitrary(with = markdown_source)]
        text: String,
        width: u8,
    },
    Patch {
        files: Vec<PatchFile>,
    },
    PatchText {
        #[arbitrary(with = patch_source)]
        patch: String,
    },
    EditDiff {
        #[arbitrary(with = code_source)]
        file: String,
        #[arbitrary(with = code_source)]
        old: String,
        #[arbitrary(with = code_source)]
        new: String,
        #[arbitrary(with = code_source)]
        anchor: String,
    },
    FileRefs {
        #[arbitrary(with = prompt_source)]
        text: String,
    },
    Prompt {
        #[arbitrary(with = prompt_source)]
        source: String,
        edits: Vec<PromptEdit>,
        width: u8,
    },
}

/// One file of a `git diff`, rendered with consistent headers.
#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct PatchFile {
    #[arbitrary(with = path_source)]
    path: String,
    change: FileChange,
    hunks: Vec<Hunk>,
    no_newline_at_end: bool,
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub enum FileChange {
    Modify,
    Add,
    Delete,
    Mode,
    Rename {
        #[arbitrary(with = path_source)]
        from: String,
    },
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct Hunk {
    /// Unchanged lines skipped before the hunk.
    gap: u8,
    lines: Vec<HunkLine>,
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct HunkLine {
    kind: LineKind,
    #[arbitrary(with = line_source)]
    text: String,
}

#[derive(Arbitrary, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineKind {
    Context,
    Add,
    Delete,
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct PromptEdit {
    at: u16,
    len: u8,
    #[arbitrary(with = prompt_source)]
    text: String,
}

pub fn run(input: Input) {
    match input {
        Input::MarkdownStream {
            text,
            cuts,
            thinking,
        } => markdown_stream(&text, &cuts, thinking),
        Input::Markdown { text, width } => markdown(&text, usize::from(width)),
        Input::InlineSpans { text, width } => inline_spans(&text, usize::from(width)),
        Input::Patch { files } => patch_round_trip(&files),
        Input::PatchText { patch } => patch_text(patch),
        Input::EditDiff {
            file,
            old,
            new,
            anchor,
        } => edit_diff(&file, &old, &new, &anchor),
        Input::FileRefs { text } => file_refs(&text),
        Input::Prompt {
            source,
            edits,
            width,
        } => prompt(source, &edits, u16::from(width).max(1)),
    }
}

fn markdown_stream(text: &str, cuts: &[u16], thinking: bool) {
    let new_stream = || {
        if thinking {
            MarkdownStream::thinking()
        } else {
            MarkdownStream::text()
        }
    };
    let finalized = |chunks: &[&str]| {
        let mut stream = new_stream();
        let mut history = BlockHistory::from_block_records(Vec::new());
        for chunk in chunks {
            stream.append(&mut history, chunk);
        }
        stream.flush(&mut history);
        history
            .window()
            .iter()
            .enumerate()
            .map(|(index, id)| {
                let block = history.block_at(index).expect("finalized block");
                (block.raw_text(), block.clone(), history.status(*id))
            })
            .collect::<Vec<_>>()
    };

    let mut bounds: Vec<usize> = cuts
        .iter()
        .map(|&cut| smelt_text::snap(text, usize::from(cut) % (text.len() + 1)))
        .collect();
    bounds.extend([0, text.len()]);
    bounds.sort_unstable();
    bounds.dedup();
    let chunks: Vec<&str> = bounds.windows(2).map(|w| &text[w[0]..w[1]]).collect();

    assert_eq!(
        finalized(&chunks),
        finalized(&[text]),
        "streaming in chunks {chunks:?} finalizes differently than at once"
    );
}

fn markdown(text: &str, width: usize) {
    let block = parse_markdown(text);
    let mut pos = 0;
    for node in &block.nodes {
        let range = node_range(node);
        assert_eq!(
            range.start, pos,
            "Markdown nodes leave a gap: {:?}",
            block.nodes
        );
        assert!(range.start <= range.end && range.end <= text.len());
        assert_char_range(text, &range, "Markdown node");
        match node {
            MarkdownNode::Text { lines, .. } => {
                let mut line_pos = range.start;
                for line in lines {
                    assert!(
                        line_pos <= line.source.start
                            && line.source.start <= line.source.end
                            && line.source.end <= range.end,
                        "Markdown line {:?} is out of order in node {range:?}",
                        line.source
                    );
                    assert_char_range(text, &line.source, "Markdown line");
                    line_pos = line.source.end;
                }
            }
            MarkdownNode::Code { body, .. } => {
                for line in body {
                    assert!(range.start <= line.start && line.end <= range.end);
                    assert_char_range(text, line, "Markdown code line");
                }
            }
            _ => {}
        }
        pos = range.end;
    }
    assert_eq!(pos, text.len(), "Markdown nodes stop before the end");

    let theme = Theme::default();
    let mut buf = Buffer::new(BufId(0), BufCreateOpts::default());
    let width = width.max(1);
    let render_width = u16::try_from(width).expect("u8 width");
    render_into(&mut buf, render_width, &theme, |out| {
        smelt_view::display_renderers::render_markdown_inner(out, text, width, false);
    });
    // Narrower than this, the one-column margin and quote or list chrome,
    // which the renderer never drops, leave no room for text.
    if width < 3 {
        return;
    }
    for line in buf.lines() {
        let cells = cell_width::text_width(line);
        assert!(
            cells <= width,
            "Markdown row takes {cells} cells, more than {width}: {line:?}"
        );
    }
}

fn node_range(node: &MarkdownNode) -> std::ops::Range<usize> {
    match node {
        MarkdownNode::Source { range }
        | MarkdownNode::Text { range, .. }
        | MarkdownNode::Code { range, .. }
        | MarkdownNode::Math { range }
        | MarkdownNode::Table { range, .. }
        | MarkdownNode::Rule { range } => range.clone(),
    }
}

fn assert_char_range(text: &str, range: &std::ops::Range<usize>, what: &str) {
    assert!(
        text.get(range.clone()).is_some(),
        "{what} {range:?} is not a char range of {} bytes",
        text.len()
    );
}

fn inline_spans(text: &str, width: usize) {
    for line in text.split('\n') {
        let spans = parse_inline_spans(line, false, &InlineOptions::default());
        let rows = wrap_inline_spans(&spans, width);
        let joined =
            |spans: &[InlineSpan]| spans.iter().map(|s| s.text.as_str()).collect::<String>();
        let unwrapped = joined(&spans);
        let wrapped: String = rows.iter().map(|row| joined(row)).collect();
        let without_spaces = |s: &str| s.chars().filter(|&c| c != ' ').collect::<String>();
        assert_eq!(
            without_spaces(&wrapped),
            without_spaces(&unwrapped),
            "wrapping at {width} changed the text"
        );
        assert!(wrapped.len() <= unwrapped.len());
        if width == 0 {
            continue;
        }
        let min_width = InlineLine::new(
            spans
                .iter()
                .map(|s| InlineRun::new(s.text.clone(), (), s.break_policy))
                .collect(),
        )
        .min_width();
        for row in &rows {
            let cells = cell_width::joined_text_width(row.iter().map(|s| s.text.as_str()));
            assert!(
                cells <= width.max(min_width),
                "wrapped row takes {cells} cells, more than {width} (widest segment {min_width}): {:?}",
                joined(row)
            );
        }
    }
}

/// What parsing a rendered [`PatchFile`] must give back.
struct ExpectedFile {
    path: String,
    old_path: String,
    status: &'static str,
    additions: u64,
    deletions: u64,
    /// The file's patch regenerated with every change kept, in either
    /// direction: its headers as written and each hunk with explicit counts.
    regenerated: String,
}

fn patch_round_trip(files: &[PatchFile]) {
    let mut patch = String::new();
    let mut expected: Vec<ExpectedFile> = Vec::new();
    for file in files {
        if expected.iter().any(|e| e.path == file.path) {
            continue;
        }
        let (text, file) = render_patch_file(file);
        patch.push_str(&text);
        expected.push(file);
    }
    let diff = Diff::parse(patch.clone());
    assert_eq!(
        diff.files.len(),
        expected.len(),
        "patch parses to other files:\n{patch}"
    );
    for (index, file) in diff.files.iter().enumerate() {
        let want = expected
            .iter()
            .find(|e| e.path.as_bytes() == file.raw_path)
            .unwrap_or_else(|| panic!("unexpected path {:?} in:\n{patch}", file.path));
        assert_eq!(
            file.raw_old_path,
            want.old_path.as_bytes(),
            "old path in:\n{patch}"
        );
        assert_eq!(
            file.status, want.status,
            "status of {:?} in:\n{patch}",
            want.path
        );
        assert_eq!(
            (file.additions, file.deletions),
            (want.additions, want.deletions),
            "changes of {:?} in:\n{patch}",
            want.path
        );
        for reverse in [false, true] {
            assert_eq!(
                diff.patch(&[(index, vec![diff.file_lines(index)])], reverse)
                    .as_ref(),
                Some(&want.regenerated),
                "regenerated {:?} (reverse: {reverse}) from:\n{patch}",
                want.path
            );
        }
    }
    let view = DiffView::new(Arc::new(diff), 3);
    let data = serde_json::to_string(&view.to_data()).expect("a view serializes");
    let other = DiffView::from_data(serde_json::from_str(&data).expect("its data reads back"));
    let rows = |view: &DiffView| -> Vec<_> {
        let rows = view.rows(0..u64::MAX, &Theme::default()).into_iter();
        rows.map(|row| (row.text, row.decoration.source_line))
            .collect()
    };
    assert_eq!(rows(&view), rows(&other), "sent {data} from:\n{patch}");
}

/// `file` as `git diff` writes it, and what parsing it must give back.
fn render_patch_file(file: &PatchFile) -> (String, ExpectedFile) {
    let old_path = match &file.change {
        FileChange::Rename { from } => from.as_str(),
        _ => file.path.as_str(),
    };
    let mut header = format!(
        "diff --git {} {}\n",
        quote_path("a/", old_path),
        quote_path("b/", &file.path)
    );
    let (status, old_name, new_name) = match &file.change {
        FileChange::Modify => {
            header.push_str("index 1111111..2222222 100644\n");
            (
                "M",
                quote_path("a/", old_path),
                quote_path("b/", &file.path),
            )
        }
        FileChange::Add => {
            header.push_str("new file mode 100644\nindex 0000000..2222222\n");
            ("A", "/dev/null".into(), quote_path("b/", &file.path))
        }
        FileChange::Delete => {
            header.push_str("deleted file mode 100644\nindex 1111111..0000000\n");
            ("D", quote_path("a/", old_path), "/dev/null".into())
        }
        FileChange::Mode => {
            header.push_str("old mode 100644\nnew mode 100755\n");
            (
                "T",
                quote_path("a/", old_path),
                quote_path("b/", &file.path),
            )
        }
        FileChange::Rename { from } => {
            header.push_str(&format!(
                "similarity index 50%\nrename from {}\nrename to {}\n",
                quote_path("", from),
                quote_path("", &file.path)
            ));
            (
                "R",
                quote_path("a/", old_path),
                quote_path("b/", &file.path),
            )
        }
    };

    let forced = match file.change {
        FileChange::Add => Some(LineKind::Add),
        FileChange::Delete => Some(LineKind::Delete),
        _ => None,
    };
    let mut hunks: Vec<(u32, Vec<(LineKind, &str)>)> = Vec::new();
    for hunk in &file.hunks {
        let lines = hunk
            .lines
            .iter()
            .map(|line| (forced.unwrap_or(line.kind), line.text.as_str()));
        match hunks.last_mut().filter(|_| forced.is_some()) {
            // A whole added or deleted file is one hunk.
            Some((_, last)) => last.extend(lines),
            None => hunks.push((u32::from(hunk.gap), lines.collect())),
        }
    }
    hunks.retain(|(_, lines)| !lines.is_empty());
    for (gap, lines) in &mut hunks {
        if forced.is_some() {
            *gap = 0;
        }
        if lines.iter().all(|(kind, _)| *kind == LineKind::Context) {
            lines[0].0 = LineKind::Add;
        }
    }

    let (mut additions, mut deletions) = (0, 0);
    let mut written = header.clone();
    let mut regenerated = String::new();
    if !hunks.is_empty() {
        let tab = |name: &str| if name.contains(' ') { "\t" } else { "" };
        written.push_str(&format!("--- {old_name}{}\n", tab(&old_name)));
        written.push_str(&format!("+++ {new_name}{}\n", tab(&new_name)));
        regenerated.push_str(&written);
    }
    let (mut old_line, mut new_line) = (1u32, 1u32);
    let last = hunks.len().saturating_sub(1);
    for (index, (gap, lines)) in hunks.iter().enumerate() {
        old_line += gap;
        new_line += gap;
        let count = |kind: LineKind| lines.iter().filter(|(k, _)| *k == kind).count() as u32;
        let old_len = count(LineKind::Context) + count(LineKind::Delete);
        let new_len = count(LineKind::Context) + count(LineKind::Add);
        additions += u64::from(count(LineKind::Add));
        deletions += u64::from(count(LineKind::Delete));
        // A side's start names its first line, or the line before it when
        // the side is empty.
        let old_start = old_line - u32::from(old_len == 0);
        let new_start = new_line - u32::from(new_len == 0);
        let range = |start: u32, len: u32| {
            if len == 1 {
                start.to_string()
            } else {
                format!("{start},{len}")
            }
        };
        written.push_str(&format!(
            "@@ -{} +{} @@\n",
            range(old_start, old_len),
            range(new_start, new_len)
        ));
        regenerated.push_str(&format!(
            "@@ -{old_start},{old_len} +{new_start},{new_len} @@\n"
        ));
        let mut body = String::new();
        for (kind, text) in lines {
            body.push(match kind {
                LineKind::Context => ' ',
                LineKind::Add => '+',
                LineKind::Delete => '-',
            });
            body.push_str(text);
            body.push('\n');
        }
        if index == last && file.no_newline_at_end {
            body.push_str("\\ No newline at end of file\n");
        }
        written.push_str(&body);
        regenerated.push_str(&body);
        old_line += old_len;
        new_line += new_len;
    }
    let expected = ExpectedFile {
        path: file.path.clone(),
        old_path: old_path.to_string(),
        status,
        additions,
        deletions,
        regenerated,
    };
    (written, expected)
}

/// `prefix` and `path` as Git writes a path: C-quoted when it holds
/// control characters, quotes, backslashes or non-ASCII bytes.
fn quote_path(prefix: &str, path: &str) -> String {
    let full = format!("{prefix}{path}");
    if !full
        .bytes()
        .any(|b| b < 0x20 || b == b'"' || b == b'\\' || b >= 0x7f)
    {
        return full;
    }
    let mut out = String::from("\"");
    for b in full.bytes() {
        match b {
            0x07 => out.push_str("\\a"),
            0x08 => out.push_str("\\b"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            0x0b => out.push_str("\\v"),
            0x0c => out.push_str("\\f"),
            b'\r' => out.push_str("\\r"),
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            0x20..=0x7e => out.push(char::from(b)),
            _ => out.push_str(&format!("\\{b:03o}")),
        }
    }
    out.push('"');
    out
}

/// Parsing and regenerating any text, patch or not, must not panic.
fn patch_text(patch: String) {
    let diff = Diff::parse(patch);
    let all: Vec<_> = (0..diff.files.len())
        .map(|file| (file, vec![diff.file_lines(file)]))
        .collect();
    for reverse in [false, true] {
        Diff::parse(
            diff.patch(&all, reverse)
                .expect("a parsed diff has its text"),
        );
    }
}

fn edit_diff(file: &str, old: &str, new: &str, anchor: &str) {
    let ir = smelt_transcript::content::highlight::build_diff_ir(old, new, anchor, "txt", file);
    let value = serde_json::to_value(&ir).expect("diff IR serializes");
    for line in value["lines"].as_array().expect("diff IR lines") {
        let Some((kind, line)) = line.as_object().and_then(|o| o.iter().next()) else {
            continue;
        };
        let Some(text) = line["text"].as_str() else {
            continue;
        };
        let mut end = 0;
        for range in line["highlights"].as_array().into_iter().flatten() {
            let start = range["start"].as_u64().expect("highlight start") as usize;
            let stop = range["end"].as_u64().expect("highlight end") as usize;
            assert!(
                end <= start && start <= stop,
                "{kind} highlights overlap or are inverted: {:?}",
                line["highlights"]
            );
            assert_char_range(text, &(start..stop), "diff highlight");
            end = stop;
        }
    }
}

fn file_refs(text: &str) {
    let mut end = 0;
    for file_ref in smelt_core::file_ref::parse_at_file_refs(text) {
        assert!(end <= file_ref.end, "@file references out of order");
        end = file_ref.end;
        let before = text
            .get(..file_ref.end)
            .unwrap_or_else(|| panic!("@file reference ends inside a char at {}", file_ref.end));
        let named = before.ends_with(&file_ref.token)
            || cell_width::graphemes(before)
                .next_back()
                .is_some_and(|closing| {
                    closing.contains('"')
                        && before[..before.len() - closing.len()].ends_with(&file_ref.token)
                });
        assert!(
            named,
            "@file token {:?} is not the text before byte {}",
            file_ref.token, file_ref.end
        );
    }
}

fn prompt(source: String, edits: &[PromptEdit], width: u16) {
    let attachments = (0..source.matches(ATTACHMENT_MARKER).count())
        .map(|i| Attachment::image(format!("{i}.png"), "data:x".into()))
        .collect();
    let mut buf = Buffer::new(BufId(0), BufCreateOpts::default());
    buf.set_parser(Arc::new(PromptBufferParser::default()));
    buf.text_mut().install(source, attachments);
    buf.ensure_rendered_at(width);
    assert_prompt_projection(&buf, width);
    for edit in edits {
        let len = buf.source().len();
        let start = usize::from(edit.at) % (len + 1);
        let end = (start + usize::from(edit.len)).min(len);
        let text: String = edit
            .text
            .chars()
            .filter(|&c| c != ATTACHMENT_MARKER)
            .collect();
        buf.text_mut().replace_range(start..end, &text);
        buf.ensure_rendered_at(width);
        assert_prompt_projection(&buf, width);
    }
}

fn assert_prompt_projection(buf: &Buffer, width: u16) {
    let mut full = buf.clone();
    full.invalidate_render_cache();
    full.ensure_rendered_at(width);
    let source = buf.source();
    assert_eq!(buf.lines(), full.lines(), "source: {source:?}");
    assert_eq!(
        buf.projection_maps(),
        full.projection_maps(),
        "source: {source:?}"
    );
    for row in 0..buf.line_count() {
        assert_eq!(buf.highlights_at(row), full.highlights_at(row));
        let cells = cell_width::text_width(buf.get_line(row).unwrap_or_default());
        for col in 0..=cells + 1 {
            let byte = buf.byte_at_display_pos(row, col);
            assert_eq!(byte, full.byte_at_display_pos(row, col));
            assert!(
                source.is_char_boundary(byte),
                "display ({row}, {col}) maps to byte {byte}, not a char boundary of {source:?}"
            );
        }
    }
    for (byte, _) in source.char_indices().chain([(source.len(), ' ')]) {
        let (row, col) = buf.display_cursor_pos(byte);
        assert_eq!((row, col), full.display_cursor_pos(byte));
        let line = buf.get_line(row).unwrap_or_else(|| {
            panic!("byte {byte} maps to row {row} of {} rows", buf.line_count())
        });
        assert!(
            col <= cell_width::text_width(line),
            "byte {byte} maps past the end of row {row}: column {col} of {line:?}"
        );
    }
}

/// One Mermaid diagram type: header lines, then statements whose `$i`,
/// `$l`, `$a` and `$n` stand for an id, a label, one of `arrows` and a
/// number.
const MARKDOWN: &[&str] = &[
    "# ",
    "## ",
    "###### ",
    "```",
    "```rust",
    "```mermaid\nflowchart LR\nA --> B\n```",
    "~~~",
    "`",
    "**",
    "*",
    "_",
    "__",
    "~~",
    "- ",
    "* ",
    "+ ",
    "1. ",
    "2) ",
    "> ",
    "| a | b |",
    "| --- | :-: |",
    "|",
    "---",
    "***",
    "===",
    "$",
    "$$",
    "\\[",
    "\\]",
    "\\(",
    "\\)",
    "\\frac{a}{b}",
    "x^2",
    "\\sum_{i=0}^n",
    "[link](http://a.b)",
    "<http://a.b>",
    "![img](x.png)",
    "<br>",
    "<div>",
    "&amp;",
    "- [ ] ",
    "- [x] ",
    "\\",
    "    ",
    "\t",
    "\n\n",
    "**Title**",
    "src/main.rs",
    "`code`",
];

const PATCH: &[&str] = &[
    "diff --git a/x b/x\n",
    "diff --git a/a b b/a b\n",
    "diff --git \"a/q\\303\\251\" \"b/q\\303\\251\"\n",
    "--- a/x\n",
    "+++ b/x\n",
    "--- /dev/null\n",
    "+++ /dev/null\n",
    "@@ -1,3 +1,4 @@\n",
    "@@ -0,0 +1 @@\n",
    "@@ -1 +1 @@\n",
    "@@ -1,0 +1,0 @@\n",
    "@@ -4294967295,1 +4294967295,2 @@\n",
    " ctx\n",
    "+add\n",
    "-del\n",
    " \n",
    "+\n",
    "-\n",
    "\\ No newline at end of file\n",
    "index 123..456 100644\n",
    "new file mode 100644\n",
    "deleted file mode 100644\n",
    "rename from a\n",
    "rename to b\n",
    "old mode 100644\n",
    "Binary files a/x and b/x differ\n",
    "GIT binary patch\n",
    "* Unmerged path x\n",
    "\n",
];

const PATH: &[&str] = &[
    "src",
    "main.rs",
    "a b",
    "a",
    "b",
    " b",
    "x ",
    "é",
    "中",
    "\"q\"",
    "back\\slash",
    "tab\there",
    "new\nline",
    "😀",
    "-",
    "@@",
    ".git",
    "dev",
    "null",
];

const CODE: &[&str] = &[
    "fn main() {\n",
    "}\n",
    "    let x = 1;\n",
    "\tlet y = 2;\n",
    "x",
    "\n",
    "\r\n",
    "  ",
    "\t",
    "中文",
    "é",
    "e\u{301}",
    "😀",
    "// comment\n",
];

const PROMPT: &[&str] = &[
    "@",
    "@\"",
    "\"",
    "@Cargo.toml",
    "@src/",
    "@\"a b\"",
    "@\"a\u{301}\"",
    "\t",
    "\n",
    " ",
    "/help",
    "!ls",
    "\u{fffc}",
    "e\u{301}",
    "中",
    "@@",
];

fn markdown_source(u: &mut Unstructured<'_>) -> arbitrary::Result<String> {
    compose(u, MARKDOWN, 64)
}

fn patch_source(u: &mut Unstructured<'_>) -> arbitrary::Result<String> {
    compose(u, PATCH, 48)
}

fn line_source(u: &mut Unstructured<'_>) -> arbitrary::Result<String> {
    Ok(compose(u, CODE, 4)?.replace('\n', ""))
}

/// One to three path segments, none empty and none holding `/` or NUL,
/// which Git paths cannot.
fn path_source(u: &mut Unstructured<'_>) -> arbitrary::Result<String> {
    let segments = u.int_in_range(1..=3)?;
    let mut path = String::new();
    for index in 0..segments {
        if index > 0 {
            path.push('/');
        }
        let mut segment: String = compose(u, PATH, 3)?
            .chars()
            .filter(|&c| c != '/' && c != '\0')
            .collect();
        if segment.is_empty() {
            segment.push('x');
        }
        path.push_str(&segment);
    }
    Ok(path)
}

fn code_source(u: &mut Unstructured<'_>) -> arbitrary::Result<String> {
    compose(u, CODE, 16)
}

fn prompt_source(u: &mut Unstructured<'_>) -> arbitrary::Result<String> {
    compose(u, PROMPT, 24)
}
