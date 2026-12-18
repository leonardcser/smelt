//! Finds the entries of an index: what Git lists, what a walk finds, or the
//! directories and checkouts below a root.

use super::{
    kind_rank, relative_slash_path, slash_path, FileEntry, ItemKind, ProjectKind, ProjectSpec,
    SharedProjectState, Tree,
};
use ignore::WalkBuilder;
use smelt_tools::file_rules::FileRules;
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const GIT_LS_FILES_TIMEOUT: Duration = Duration::from_secs(5);
const PARTIAL_PUBLISH_START: usize = 2_000;
/// How deep the `Directories` and `Checkouts` sources look below their root.
const DIRECTORY_SCAN_DEPTH: usize = 6;

pub(super) fn scan_project(spec: &ProjectSpec, state: &SharedProjectState) {
    if let Ok(mut state) = state.write() {
        state.scanning = true;
        state.scanned = 0;
        state.last_error = None;
    }

    let ProjectSpec { root, kind, rules } = spec;
    let scan = match kind {
        ProjectKind::Git => scan_git_project(root, rules),
        ProjectKind::GitTracked => scan_tracked_project(root),
        ProjectKind::Filesystem | ProjectKind::Shallow => {
            scan_filesystem_project(root, rules, kind.scan_depth(), state)
        }
        ProjectKind::Directories => scan_directories(root, rules, false, state),
        ProjectKind::Checkouts => scan_directories(root, rules, true, state),
    };
    publish_scan(
        state,
        ScanPublish {
            entries: scan.entries,
            files: scan.files,
            dirs: scan.dirs,
            scanned: scan.scanned,
            scanning: false,
            warmup_complete: true,
            error: scan.error,
        },
    );
}

struct ScanResult {
    entries: Vec<FileEntry>,
    files: usize,
    dirs: usize,
    scanned: usize,
    error: Option<String>,
}

impl ScanResult {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            files: 0,
            dirs: 0,
            scanned: 0,
            error: None,
        }
    }

    fn finish(mut self) -> Self {
        self.entries.sort_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then_with(|| kind_rank(a.kind).cmp(&kind_rank(b.kind)))
        });
        self
    }
}

fn scan_tracked_project(root: &Path) -> ScanResult {
    let mut scan = ScanResult::new();
    match git_ls_files(root, &["--cached", "--deduplicate"]) {
        Ok(paths) => {
            let mut seen = HashSet::new();
            for path in paths {
                add_scan_entry(&mut scan, &mut seen, path, ItemKind::File);
            }
        }
        Err(err) => scan.error = Some(format!("git ls-files failed: {err}")),
    }
    scan.finish()
}

fn scan_git_project(root: &Path, rules: &Arc<FileRules>) -> ScanResult {
    let tracked = match git_ls_files(root, &["--cached", "--recurse-submodules"])
        .or_else(|_| git_ls_files(root, &["--cached"]))
    {
        Ok(paths) => paths,
        Err(err) => {
            let mut scan = ScanResult::new();
            scan.error = Some(format!("git ls-files failed: {err}"));
            return scan.finish();
        }
    };
    let (untracked, error) = match git_ls_files(root, &["--others", "--exclude-standard"]) {
        Ok(paths) => (paths, None),
        Err(err) => (
            Vec::new(),
            Some(format!("git ls-files --others failed: {err}")),
        ),
    };

    let mut scan = ScanResult::new();
    scan.error = error;
    let mut seen = HashSet::new();
    let ignored = Tree::new(root, rules, true).shown_files();
    let listed = tracked.into_iter().chain(untracked).chain(ignored);
    for path in listed.filter(|path| !rules.skips(path, false)) {
        add_existing_file(root, &mut scan, &mut seen, path);
    }
    scan.finish()
}

fn git_ls_files(root: &Path, args: &[&str]) -> Result<Vec<String>, String> {
    let stdout = git_ls_files_stdout(root, args)?;
    Ok(stdout
        .split(|b| *b == 0)
        .filter(|raw| !raw.is_empty())
        .filter_map(|raw| normalize_git_path(&String::from_utf8_lossy(raw)))
        .collect())
}

