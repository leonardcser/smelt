//! What tools know about files: text windows, file kinds, the files the
//! model has read, and edits checked against them. Files themselves are
//! reached through a [`Workspace`].

use crate::workspace::{EntryKind, Workspace, WriteCondition, WriteError};
use std::borrow::Cow;
use std::path::{Path, PathBuf};

pub const TEXT_WINDOW_LINE_LIMIT: usize = 2000;

/// Raw 1-based window with original line endings and bounded line lengths.
pub fn render_text_window(content: &str, offset: usize, limit: usize) -> Option<String> {
    text_window(content, offset, limit, |_, _| {})
}

pub(crate) fn text_window(
    content: &str,
    offset: usize,
    limit: usize,
    mut display: impl FnMut(usize, &str),
) -> Option<String> {
    let start = offset.max(1) - 1;
    let total = content.lines().count();
    if start >= total {
        return (start == 0).then(String::new);
    }
    let end = start.saturating_add(limit).min(total);
    let mut out = if start != 0 || end != total {
        format!("[lines {}-{end} of {total}]\n", start + 1)
    } else {
        String::new()
    };
    for (index, line) in content
        .split_inclusive('\n')
        .enumerate()
        .skip(start)
        .take(limit)
    {
        let body = line
            .strip_suffix("\r\n")
            .or_else(|| line.strip_suffix('\n'))
            .unwrap_or(line);
        let text = smelt_text::grapheme_prefix(body, TEXT_WINDOW_LINE_LIMIT);
        let line_number = index + 1;
        if text.len() < body.len() {
            let marked = format!(
                "{text} [line {line_number} truncated: {} of {} bytes; use shell for the rest]",
                text.len(),
                body.len()
            );
            display(line_number, &marked);
            out.push_str(&marked);
        } else {
            display(line_number, text);
            out.push_str(text);
        }
        out.push_str(smelt_text::slice(line, body.len()..line.len()));
    }
    Some(out)
}

/// What a file holds, judged from its first bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Text,
    Image,
    Pdf,
    Binary,
}

/// What the regular file at `path` holds.
pub fn file_kind(workspace: &dyn Workspace, path: &Path) -> Result<FileKind, String> {
    let meta = workspace.metadata(path).map_err(|e| e.to_string())?;
    if meta.kind != EntryKind::File {
        return Err("not a regular file".into());
    }
    let sample = workspace
        .read(path, Some(8192))
        .map_err(|e| e.to_string())?;
    Ok(classify_sample(
        &sample.bytes,
        sample.len > sample.bytes.len() as u64,
    ))
}

/// What a file holds, judged from `sample`, its first bytes. `has_more` when
/// the file goes on past the sample.
fn classify_sample(sample: &[u8], has_more: bool) -> FileKind {
    if sample.starts_with(b"%PDF-") {
        FileKind::Pdf
    } else if protocol::image::sniff_image_mime(sample).is_some() {
        FileKind::Image
    } else {
        match std::str::from_utf8(sample) {
            Ok(_) => FileKind::Text,
            // A sample may stop inside a valid multibyte character.
            Err(err) if has_more && err.error_len().is_none() => FileKind::Text,
            Err(_) => FileKind::Binary,
        }
    }
}

pub use smelt_paths::write_atomic;

