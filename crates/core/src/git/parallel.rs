//! Patches and line totals of many files or commits, read by several `git`
//! processes at once.

use std::collections::HashSet;
use std::future::Future;

use smelt_transcript::diff::{Diff, Section};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::review::Stats;
use super::*;

/// Processes one read runs at a time.
const PROCESSES: usize = 8;

/// Files or commits that keep one process busy for longer than it takes to
/// start.
const MIN_ITEMS: usize = 8;

/// Bytes of path arguments per process. Windows takes 32 KiB per command.
const PATH_BYTES: usize = 16 * 1024;

/// Options that decide which lines a diff counts as changed. Every patch and
/// every line total passes them, so a commit's totals match its patch.
const LINE_OPTIONS: &[&str] = &[
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--diff-algorithm=histogram",
    "--find-renames",
];

/// Options of a patch that is indexed once with full context, then folded
/// without loading source blobs or running Git again. Scrolling and
/// expanding never shell out or reparse it.
const PATCH_OPTIONS: &[&str] = &[
    "--patch",
    "--no-relative",
    "--src-prefix=a/",
    "--dst-prefix=b/",
    "--unified=2147483647",
    "--submodule=short",
    "--ignore-submodules=none",
];

/// A changed file and its status letter, such as `M` or `A`.
type Changed = (Vec<u8>, char);

/// The changed files of a working tree. A file can have both staged and
/// other changes.
struct Changes {
    unstaged: Vec<Changed>,
    staged: Vec<Changed>,
    untracked: Vec<Vec<u8>>,
    unmerged: Vec<Vec<u8>>,
}

impl Changes {
    fn of(status: &Status) -> Self {
        let mut changes = Self {
            unstaged: Vec::new(),
            staged: Vec::new(),
            untracked: Vec::new(),
            unmerged: Vec::new(),
        };
        for (path, file) in status {
            if file.unmerged() {
                changes.unmerged.push(path.clone());
                continue;
            }
            if file.index != ' ' {
                changes.staged.push((path.clone(), file.index));
            }
            match file.worktree {
                ' ' => {}
                // Only embedded repositories show as directories. Their
                // contents are not this repository's.
                '?' if path.ends_with(b"/") => {}
                '?' => changes.untracked.push(path.clone()),
                worktree => changes.unstaged.push((path.clone(), worktree)),
            }
        }
        changes
    }
}

/// The files `status` lists, without their patches. A renamed file shows as
/// a deleted and a new one.
pub(super) fn listed(status: &Status) -> Diff {
    let letter = |status| match status {
        'A' => "A",
        'D' => "D",
        'T' => "T",
        _ => "M",
    };
    let changes = Changes::of(status);
    let unstaged = changes.unstaged.into_iter();
    let staged = changes.staged.into_iter();
    let untracked = changes.untracked.into_iter();
    let unmerged = changes.unmerged.into_iter();
    Diff::working(
        unstaged
            .map(|(path, status)| (path, Section::Unstaged, letter(status)))
            .chain(staged.map(|(path, status)| (path, Section::Staged, letter(status))))
            .chain(untracked.map(|path| (path, Section::Unstaged, "?")))
            .chain(unmerged.map(|path| (path, Section::Unstaged, "U")))
            .map(|(path, section, status)| Diff::listed(path, section, status, &[]))
            .collect(),
    )
}

/// One process that prints patches of `section`.
struct Part {
    section: Section,
    call: Call,
    /// Untracked files to print whole. Git only reads them through an index.
    untracked: Vec<Vec<u8>>,
}

/// The unstaged, untracked and staged changes that `status` lists within
/// `paths`. `empty_tree` is the base of untracked files and of a branch
/// without commits.
pub(super) async fn working(
    root: &Path,
    status: &Status,
    paths: &Pathspec,
    has_head: bool,
    empty_tree: &str,
    cancel: &CancellationToken,
) -> Result<Diff, String> {
    let Changes {
        unstaged,
        staged,
        untracked,
        unmerged,
    } = Changes::of(status);
    // Git compares a conflicted file with our side as a modified one.
    let modified = unmerged.iter().map(|path| (path.clone(), 'M'));
    let unstaged = unstaged.into_iter().chain(modified).collect();
    let base = if has_head { "HEAD" } else { empty_tree };
    let mut parts = patches(Section::Unstaged, &["diff", "--ours"], &[], unstaged, paths);
    parts.extend(patches(
        Section::Staged,
        &["diff", "--cached"],
        &[base],
        staged,
        paths,
    ));
    parts.extend(
        batches(untracked, Vec::len)
            .into_iter()
            .map(|untracked| Part {
                section: Section::Unstaged,
                call: Call::new(patch_args(&["diff"], &[empty_tree, "--"])),
                untracked,
            }),
    );
    let mut parts = read_patches(root, parts, empty_tree, cancel).await?;
    let mut unmerged: HashSet<_> = unmerged.into_iter().collect();
    for file in parts.iter_mut().flat_map(|part| &mut part.files) {
        if file.section == Section::Unstaged && unmerged.remove(&file.raw_path) {
            file.status = "U";
        }
    }
    // The rest match our side, or that side is missing.
    parts.extend(unmerged.into_iter().map(|path| {
        let notes = ["conflicted", "resolve conflicts, then stage"];
        Diff::listed(path, Section::Unstaged, "U", &notes)
    }));
    blocking(|| Diff::working(parts)).await
}

