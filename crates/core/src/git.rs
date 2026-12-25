//! Git snapshots and explicit file-level index operations, off the UI thread.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use smelt_transcript::diff::DiffView;

mod parallel;
pub mod repo;
pub mod review;

pub struct DiffSnapshot {
    pub root: PathBuf,
    pub view: Arc<DiffView>,
    /// Branch state of a working-tree snapshot; comparisons have none.
    pub tracking: Option<Tracking>,
}

/// Where the checkout stands relative to its upstream branch.
#[derive(Debug, Default)]
pub struct Tracking {
    /// Checked-out branch, or `None` on a detached HEAD.
    pub branch: Option<String>,
    /// `HEAD` commit, or `None` in a repository without commits.
    pub head: Option<String>,
    /// Upstream of `branch`, such as `origin/main`, when one is configured
    /// and still exists.
    pub upstream: Option<String>,
    /// Commits on `HEAD` that the upstream lacks, newest first, one page at most.
    pub unpushed: Vec<review::Commit>,
    /// Commits on the upstream that `HEAD` lacks, newest first, one page at most.
    pub unpulled: Vec<review::Commit>,
    /// Full counts, which exceed the lists when they were truncated.
    pub ahead: usize,
    pub behind: usize,
    /// Multi-step operation in progress: `rebase`, `merge`, `cherry-pick`,
    /// `revert` or `bisect`.
    pub operation: Option<&'static str>,
}

impl Tracking {
    /// The non-empty commit lists a file tree shows after its file sections.
    /// A checkout without an upstream has none.
    fn commit_sections(&self) -> Vec<smelt_transcript::diff::tree::CommitSection> {
        use smelt_transcript::diff::tree::{CommitList, CommitRow, CommitSection};
        let Some(upstream) = &self.upstream else {
            return Vec::new();
        };
        [
            (CommitList::Unpushed, self.ahead, &self.unpushed),
            (CommitList::Unpulled, self.behind, &self.unpulled),
        ]
        .into_iter()
        .filter(|(_, total, _)| *total > 0)
        .map(|(list, total, commits)| CommitSection {
            list,
            upstream: upstream.clone(),
            total,
            commits: commits
                .iter()
                .map(|commit| CommitRow {
                    id: commit.id.clone(),
                    subject: commit.subject.clone(),
                })
                .collect(),
        })
        .collect()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct FileStatus {
    pub index: char,
    pub worktree: char,
}

impl FileStatus {
    /// Whether a merge left the file in conflict.
    fn unmerged(&self) -> bool {
        matches!(
            (self.index, self.worktree),
            ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D')
        )
    }
}

pub(crate) type Status = HashMap<Vec<u8>, FileStatus>;

#[cfg(test)]
fn file_status(file: &smelt_transcript::diff::File, status: &Status) -> (char, char) {
    let mut columns = status
        .get(&file.raw_path)
        .map_or((' ', ' '), |s| (s.index, s.worktree));
    if file.raw_path != file.raw_old_path {
        if let Some(old) = status.get(&file.raw_old_path) {
            if old.index == 'D' && matches!(columns.0, ' ' | 'A') {
                columns.0 = 'R';
            }
            if old.worktree == 'D' {
                columns.1 = 'R';
            }
        }
    }
    columns
}

/// File states plus branch, upstream and ahead/behind counts, all from one
/// `git status`. Branch fields fill `tracking`; its commit lists stay empty.
/// Renames are not paired: each side of one is its own entry, an addition
/// and a deletion, however the diff pairs them.
async fn read_status(
    root: &Path,
    paths: &Pathspec,
    cancel: &CancellationToken,
) -> Result<(Status, Tracking), String> {
    let mut argv = args(&[
        "status",
        "--porcelain=v2",
        "--branch",
        "--no-renames",
        "-z",
        "--untracked-files=all",
        "--ignore-submodules=none",
        "--",
    ]);
    argv.extend(paths.args());
    let output = checked(git(root, &argv, cancel).await?)?;
    parse_status(&output)
}

fn parse_status(output: &[u8]) -> Result<(Status, Tracking), String> {
    let invalid = || "invalid Git status record".to_string();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    // `.` marks an unchanged side in porcelain v2.
    let column = |byte: u8| if byte == b'.' { ' ' } else { char::from(byte) };
    let mut status = Status::new();
    let mut tracking = Tracking::default();
    let mut upstream_exists = false;
    let fields = output
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty());
    for field in fields {
        if let Some(header) = field.strip_prefix(b"# ") {
            let mut parts = header.splitn(2, |byte| *byte == b' ');
            let (key, value) = (parts.next().unwrap_or_default(), parts.next());
            let value = value.filter(|value| !value.starts_with(b"("));
            match key {
                b"branch.oid" => tracking.head = value.map(text),
                b"branch.head" => tracking.branch = value.map(text),
                b"branch.upstream" => tracking.upstream = value.map(text),
                // Only printed while the upstream exists.
                b"branch.ab" => {
                    upstream_exists = true;
                    let counts = text(value.unwrap_or_default());
                    // `+<ahead> -<behind>`
                    let mut counts = counts
                        .split(' ')
                        .map(|count| count.trim_start_matches(['+', '-']).parse().unwrap_or(0));
                    tracking.ahead = counts.next().unwrap_or(0);
                    tracking.behind = counts.next().unwrap_or(0);
                }
                _ => {}
            }
            continue;
        }
        // Ordinary and unmerged records name their path after a fixed
        // number of space-separated fields; untracked ones after one.
        let kind = field[0];
        let spaces = match kind {
            b'1' => 8,
            b'u' => 10,
            b'?' => 1,
            _ => continue,
        };
        let mut parts = field.splitn(spaces + 1, |byte| *byte == b' ');
        let path = parts.nth(spaces).ok_or_else(invalid)?.to_vec();
        if kind == b'?' {
            // A path deleted from the index can also be untracked on disk.
            status
                .entry(path)
                .and_modify(|file| file.worktree = '?')
                .or_insert(FileStatus {
                    index: ' ',
                    worktree: '?',
                });
            continue;
        }
        let xy = field.get(2..4).ok_or_else(invalid)?;
        status.insert(
            path,
            FileStatus {
                index: column(xy[0]),
                worktree: column(xy[1]),
            },
        );
    }
    // A configured upstream that was deleted counts as none, so a push sets
    // a new one.
    if !upstream_exists {
        tracking.upstream = None;
    }
    Ok((status, tracking))
}

#[derive(Clone, Copy)]
pub(crate) enum IndexAction {
    Stage,
    Unstage,
    Toggle,
}

/// Mutate only the selected files' index entries in one Git operation. A toggle
/// acts on their shared section, not another section containing the same paths.
pub(crate) async fn update_index(
    root: PathBuf,
    files: &[smelt_transcript::diff::File],
    action: IndexAction,
    cancel: CancellationToken,
) -> Result<(), String> {
    let Some(first) = files.first() else {
        return Ok(());
    };
    if first.section == smelt_transcript::diff::Section::Changes {
        return Err("historical comparisons are read-only".into());
    }
    if files.iter().any(|file| file.section != first.section) {
        return Err("index selection must belong to one section".into());
    }
    let (status, tracking) = read_status(&root, &Pathspec::default(), &cancel).await?;
    let stage = match action {
        IndexAction::Stage => true,
        IndexAction::Unstage => false,
        IndexAction::Toggle => first.section == smelt_transcript::diff::Section::Unstaged,
    };
    let mut paths = Vec::new();
    for file in files {
        if let Some(current) = status.get(&file.raw_path) {
            if if stage {
                current.worktree != ' '
            } else {
                current.index != ' '
            } {
                paths.push(file.raw_path.clone());
            }
        }
        if file.raw_old_path != file.raw_path {
            if let Some(old) = status.get(&file.raw_old_path) {
                if if stage {
                    old.worktree == 'D'
                } else {
                    old.index == 'D'
                } {
                    paths.push(file.raw_old_path.clone());
                }
            }
        }
    }
    paths.sort();
    paths.dedup();
    if paths.is_empty() {
        return Ok(());
    }
    if !stage
        && status.iter().any(|(other, state)| {
            if state.index == ' ' || paths.binary_search(other).is_ok() {
                return false;
            }
            let selected_ancestor = other.iter().enumerate().any(|(end, byte)| {
                *byte == b'/'
                    && paths
                        .binary_search_by(|path| path.as_slice().cmp(&other[..end]))
                        .is_ok()
            });
            selected_ancestor
                || (state.index != 'D' && {
                    let mut prefix = other.clone();
                    prefix.push(b'/');
                    let descendant = paths.partition_point(|path| path < &prefix);
                    paths
                        .get(descendant)
                        .is_some_and(|path| path.starts_with(&prefix))
                })
        })
    {
        return Err(
            "conflicting staged paths: unstage the conflicting directory changes first".into(),
        );
    }
    let input = nul_list(&paths);
    let argv = if stage {
        // update-index consumes exact file names, including deletions. A literal
        // `git add` pathspec would also stage an unrelated replacement directory.
        args(&["update-index", "--add", "--remove", "-z", "--stdin"])
    } else {
        let base = match tracking.head {
            Some(head) => head,
            None => empty_tree(&root, &cancel).await?,
        };
        let mut argv = args(&["reset", "--quiet"]);
        argv.push(OsString::from(base));
        argv.extend(args(&["--pathspec-from-file=-", "--pathspec-file-nul"]));
        argv
    };
    checked(git_input(&root, &argv, &input, &cancel).await?)?;
    Ok(())
}

/// Throw away the selected unstaged changes: tracked files return to their
/// staged content and new files, untracked or intent-to-add, are deleted.
/// Staged changes stay.
pub(crate) async fn discard(
    root: PathBuf,
    files: &[smelt_transcript::diff::File],
    cancel: CancellationToken,
) -> Result<(), String> {
    if files
        .iter()
        .any(|file| file.section != smelt_transcript::diff::Section::Unstaged)
    {
        return Err("only unstaged changes can be discarded".into());
    }
    let (status, _) = read_status(&root, &Pathspec::default(), &cancel).await?;
    let (mut tracked, mut intended, mut untracked) = (Vec::new(), Vec::new(), Vec::new());
    for file in files {
        let path = file.raw_path.clone();
        // A renamed file's old path is still in the index.
        if file.raw_old_path != path {
            tracked.push(file.raw_old_path.clone());
        }
        match status.get(&path).map(|state| state.worktree) {
            Some(' ') | None => {}
            Some('?') => untracked.push(path),
            // `git add -N` records an empty entry: restoring it would empty
            // the file, so drop the entry and delete it like an untracked one.
            Some('A') => {
                intended.push(path.clone());
                untracked.push(path);
            }
            Some(_) => tracked.push(path),
        }
    }
    if !tracked.is_empty() {
        let argv = args(&[
            "restore",
            "--worktree",
            "--pathspec-from-file=-",
            "--pathspec-file-nul",
        ]);
        checked(git_input(&root, &argv, &nul_list(&tracked), &cancel).await?)?;
    }
    if !intended.is_empty() {
        let argv = args(&["update-index", "--force-remove", "-z", "--stdin"]);
        checked(git_input(&root, &argv, &nul_list(&intended), &cancel).await?)?;
    }
    // Git holds no copy of these files, so only they are removed.
    for path in untracked {
        let path = root.join(path_bytes(path));
        tokio::fs::remove_file(&path)
            .await
            .map_err(|error| format!("remove {}: {error}", path.display()))?;
    }
    Ok(())
}

/// What a hunk change does to the changes it selects.
#[derive(Clone, Copy)]
pub(crate) enum HunkAction {
    Index(IndexAction),
    Discard,
}

/// Stage, unstage or discard the changes `selection` picks from `diff`.
/// Modified text files change through one `git apply`: whole, or only their
/// selected hunks. It must match the index or worktree, so a stale snapshot
/// fails and changes none of them. Other files, such as new, deleted,
/// renamed or binary ones, change only whole, as [`update_index`] and
/// [`discard`] change them, after the patch applies.
pub(crate) async fn change_hunks(
    root: PathBuf,
    diff: &smelt_transcript::diff::Diff,
    selection: &smelt_transcript::diff::Selection,
    action: HunkAction,
    cancel: CancellationToken,
) -> Result<(), String> {
    use smelt_transcript::diff::Section;
    let files = &diff.files;
    let mut chosen = selection.files();
    let Some(first) = chosen.next() else {
        return Ok(());
    };
    let section = files[first].section;
    if chosen.any(|file| files[file].section != section) {
        return Err("select changes of one section".into());
    }
    if section == Section::Changes {
        return Err("historical comparisons are read-only".into());
    }
    let patchable = |file: usize| !files[file].binary && files[file].status == "M";
    if let Some((file, _)) = selection.partial.iter().find(|(file, _)| !patchable(*file)) {
        return Err(format!(
            "{} changes only as a whole; select all of it",
            files[*file].path
        ));
    }
    let unstaged = section == Section::Unstaged;
    // Which way the patch applies: forward stages, backwards unstages or
    // discards, and only discarding touches the worktree.
    let (apply, reverse, cached) = match action {
        HunkAction::Index(IndexAction::Stage) => (unstaged, false, true),
        HunkAction::Index(IndexAction::Unstage) => (!unstaged, true, true),
        HunkAction::Index(IndexAction::Toggle) => (true, !unstaged, true),
        HunkAction::Discard if unstaged => (true, true, false),
        HunkAction::Discard => return Err("only unstaged changes can be discarded".into()),
    };
    if !apply {
        return Ok(());
    }
    let (patched, whole): (Vec<usize>, Vec<usize>) = selection
        .whole
        .iter()
        .copied()
        .partition(|&file| patchable(file));
    let mut parts = selection.partial.clone();
    parts.extend(
        patched
            .into_iter()
            .map(|file| (file, vec![diff.file_lines(file)])),
    );
    if !parts.is_empty() {
        let mut argv = args(&["apply", "--whitespace=nowarn"]);
        if cached {
            argv.push("--cached".into());
        }
        if reverse {
            argv.push("--reverse".into());
        }
        argv.push("-".into());
        let patch = diff.patch(&parts, reverse);
        let patch = patch.ok_or("the text of the changes is not here")?;
        checked(git_input(&root, &argv, patch.as_bytes(), &cancel).await?)?;
    }
    let whole: Vec<_> = whole.into_iter().map(|file| files[file].clone()).collect();
    if whole.is_empty() {
        return Ok(());
    }
    match action {
        HunkAction::Index(action) => update_index(root, &whole, action, cancel).await,
        HunkAction::Discard => discard(root, &whole, cancel).await,
    }
}

/// Paths as NUL-terminated stdin for `-z --stdin` and `--pathspec-file-nul`.
fn nul_list(paths: &[Vec<u8>]) -> Vec<u8> {
    paths
        .iter()
        .flat_map(|path| path.iter().copied().chain([0]))
        .collect()
}

/// The empty tree, which an unborn branch and a root commit compare against.
async fn empty_tree(root: &Path, cancel: &CancellationToken) -> Result<String, String> {
    let id = checked(
        git(
            root,
            &args(&["hash-object", "-t", "tree", "--stdin"]),
            cancel,
        )
        .await?,
    )?;
    Ok(String::from_utf8_lossy(&id).trim().to_string())
}

/// One `git` process.
struct Call {
    args: Vec<OsString>,
    /// Its paths name files. Otherwise they are pathspecs.
    literal: bool,
    input: Option<Vec<u8>>,
    /// The index to use instead of the repository's own.
    index: Option<PathBuf>,
}

impl Call {
    fn new(args: Vec<OsString>) -> Self {
        Self {
            args,
            literal: false,
            input: None,
            index: None,
        }
    }