fn git_ls_files_stdout(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let (stdout_path, stdout_file) = create_git_stdout_file()?;
    let spawn = std::process::Command::new("git")
        .arg("ls-files")
        .args(args)
        .arg("-z")
        .current_dir(root)
        .stdout(std::process::Stdio::from(stdout_file))
        .stderr(std::process::Stdio::null())
        .spawn();
    let mut child = match spawn {
        Ok(child) => child,
        Err(err) => {
            let _ = std::fs::remove_file(&stdout_path);
            return Err(err.to_string());
        }
    };

    let deadline = Instant::now() + GIT_LS_FILES_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&stdout_path);
                return Err(format!(
                    "timed out after {}s",
                    GIT_LS_FILES_TIMEOUT.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&stdout_path);
                return Err(err.to_string());
            }
        }
    };

    let stdout = std::fs::read(&stdout_path).map_err(|err| err.to_string());
    let _ = std::fs::remove_file(&stdout_path);
    if !status.success() {
        return Err(status.to_string());
    }
    stdout
}

fn create_git_stdout_file() -> Result<(PathBuf, std::fs::File), String> {
    for attempt in 0..16 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "smelt-git-ls-files-{}-{nanos}-{attempt}.out",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.to_string()),
        }
    }
    Err("could not create git ls-files output file".to_string())
}

fn add_existing_file(root: &Path, scan: &mut ScanResult, seen: &mut HashSet<String>, path: String) {
    let full_path = root.join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
    if full_path.is_file() {
        add_parent_dirs(scan, seen, &path);
        add_scan_entry(scan, seen, path, ItemKind::File);
    }
}