/// The changes `command` prints within `paths`, a Git command that takes diff
/// options and compares two trees.
pub(super) async fn comparison(
    root: &Path,
    command: &[&str],
    trees: &[&str],
    paths: &Pathspec,
    cancel: &CancellationToken,
) -> Result<Diff, String> {
    let mut list = args(command);
    list.extend(args(&[
        "--raw",
        "-z",
        "--no-renames",
        "--ignore-submodules=none",
    ]));
    list.extend(args(trees));
    list.push("--".into());
    list.extend(paths.args());
    let files = parse_raw(&checked(git(root, &list, cancel).await?)?)?;
    let parts = patches(Section::Changes, command, trees, files, paths);
    let parts = read_patches(root, parts, "", cancel).await?;
    blocking(|| Diff::comparison(parts)).await
}

/// `:<mode> <mode> <id> <id> <status>`, then the path, each NUL-terminated.
fn parse_raw(output: &[u8]) -> Result<Vec<Changed>, String> {
    let mut fields = output.split(|byte| *byte == 0);
    let mut files = Vec::new();
    while let Some(record) = fields.next().filter(|record| !record.is_empty()) {
        let (Some(status), Some(path)) =
            (record.rsplit(|byte| *byte == b' ').next(), fields.next())
        else {
            return Err("invalid Git change record".into());
        };
        let status = status.first().copied().map_or('M', char::from);
        files.push((path.to_vec(), status));
    }
    Ok(files)
}

/// Line totals of each commit in `ids` within `paths`, by full commit ID.
pub(super) async fn stats(
    root: &Path,
    ids: Vec<String>,
    paths: &Pathspec,
    cancel: &CancellationToken,
) -> Result<HashMap<String, Stats>, String> {
    let mut argv = args(&[
        "log",
        "--no-walk=unsorted",
        "--stdin",
        "--diff-merges=first-parent",
        "--root",
        "--numstat",
        "--format=%x01%H",
    ]);
    argv.extend(args(LINE_OPTIONS));
    argv.push("--".into());
    argv.extend(paths.args());
    let reads = batches(ids, String::len).into_iter().map(|ids| {
        let call = Call {
            input: Some((ids.join("\n") + "\n").into_bytes()),
            ..Call::new(argv.clone())
        };
        let (root, cancel) = (root.to_path_buf(), cancel.clone());
        async move { Ok(parse_stats(&checked(call.run(&root, &cancel).await?)?)) }
    });
    Ok(gather(reads).await?.into_iter().flatten().collect())
}

/// `\x01<id>` heads each commit; its `<added>\t<deleted>\t<path>` lines
/// follow, with `-` counts for a binary file.
fn parse_stats(output: &[u8]) -> Vec<(String, Stats)> {
    let mut stats: Vec<(String, Stats)> = Vec::new();
    for line in String::from_utf8_lossy(output).lines() {
        if let Some(id) = line.strip_prefix('\x01') {
            stats.push((id.to_string(), Stats::default()));
            continue;
        }
        let (Some((_, commit)), Some((added, rest))) = (stats.last_mut(), line.split_once('\t'))
        else {
            continue;
        };
        let deleted = rest.split('\t').next().unwrap_or_default();
        match (added.parse::<u64>(), deleted.parse::<u64>()) {
            (Ok(added), Ok(deleted)) => {
                commit.additions += added;
                commit.deletions += deleted;
            }
            _ => commit.binary = true,
        }
    }
    stats
}