/// `bytes` as text, cut to at most `max_bytes` on a grapheme boundary.
/// Read a few bytes past `max_bytes`, so the cut sees whole characters.
pub fn decode_limited(bytes: &[u8], max_bytes: usize) -> String {
    let decoded = String::from_utf8_lossy(bytes);
    if bytes.len() > max_bytes {
        smelt_text::grapheme_prefix(&decoded, max_bytes).to_string()
    } else {
        decoded.into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_sample_split_inside_utf8_character_is_text() {
        let content = format!("{}─", "a".repeat(8191));
        let sample = &content.as_bytes()[..8192];

        assert!(std::str::from_utf8(sample).is_err());
        assert_eq!(classify_sample(sample, true), FileKind::Text);
    }

    #[test]
    fn incomplete_utf8_at_end_of_file_is_binary() {
        assert_eq!(classify_sample(b"text\xe2", false), FileKind::Binary);
    }

    #[test]
    fn malformed_utf8_inside_sample_is_binary() {
        assert_eq!(classify_sample(b"text\xffmore", true), FileKind::Binary);
    }

    #[test]
    fn render_text_window_truncates_long_lines_on_grapheme_boundary() {
        let long = format!("{}e\u{301}x", "a".repeat(TEXT_WINDOW_LINE_LIMIT - 1));
        let rendered = render_text_window(&long, 1, 1).unwrap();
        assert_eq!(
            rendered,
            format!(
                "{} [line 1 truncated: 1999 of 2003 bytes; use shell for the rest]",
                "a".repeat(TEXT_WINDOW_LINE_LIMIT - 1)
            )
        );
    }

    #[test]
    fn limited_text_does_not_expose_partial_graphemes() {
        let bytes = "e\u{301}x".as_bytes();
        assert_eq!(decode_limited(bytes, 1), "");
        assert_eq!(decode_limited(bytes, "e\u{301}".len()), "e\u{301}");
    }

    #[test]
    fn limited_text_drops_long_partial_graphemes() {
        for grapheme in ["e\u{301}", "9\u{fe0f}", "👩\u{200d}💻", "🇨🇦"] {
            let text = format!("{grapheme}x");
            for budget in 1..grapheme.len() {
                assert_eq!(
                    decode_limited(text.as_bytes(), budget),
                    "",
                    "{grapheme:?} at {budget} bytes"
                );
            }
            assert_eq!(decode_limited(text.as_bytes(), grapheme.len()), grapheme);
        }
    }

    #[test]
    fn limited_text_replaces_invalid_utf8_before_grapheme_truncation() {
        assert_eq!(decode_limited(b"a\xffb", 1), "a");
        assert_eq!(decode_limited(b"a\xffb", 2), "a");
        assert_eq!(decode_limited(b"a\xffb", 3), "a\u{fffd}b");
    }
}

// ── File-state cache ──────────────────────────────────────────────────────

use std::collections::HashMap;
use std::path::Component;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileState {
    pub content: String,
    pub revision: u64,
    // `Some` only for read-provenance entries. Writes leave this `None` so a
    // subsequent read_file doesn't dedup against pre-edit content.
    pub read_range: Option<(usize, usize)>,
}

const MAX_ENTRIES: usize = 100;
const MAX_TOTAL_BYTES: usize = 25 * 1024 * 1024;

/// Collapse `.` and `..` without touching the filesystem. Used as the cache
/// key so `./foo` and `foo/../foo` hit the same entry.
fn normalize_path(p: &str) -> String {
    let path = Path::new(p);
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    if out.as_os_str().is_empty() {
        return p.to_string();
    }
    out.to_string_lossy().into_owned()
}

/// Shared cache of recent file observations. Arc-backed, cheap to clone.
#[derive(Clone, Default)]
pub struct FileStateCache(Arc<Mutex<Inner>>);

#[derive(Default)]
struct Inner {
    entries: HashMap<String, Entry>,
    seq: u64,
    total_bytes: usize,
}

struct Entry {
    state: FileState,
    seq: u64,
}

impl FileStateCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, path: &str) -> Option<FileState> {
        self.with_state(path, Clone::clone)
    }

    fn with_state<T>(&self, path: &str, inspect: impl FnOnce(&FileState) -> T) -> Option<T> {
        let key = normalize_path(path);
        self.0
            .lock()
            .ok()?
            .entries
            .get(&key)
            .map(|entry| inspect(&entry.state))
    }

    pub fn has(&self, path: &str) -> bool {
        let key = normalize_path(path);
        self.0
            .lock()
            .map(|m| m.entries.contains_key(&key))
            .unwrap_or(false)
    }

    pub(crate) fn matches_read(
        &self,
        path: &str,
        content: &str,
        range: (usize, usize),
        revision: u64,
    ) -> bool {
        self.with_state(path, |cached| {
            cached.read_range == Some(range)
                && cached.revision == revision
                && cached.content == content
        })
        .unwrap_or(false)
    }

    /// Cache a read so an identical read can be deduplicated.
    pub fn record_read(&self, path: &str, content: String, range: (usize, usize), revision: u64) {
        self.set(
            path,
            FileState {
                content,
                revision,
                read_range: Some(range),
            },
        );
    }

    /// Remember a write without deduplicating the next read.
    pub fn record_write(&self, path: &str, content: String, revision: u64) {
        self.set(
            path,
            FileState {
                content,
                revision,
                read_range: None,
            },
        );
    }

    /// Insert or replace an entry, evicting oldest entries when either cap is exceeded.
    /// Entries larger than `MAX_TOTAL_BYTES` are silently dropped.
    pub fn set(&self, path: &str, state: FileState) {
        let new_bytes = state.content.len();
        if new_bytes > MAX_TOTAL_BYTES {
            return;
        }
        let key = normalize_path(path);
        let Ok(mut inner) = self.0.lock() else {
            return;
        };
        inner.seq += 1;
        let seq = inner.seq;
        if let Some(old) = inner.entries.remove(&key) {
            inner.total_bytes = inner.total_bytes.saturating_sub(old.state.content.len());
        }
        inner.total_bytes += new_bytes;
        inner.entries.insert(key.clone(), Entry { state, seq });
        while (inner.entries.len() > MAX_ENTRIES || inner.total_bytes > MAX_TOTAL_BYTES)
            && inner.entries.len() > 1
        {
            // Evict the oldest entry that is NOT the one we just inserted.
            let oldest_key = inner
                .entries
                .iter()
                .filter(|(k, _)| **k != key)
                .min_by_key(|(_, e)| e.seq)
                .map(|(k, _)| k.clone());
            let Some(oldest) = oldest_key else { break };
            if let Some(old) = inner.entries.remove(&oldest) {
                inner.total_bytes = inner.total_bytes.saturating_sub(old.state.content.len());
            }
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.0.lock().map(|m| m.entries.len()).unwrap_or(0)
    }
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn cached_state(cache: &FileStateCache, path: &str, noun: &str) -> Result<FileState, String> {
    cache
        .get(path)
        .ok_or_else(|| format!("read the {noun} with read_file before editing"))
}

fn stale(noun: &str) -> String {
    format!(
        "{noun} has been modified since last read; use read_file to read the current contents before editing"
    )
}

fn ensure_cached_state_is_current(
    workspace: &dyn Workspace,
    path: &str,
    cached: &FileState,
    noun: &str,
) -> Result<(), String> {
    match workspace.metadata(Path::new(path)) {
        Ok(current) if current.revision == cached.revision => Ok(()),
        Err(err) => Err(err.to_string()),
        Ok(_) => Err(stale(noun)),
    }
}

fn fresh_cached_state(
    workspace: &dyn Workspace,
    cache: &FileStateCache,
    path: &str,
    noun: &str,
) -> Result<FileState, String> {
    let cached = cached_state(cache, path, noun)?;
    ensure_cached_state_is_current(workspace, path, &cached, noun)?;
    Ok(cached)
}

/// Verify the actual bytes as well as the revision before computing an edit.
/// A workspace may have coarse timestamps or reuse a file identity.
pub fn verified_file_state(
    workspace: &dyn Workspace,
    cache: &FileStateCache,
    path: &str,
    noun: &str,
    expected_revision: Option<u64>,
) -> Result<FileState, String> {
    let cached = cached_state(cache, path, noun)?;
    if expected_revision.is_some_and(|expected| expected != cached.revision) {
        return Err(format!(
            "{noun} changed since edit preparation; read the {noun} again before editing"
        ));
    }
    ensure_cached_state_is_current(workspace, path, &cached, noun)?;
    let read = workspace
        .read(Path::new(path), None)
        .map_err(|e| e.to_string())?;
    if read.revision != cached.revision || read.bytes != cached.content.as_bytes() {
        return Err(stale(noun));
    }
    Ok(cached)
}

/// `None` when safe to proceed; error string when the cache has no prior read,
/// the current file state cannot be inspected, or its revision has changed. `noun`
/// (`"file"` or `"notebook"`) phrases the message for the caller tool.
pub fn staleness_error(
    workspace: &dyn Workspace,
    cache: &FileStateCache,
    path: &str,
    noun: &str,
) -> Option<String> {
    fresh_cached_state(workspace, cache, path, noun).err()
}

/// Writes `contents` over the file at `path` as the model last read it, and
/// remembers the write. `noun` phrases errors for the caller tool.
pub fn checked_replace(
    workspace: &dyn Workspace,
    cache: &FileStateCache,
    path: &str,
    contents: String,
    read_revision: u64,
    noun: &str,
) -> Result<(), String> {
    let written = workspace.write(
        Path::new(path),
        contents.as_bytes(),
        WriteCondition::Unchanged(read_revision),
    );
    let revision = match written {
        Ok(revision) => revision,
        Err(WriteError::Changed) => return Err(stale(noun)),
        Err(error) => return Err(error.to_string()),
    };
    cache.record_write(path, contents, revision);
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditFileOutcome {
    pub old_content: String,
    pub new_content: String,
}

#[derive(Debug)]
pub struct PreparedEditFile {
    pub outcome: EditFileOutcome,
    pub revision: u64,
}

fn validate_edit_file_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("missing required parameter: file_path".into());
    }
    if crate::notebook::is_notebook_path(path) {
        return Err("cannot use edit_file on a Jupyter notebook; use edit_notebook instead".into());
    }
    Ok(())
}