    async fn run(
        &self,
        root: &Path,
        cancel: &CancellationToken,
    ) -> Result<std::process::Output, String> {
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        let mut command = Command::new("git");
        command.current_dir(root).args([
            "--no-pager",
            "-c",
            "core.quotePath=true",
            "-c",
            "diff.suppressBlankEmpty=false",
            // Unlike other reads, `git diff` updates the index even when
            // optional locks are off.
            "-c",
            "diff.autoRefreshIndex=false",
        ]);
        if self.literal {
            command.arg("--literal-pathspecs");
        }
        if let Some(index) = &self.index {
            command
                .args(["-c", "core.splitIndex=false", "-c", "core.fsmonitor=false"])
                .env("GIT_INDEX_FILE", index);
        }
        command
            .args(&self.args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(if self.input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let output = async {
            let mut child = command.spawn()?;
            let stdin = child.stdin.take();
            let write = async {
                if let (Some(mut stdin), Some(input)) = (stdin, &self.input) {
                    stdin.write_all(input).await?;
                }
                Ok::<_, std::io::Error>(())
            };
            let (_, output) = tokio::try_join!(write, child.wait_with_output())?;
            Ok::<_, std::io::Error>(output)
        };
        tokio::select! {
            _ = cancel.cancelled() => Err("cancelled".into()),
            result = output => result.map_err(|error| format!("git: {error}")),
        }
    }
}

/// Run a Git command that reads. Its paths are pathspecs.
async fn git(
    root: &Path,
    args: &[OsString],
    cancel: &CancellationToken,
) -> Result<std::process::Output, String> {
    Call::new(args.to_vec()).run(root, cancel).await
}

/// Run a Git command on what it reads from `input`. Its paths are literal.
async fn git_input(
    root: &Path,
    args: &[OsString],
    input: &[u8],
    cancel: &CancellationToken,
) -> Result<std::process::Output, String> {
    let call = Call {
        literal: true,
        input: Some(input.to_vec()),
        ..Call::new(args.to_vec())
    };
    call.run(root, cancel).await
}

fn operation(git_dir: &Path) -> Option<&'static str> {
    [
        ("rebase-merge", "rebase"),
        ("rebase-apply", "rebase"),
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
        ("BISECT_LOG", "bisect"),
    ]
    .into_iter()
    .find(|(marker, _)| git_dir.join(marker).exists())
    .map(|(_, name)| name)
}

fn args(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

/// Paths a Git read is limited to, in Git pathspec syntax, so globs such as
/// `*.rs` work. Each is absolute, so it means the same in whichever directory
/// Git runs. Empty covers the whole repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pathspec(Vec<PathBuf>);

impl Pathspec {
    /// `paths` relative to `base`, unless absolute. `base` is resolved to its
    /// real path, the one Git compares against its worktree.
    pub fn resolve(base: &Path, paths: &[String]) -> Self {
        let base = std::fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf());
        Self(paths.iter().map(|path| base.join(path)).collect())
    }

    /// The arguments after `--`.
    fn args(&self) -> Vec<OsString> {
        self.0
            .iter()
            .map(|path| path.as_os_str().to_owned())
            .collect()
    }
}

fn checked(output: std::process::Output) -> Result<Vec<u8>, String> {
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

fn path_bytes(bytes: Vec<u8>) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(bytes)
    }
    #[cfg(not(unix))]
    {
        OsString::from(String::from_utf8_lossy(&bytes).as_ref())
    }
}

/// Run `work` off the async threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| format!("diff: {error}"))
}