/// The processes that print the patches of `files`, which `command` finds
/// between `trees` within `paths`. Git may pair new files with deleted ones, so
/// when there are both, one process compares every file that is not modified.
fn patches(
    section: Section,
    command: &[&str],
    trees: &[&str],
    files: Vec<Changed>,
    paths: &Pathspec,
) -> Vec<Part> {
    if files.is_empty() {
        return Vec::new();
    }
    let any = |status| files.iter().any(|(_, other)| *other == status);
    let renames = any('A') && any('D');
    let part = |filter: Option<&str>, literal: bool, paths: Vec<OsString>| {
        let command = [command, filter.as_slice()].concat();
        let mut args = patch_args(&command, &[trees, &["--"]].concat());
        args.extend(paths);
        Part {
            section,
            call: Call {
                literal,
                ..Call::new(args)
            },
            untracked: Vec::new(),
        }
    };
    let (single, paired): (Vec<_>, Vec<_>) = files
        .into_iter()
        .partition(|(_, status)| !renames || *status == 'M');
    let batches = batches(single, |(path, _)| path.len());
    if batches.len() < 2 {
        return vec![part(None, false, paths.args())];
    }
    let mut parts: Vec<_> = batches
        .into_iter()
        .map(|files| {
            let paths = files.into_iter().map(|(path, _)| path_bytes(path));
            part(renames.then_some("--diff-filter=M"), true, paths.collect())
        })
        .collect();
    if !paired.is_empty() {
        parts.push(part(Some("--diff-filter=m"), false, paths.args()));
    }
    parts
}

fn patch_args(command: &[&str], trees: &[&str]) -> Vec<OsString> {
    args(&[command, LINE_OPTIONS, PATCH_OPTIONS, trees].concat())
}

/// Deal `items` out to processes: as many as are worth starting, but more when
/// their arguments, `bytes` long each, would not fit.
fn batches<T>(items: Vec<T>, bytes: impl Fn(&T) -> usize) -> Vec<Vec<T>> {
    let total: usize = items.iter().map(bytes).sum();
    let count = (items.len() / MIN_ITEMS)
        .min(PROCESSES)
        .max(total.div_ceil(PATH_BYTES))
        .min(items.len());
    let mut batches: Vec<_> = (0..count).map(|_| Vec::new()).collect();
    for (index, item) in items.into_iter().enumerate() {
        batches[index % count].push(item);
    }
    batches
}

async fn read_patches(
    root: &Path,
    parts: Vec<Part>,
    empty_tree: &str,
    cancel: &CancellationToken,
) -> Result<Vec<Diff>, String> {
    gather(parts.into_iter().map(|part| {
        let (root, cancel) = (root.to_path_buf(), cancel.clone());
        let empty_tree = empty_tree.to_string();
        async move {
            let Part {
                section,
                mut call,
                untracked,
            } = part;
            let index = if untracked.is_empty() {
                None
            } else {
                Some(private_index(&root, &untracked, &empty_tree, &cancel).await?)
            };
            call.index = index
                .as_ref()
                .map(|directory| directory.path().join("index"));
            let patch = checked(call.run(&root, &cancel).await?)?;
            blocking(move || {
                let mut diff = Diff::part(section, String::from_utf8_lossy(&patch).into_owned());
                if !untracked.is_empty() {
                    for file in &mut diff.files {
                        file.status = "?";
                    }
                }
                diff
            })
            .await
        }
    }))
    .await
}

/// An index of only `files`, in a directory of its own. None of its entries
/// match the worktree, so Git reads every file from there, with its own
/// attributes, filters, encodings, modes and binary handling. Nothing reads
/// the `id` each entry names.
async fn private_index(
    root: &Path,
    files: &[Vec<u8>],
    id: &str,
    cancel: &CancellationToken,
) -> Result<tempfile::TempDir, String> {
    let directory =
        tempfile::tempdir().map_err(|error| format!("diff temporary index: {error}"))?;
    let mut input = Vec::new();
    for file in files {
        input.extend_from_slice(format!("100644 {id}\t").as_bytes());
        input.extend_from_slice(file);
        input.push(0);
    }
    let call = Call {
        input: Some(input),
        index: Some(directory.path().join("index")),
        ..Call::new(args(&["update-index", "-z", "--index-info"]))
    };
    checked(call.run(root, cancel).await?)?;
    Ok(directory)
}

/// Run `reads`, a few at a time. The first error stops the others.
async fn gather<T: Send + 'static>(
    reads: impl IntoIterator<Item = impl Future<Output = Result<T, String>> + Send + 'static>,
) -> Result<Vec<T>, String> {
    let slots = Arc::new(Semaphore::new(PROCESSES));
    let mut tasks = JoinSet::new();
    for read in reads {
        let slots = Arc::clone(&slots);
        tasks.spawn(async move {
            let _slot = slots.acquire().await.map_err(|error| error.to_string())?;
            read.await
        });
    }
    let mut results = Vec::with_capacity(tasks.len());
    while let Some(result) = tasks.join_next().await {
        results.push(result.map_err(|error| format!("git: {error}"))??);
    }
    Ok(results)
}