pub fn checked_write_file(
    workspace: &dyn Workspace,
    path: &str,
    content: &str,
    cache: &FileStateCache,
) -> Result<usize, String> {
    if path.is_empty() {
        return Err("missing required parameter: file_path".into());
    }
    let file = Path::new(path);
    if let Some(parent) = file.parent().filter(|p| !p.as_os_str().is_empty()) {
        workspace
            .create_dir_all(parent)
            .map_err(|e| e.to_string())?;
    }
    let create = || workspace.write(file, content.as_bytes(), WriteCondition::Create);
    let written = match cache.get(path) {
        Some(cached) => {
            match workspace.write(
                file,
                content.as_bytes(),
                WriteCondition::Unchanged(cached.revision),
            ) {
                // The file the model read is gone: write it anew.
                Err(WriteError::Missing) => create(),
                written => written,
            }
        }
        None => create(),
    };
    let revision = match written {
        Ok(revision) => revision,
        Err(WriteError::Exists) => {
            return Err("file already exists; use edit_file to modify existing files, or read_file then write_file to replace".into())
        }
        Err(WriteError::Changed) => return Err(stale("file")),
        Err(error) => return Err(error.to_string()),
    };
    cache.record_write(path, content.to_string(), revision);
    Ok(content.len())
}

/// The model writes `\n` for a new line. In a file with CRLF line ends,
/// text of several lines matches only in those ends, and the edit keeps them.
fn in_file_line_ends<'a>(
    content: &str,
    old_string: &'a str,
    new_string: &'a str,
) -> (Cow<'a, str>, Cow<'a, str>) {
    let crlf = |text: &str| Cow::Owned(text.replace("\r\n", "\n").replace('\n', "\r\n"));
    if old_string.contains('\n') && !content.contains(old_string) && content.contains("\r\n") {
        (crlf(old_string), crlf(new_string))
    } else {
        (Cow::Borrowed(old_string), Cow::Borrowed(new_string))
    }
}