/// How much of the working tree's changes to load.
#[derive(Clone, Copy)]
pub enum Detail {
    /// The changed files and the branch, all from one `git status`.
    Files,
    /// Every changed line as well, with `context` lines around each change,
    /// and the commits to push and pull.
    Patches { context: usize },
}

/// Unstaged and staged changes of the repository at `cwd`, limited to `paths`.
pub async fn working_diff(
    cwd: PathBuf,
    paths: Pathspec,
    detail: Detail,
    cancel: CancellationToken,
) -> Result<DiffSnapshot, String> {
    tokio::time::timeout(
        Duration::from_secs(120),
        load_working_diff(cwd, paths, detail, cancel),
    )
    .await
    .map_err(|_| "git diff timed out after 120 seconds".to_string())?
}

async fn load_working_diff(
    cwd: PathBuf,
    paths: Pathspec,
    detail: Detail,
    cancel: CancellationToken,
) -> Result<DiffSnapshot, String> {
    let dirs_args = args(&["rev-parse", "--show-toplevel", "--absolute-git-dir"]);
    let (dirs, status, empty_tree) = tokio::join!(
        git(&cwd, &dirs_args, &cancel),
        read_status(&cwd, &paths, &cancel),
        empty_tree(&cwd, &cancel),
    );
    let mut dirs = checked(dirs?)?;
    if dirs.last() == Some(&b'\n') {
        dirs.pop();
    }
    let split = dirs
        .iter()
        .rposition(|byte| *byte == b'\n')
        .ok_or("git rev-parse: missing repository paths")?;
    let git_dir = PathBuf::from(path_bytes(dirs.split_off(split + 1)));
    dirs.pop();
    let root = PathBuf::from(path_bytes(dirs));
    let (status, mut tracking) = status?;
    let empty_tree = empty_tree?;
    tracking.operation = operation(&git_dir);
    let Detail::Patches { context } = detail else {
        let view =
            blocking(move || Arc::new(DiffView::new(Arc::new(parallel::listed(&status)), 0)));
        return Ok(DiffSnapshot {
            root,
            view: view.await?,
            tracking: Some(tracking),
        });
    };
    // Commit lists exist only when the counts say there is something to list.
    let commits = |count: usize, range: &'static str| {
        let (root, cancel) = (&root, &cancel);
        async move {
            if count == 0 {
                return Ok(Vec::new());
            }
            // The commit lists describe the branch, so they cover every path.
            Ok(review::log(root, range, 0, &Pathspec::default(), cancel)
                .await?
                .0)
        }
    };
    let (diff, unpushed, unpulled) = tokio::try_join!(
        parallel::working(
            &root,
            &status,
            &paths,
            tracking.head.is_some(),
            &empty_tree,
            &cancel,
        ),
        commits(tracking.ahead, "@{upstream}..HEAD"),
        commits(tracking.behind, "HEAD..@{upstream}"),
    )?;
    tracking.unpushed = unpushed;
    tracking.unpulled = unpulled;
    let commits = tracking.commit_sections();
    let view = blocking(move || Arc::new(DiffView::with_commits(Arc::new(diff), context, commits)))
        .await?;
    Ok(DiffSnapshot {
        root,
        view,
        tracking: Some(tracking),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_buffer::document::RowSource;
    #[cfg(unix)]
    use smelt_transcript::diff::Diff;
    use smelt_transcript::diff::Section;

    fn run(root: &Path, argv: &[&str]) {
        let output = std::process::Command::new("git")
            .current_dir(root)
            .args(argv)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    async fn file_states(root: &Path) -> Status {
        read_status(root, &Pathspec::default(), &CancellationToken::new())
            .await
            .unwrap()
            .0
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        run(dir.path(), &["init", "-qb", "main"]);
        run(dir.path(), &["config", "user.name", "test"]);
        run(
            dir.path(),
            &["config", "user.email", "test@example.invalid"],
        );
        run(dir.path(), &["config", "merge.conflictStyle", "merge"]);
        dir
    }

    async fn tracking(root: PathBuf) -> Tracking {
        working_diff(
            root,
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap()
        .tracking
        .unwrap()
    }

    #[tokio::test]
    async fn tracking_lists_unpushed_and_unpulled_commits_from_local_refs() {
        let dir = repo();
        let origin = dir.path().join("origin.git");
        let work = dir.path().join("work");
        let other = dir.path().join("other");
        run(
            dir.path(),
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                origin.to_str().unwrap(),
            ],
        );
        for clone in [&work, &other] {
            run(
                dir.path(),
                &[
                    "clone",
                    "-q",
                    origin.to_str().unwrap(),
                    clone.to_str().unwrap(),
                ],
            );
            run(clone, &["config", "user.name", "test"]);
            run(clone, &["config", "user.email", "test@example.invalid"]);
        }
        std::fs::write(work.join("file"), "base\n").unwrap();
        run(&work, &["add", "."]);
        run(&work, &["commit", "-qm", "base"]);
        run(&work, &["push", "-q", "-u", "origin", "main"]);
        run(&other, &["pull", "-q", "origin", "main"]);
        std::fs::write(other.join("theirs"), "a\nb\n").unwrap();
        run(&other, &["add", "."]);
        run(&other, &["commit", "-qm", "theirs"]);
        run(&other, &["push", "-q", "origin", "main"]);
        std::fs::write(work.join("file"), "ours\n").unwrap();
        run(&work, &["commit", "-qam", "ours"]);

        let stale = tracking(work.clone()).await;
        assert_eq!(stale.branch.as_deref(), Some("main"));
        assert_eq!(stale.upstream.as_deref(), Some("origin/main"));
        assert_eq!((stale.ahead, stale.behind), (1, 0), "no fetch runs");

        run(&work, &["fetch", "-q"]);
        let status = tracking(work.clone()).await;
        assert_eq!((status.ahead, status.behind), (1, 1));
        let subjects = |commits: &[review::Commit]| {
            commits
                .iter()
                .map(|c| c.subject.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(subjects(&status.unpushed), ["ours"]);
        assert_eq!(subjects(&status.unpulled), ["theirs"]);
        assert_eq!(status.operation, None);

        let merge = std::process::Command::new("git")
            .current_dir(&work)
            .args(["merge", "--no-commit", "--no-ff", "origin/main"])
            .output()
            .unwrap();
        assert!(
            merge.status.success(),
            "{}",
            String::from_utf8_lossy(&merge.stderr)
        );
        let merging = tracking(work.clone()).await;
        assert_eq!(merging.operation, Some("merge"));

        run(&other, &["checkout", "-qb", "gone"]);
        run(&other, &["push", "-q", "-u", "origin", "gone"]);
        run(&other, &["push", "-q", "origin", "--delete", "gone"]);
        run(&other, &["fetch", "-q", "--prune"]);
        assert_eq!(
            tracking(other).await.upstream,
            None,
            "a deleted upstream counts as none"
        );
    }

    #[tokio::test]
    async fn tracking_reports_detached_and_unborn_heads_without_upstream() {
        let dir = repo();
        let root = dir.path().to_path_buf();
        let unborn = tracking(root.clone()).await;
        assert_eq!(unborn.branch.as_deref(), Some("main"));
        assert_eq!((unborn.head, unborn.upstream), (None, None));

        std::fs::write(root.join("file"), "base\n").unwrap();
        run(&root, &["add", "."]);
        run(&root, &["commit", "-qm", "base"]);
        run(&root, &["checkout", "-q", "--detach"]);
        let detached = tracking(root).await;
        assert_eq!(detached.branch, None);
        assert!(detached.head.is_some());
        assert_eq!(detached.upstream, None);
    }

    fn repository_files(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        let mut files = std::collections::BTreeMap::new();
        for entry in std::fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(repository_files(&path));
            } else {
                files.insert(path.clone(), std::fs::read(path).unwrap());
            }
        }
        files
    }

    #[tokio::test]
    async fn working_snapshot_includes_staged_unstaged_untracked_renames_and_binary() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run(root, &["init", "-q"]);
        run(root, &["config", "user.name", "test"]);
        run(root, &["config", "user.email", "test@example.invalid"]);
        std::fs::write(root.join("tracked"), "base\n").unwrap();
        std::fs::write(root.join("rename me"), "rename body\n").unwrap();
        run(root, &["add", "."]);
        run(root, &["commit", "-qm", "base"]);
        std::fs::write(root.join("tracked"), "staged\n").unwrap();
        run(root, &["add", "tracked"]);
        std::fs::write(root.join("tracked"), "unstaged\n").unwrap();
        run(root, &["mv", "rename me", "renamed file"]);
        std::fs::write(root.join("new\t界"), "untracked\n").unwrap();
        std::fs::create_dir(root.join("space b")).unwrap();
        std::fs::write(root.join("space b/binary"), [0u8, 1, 2]).unwrap();
        let snapshot = working_diff(
            root.to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(snapshot.view.diff.files.len(), 5);
        assert!(snapshot
            .view
            .diff
            .files
            .iter()
            .any(|file| file.status == "R" && file.path == "renamed file"));
        assert!(snapshot
            .view
            .diff
            .files
            .iter()
            .any(|file| file.path == "new\t界"));
        assert!(
            snapshot
                .view
                .diff
                .files
                .iter()
                .any(|file| file.path == "space b/binary"),
            "{:?}",
            snapshot.view.diff.files
        );
        let rows = snapshot.view.rows(0..100, &crate::theme::Theme::default());
        assert!(rows.iter().any(|row| row.text == "+ unstaged"));
        assert!(rows.iter().any(|row| row.text == "+ staged"));
        assert!(rows.iter().any(|row| row.text == "- staged"));
        assert!(rows.iter().any(|row| row.text.contains("Binary files")));
    }

    #[tokio::test]
    async fn embedded_repositories_stay_out_of_untracked_files() {
        let dir = repo();
        let root = dir.path();
        std::fs::write(root.join("a"), "a\n").unwrap();
        run(root, &["add", "."]);
        run(root, &["commit", "-qm", "base"]);
        std::fs::write(root.join("new"), "x\n").unwrap();
        for name in ["empty", "committed"] {
            std::fs::create_dir(root.join(name)).unwrap();
            run(&root.join(name), &["init", "-q"]);
        }
        run(
            &root.join("committed"),
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "nested",
            ],
        );
        let snapshot = working_diff(
            root.to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let paths: Vec<_> = snapshot.view.diff.files.iter().map(|f| &f.path).collect();
        assert_eq!(paths, ["new"]);
    }

    #[tokio::test]
    async fn discard_restores_staged_content_and_removes_new_files() {
        let dir = repo();
        let root = dir.path();
        for name in ["edited", "deleted", "kept"] {
            std::fs::write(root.join(name), "base\n").unwrap();
        }
        std::fs::write(root.join("moved"), "moved\n").unwrap();
        run(root, &["add", "."]);
        run(root, &["commit", "-qm", "base"]);
        std::fs::write(root.join("edited"), "staged\n").unwrap();
        run(root, &["add", "edited"]);
        std::fs::write(root.join("edited"), "unstaged\n").unwrap();
        std::fs::remove_file(root.join("deleted")).unwrap();
        std::fs::write(root.join("kept"), "keep me\n").unwrap();
        std::fs::write(root.join("new\t界"), "untracked\n").unwrap();
        std::fs::write(root.join("intended"), "intent to add\n").unwrap();
        run(root, &["add", "-N", "intended"]);
        std::fs::rename(root.join("moved"), root.join("renamed")).unwrap();
        run(root, &["add", "-N", "renamed"]);
        let snapshot = working_diff(
            root.to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let files = &snapshot.view.diff.files;
        let unstaged = |path: &str| {
            files
                .iter()
                .find(|file| file.path == path && file.section == Section::Unstaged)
                .unwrap()
                .clone()
        };
        let selected = ["edited", "deleted", "new\t界", "intended", "renamed"].map(unstaged);
        discard(root.to_owned(), &selected, CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(std::fs::read(root.join("edited")).unwrap(), b"staged\n");
        assert_eq!(std::fs::read(root.join("deleted")).unwrap(), b"base\n");
        assert!(!root.join("new\t界").exists());
        assert!(!root.join("intended").exists());
        assert!(!root.join("renamed").exists());
        assert_eq!(std::fs::read(root.join("moved")).unwrap(), b"moved\n");
        assert!(
            !file_states(root).await.contains_key(b"intended".as_slice()),
            "no index entry left"
        );
        assert_eq!(std::fs::read(root.join("kept")).unwrap(), b"keep me\n");
        let staged = files
            .iter()
            .find(|file| file.section == Section::Staged)
            .unwrap()
            .clone();
        assert!(
            discard(root.to_owned(), &[staged], CancellationToken::new())
                .await
                .is_err()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deletion_mode_change_symlink_and_empty_untracked_are_visible() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run(root, &["init", "-q"]);
        run(root, &["config", "user.name", "test"]);
        run(root, &["config", "user.email", "test@example.invalid"]);
        std::fs::write(root.join("deleted"), "old\n").unwrap();
        std::fs::write(root.join("executable"), "script\n").unwrap();
        run(root, &["add", "."]);
        run(root, &["commit", "-qm", "base"]);
        std::fs::remove_file(root.join("deleted")).unwrap();
        std::fs::set_permissions(
            root.join("executable"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        symlink("missing", root.join("link")).unwrap();
        std::fs::write(root.join("empty"), "").unwrap();
        let snapshot = working_diff(
            root.to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let files = &snapshot.view.diff.files;
        assert_eq!(files.len(), 4, "{files:?}");
        assert!(files
            .iter()
            .any(|file| file.path == "deleted" && file.status == "D"));
        assert!(files
            .iter()
            .any(|file| file.path == "executable" && file.status == "T"));
        assert!(files
            .iter()
            .any(|file| file.path == "link" && file.status == "?"));
        assert!(files
            .iter()
            .any(|file| file.path == "empty" && file.status == "?"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn untracked_rows_match_git_attributes_filters_encodings_modes_and_newlines() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run(root, &["init", "-q"]);
        run(root, &["config", "core.autocrlf", "true"]);
        run(root, &["config", "filter.canonical.clean", "tr a-z A-Z"]);
        run(root, &["config", "diff.forced.binary", "true"]);
        std::fs::write(
            root.join(".gitattributes"),
            "*.force -diff\n*.text diff\n*.clean filter=canonical\n*.utf16 text working-tree-encoding=UTF-16LE\n*.driver diff=forced\n",
        ).unwrap();
        async fn compare(root: &Path, snapshot: &DiffSnapshot, path: &str) {
            let cancel = CancellationToken::new();
            let expected = git(
                root,
                &args(&[
                    "diff",
                    "--no-index",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    "--",
                    "/dev/null",
                    path,
                ]),
                &cancel,
            )
            .await
            .unwrap();
            assert!(expected.status.success() || expected.status.code() == Some(1));
            let mut expected = Diff::parse(String::from_utf8_lossy(&expected.stdout).into_owned());
            expected.files[0].status = "?";
            let expected = DiffView::new(Arc::new(expected), 3);
            let file = snapshot
                .view
                .diff
                .files
                .iter()
                .position(|file| file.path == path)
                .unwrap();
            let start = snapshot.view.file_row(file).unwrap();
            let end = snapshot
                .view
                .file_row(file + 1)
                .map_or(u64::MAX, |row| row - 2);
            let rows = |rows: Vec<smelt_buffer::document::DocumentRow>| {
                rows.into_iter()
                    .map(|row| (row.text, row.decoration.source_line))
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                rows(
                    snapshot
                        .view
                        .rows(start..end, &crate::theme::Theme::default())
                ),
                rows(expected.rows(0..u64::MAX, &crate::theme::Theme::default())),
                "{path}"
            );
        }
        let cases = [
            ("normal.rs", &b"let value = 42;\n"[..]),
            ("crlf.rs", &b"first\r\nsecond\r\n"[..]),
            ("no-newline", &b"first\nlast"[..]),
            ("empty", &b""[..]),
            ("empty.force", &b""[..]),
            ("binary", &b"a\0b"[..]),
            ("binary.text", &b"a\0b"[..]),
            ("ascii.force", &b"text\n"[..]),
            ("quoted \"\\\t界.rs", &b"source\n"[..]),
            ("invalid-utf8", &[0xff, b'\n'][..]),
            ("executable", &b"#!/bin/sh\n"[..]),
            ("filter.clean", &b"normalized\n"[..]),
            ("encoding.utf16", &b"a\0b\0\n\0"[..]),
            ("binary.driver", &b"source\n"[..]),
            (":(glob)*.[rs]", &b"literal path\n"[..]),
        ];
        for (path, data) in cases {
            std::fs::write(root.join(path), data).unwrap();
            if path == "executable" {
                std::fs::set_permissions(root.join(path), std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
        }
        symlink("missing\n界", root.join("link")).unwrap();
        let before = repository_files(&root.join(".git"));
        let snapshot = working_diff(
            root.to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(before, repository_files(&root.join(".git")));
        assert_eq!(snapshot.view.diff.files.len(), cases.len() + 2);
        for (path, _) in cases {
            compare(root, &snapshot, path).await;
        }
        compare(root, &snapshot, "link").await;
        let rows = snapshot.view.rows(0..200, &crate::theme::Theme::default());
        assert!(rows.iter().any(|row| row.text == "+ NORMALIZED"));
        assert!(rows.iter().any(|row| row.text == "+ ab"));
    }

    /// Every row of `diff`, with nothing folded.
    #[cfg(unix)]
    fn all_rows(diff: Arc<Diff>) -> Vec<(String, Option<smelt_buffer::buffer::SourceLine>)> {
        DiffView::new(diff, usize::MAX)
            .rows(0..u64::MAX, &crate::theme::Theme::default())
            .into_iter()
            .map(|row| (row.text, row.decoration.source_line))
            .collect()
    }

    /// What `git diff` prints for `argv`, with every line as context.
    #[cfg(unix)]
    fn git_diff(root: &Path, section: Section, argv: &[&str]) -> Diff {
        let output = std::process::Command::new("git")
            .current_dir(root)
            .args(["diff", "--unified=2147483647", "--diff-algorithm=histogram"])
            .args([
                "--ignore-submodules=none",
                "--no-textconv",
                "--find-renames",
            ])
            .args(argv)
            .output()
            .unwrap();
        assert!(output.status.success());
        Diff::part(
            section,
            String::from_utf8_lossy(&output.stdout).into_owned(),
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn changes_match_git_diff_in_every_section_and_comparison() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = repo();
        let root = &std::fs::canonicalize(dir.path()).unwrap();
        let write = |path: &str, data: &[u8]| std::fs::write(root.join(path), data).unwrap();
        let mode = |path: &str, mode| {
            std::fs::set_permissions(root.join(path), std::fs::Permissions::from_mode(mode))
                .unwrap()
        };
        let remove = |path: &str| std::fs::remove_file(root.join(path)).unwrap();
        let body = |name: &str| -> String { (0..60).map(|n| format!("{name} {n}\n")).collect() };
        run(root, &["config", "core.autocrlf", "input"]);
        run(root, &["config", "filter.canonical.clean", "tr a-z A-Z"]);
        run(root, &["config", "diff.forced.binary", "true"]);
        run(root, &["config", "diff.words.textconv", "wc"]);
        write(
            ".gitattributes",
            b"*.force -diff\n*.text diff\n*.clean filter=canonical\n*.driver diff=forced\n*.words diff=words\n",
        );
        std::fs::create_dir(root.join("module")).unwrap();
        run(&root.join("module"), &["init", "-q"]);
        let commit_module = || {
            run(
                &root.join("module"),
                &[
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.invalid",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "module",
                ],
            )
        };
        commit_module();
        let texts = [
            "edited",
            "moved",
            "moved edited",
            "moved mode",
            "to link",
            "dir file",
            "mode",
            "gone",
            "crlf",
            "end",
            "a \"b\"\t界",
            "one.words",
            "x.clean",
        ];
        for path in texts {
            write(path, body(path).as_bytes());
        }
        // Enough edited files for several processes to share.
        let many: Vec<_> = (0..40).map(|n| format!("many/{n}")).collect();
        std::fs::create_dir(root.join("many")).unwrap();
        for path in &many {
            write(path, body(path).as_bytes());
        }
        let binaries = ["bin", "bin mode", "x.force", "x.driver", "gone bin"];
        for path in binaries {
            write(path, b"a\0b\n");
        }
        write("nul.text", b"a\0b\n");
        write("emptied", b"x\n");
        write("filled", b"");
        write("moved empty", b"");
        let invalid = std::ffi::OsStr::from_bytes(b"invalid \xff");
        std::fs::write(root.join(invalid), "x\n").unwrap();
        symlink("target", root.join("link")).unwrap();
        run(root, &["add", "."]);
        run(root, &["commit", "-qm", "base"]);

        let change = |round: &str| {
            for path in ["edited", "one.words", "a \"b\"\t界", "x.clean"] {
                let text = body(path)
                    .replace(&format!("{path} 7\n"), &format!("{round}\n"))
                    .replace(&format!("{path} 40\n"), "")
                    + round;
                write(path, text.as_bytes());
            }
            for path in &many {
                write(path, (body(path) + round).as_bytes());
            }
            write("crlf", body(round).replace('\n', "\r\n").as_bytes());
            write("end", body("end").trim_end().as_bytes());
            for path in ["bin", "x.force", "x.driver", "nul.text"] {
                write(path, format!("{round}\0\n").as_bytes());
            }
            std::fs::write(root.join(invalid), round).unwrap();
            remove("link");
            symlink(round, root.join("link")).unwrap();
            commit_module();
        };
        change("staged");
        for (from, to) in [
            ("moved", "sub/moved"),
            ("moved edited", "moved elsewhere"),
            ("moved mode", "moved executable"),
            ("moved empty", "moved nothing"),
        ] {
            let _ = std::fs::create_dir(root.join("sub"));
            std::fs::rename(root.join(from), root.join(to)).unwrap();
        }
        write(
            "moved elsewhere",
            (body("moved edited") + "more\n").as_bytes(),
        );
        for path in ["mode", "bin mode", "moved executable"] {
            mode(path, 0o755);
        }
        remove("to link");
        symlink("edited", root.join("to link")).unwrap();
        remove("dir file");
        std::fs::create_dir(root.join("dir file")).unwrap();
        write("dir file/new", b"inside\n");
        remove("gone");
        remove("gone bin");
        write("emptied", b"");
        write("filled", b"x");
        write("added empty", b"");
        run(root, &["add", "."]);
        change("unstaged");
        mode("mode", 0o644);
        remove("sub/moved");
        remove("filled");
        remove("to link");
        write("to link", b"a file again\n");
        write("module/dirty", b"untracked\n");
        write("intended", b"intent\n");
        write("moved again", (body("moved edited") + "again\n").as_bytes());
        remove("moved elsewhere");
        run(root, &["add", "-N", "intended", "moved again"]);
        run(root, &["config", "core.safecrlf", "true"]);

        let working = || {
            Arc::new(Diff::working(vec![
                git_diff(root, Section::Unstaged, &[]),
                git_diff(root, Section::Staged, &["--cached"]),
            ]))
        };
        let before = repository_files(&root.join(".git"));
        let snapshot = working_diff(
            root.clone(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(before, repository_files(&root.join(".git")));
        let diff = Arc::clone(&snapshot.view.diff);
        let statuses = |diff: &Diff| -> Vec<_> {
            diff.files
                .iter()
                .map(|file| {
                    (
                        file.section,
                        file.raw_path.clone(),
                        file.status,
                        file.binary,
                    )
                })
                .collect()
        };
        assert_eq!(statuses(&diff), statuses(&working()));
        assert_eq!(all_rows(diff), all_rows(working()));

        // Another process shows the same view and selects the same changes.
        let view = snapshot.view;
        let shown = |view: &DiffView| {
            let rows = view.rows(0..u64::MAX, &crate::theme::Theme::default());
            rows.into_iter().map(|row| row.text).collect::<Vec<_>>()
        };
        let folded = shown(&view).len() as u64;
        assert!((0..folded).any(|row| view.toggle_fold(row).is_some()));
        let rows = shown(&view);
        assert!(rows.len() as u64 > folded);
        let sent = serde_json::to_string(&view.to_data().unwrap()).unwrap();
        let other = DiffView::from_data(serde_json::from_str(&sent).unwrap());
        assert_eq!(statuses(&view.diff), statuses(&other.diff));
        assert_eq!(rows, shown(&other));
        let selected = |view: &DiffView, row| view.selection(row..=row);
        for row in 0..rows.len() as u64 {
            assert_eq!(selected(&view, row), selected(&other, row), "row {row}");
        }

        let closed = (0..rows.len())
            .rev()
            .filter(|row| rows[*row].starts_with('▶'));
        for row in closed {
            let marker = view.toggle_fold(row as u64);
            assert!(marker.is_some());
            assert_eq!(marker, other.toggle_fold(row as u64));
        }
        let same = |row: &(&String, &String)| row.0 == row.1;
        let (rows, others) = (shown(&view), shown(&other));
        assert_eq!(rows.len(), others.len());
        assert!(!rows.iter().zip(&others).all(|row| same(&row)));

        run(root, &["commit", "-qm", "changed"]);
        let comparison = review::comparison(
            root.clone(),
            "HEAD".into(),
            None,
            Pathspec::default(),
            3,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let diff = Arc::clone(&comparison.view.diff);
        let expected = Arc::new(Diff::comparison(vec![git_diff(
            root,
            Section::Changes,
            &["HEAD~", "HEAD"],
        )]));
        let totals = |diff: &Diff| {
            diff.files.iter().fold((0, 0), |(added, deleted), file| {
                (added + file.additions, deleted + file.deletions)
            })
        };
        let shown = totals(&diff);
        assert_eq!(shown, totals(&expected));
        assert_eq!(all_rows(diff), all_rows(expected));
        let added = review::comparison(
            root.clone(),
            "HEAD~".into(),
            None,
            Pathspec::default(),
            3,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let empty = empty_tree(root, &CancellationToken::new()).await.unwrap();
        assert_eq!(
            all_rows(Arc::clone(&added.view.diff)),
            all_rows(Arc::new(Diff::comparison(vec![git_diff(
                root,
                Section::Changes,
                &[&empty, "HEAD~"]
            )])))
        );
        let head = head_commit(root);
        let stats = review::stats(
            root.clone(),
            vec![head[..12].to_string()],
            Pathspec::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let stats = &stats[&head];
        assert_eq!((stats.additions, stats.deletions), shown);
        assert!(stats.binary);
    }

    #[tokio::test]
    async fn conflicts_compare_with_our_side_and_stay_listed_without_a_patch() {
        let dir = repo();
        let root = &std::fs::canonicalize(dir.path()).unwrap();
        let write = |path: &str, data: &str| std::fs::write(root.join(path), data).unwrap();
        for path in ["both", "deleted here", "deleted there"] {
            write(path, "base\n");
        }
        // Enough edited files for several processes to share.
        let many: Vec<_> = (0..40).map(|n| format!("many {n}")).collect();
        for path in &many {
            write(path, "base\n");
        }
        run(root, &["add", "."]);
        run(root, &["commit", "-qm", "base"]);
        run(root, &["checkout", "-qb", "theirs"]);
        write("both", "theirs\n");
        write("deleted here", "theirs\n");
        write("added", "theirs\n");
        run(root, &["rm", "-q", "deleted there"]);
        run(root, &["add", "."]);
        run(root, &["commit", "-qm", "theirs"]);
        run(root, &["checkout", "-q", "main"]);
        write("both", "ours\n");
        write("deleted there", "ours\n");
        write("added", "ours\n");
        run(root, &["rm", "-q", "deleted here"]);
        run(root, &["add", "."]);
        run(root, &["commit", "-qm", "ours"]);
        let merge = std::process::Command::new("git")
            .current_dir(root)
            .args(["merge", "-q", "theirs"])
            .output()
            .unwrap();
        assert!(!merge.status.success(), "the merge conflicts");
        for path in &many {
            write(path, "edited\n");
        }

        let snapshot = working_diff(
            root.clone(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let files: Vec<_> = snapshot
            .view
            .diff
            .files
            .iter()
            .filter(|file| !many.contains(&file.path))
            .map(|file| {
                (
                    file.path.as_str(),
                    file.section,
                    file.status,
                    file.additions,
                )
            })
            .collect();
        // Conflict markers and their side come on top of our side.
        assert_eq!(
            files,
            [
                ("added", Section::Unstaged, "U", 4),
                ("both", Section::Unstaged, "U", 4),
                ("deleted here", Section::Unstaged, "U", 0),
                ("deleted there", Section::Unstaged, "U", 0),
            ]
        );
        let rows = snapshot
            .view
            .rows(0..u64::MAX, &crate::theme::Theme::default());
        let conflicted = rows.iter().filter(|row| row.text == "conflicted").count();
        assert_eq!(conflicted, 2, "files without a patch say why they show");
    }

    #[tokio::test]
    async fn file_list_names_every_changed_file_without_its_lines() {
        let dir = repo();
        let root = dir.path();
        let write = |path: &str, data: &str| std::fs::write(root.join(path), data).unwrap();
        for path in ["both", "deleted", "edited", "removed", "same"] {
            write(path, "base\n");
        }
        run(root, &["add", "."]);
        run(root, &["commit", "-qm", "base"]);
        write("both", "staged\n");
        run(root, &["rm", "-q", "removed"]);
        run(root, &["add", "both"]);
        write("both", "edited\n");
        write("edited", "edited\n");
        std::fs::remove_file(root.join("deleted")).unwrap();
        std::fs::create_dir(root.join("dir")).unwrap();
        write("dir/new", "new\n");
        run(root, &["init", "-q", "embedded"]);
        let load = |detail| {
            working_diff(
                root.into(),
                Pathspec::default(),
                detail,
                CancellationToken::new(),
            )
        };
        let list = load(Detail::Files).await.unwrap();
        let full = load(Detail::Patches { context: 3 }).await.unwrap();
        let files = |snapshot: &DiffSnapshot| -> Vec<_> {
            let files = snapshot.view.diff.files.iter();
            files
                .map(|file| (file.section, file.path.clone(), file.status))
                .collect()
        };
        assert_eq!(files(&list).len(), 6);
        assert_eq!(files(&list), files(&full));
        assert!(list.view.diff.files.iter().all(|file| file.additions == 0));
        assert_eq!(list.tracking.unwrap().branch.as_deref(), Some("main"));
    }

    /// Reads do not depend on how a repository stores its refs and objects,
    /// or on how much of its history a clone has.
    #[tokio::test]
    async fn every_repository_format_and_clone_reads_the_same_changes() {
        let dir = tempfile::tempdir().unwrap();
        let base = &std::fs::canonicalize(dir.path()).unwrap();
        for (name, format) in [
            ("sha1", "--object-format=sha1"),
            ("sha256", "--object-format=sha256"),
            ("reftable", "--ref-format=reftable"),
        ] {
            let root = &base.join(name);
            let init = std::process::Command::new("git")
                .current_dir(base)
                .args(["init", "-qb", "main", format, name])
                .output()
                .unwrap();
            // Git reads and writes reftables since 2.45.
            if name == "reftable" && !init.status.success() {
                continue;
            }
            run(root, &["config", "user.name", "test"]);
            run(root, &["config", "user.email", "test@example.invalid"]);
            run(root, &["config", "uploadpack.allowFilter", "true"]);
            run(root, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
            std::fs::create_dir(root.join("dir")).unwrap();
            for round in ["one\n", "two\nlines\n", "last\n"] {
                std::fs::write(root.join("dir/file"), round).unwrap();
                run(root, &["add", "."]);
                run(root, &["commit", "-qm", "change"]);
            }
            std::fs::write(root.join("dir/file"), "worktree\n").unwrap();
        }
        let origin = format!("file://{}", base.join("sha1").display());
        for (name, limit) in [
            ("shallow", "--depth=1"),
            ("blobless", "--filter=blob:none"),
            ("treeless", "--filter=tree:0"),
        ] {
            run(base, &["clone", "-q", limit, &origin, name]);
            std::fs::write(base.join(name).join("dir/file"), "worktree\n").unwrap();
        }
        for name in [
            "sha1", "sha256", "reftable", "shallow", "blobless", "treeless",
        ] {
            let root = base.join(name);
            if !root.exists() {
                continue;
            }
            let head = head_commit(&root);
            let cancel = CancellationToken::new;
            let everything = Pathspec::default;
            let counts = |snapshot: &DiffSnapshot| {
                let file = &snapshot.view.diff.files[0];
                (file.additions, file.deletions)
            };
            let working = working_diff(
                root.clone(),
                everything(),
                Detail::Patches { context: 3 },
                cancel(),
            )
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(counts(&working), (1, 1), "{name}");
            let commit =
                review::comparison(root.clone(), head.clone(), None, everything(), 3, cancel())
                    .await
                    .unwrap_or_else(|error| panic!("{name}: {error}"));
            // A shallow clone ends at its first commit, which then adds all.
            let expected = if name == "shallow" { (1, 0) } else { (1, 2) };
            assert_eq!(counts(&commit), expected, "{name}");
            let page = review::history(root.clone(), None, false, None, 0, everything(), cancel())
                .await
                .unwrap();
            let commits: Vec<_> = page.commits.into_iter().map(|commit| commit.id).collect();
            assert_eq!(commits.len(), if name == "shallow" { 1 } else { 3 });
            let stats = review::stats(root, commits, everything(), cancel())
                .await
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            let stats = &stats[&head];
            assert_eq!((stats.additions, stats.deletions), expected, "{name}");
        }
    }

    fn head_commit(root: &Path) -> String {
        let output = std::process::Command::new("git")
            .current_dir(root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    #[tokio::test]
    async fn snapshot_preserves_linked_worktree_split_index_and_keeps_index_only_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir
            .path()
            .join(if cfg!(unix) { "repo: \"界" } else { "repo" });
        std::fs::create_dir(&root).unwrap();
        run(&root, &["init", "-q"]);
        run(&root, &["config", "user.name", "test"]);
        run(&root, &["config", "user.email", "test@example.invalid"]);
        std::fs::write(root.join("tracked"), "base\n").unwrap();
        std::fs::write(root.join("recreated"), "base\n").unwrap();
        std::fs::write(root.join(".gitignore"), "ignored*\n").unwrap();
        run(&root, &["add", "."]);
        run(&root, &["commit", "-qm", "base"]);
        run(&root, &["worktree", "add", "-qb", "linked", "../linked"]);
        // Git reports the worktree by its real path, as the snapshot does.
        let worktree = std::fs::canonicalize(dir.path().join("linked")).unwrap();
        std::fs::write(worktree.join("tracked"), "staged\n").unwrap();
        run(&worktree, &["add", "tracked"]);
        std::fs::write(worktree.join("tracked"), "base\n").unwrap();
        run(&worktree, &["rm", "-q", "recreated"]);
        std::fs::write(worktree.join("recreated"), "replacement\n").unwrap();
        std::fs::write(worktree.join("ignored-tracked"), "included\n").unwrap();
        run(&worktree, &["add", "-f", "ignored-tracked"]);
        std::fs::write(worktree.join("ignored-untracked"), "excluded\n").unwrap();
        std::fs::write(worktree.join("new"), "new\n").unwrap();
        run(&worktree, &["config", "core.splitIndex", "true"]);
        run(&worktree, &["update-index", "--split-index"]);
        let before = repository_files(&root.join(".git"));
        let snapshot = working_diff(
            worktree.clone(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(before, repository_files(&root.join(".git")));
        assert_eq!(snapshot.root, worktree);
        assert_eq!(snapshot.tracking.unwrap().branch.as_deref(), Some("linked"));
        let files = &snapshot.view.diff.files;
        assert_eq!(files.len(), 6, "{files:?}");
        for path in ["tracked", "recreated"] {
            let entries: Vec<_> = files.iter().filter(|f| f.path == path).collect();
            assert_eq!(entries.len(), 2);
            assert_eq!(
                entries[0].section,
                smelt_transcript::diff::Section::Unstaged
            );
            assert_eq!(entries[1].section, smelt_transcript::diff::Section::Staged);
        }
        assert!(files
            .iter()
            .any(|f| f.path == "recreated" && f.status == "?"));
        assert!(files
            .iter()
            .any(|f| f.path == "recreated" && f.status == "D"));
        let rows = snapshot.view.rows(0..100, &crate::theme::Theme::default());
        assert!(rows.iter().any(|row| row.text == "+ included"));
        assert!(rows.iter().any(|row| row.text == "+ replacement"));
        assert!(rows.iter().any(|row| row.text == "+ staged"));
        assert!(rows.iter().any(|row| row.text == "- staged"));
        assert!(rows.iter().any(|row| row.text == "+ base"));
        assert!(rows.iter().any(|row| row.text == "- base"));
    }

    #[tokio::test]
    async fn index_operations_handle_unborn_renames_deletions_and_cancelled_requests() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run(root, &["init", "-q"]);
        run(root, &["config", "user.name", "test"]);
        run(root, &["config", "user.email", "test@example.invalid"]);
        std::fs::write(root.join("new"), "new\n").unwrap();
        let snapshot = working_diff(
            root.to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let file = snapshot.view.diff.files[0].clone();
        update_index(
            root.to_owned(),
            std::slice::from_ref(&file),
            IndexAction::Stage,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let status = file_states(root).await;
        assert_eq!(file_status(&file, &status), ('A', ' '));
        update_index(
            root.to_owned(),
            std::slice::from_ref(&file),
            IndexAction::Unstage,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let status = file_states(root).await;
        assert_eq!(file_status(&file, &status), (' ', '?'));
        assert_eq!(std::fs::read_to_string(root.join("new")).unwrap(), "new\n");
        run(root, &["add", "."]);
        run(root, &["commit", "-qm", "base"]);
        run(root, &["mv", "new", "renamed"]);
        let snapshot = working_diff(
            root.to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let file = snapshot.view.diff.files[0].clone();
        assert_eq!(file.status, "R");
        update_index(
            root.to_owned(),
            std::slice::from_ref(&file),
            IndexAction::Unstage,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let status = file_states(root).await;
        assert_eq!(status[b"new".as_slice()].worktree, 'D');
        assert_eq!(status[b"renamed".as_slice()].worktree, '?');
        update_index(
            root.to_owned(),
            std::slice::from_ref(&file),
            IndexAction::Stage,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let status = file_states(root).await;
        assert_eq!(file_status(&file, &status), ('R', ' '));
        assert!(!root.join("new").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("renamed")).unwrap(),
            "new\n"
        );
        run(root, &["commit", "-qm", "rename"]);
        std::fs::remove_file(root.join("renamed")).unwrap();
        let snapshot = working_diff(
            root.to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let file = snapshot.view.diff.files[0].clone();
        let before = repository_files(&root.join(".git"));
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(update_index(
            root.to_owned(),
            std::slice::from_ref(&file),
            IndexAction::Stage,
            cancel
        )
        .await
        .is_err());
        assert_eq!(before, repository_files(&root.join(".git")));
        update_index(
            root.to_owned(),
            std::slice::from_ref(&file),
            IndexAction::Toggle,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let status = file_states(root).await;
        assert_eq!(file_status(&file, &status), ('D', ' '));
        let staged = working_diff(
            root.to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        update_index(
            root.to_owned(),
            &staged.view.diff.files[..1],
            IndexAction::Toggle,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let status = file_states(root).await;
        assert_eq!(file_status(&file, &status), (' ', 'D'));
        assert!(!root.join("renamed").exists());
        std::fs::write(root.join(".git/index.lock"), "held").unwrap();
        assert!(update_index(
            root.to_owned(),
            &[file],
            IndexAction::Stage,
            CancellationToken::new()
        )
        .await
        .unwrap_err()
        .contains("index.lock"));
    }

    #[tokio::test]
    async fn index_operations_preserve_replacements_and_resolve_net_zero_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run(root, &["init", "-q"]);
        run(root, &["config", "user.name", "test"]);
        run(root, &["config", "user.email", "test@example.invalid"]);
        std::fs::write(root.join("old"), "original\n").unwrap();
        std::fs::write(root.join("zero"), "base\n").unwrap();
        run(root, &["add", "."]);
        run(root, &["commit", "-qm", "base"]);
        run(root, &["mv", "old", "renamed"]);
        let snapshot = working_diff(
            root.to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let renamed = snapshot
            .view
            .diff
            .files
            .iter()
            .find(|f| f.path == "renamed")
            .unwrap()
            .clone();
        std::fs::write(root.join("old"), "replacement\n").unwrap();
        run(root, &["add", "old"]);
        let old_entry = checked(
            git(root, &args(&["show", ":old"]), &CancellationToken::new())
                .await
                .unwrap(),
        )
        .unwrap();
        update_index(
            root.to_owned(),
            &[renamed],
            IndexAction::Unstage,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            checked(
                git(root, &args(&["show", ":old"]), &CancellationToken::new())
                    .await
                    .unwrap()
            )
            .unwrap(),
            old_entry
        );
        assert_eq!(
            std::fs::read_to_string(root.join("renamed")).unwrap(),
            "original\n"
        );
        for action in [IndexAction::Stage, IndexAction::Unstage] {
            std::fs::write(root.join("zero"), "staged\n").unwrap();
            run(root, &["add", "zero"]);
            std::fs::write(root.join("zero"), "base\n").unwrap();
            let snapshot = working_diff(
                root.to_owned(),
                Pathspec::default(),
                Detail::Patches { context: 3 },
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let file = snapshot
                .view
                .diff
                .files
                .iter()
                .find(|f| f.path == "zero")
                .unwrap()
                .clone();
            assert_eq!(
                snapshot
                    .view
                    .diff
                    .files
                    .iter()
                    .filter(|f| f.path == "zero")
                    .count(),
                2
            );
            update_index(root.to_owned(), &[file], action, CancellationToken::new())
                .await
                .unwrap();
            let status = file_states(root).await;
            assert!(!status.contains_key(b"zero".as_slice()));
            assert_eq!(
                std::fs::read_to_string(root.join("zero")).unwrap(),
                "base\n"
            );
        }
        run(root, &["rm", "-q", "zero"]);
        std::fs::write(root.join("zero"), "replacement\n").unwrap();
        let snapshot = working_diff(
            root.to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let file = snapshot
            .view
            .diff
            .files
            .iter()
            .find(|f| f.path == "zero")
            .unwrap()
            .clone();
        assert_eq!(file_status(&file, &file_states(root).await), ('D', '?'));
        update_index(
            root.to_owned(),
            std::slice::from_ref(&file),
            IndexAction::Toggle,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let status = file_states(root).await;
        assert_eq!(file_status(&file, &status), ('M', ' '));
        update_index(
            root.to_owned(),
            &[file],
            IndexAction::Unstage,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("zero")).unwrap(),
            "replacement\n"
        );
        std::fs::remove_file(root.join("zero")).unwrap();
        std::fs::create_dir(root.join("zero")).unwrap();
        std::fs::write(root.join("zero/child"), "unrelated\n").unwrap();
        let snapshot = working_diff(
            root.to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let file = snapshot
            .view
            .diff
            .files
            .iter()
            .find(|f| f.path == "zero")
            .unwrap()
            .clone();
        update_index(
            root.to_owned(),
            &[file],
            IndexAction::Stage,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let status = file_states(root).await;
        assert_eq!(
            status[b"zero/child".as_slice()].index,
            ' ',
            "staging a deleted file staged its replacement directory"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("zero/child")).unwrap(),
            "unrelated\n"
        );
        run(root, &["add", "zero/child"]);
        let before = std::fs::read(root.join(".git/index")).unwrap();
        let file = snapshot
            .view
            .diff
            .files
            .iter()
            .find(|f| f.path == "zero")
            .unwrap()
            .clone();
        assert!(
            update_index(
                root.to_owned(),
                &[file],
                IndexAction::Unstage,
                CancellationToken::new()
            )
            .await
            .is_err(),
            "unstaging a file discarded staged descendants"
        );
        assert_eq!(std::fs::read(root.join(".git/index")).unwrap(), before);
    }

    #[tokio::test]
    async fn batch_unstage_checks_file_directory_conflicts_not_name_prefixes() {
        for (old_path, new_path) in [("src/a", "src/a/child"), ("src/a/child", "src/a")] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            run(root, &["init", "-q"]);
            run(root, &["config", "user.name", "test"]);
            run(root, &["config", "user.email", "test@example.invalid"]);
            std::fs::create_dir_all(root.join(old_path).parent().unwrap()).unwrap();
            std::fs::write(root.join(old_path), "old file\n").unwrap();
            std::fs::write(root.join("src/ab"), "base\n").unwrap();
            run(root, &["add", "."]);
            run(root, &["commit", "-qm", "base"]);
            run(root, &["rm", "-q", old_path]);
            std::fs::create_dir_all(root.join(new_path).parent().unwrap()).unwrap();
            std::fs::write(root.join(new_path), "replacement\n").unwrap();
            std::fs::write(root.join("src/ab"), "changed\n").unwrap();
            run(root, &["add", "."]);
            let snapshot = working_diff(
                root.to_owned(),
                Pathspec::default(),
                Detail::Patches { context: 3 },
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let files = &snapshot.view.diff.files;
            assert_eq!(files.len(), 3);
            let removed = files.iter().find(|file| file.path == old_path).unwrap();
            let similar = files.iter().find(|file| file.path == "src/ab").unwrap();
            let before = std::fs::read(root.join(".git/index")).unwrap();
            let error = update_index(
                root.to_owned(),
                &[removed.clone(), similar.clone()],
                IndexAction::Unstage,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
            assert!(
                error.contains("conflicting staged paths"),
                "{old_path}: {error}"
            );
            assert_eq!(std::fs::read(root.join(".git/index")).unwrap(), before);

            update_index(
                root.to_owned(),
                std::slice::from_ref(similar),
                IndexAction::Unstage,
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let status = file_states(root).await;
            assert_eq!(status[b"src/ab".as_slice()].index, ' ');
            assert_eq!(
                status.values().filter(|state| state.index != ' ').count(),
                2
            );

            update_index(
                root.to_owned(),
                files,
                IndexAction::Unstage,
                CancellationToken::new(),
            )
            .await
            .unwrap();
            run(root, &["diff", "--cached", "--exit-code"]);
            assert_eq!(
                std::fs::read_to_string(root.join(new_path)).unwrap(),
                "replacement\n"
            );
            assert_eq!(
                std::fs::read_to_string(root.join("src/ab")).unwrap(),
                "changed\n"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staging_uses_literal_raw_paths_not_lossy_display_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run(root, &["init", "-q"]);
        let paths = [
            b"bad\xff.rs".to_vec(),
            b"bad\xfe.rs".to_vec(),
            b":(glob)*.rs".to_vec(),
            b"tab\tline\n.rs".to_vec(),
        ];
        for path in &paths {
            std::fs::write(root.join(path_bytes(path.clone())), b"source\n").unwrap();
        }
        let snapshot = working_diff(
            root.to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        for path in &paths {
            let file = snapshot
                .view
                .diff
                .files
                .iter()
                .find(|file| file.raw_path == *path)
                .unwrap()
                .clone();
            update_index(
                root.to_owned(),
                std::slice::from_ref(&file),
                IndexAction::Stage,
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let status = file_states(root).await;
            assert_eq!(
                status.values().filter(|state| state.index != ' ').count(),
                1
            );
            assert_eq!(status[path].index, 'A');
            update_index(
                root.to_owned(),
                &[file],
                IndexAction::Unstage,
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let status = file_states(root).await;
            assert!(status.values().all(|state| state.index == ' '));
        }
        update_index(
            root.to_owned(),
            &snapshot.view.diff.files,
            IndexAction::Toggle,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let staged = working_diff(
            root.to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(staged.view.diff.files.len(), paths.len());
        assert!(staged
            .view
            .diff
            .files
            .iter()
            .all(|file| file.section == smelt_transcript::diff::Section::Staged));
        update_index(
            root.to_owned(),
            &staged.view.diff.files,
            IndexAction::Toggle,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let status = file_states(root).await;
        assert!(status.values().all(|state| state.index == ' '));
    }

    #[tokio::test]
    async fn unborn_clean_non_repository_and_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        assert!(working_diff(
            dir.path().to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new()
        )
        .await
        .is_err());
        run(dir.path(), &["init", "-q"]);
        let snapshot = working_diff(
            dir.path().to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(snapshot.view.diff.files.is_empty());
        std::fs::write(dir.path().join("new"), "new\n").unwrap();
        let snapshot = working_diff(
            dir.path().to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(snapshot.view.diff.files[0].status, "?");
        assert_eq!(
            snapshot.view.diff.files[0].section,
            smelt_transcript::diff::Section::Unstaged
        );
        run(dir.path(), &["add", "."]);
        let snapshot = working_diff(
            dir.path().to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(snapshot.view.diff.files[0].status, "A");
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(working_diff(
            dir.path().to_owned(),
            Pathspec::default(),
            Detail::Patches { context: 3 },
            cancel
        )
        .await
        .is_err());
    }
}