fn scan_filesystem_project(
    root: &Path,
    rules: &Arc<FileRules>,
    max_depth: Option<usize>,
    state: &SharedProjectState,
) -> ScanResult {
    let mut scan = ScanResult::new();
    let mut seen = HashSet::new();
    let mut next_publish = PARTIAL_PUBLISH_START;

    let mut builder = WalkBuilder::new(root);
    let tree = Tree::new(root, rules, false);
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    builder
        .standard_filters(false)
        .hidden(false)
        .ignore(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .parents(false)
        .follow_links(true)
        .max_depth(max_depth)
        .filter_entry(move |entry| {
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            entry.depth() == 0
                || (tree.admits(entry.path(), is_dir)
                    && !is_symlink_escape(&canonical_root, entry.path(), entry.path_is_symlink()))
        });

    for result in builder.build() {
        let entry = match result {
            Ok(entry) => entry,
            Err(err) => {
                if scan.error.is_none() {
                    scan.error = Some(err.to_string());
                }
                continue;
            }
        };
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if entry.path() == root {
            continue;
        }
        let Some(path) = relative_slash_path(root, entry.path()) else {
            continue;
        };
        if file_type.is_dir() {
            // A skipped directory on the way to something shown is listed
            // with the first file found there.
            if !rules.skips(&path, true) {
                add_scan_entry(&mut scan, &mut seen, path, ItemKind::Dir);
            }
        } else if file_type.is_file() {
            if rules.has_show() {
                add_parent_dirs(&mut scan, &mut seen, &path);
            }
            add_scan_entry(&mut scan, &mut seen, path, ItemKind::File);
        }

        publish_partial_scan(state, &scan, &mut next_publish);
    }

    scan.finish()
}

/// List the directories below `root`, or only its Git checkouts, nearest
/// first. Reading each directory once also tells whether it is a checkout.
fn scan_directories(
    root: &Path,
    rules: &FileRules,
    checkouts: bool,
    state: &SharedProjectState,
) -> ScanResult {
    let mut scan = ScanResult::new();
    let mut seen = HashSet::new();
    let mut next_publish = PARTIAL_PUBLISH_START;
    let mut queue = VecDeque::from([(root.to_path_buf(), root.to_path_buf(), 0)]);
    while let Some((dir, rules_root, depth)) = queue.pop_front() {
        let children: Vec<_> = match std::fs::read_dir(&dir) {
            Ok(children) => children.flatten().collect(),
            Err(err) => {
                if depth == 0 {
                    scan.error = Some(err.to_string());
                }
                continue;
            }
        };
        let is_checkout = children.iter().any(|child| child.file_name() == ".git");
        if checkouts && depth > 0 && is_checkout {
            if let Some(path) = relative_slash_path(root, &dir) {
                add_scan_entry(&mut scan, &mut seen, path, ItemKind::Dir);
            }
            continue;
        }
        if depth == DIRECTORY_SCAN_DEPTH {
            continue;
        }
        // Rules start at the project.
        let rules_root = if is_checkout { dir } else { rules_root };
        for child in children {
            if !is_scannable_dir(root, &child) {
                continue;
            }
            let path = child.path();
            let (Some(relative), Some(ruled)) = (
                relative_slash_path(root, &path),
                relative_slash_path(&rules_root, &path),
            ) else {
                continue;
            };
            let hidden = child.file_name().to_string_lossy().starts_with('.');
            let skipped = rules.skips(&ruled, true);
            // The bundled names mean build output inside a project. A
            // checkout with such a name is a project.
            let has_git = (hidden || skipped) && path.join(".git").exists();
            if !has_git && !rules.admits(&ruled, true) {
                continue;
            }
            if !checkouts && (has_git || !skipped) {
                add_scan_entry(&mut scan, &mut seen, relative, ItemKind::Dir);
            }
            if has_git || !hidden || rules.shows(&ruled, true) {
                queue.push_back((path, rules_root.clone(), depth + 1));
            }
        }
        publish_partial_scan(state, &scan, &mut next_publish);
    }
    scan.finish()
}

/// Whether `entry` is a directory, or a link to one outside `root`. Links
/// into `root` would list the same directories twice.
fn is_scannable_dir(root: &Path, entry: &std::fs::DirEntry) -> bool {
    let Ok(file_type) = entry.file_type() else {
        return false;
    };
    if !file_type.is_symlink() {
        return file_type.is_dir();
    }
    std::fs::canonicalize(entry.path()).is_ok_and(|target| {
        target.is_dir() && !target.starts_with(root) && !root.starts_with(&target)
    })
}

/// Show a first scan's entries while it runs. Later scans keep the complete
/// previous entries until they finish.
fn publish_partial_scan(state: &SharedProjectState, scan: &ScanResult, next_publish: &mut usize) {
    if scan.scanned < *next_publish {
        return;
    }
    *next_publish = next_publish.saturating_mul(2).max(scan.scanned + 1);
    if state.read().is_ok_and(|state| state.warmup_complete) {
        return;
    }
    publish_scan(
        state,
        ScanPublish {
            entries: scan.entries.clone(),
            files: scan.files,
            dirs: scan.dirs,
            scanned: scan.scanned,
            scanning: true,
            warmup_complete: false,
            error: None,
        },
    );
}

fn add_parent_dirs(scan: &mut ScanResult, seen: &mut HashSet<String>, path: &str) {
    for (idx, ch) in path.char_indices() {
        if ch == '/' {
            add_scan_entry(scan, seen, path[..idx].to_string(), ItemKind::Dir);
        }
    }
}

fn add_scan_entry(scan: &mut ScanResult, seen: &mut HashSet<String>, path: String, kind: ItemKind) {
    if path.is_empty() || !seen.insert(format!("{}:{path}", kind.as_str())) {
        return;
    }
    match kind {
        ItemKind::File => scan.files += 1,
        ItemKind::Dir => scan.dirs += 1,
    }
    scan.scanned += 1;
    scan.entries.push(FileEntry::new(path, kind));
}

fn normalize_git_path(path: &str) -> Option<String> {
    let path = path.trim_matches('/');
    if path.is_empty() {
        return None;
    }
    slash_path(Path::new(path))
}

struct ScanPublish {
    entries: Vec<FileEntry>,
    files: usize,
    dirs: usize,
    scanned: usize,
    scanning: bool,
    warmup_complete: bool,
    error: Option<String>,
}

fn publish_scan(state: &SharedProjectState, update: ScanPublish) {
    if let Ok(mut state) = state.write() {
        state.entries = Arc::new(update.entries);
        state.files = update.files;
        state.dirs = update.dirs;
        state.scanned = update.scanned;
        state.scanning = update.scanning;
        state.warmup_complete |= update.warmup_complete;
        state.last_error = update.error;
        state.generation = state.generation.saturating_add(1);
        if !update.scanning {
            state.scanned_at = Some(Instant::now());
        }
    }
}

fn is_symlink_escape(canonical_root: &Path, path: &Path, path_is_symlink: bool) -> bool {
    if !path_is_symlink {
        return false;
    }
    std::fs::canonicalize(path)
        .map(|target| !target.starts_with(canonical_root))
        .unwrap_or(true)
}