#[derive(serde::Deserialize)]
pub(crate) struct Replacement {
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

fn plan_edit_batch(content: String, edits: &[Replacement]) -> Result<EditFileOutcome, String> {
    if edits.is_empty() {
        return Err("edits must not be empty".into());
    }
    let mut ranges = Vec::new();
    for (i, edit) in edits.iter().enumerate() {
        let (old, new) = in_file_line_ends(&content, &edit.old_string, &edit.new_string);
        let error = |message: String| {
            if edits.len() == 1 {
                message
            } else {
                format!("edit {}: {message}", i + 1)
            }
        };
        if old == new {
            return Err(error("old_string and new_string are identical".into()));
        }
        let mut matches = content.match_indices(old.as_ref());
        let Some((first, _)) = matches.next().filter(|_| !old.is_empty()) else {
            return Err(error("old_string not found in file".into()));
        };
        if edit.replace_all {
            ranges.extend(matches.map(|(start, _)| (start..start + old.len(), new.clone())));
        } else {
            let count = 1 + matches.count();
            if count > 1 {
                return Err(error(format!(
                    "old_string matched {count} times; make it unique or set replace_all to true"
                )));
            }
        }
        ranges.push((first..first + old.len(), new));
    }
    ranges.sort_unstable_by_key(|(range, _)| range.start);
    let mut new_content = String::with_capacity(content.len());
    let mut cursor = 0;
    for (range, new) in ranges {
        if range.start < cursor {
            return Err("overlapping edits; merge them into one replacement".into());
        }
        new_content.push_str(smelt_text::slice(&content, cursor..range.start));
        new_content.push_str(&new);
        cursor = range.end;
    }
    new_content.push_str(smelt_text::slice(&content, cursor..content.len()));

    Ok(EditFileOutcome {
        old_content: content,
        new_content,
    })
}

pub(crate) fn checked_plan_edit_batch(
    workspace: &dyn Workspace,
    path: &str,
    edits: &[Replacement],
    cache: &FileStateCache,
) -> Result<PreparedEditFile, String> {
    validate_edit_file_path(path)?;
    let cached = fresh_cached_state(workspace, cache, path, "file")?;
    let outcome = plan_edit_batch(cached.content, edits)?;
    Ok(PreparedEditFile {
        outcome,
        revision: cached.revision,
    })
}

pub fn checked_edit_file(
    workspace: &dyn Workspace,
    path: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
    cache: &FileStateCache,
    expected_revision: Option<u64>,
) -> Result<EditFileOutcome, String> {
    let edit = Replacement {
        old_string: old_string.into(),
        new_string: new_string.into(),
        replace_all,
    };
    checked_edit_batch(workspace, path, &[edit], cache, expected_revision)
}

pub(crate) fn checked_edit_batch(
    workspace: &dyn Workspace,
    path: &str,
    edits: &[Replacement],
    cache: &FileStateCache,
    expected_revision: Option<u64>,
) -> Result<EditFileOutcome, String> {
    validate_edit_file_path(path)?;
    let cached = verified_file_state(workspace, cache, path, "file", expected_revision)?;
    let outcome = plan_edit_batch(cached.content, edits)?;
    checked_replace(
        workspace,
        cache,
        path,
        outcome.new_content.clone(),
        cached.revision,
        "file",
    )?;
    Ok(outcome)
}

#[cfg(test)]
mod edit_file_tests {
    use super::*;
    use crate::workspace::MemoryWorkspace;

    fn plan_edit_file(
        content: String,
        old: &str,
        new: &str,
        replace_all: bool,
    ) -> Result<EditFileOutcome, String> {
        plan_edit_batch(
            content,
            &[Replacement {
                old_string: old.into(),
                new_string: new.into(),
                replace_all,
            }],
        )
    }

    const CONTENT: &str = "alpha\nbeta\nalpha\n";

    const PATH: &str = "/work/a.txt";

    fn workspace_with(content: &str) -> (MemoryWorkspace, FileStateCache, u64) {
        let workspace = MemoryWorkspace::default().with_file(PATH, content);
        let revision = workspace.metadata(Path::new(PATH)).unwrap().revision;
        let cache = FileStateCache::new();
        cache.record_read(PATH, content.into(), (0, 1), revision);
        (workspace, cache, revision)
    }

    #[test]
    fn prepared_edit_rejects_a_newer_read_snapshot() {
        let (workspace, cache, _) = workspace_with("old");
        let prepared = checked_plan_edit_batch(
            &workspace,
            PATH,
            &[Replacement {
                old_string: "old".into(),
                new_string: "new".into(),
                replace_all: false,
            }],
            &cache,
        )
        .unwrap();
        let changed = workspace
            .write(
                Path::new(PATH),
                b"old plus external change",
                WriteCondition::Always,
            )
            .unwrap();
        cache.record_read(PATH, "old plus external change".into(), (0, 1), changed);

        let error = checked_edit_file(
            &workspace,
            PATH,
            "old",
            "new",
            false,
            &cache,
            Some(prepared.revision),
        )
        .unwrap_err();
        assert!(error.contains("changed since edit preparation"));
        assert_eq!(
            workspace.text(Path::new(PATH)).unwrap(),
            "old plus external change"
        );
    }

    #[test]
    fn an_edit_refuses_a_file_changed_since_it_was_read() {
        let (workspace, cache, _) = workspace_with("old");
        workspace
            .write(Path::new(PATH), b"old elsewhere", WriteCondition::Always)
            .unwrap();

        let error =
            checked_edit_file(&workspace, PATH, "old", "new", false, &cache, None).unwrap_err();
        assert!(error.contains("modified since last read"), "{error}");
        assert_eq!(workspace.text(Path::new(PATH)).unwrap(), "old elsewhere");
    }

    #[test]
    fn an_edit_writes_the_file_and_remembers_it() {
        let (workspace, cache, revision) = workspace_with("old");

        checked_edit_file(&workspace, PATH, "old", "new", false, &cache, None).unwrap();

        assert_eq!(workspace.text(Path::new(PATH)).unwrap(), "new");
        let cached = cache.get(PATH).unwrap();
        assert_eq!(cached.content, "new");
        assert_ne!(cached.revision, revision);
    }

    #[test]
    fn writing_needs_a_read_of_an_existing_file() {
        let (workspace, cache, _) = workspace_with("old");
        let unread = "/work/b.txt";
        workspace
            .write(Path::new(unread), b"there", WriteCondition::Always)
            .unwrap();

        let error = checked_write_file(&workspace, unread, "new", &cache).unwrap_err();
        assert!(error.contains("already exists"), "{error}");
        checked_write_file(&workspace, PATH, "replaced", &cache).unwrap();
        checked_write_file(&workspace, "/work/c.txt", "created", &cache).unwrap();
        assert_eq!(workspace.text(Path::new(PATH)).unwrap(), "replaced");
        assert_eq!(workspace.text(Path::new("/work/c.txt")).unwrap(), "created");
    }

    #[test]
    fn planner_replaces_one_unique_match() {
        assert_eq!(
            plan_edit_file(CONTENT.into(), "beta", "gamma", false),
            Ok(EditFileOutcome {
                old_content: CONTENT.into(),
                new_content: "alpha\ngamma\nalpha\n".into(),
            })
        );
    }

    #[test]
    fn planner_replaces_all_matches() {
        assert_eq!(
            plan_edit_file(CONTENT.into(), "alpha", "gamma", true),
            Ok(EditFileOutcome {
                old_content: CONTENT.into(),
                new_content: "gamma\nbeta\ngamma\n".into(),
            })
        );
    }

    #[test]
    fn planner_matches_lines_in_crlf_file_and_keeps_its_line_ends() {
        let content = "alpha = 1\r\nbeta = 2\r\n";
        assert_eq!(
            plan_edit_file(
                content.into(),
                "alpha = 1\nbeta = 2",
                "alpha = 1\nbeta = 3",
                false
            )
            .map(|outcome| outcome.new_content),
            Ok("alpha = 1\r\nbeta = 3\r\n".into())
        );
    }

    #[test]
    fn planner_rejects_invalid_edits() {
        for (old_string, new_string, replace_all, expected) in [
            (
                "alpha",
                "alpha",
                false,
                "old_string and new_string are identical",
            ),
            ("", "gamma", false, "old_string not found in file"),
            ("missing", "gamma", false, "old_string not found in file"),
            (
                "alpha",
                "gamma",
                false,
                "old_string matched 2 times; make it unique or set replace_all to true",
            ),
        ] {
            assert_eq!(
                plan_edit_file(CONTENT.into(), old_string, new_string, replace_all),
                Err(expected.into())
            );
        }
    }
}

#[cfg(test)]
mod file_state_tests {
    use super::*;
    use std::path::MAIN_SEPARATOR_STR;

    fn sep(s: &str) -> String {
        s.replace('/', MAIN_SEPARATOR_STR)
    }

    fn state(content: &str, revision: u64, range: Option<(usize, usize)>) -> FileState {
        FileState {
            content: content.to_string(),
            revision,
            read_range: range,
        }
    }

    #[test]
    fn normalize_strips_curdir() {
        assert_eq!(normalize_path("./foo/bar"), sep("foo/bar"));
        assert_eq!(normalize_path("foo/./bar"), sep("foo/bar"));
    }

    #[test]
    fn normalize_collapses_parent_dir() {
        assert_eq!(normalize_path("/a/b/../c"), sep("/a/c"));
        assert_eq!(normalize_path("/a/b/../../c"), sep("/c"));
    }

    #[test]
    fn normalize_preserves_absolute() {
        assert_eq!(normalize_path("/abs/path"), sep("/abs/path"));
    }

    #[test]
    fn normalize_empty_returns_input() {
        assert_eq!(normalize_path(""), "");
    }

    #[test]
    fn normalize_single_component() {
        assert_eq!(normalize_path("foo"), "foo");
    }

    #[test]
    fn normalize_leading_parent_kept() {
        assert_eq!(normalize_path("../foo"), sep("../foo"));
    }

    #[test]
    fn set_and_get_roundtrip() {
        let c = FileStateCache::new();
        c.set("/tmp/a.txt", state("hello", 100, Some((1, 2000))));
        let got = c.get("/tmp/a.txt").unwrap();
        assert_eq!(got.content, "hello");
        assert_eq!(got.revision, 100);
        assert_eq!(got.read_range, Some((1, 2000)));
    }

    #[test]
    fn get_misses_on_unknown_path() {
        let c = FileStateCache::new();
        assert!(c.get("/nope").is_none());
        assert!(!c.has("/nope"));
    }

    #[test]
    fn has_returns_true_after_set() {
        let c = FileStateCache::new();
        c.set("/tmp/x", state("x", 1, None));
        assert!(c.has("/tmp/x"));
    }

    #[test]
    fn set_replaces_existing_entry_and_updates_bytes() {
        let c = FileStateCache::new();
        c.set("/tmp/a", state("aaaa", 1, None));
        c.set("/tmp/a", state("bb", 2, None));
        let got = c.get("/tmp/a").unwrap();
        assert_eq!(got.content, "bb");
        assert_eq!(got.revision, 2);
        assert_eq!(c.len(), 1);
    }

    #[test]
    fn normalized_paths_hit_same_entry() {
        let c = FileStateCache::new();
        c.set("/tmp/./foo", state("x", 1, None));
        assert!(c.has("/tmp/foo"));
        assert!(c.has("/tmp/bar/../foo"));
    }

    #[test]
    fn eviction_removes_oldest_on_entry_overflow() {
        let c = FileStateCache::new();
        for i in 0..(MAX_ENTRIES + 5) {
            c.set(&format!("/tmp/f{i}"), state("x", i as u64, None));
        }
        assert_eq!(c.len(), MAX_ENTRIES);
        // Oldest 5 should be gone.
        for i in 0..5 {
            assert!(
                !c.has(&format!("/tmp/f{i}")),
                "oldest entry f{i} should have been evicted"
            );
        }
        // The most recent should all be present.
        for i in 5..(MAX_ENTRIES + 5) {
            assert!(c.has(&format!("/tmp/f{i}")), "recent f{i} should remain");
        }
    }

    #[test]
    fn eviction_removes_oldest_on_byte_overflow() {
        let c = FileStateCache::new();
        // Half the cap each - third insertion should evict the first.
        let big = "x".repeat(MAX_TOTAL_BYTES / 2 + 1);
        c.set("/tmp/a", state(&big, 1, None));
        c.set("/tmp/b", state(&big, 2, None));
        c.set("/tmp/c", state(&big, 3, None));
        assert!(!c.has("/tmp/a"));
        assert!(c.has("/tmp/c"));
    }

    #[test]
    fn entry_exceeding_total_cap_is_not_cached() {
        let c = FileStateCache::new();
        let too_big = "x".repeat(MAX_TOTAL_BYTES + 1);
        c.set("/tmp/huge", state(&too_big, 1, None));
        assert!(!c.has("/tmp/huge"));
        assert_eq!(c.len(), 0);
    }
}
