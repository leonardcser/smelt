//! Indexed diff and asynchronous Git snapshot primitives.

use super::document::LuaDocument;
use crate::git::{review, HunkAction, IndexAction, Pathspec};
use crate::lua::doc::{record_class, Tier};
use crate::lua::kept_diffs::{SentDiff, ShownDiff};
use crate::lua::lua_type::{LuaClassDecl, LuaClassField, LuaType};
use crate::lua::module::LuaMod;
use crate::lua::{value, LuaResumeSink, LuaShared};
use lua_doc_derive::{LuaOpts, LuaRecord};
use mlua::prelude::*;
use smelt_transcript::diff::tree::{CommitList, DiffTree, TreeSection};
use smelt_transcript::diff::{Diff, DiffView, Section, TextLoader};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Options of `smelt.git.diff`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.git.DiffOpts")]
struct DiffOpts {
    /// Directory in the repository. Defaults to the runtime workspace.
    cwd: Option<String>,
    /// Unchanged lines around each change. Defaults to 3.
    context: Option<usize>,
    /// Load this commit's first-parent patch instead of the working tree.
    revision: Option<String>,
    /// Compare the merge base of `base` and `revision` to `revision`.
    base: Option<String>,
    /// False only lists the changed files of the working tree. Defaults to true.
    patches: Option<bool>,
    /// Git pathspecs relative to `cwd`, such as `src` or `*.rs`.
    #[lua(default)]
    paths: Vec<String>,
}

/// Options of `smelt.git.repo`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.git.RepoOpts")]
struct RepoOpts {
    /// Directory in the repository. Defaults to the runtime workspace.
    cwd: Option<String>,
}

/// Options of `smelt.git.history`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.git.HistoryOpts")]
struct HistoryOpts {
    /// Directory in the repository. Defaults to the runtime workspace.
    cwd: Option<String>,
    /// Start of the range for `branch`. Defaults to main, then master.
    base: Option<String>,
    /// List only `base..HEAD`.
    branch: Option<bool>,
    /// List from this commit. Pass the returned `head` for stable pagination.
    head: Option<String>,
    /// Commits to skip.
    skip: Option<usize>,
    /// Keep only commits that touch these pathspecs, relative to `cwd`.
    #[lua(default)]
    paths: Vec<String>,
}

/// Options of `smelt.git.stats`.
#[derive(LuaOpts)]
#[lua(name = "smelt.git.StatsOpts")]
struct StatsOpts {
    /// Directory in the repository. Defaults to the runtime workspace.
    cwd: Option<String>,
    /// Full or abbreviated hexadecimal commit IDs. Revision syntax is rejected.
    commits: Vec<String>,
    /// Count only lines within these pathspecs, relative to `cwd`.
    #[lua(default)]
    paths: Vec<String>,
}

/// Line totals of one commit.
#[derive(LuaOpts)]
#[lua(name = "smelt.diff.Totals")]
struct Totals {
    additions: u64,
    deletions: u64,
    /// The commit changes a binary file.
    #[lua(default)]
    binary: bool,
}

/// Directory of a `smelt.git` read.
fn repo_dir(shared: &LuaShared, cwd: Option<String>) -> PathBuf {
    cwd.map_or_else(
        || shared.evaluation_cwd(),
        |cwd| shared.resolve_project_path(cwd),
    )
}

/// One section's changed file metadata. Paths are repository-relative;
/// partially staged files have a separate entry in each section. Status is ?,
/// A, D, M, R, T, or U (unmerged).
#[derive(LuaRecord)]
#[lua(name = "smelt.diff.File")]
struct File {
    /// New path (old path for a deletion).
    path: String,
    /// Original path, including for a rename.
    old_path: String,
    /// Git change status.
    status: &'static str,
    /// Added lines.
    additions: u64,
    /// Removed lines.
    deletions: u64,
    /// Theme foreground group for the file's change kind.
    hl_group: &'static str,
    /// Raw path bytes, for stable section-local identity across snapshots. Use
    /// path for display.
    #[lua(ty = "string")]
    key: mlua::BString,
    /// Patch section. Untracked files belong to unstaged with status ?.
    #[lua(ty = "'unstaged'|'staged'|'changes'")]
    section: &'static str,
    /// Whether Git reports a binary patch instead of line changes.
    binary: bool,
}

impl From<&smelt_transcript::diff::File> for File {
    fn from(file: &smelt_transcript::diff::File) -> Self {
        Self {
            path: file.path.clone(),
            old_path: file.old_path.clone(),
            status: file.status,
            additions: file.additions,
            deletions: file.deletions,
            hl_group: file.highlight_group(),
            key: file.raw_path.clone().into(),
            section: file.section.name(),
            binary: file.binary,
        }
    }
}

/// Metadata for one visible file-tree row. File indices and tree rows are
/// 1-based.
#[derive(LuaRecord)]
#[lua(name = "smelt.diff.TreeNode")]
struct TreeNode {
    /// File index, or nil for a directory or commit.
    index: Option<usize>,
    /// The commit an unpushed or unpulled row lists.
    commit: Option<TreeCommit>,
    /// First descendant file index.
    first: usize,
    /// Inclusive last descendant file index, including collapsed descendants.
    /// Less than first for an empty section.
    last: usize,
    /// Visible parent directory row.
    parent: Option<u64>,
    /// Whether this row is an expandable directory. Section headings are fixed.
    children: bool,
    /// Section containing this row.
    #[lua(ty = "'unstaged'|'staged'|'changes'|'unpushed'|'unpulled'")]
    section: &'static str,
    /// Whether this is a section header.
    group: bool,
    /// Whether the directory is expanded. Always true for section headings.
    expanded: bool,
}

#[derive(LuaRecord)]
struct TreeCommit {
    id: String,
    subject: String,
}

/// A `smelt.git.diff` result. Branch fields are present only for working
/// snapshots.
#[derive(LuaRecord)]
#[lua(name = "smelt.git.Snapshot")]
struct Snapshot {
    /// Repository root.
    root: PathBuf,
    /// The snapshot.
    diff: LuaDiff,
    /// Checked-out branch. Nil when detached.
    branch: Option<String>,
    /// `HEAD` commit. Nil before the first commit.
    head: Option<String>,
    /// Upstream such as `origin/main`. Nil when none is configured or it was
    /// deleted.
    upstream: Option<String>,
    /// Commits on `HEAD` but not on the upstream.
    ahead: Option<usize>,
    /// Commits on the upstream but not on `HEAD`.
    behind: Option<usize>,
    /// Rebase, merge, cherry-pick, revert or bisect in progress.
    operation: Option<&'static str>,
}

impl From<crate::git::DiffSnapshot> for Snapshot {
    fn from(snapshot: crate::git::DiffSnapshot) -> Self {
        let root = (!snapshot.view.diff.is_comparison()).then(|| snapshot.root.as_path().into());
        let counts = snapshot.tracking.as_ref().map(|t| (t.ahead, t.behind));
        let tracking = snapshot.tracking.unwrap_or_default();
        Self {
            root: snapshot.root,
            diff: LuaDiff::new(snapshot.view, root),
            branch: tracking.branch,
            head: tracking.head,
            upstream: tracking.upstream,
            ahead: counts.map(|(ahead, _)| ahead),
            behind: counts.map(|(_, behind)| behind),
            operation: tracking.operation,
        }
    }
}

/// A file section named by Lua.
struct FileSection(Section);

impl FromLua for FileSection {
    fn from_lua(value: LuaValue, lua: &Lua) -> LuaResult<Self> {
        match String::from_lua(value, lua)?.as_str() {
            "unstaged" => Ok(Self(Section::Unstaged)),
            "staged" => Ok(Self(Section::Staged)),
            "changes" => Ok(Self(Section::Changes)),
            _ => Err(LuaError::external(
                "section must be unstaged, staged, or changes",
            )),
        }
    }
}

/// A section of the file tree named by Lua: files or commits.
struct AnySection(TreeSection);

impl FromLua for AnySection {
    fn from_lua(value: LuaValue, lua: &Lua) -> LuaResult<Self> {
        match String::from_lua(value.clone(), lua)?.as_str() {
            "unpushed" => Ok(Self(TreeSection::Commits(CommitList::Unpushed))),
            "unpulled" => Ok(Self(TreeSection::Commits(CommitList::Unpulled))),
            _ => match FileSection::from_lua(value, lua) {
                Ok(FileSection(section)) => Ok(Self(TreeSection::Files(section))),
                Err(_) => Err(LuaError::external(
                    "section must be unstaged, staged, changes, unpushed, or unpulled",
                )),
            },
        }
    }
}

/// The 0-based display row of 1-based Lua `row`; `None` for row 0.
fn row_index(row: u64) -> Option<u64> {
    row.checked_sub(1)
}

/// The 1-based Lua row of 0-based display `row`.
fn lua_row(row: u64) -> u64 {
    row + 1
}

#[derive(Clone)]
struct LuaDiffTree(Arc<DiffTree>);

impl LuaType for LuaDiffTree {
    fn lua_type() -> String {
        "smelt.diff.Tree".into()
    }
}

impl FromLua for LuaDiffTree {
    fn from_lua(value: LuaValue, _: &Lua) -> LuaResult<Self> {
        match value {
            LuaValue::UserData(value) => Ok(value.borrow::<Self>()?.clone()),
            _ => Err(LuaError::external("expected a smelt.diff.Tree")),
        }
    }
}

impl mlua::UserData for LuaDiffTree {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("document", |_, this, ()| Ok(LuaDocument(this.0.clone())));
        methods.add_method("width", |_, this, width: usize| {
            this.0.set_width(width);
            Ok(())
        });
        methods.add_method("node", |_, this, row: u64| {
            Ok(row_index(row)
                .and_then(|row| this.0.node(row))
                .map(|node| TreeNode {
                    index: node.file.map(|file| file + 1),
                    commit: node.commit.map(|commit| TreeCommit {
                        id: commit.id,
                        subject: commit.subject,
                    }),
                    first: node.first + 1,
                    last: node.end,
                    parent: node.parent.map(lua_row),
                    children: node.children,
                    section: node.section.name(),
                    group: node.group,
                    expanded: node.expanded,
                }))
        });
        methods.add_method(
            "file_row",
            |_, this, (index, reveal): (usize, Option<bool>)| {
                Ok(index
                    .checked_sub(1)
                    .and_then(|index| this.0.file_row(index, reveal.unwrap_or(false)))
                    .map(lua_row))
            },
        );
        methods.add_method("visible_file_row", |_, this, index: usize| {
            Ok(index
                .checked_sub(1)
                .and_then(|index| this.0.visible_file_row(index))
                .map(lua_row))
        });
        methods.add_method("toggle", |_, this, row: u64| {
            Ok(row_index(row)
                .and_then(|row| this.0.toggle(row))
                .map(lua_row))
        });
        methods.add_method("collapsed", |_, this, ()| Ok(this.0.collapsed()));
        methods.add_method("commit_row", |_, this, id: String| {
            Ok(this.0.commit_row(&id).map(lua_row))
        });
        methods.add_method("commits", |_, this, ()| Ok(this.0.commit_ids()));
        methods.add_method(
            "commit_totals",
            |_, this, totals: HashMap<String, Totals>| {
                for (id, totals) in totals {
                    this.0.set_commit_totals(
                        &id,
                        totals.additions,
                        totals.deletions,
                        totals.binary,
                    );
                }
                Ok(())
            },
        );
        methods.add_method("section_row", |_, this, section: AnySection| {
            Ok(this.0.section_row(section.0).map(lua_row))
        });
        methods.add_method(
            "restore_group",
            |_, this, (previous, row): (LuaDiffTree, u64)| {
                Ok(row_index(row)
                    .and_then(|row| this.0.restore_group(&previous.0, row))
                    .map(lua_row))
            },
        );
    }
}

#[derive(Clone)]
struct LuaDiff {
    view: Arc<DiffView>,
    /// The repository root of a working snapshot, which file changes apply to.
    /// Comparisons have none: they are read-only.
    root: Option<Arc<Path>>,
    /// What the session elsewhere that it came from keeps it as.
    kept: Option<Arc<str>>,
}

impl LuaDiff {
    fn new(view: impl Into<Arc<DiffView>>, root: Option<Arc<Path>>) -> Self {
        Self {
            view: view.into(),
            root,
            kept: None,
        }
    }
}

impl LuaType for LuaDiff {
    fn lua_type() -> String {
        "smelt.diff.Diff".into()
    }
}

impl FromLua for LuaDiff {
    fn from_lua(value: LuaValue, _: &Lua) -> LuaResult<Self> {
        match value {
            LuaValue::UserData(value) => Ok(value.borrow::<Self>()?.clone()),
            _ => Err(LuaError::external("expected a smelt.diff.Diff")),
        }
    }
}

impl mlua::UserData for LuaDiff {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("document", |_, this, ()| Ok(LuaDocument(this.view.clone())));
        methods.add_method("view", |_, this, ()| {
            Ok(LuaDiff {
                view: Arc::new(this.view.fork()),
                ..this.clone()
            })
        });
        methods.add_method("tree", |_, this, collapsed: Option<Vec<String>>| {
            let tree = this.view.tree();
            tree.restore_collapsed(&collapsed.unwrap_or_default());
            Ok(LuaDiffTree(Arc::new(tree)))
        });
        methods.add_method(
            "restore",
            |_, this, (previous, cursor, top): (LuaDiff, u64, u64)| {
                let (cursor, top) = this.view.restore(
                    &previous.view,
                    cursor.saturating_sub(1),
                    top.saturating_sub(1),
                );
                Ok((cursor.map(lua_row), top.map(lua_row)))
            },
        );
        methods.add_method("files", |_, this, ()| {
            Ok(this
                .view
                .diff
                .files
                .iter()
                .map(File::from)
                .collect::<Vec<_>>())
        });
        methods.add_method("totals", |_, this, ()| {
            let files = &this.view.diff.files;
            Ok((
                files.iter().map(|file| file.additions).sum::<u64>(),
                files.iter().map(|file| file.deletions).sum::<u64>(),
                files.iter().any(|file| file.binary),
            ))
        });
        methods.add_method("file_count", |_, this, ()| Ok(this.view.diff.files.len()));
        methods.add_method("file", |_, this, index: usize| {
            Ok(index
                .checked_sub(1)
                .and_then(|index| this.view.diff.files.get(index))
                .map(File::from))
        });
        methods.add_method(
            "find_file",
            |_, this, (section, key): (FileSection, mlua::LuaString)| {
                let mut files = this.view.diff.files.iter();
                Ok(files
                    .position(|file| {
                        file.section == section.0 && file.raw_path == key.as_bytes().as_ref()
                    })
                    .map(|index| index + 1))
            },
        );
        methods.add_method("section_range", |_, this, section: FileSection| {
            let files = &this.view.diff.files;
            Ok((
                files.partition_point(|file| file.section < section.0) + 1,
                files.partition_point(|file| file.section <= section.0),
            ))
        });
        methods.add_method("file_row", |_, this, index: usize| {
            Ok(index
                .checked_sub(1)
                .and_then(|index| this.view.file_row(index))
                .map(lua_row))
        });
        methods.add_method("file_at", |_, this, row: u64| {
            Ok(row_index(row)
                .and_then(|row| this.view.file_at(row))
                .map(|index| index + 1))
        });
        methods.add_method("source_line", |_, this, row: u64| {
            Ok(row_index(row).and_then(|row| this.view.source_line(row)))
        });
        methods.add_method("hunk", |_, this, (row, forward): (u64, bool)| {
            Ok(row_index(row)
                .and_then(|row| this.view.hunk(row, forward))
                .map(lua_row))
        });
        methods.add_method("toggle_fold", |_, this, row: u64| {
            Ok(row_index(row)
                .and_then(|row| this.view.toggle_fold(row))
                .map(lua_row))
        });
    }
}

/// Gets the text of a diff that came from a session elsewhere. It does not keep
/// the diff alive.
struct LuaTextLoader {
    text: TextLoader,
    demand: Arc<Mutex<Demand>>,
    sink: LuaResumeSink,
}

/// Whether other lines are wanted since the task last looked.
#[derive(Default)]
struct Demand {
    changed: bool,
    /// The task that waits for it.
    waiter: Option<u64>,
}

impl LuaTextLoader {
    fn new(view: &DiffView, sink: LuaResumeSink) -> Self {
        let text = view.loader();
        let demand = Arc::<Mutex<Demand>>::default();
        let (changed, resume) = (Arc::clone(&demand), sink.clone());
        text.set_wake(smelt_transcript::Wake::new(move || {
            let mut demand = changed.lock().unwrap();
            match demand.waiter.take() {
                Some(task) => resume.resolve_json(task, serde_json::Value::Null),
                None => demand.changed = true,
            }
        }));
        Self { text, demand, sink }
    }
}

impl LuaType for LuaTextLoader {
    fn lua_type() -> String {
        "userdata".into()
    }
}

impl mlua::UserData for LuaTextLoader {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("wanted", |_, this, ()| {
            let wanted = this.text.wanted();
            Ok(wanted.map(|lines| -> Vec<_> {
                lines.iter().map(|lines| [lines.start, lines.end]).collect()
            }))
        });
        methods.add_method(
            "fill",
            |_, this, (wanted, text): (Vec<[usize; 2]>, String)| {
                let filled = this.text.fill(&ranges(&wanted), &text);
                filled.map_err(LuaError::runtime)
            },
        );
        // The wanted lines did not come. With `ended`, none will.
        methods.add_method("fail", |_, this, ended: bool| {
            this.text.fail(ended);
            Ok(())
        });
        // Resume task `id` once other lines may be wanted.
        methods.add_method("resume", |_, this, id: u64| {
            let mut demand = this.demand.lock().unwrap();
            if std::mem::take(&mut demand.changed) {
                this.sink.resolve_json(id, serde_json::Value::Null);
            } else {
                demand.waiter = Some(id);
            }
            Ok(())
        });
    }
}

/// Raw lines of a diff that Lua passes on.
fn ranges(lines: &[[usize; 2]]) -> Vec<std::ops::Range<usize>> {
    lines.iter().map(|[start, end]| *start..*end).collect()
}

/// What a `git.index` or `git.discard` request does.
fn change_action(action: &str) -> LuaResult<HunkAction> {
    Ok(match action {
        "stage" => HunkAction::Index(IndexAction::Stage),
        "unstage" => HunkAction::Index(IndexAction::Unstage),
        "toggle" => HunkAction::Index(IndexAction::Toggle),
        "discard" => HunkAction::Discard,
        _ => {
            return Err(LuaError::external(
                "action must be stage, unstage, toggle, or discard",
            ))
        }
    })
}

/// Run `change` on the repository behind `diff` off the UI thread. Reloading
/// the snapshot is the caller's choice.
fn start_change<Fut>(
    shared: &LuaShared,
    diff: LuaDiff,
    change: impl FnOnce(PathBuf, LuaDiff, tokio_util::sync::CancellationToken) -> Fut + Send + 'static,
) -> LuaResult<u64>
where
    Fut: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    let root = diff
        .root
        .as_ref()
        .ok_or_else(|| LuaError::external("file changes require a working Git snapshot"))?
        .to_path_buf();
    let change = change(root, diff, task_cancel());
    Ok(shared.start(async move {
        tokio::time::timeout(std::time::Duration::from_secs(120), change)
            .await
            .unwrap_or_else(|_| {
                Err(
                    "git operation timed out after 120 seconds; refresh to verify repository state"
                        .into(),
                )
            })
            .map(|()| true)
    }))
}

/// Read `data` of a diff off the UI thread.
fn start_reading<T: serde::de::DeserializeOwned + Send + 'static>(
    lua: &Lua,
    shared: &LuaShared,
    data: &LuaValue,
    read: impl FnOnce(T) -> Result<LuaDiff, String> + Send + 'static,
) -> LuaResult<u64> {
    let data = value::to_json(lua, data)?;
    let wake = shared.waker().as_wake();
    Ok(shared.start_blocking(move || {
        let data = serde_json::from_value(data);
        let diff = read(data.map_err(|error| format!("cannot read the diff: {error}"))?)?;
        diff.view.set_wake(wake);
        Ok(diff)
    }))
}

fn to_lua(lua: &Lua, data: &impl serde::Serialize) -> LuaResult<LuaValue> {
    let data = serde_json::to_value(data).map_err(LuaError::external)?;
    value::from_json(lua, &data)
}

fn task_cancel() -> tokio_util::sync::CancellationToken {
    crate::lua::current_task_cancel().unwrap_or_default()
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(lua, smelt, "diff", "Compact unified-patch indexing, metadata and expandable context folds. Rendering cost is proportional to the viewport, not patch length.", Tier::Host)?;
    File::lua_type();
    TreeNode::lua_type();
    record_class(LuaClassDecl {
        name: "smelt.diff.Tree",
        visibility: crate::lua::doc::visibility_for_type("smelt.diff.Tree"),
        doc: "Independent virtual file sidebar sharing immutable file metadata and ordering. Each tree owns its collapsed directories; each attached window supplies its own width. Only requested rows are formatted; folder toggles rebuild compact visible-node indices, not offscreen strings or spans.",
        fields: vec![
            LuaClassField { name: "document", ty: "fun(self: smelt.diff.Tree): smelt.document.Document".into(), optional: false, doc: "Row source for a window. Includes neutral filenames, colored status letters, folder triangles, and green/red counts immediately after file and section labels, separated by single spaces." },
            LuaClassField { name: "width", ty: "fun(self: smelt.diff.Tree, width: integer)".into(), optional: false, doc: "Set fallback content width for row access outside a window. Attached windows use their own content width automatically." },
            LuaClassField { name: "node", ty: "fun(self: smelt.diff.Tree, row: integer): smelt.diff.TreeNode?".into(), optional: false, doc: "Metadata for one visible row, or nil for the blank section separator or an invalid row. Constant-time lookup." },
            LuaClassField { name: "file_row", ty: "fun(self: smelt.diff.Tree, index: integer, reveal: boolean?): integer?".into(), optional: false, doc: "Visible row of a file, or nil when hidden. With reveal=true, expand its ancestors first. Logarithmic lookup when no folders change." },
            LuaClassField { name: "visible_file_row", ty: "fun(self: smelt.diff.Tree, index: integer): integer?".into(), optional: false, doc: "Row of a file or its nearest visible ancestor. Never expands folders. Returns nil for an invalid file index." },
            LuaClassField { name: "toggle", ty: "fun(self: smelt.diff.Tree, row: integer): integer?".into(), optional: false, doc: "Toggle a directory and return its row. Files, section headings, the blank separator and invalid rows return nil." },
            LuaClassField { name: "collapsed", ty: "fun(self: smelt.diff.Tree): string[]".into(), optional: false, doc: "Opaque collapsed directory keys for restoring a new snapshot." },
            LuaClassField { name: "commit_row", ty: "fun(self: smelt.diff.Tree, id: string): integer?".into(), optional: false, doc: "Visible row of an unpushed or unpulled commit, or nil when the tree does not list it." },
            LuaClassField { name: "commits", ty: "fun(self: smelt.diff.Tree): string[]".into(), optional: false, doc: "IDs of the unpushed and unpulled commits the tree lists, in row order." },
            LuaClassField { name: "commit_totals", ty: "fun(self: smelt.diff.Tree, totals: table<string, smelt.diff.Totals>)".into(), optional: false, doc: "Show line totals, such as those of `smelt.git.stats`, after the rows of the listed commits they name. An empty commit reads `empty`; one with binary files also reads `binary`. Commits the tree does not list are ignored." },
            LuaClassField { name: "section_row", ty: "fun(self: smelt.diff.Tree, section: 'unstaged'|'staged'|'changes'|'unpushed'|'unpulled'): integer?".into(), optional: false, doc: "Visible row of a section header. File sections always have one, even when empty; a commit section has one only when the tree lists it." },
            LuaClassField { name: "restore_group", ty: "fun(self: smelt.diff.Tree, previous: smelt.diff.Tree, row: integer): integer?".into(), optional: false, doc: "Restore a folder or section selection across snapshots by section and raw directory identity. Never expands folders. Returns the nearest visible ancestor if hidden, or its section header if the directory disappeared. Returns nil for a file, separator or invalid row. Directory lookup is logarithmic." },
        ],
    });
    record_class(LuaClassDecl {
        name: "smelt.diff.Diff",
        visibility: crate::lua::doc::visibility_for_type("smelt.diff.Diff"),
        doc: "Indexed unified patch with a continuous foldable row projection. File indices and display rows are 1-based. No patch line tables cross into Lua.",
        fields: vec![
            LuaClassField { name: "document", ty: "fun(self: smelt.diff.Diff): smelt.document.Document".into(), optional: false, doc: "Row source for `win:document`. Native storage is shared, not copied." },
            LuaClassField { name: "view", ty: "fun(self: smelt.diff.Diff): smelt.diff.Diff".into(), optional: false, doc: "Create an independent view, initially preserving the current folds. Shares immutable patch storage, metadata and syntax caches, not subsequent fold changes. Each attached window submits independent syntax demand." },
            LuaClassField { name: "tree", ty: "fun(self: smelt.diff.Diff, collapsed: string[]?): smelt.diff.Tree".into(), optional: false, doc: "Create an independent virtual file tree. Optionally restore opaque collapsed keys from an earlier tree. Section headers include file counts and section-local line totals; attached windows provide their own width. A working `smelt.git.diff` snapshot also lists its unpushed and unpulled commits after the file sections, each list headed by the upstream name and its commit count." },
            LuaClassField { name: "restore", ty: "fun(self: smelt.diff.Diff, previous: smelt.diff.Diff, cursor: integer, top: integer): integer?, integer?".into(), optional: false, doc: "Restore expanded context and return cursor/top rows for a refreshed snapshot, matching section, raw path and source line numbers rather than display offsets. A missing file returns nil for its anchor. Does not change the previous view." },
            LuaClassField { name: "files", ty: "fun(self: smelt.diff.Diff): smelt.diff.File[]".into(), optional: false, doc: "All file metadata, grouped by section and directory-first within each section. Prefer file(index) for bounded UI-thread allocation." },
            LuaClassField { name: "totals", ty: "fun(self: smelt.diff.Diff): integer, integer, boolean".into(), optional: false, doc: "Added and deleted line totals, plus whether any file is binary. Linear in changed files, not patch lines. Working snapshots count each section separately." },
            LuaClassField { name: "file_count", ty: "fun(self: smelt.diff.Diff): integer".into(), optional: false, doc: "Number of section-local file entries. A partial file counts twice." },
            LuaClassField { name: "file", ty: "fun(self: smelt.diff.Diff, index: integer): smelt.diff.File?".into(), optional: false, doc: "Metadata for one file entry. Constant-time lookup." },
            LuaClassField { name: "find_file", ty: "fun(self: smelt.diff.Diff, section: 'unstaged'|'staged'|'changes', key: string): integer?".into(), optional: false, doc: "Find a file by section and raw path bytes when restoring selection in a new snapshot." },
            LuaClassField { name: "section_range", ty: "fun(self: smelt.diff.Diff, section: 'unstaged'|'staged'|'changes'): integer, integer".into(), optional: false, doc: "Inclusive first and last file indices for a section. First exceeds last when the section is empty." },
            LuaClassField { name: "file_row", ty: "fun(self: smelt.diff.Diff, index: integer): integer?".into(), optional: false, doc: "Current display row of a file header. Accounts for expanded folds." },
            LuaClassField { name: "file_at", ty: "fun(self: smelt.diff.Diff, row: integer): integer?".into(), optional: false, doc: "File containing a display row. Logarithmic lookup." },
            LuaClassField { name: "source_line", ty: "fun(self: smelt.diff.Diff, row: integer): integer?".into(), optional: false, doc: "One-based line on the new side of the patch for an added or context row, otherwise nil." },
            LuaClassField { name: "hunk", ty: "fun(self: smelt.diff.Diff, row: integer, forward: boolean): integer?".into(), optional: false, doc: "Next/previous change group, strictly after/before row. Full-context Git patches retain navigation between edits separated by unchanged lines." },
            LuaClassField { name: "toggle_fold", ty: "fun(self: smelt.diff.Diff, row: integer): integer?".into(), optional: false, doc: "Toggle the context fold containing row. Returns the fold marker's row, or nil. Does not reparse the patch." },
        ],
    });
    let parse_shared = Arc::clone(shared);
    m.fn_("parse", "Index Git patch rows and folds without tokenizing source. `context` defaults to 3 visible lines at each edge of an unchanged run. Row indexing is linear and synchronous; use `smelt.git.diff` for asynchronous repository acquisition. Syntax and inline highlights are computed on demand in a background worker with bounded caches and old/new parser checkpoints. Each visible window submits its own demand; copying and searching only read cached results. Inline results publish before distant syntax seeks; large replacement blocks compare only viewport pairs. The first 128-256 rows of the previous and next file are prefetched after visible work, without keeping the UI repainting. Text and navigation are immediately available; highlights appear when ready without blocking a frame.", &["patch", "context"],
        move |_, (patch, context): (String, Option<usize>)| -> LuaResult<LuaDiff> {
            let view = DiffView::new(Arc::new(Diff::parse(patch)), context.unwrap_or(3));
            view.set_wake(parse_shared.waker().as_wake());
            Ok(LuaDiff::new(view, None))
        })?;
    // A session keeps a diff that it sends to a UI elsewhere, and the UI names
    // that one when it sends it back.
    let s = Arc::clone(shared);
    m.private_live_only_fn("__send", &["diff"], move |lua, (diff,): (LuaDiff,)| {
        let view = diff.view.to_data();
        let sent = SentDiff {
            view: view.ok_or_else(|| LuaError::runtime("the diff lacks text"))?,
            root: diff.root.as_ref().map(|root| root.to_path_buf()),
            id: s.services.kept_diffs.keep(&diff.view, diff.root),
        };
        to_lua(lua, &sent)
    })?;
    let s = Arc::clone(shared);
    m.private_live_only_fn("__receive", &["data"], move |lua, data: LuaValue| {
        start_reading(lua, &s, &data, |sent: SentDiff| {
            let view = DiffView::from_data(sent.view);
            Ok(LuaDiff {
                kept: Some(sent.id),
                ..LuaDiff::new(view, sent.root.map(Into::into))
            })
        })
    })?;
    m.private_live_only_fn("__send_back", &["diff"], |lua, (diff,): (LuaDiff,)| {
        let id = diff.kept.ok_or_else(|| {
            LuaError::runtime("the session only takes diffs that it sent, such as from smelt.git")
        })?;
        let open = diff.view.open_folds();
        to_lua(lua, &ShownDiff { id, open })
    })?;
    let s = Arc::clone(shared);
    m.private_live_only_fn("__receive_back", &["data"], move |lua, data: LuaValue| {
        let kept = Arc::clone(&s.services.kept_diffs);
        start_reading(lua, &s, &data, move |shown: ShownDiff| {
            let (view, root) = kept.view(&shown)?;
            Ok(LuaDiff::new(view, root))
        })
    })?;
    // The text of raw lines of a kept diff, as many as fit in an answer.
    let s = Arc::clone(shared);
    m.private_live_only_fn(
        "__kept_text",
        &["id", "lines"],
        move |_, (id, lines): (String, Vec<[usize; 2]>)| {
            let diff = s.services.kept_diffs.diff(&id).map_err(LuaError::runtime)?;
            Ok(diff.text(&ranges(&lines)))
        },
    )?;
    let s = Arc::clone(shared);
    m.private_live_only_fn("__release", &["id"], move |_, id: String| {
        s.services.kept_diffs.release(&id);
        Ok(())
    })?;
    // What the session keeps a received diff as, and what gets its text.
    let s = Arc::clone(shared);
    m.private_live_only_fn("__loader", &["diff"], move |_, (diff,): (LuaDiff,)| {
        let loader = LuaTextLoader::new(&diff.view, s.resume_sink());
        Ok((diff.kept.as_deref().map(str::to_owned), loader))
    })?;
    let git = LuaMod::public(lua, smelt, "git", "Read Git repositories, and stage or discard changes. Calls are asynchronous.\n\
     \n\
     - `git.repo` reads the branch, upstream, remotes and default branch.\n\
     - `git.history` loads pages of commits, and `git.stats` their line totals.\n\
     - `git.diff` compares the index and the working tree, or with `revision` a commit or branch with its base.\n\
     - `git.index` stages or unstages files and hunks of a diff, and `git.discard` throws their unstaged changes away.\n\
     \n\
     Changes return `true` or `nil, error`. A diff does not update itself: load a new one after a change.", Tier::Host)?;
    crate::git::repo::Repo::lua_type();
    Snapshot::lua_type();
    review::Commit::lua_type();

    let s = Arc::clone(shared);
    git.private_live_only_fn(
        "__history",
        &["opts"],
        move |_, opts: Option<HistoryOpts>| -> LuaResult<u64> {
            let opts = opts.unwrap_or_default();
            let cwd = repo_dir(&s, opts.cwd);
            let paths = Pathspec::resolve(&cwd, &opts.paths);
            Ok(s.start(review::history(
                cwd,
                opts.base,
                opts.branch.unwrap_or(false),
                opts.head,
                opts.skip.unwrap_or(0),
                paths,
                task_cancel(),
            )))
        },
    )?;
    let s = Arc::clone(shared);
    git.private_live_only_fn(
        "__repo",
        &["opts"],
        move |_, opts: Option<RepoOpts>| -> LuaResult<u64> {
            let cwd = repo_dir(&s, opts.unwrap_or_default().cwd);
            Ok(s.start(crate::git::repo::repo(cwd, task_cancel())))
        },
    )?;
    let s = Arc::clone(shared);
    git.private_live_only_fn(
        "__stats",
        &["opts"],
        move |_, opts: StatsOpts| -> LuaResult<u64> {
            let cwd = repo_dir(&s, opts.cwd);
            let paths = Pathspec::resolve(&cwd, &opts.paths);
            Ok(s.start(review::stats(cwd, opts.commits, paths, task_cancel())))
        },
    )?;
    let s = Arc::clone(shared);
    git.private_live_only_fn(
        "__diff",
        &["opts"],
        move |_, opts: Option<DiffOpts>| -> LuaResult<u64> {
            let opts = opts.unwrap_or_default();
            let cwd = repo_dir(&s, opts.cwd);
            let paths = Pathspec::resolve(&cwd, &opts.paths);
            let context = opts.context.unwrap_or(3);
            let (revision, base) = (opts.revision, opts.base);
            if base.is_some() && revision.is_none() {
                return Err(LuaError::external("base requires revision"));
            }
            let detail = if opts.patches.unwrap_or(true) {
                crate::git::Detail::Patches { context }
            } else if revision.is_none() {
                crate::git::Detail::Files
            } else {
                return Err(LuaError::external("a revision loads with its patches"));
            };
            let cancel = task_cancel();
            let wake = s.waker().as_wake();
            Ok(s.start(async move {
                let snapshot = match revision {
                    Some(revision) => {
                        review::comparison(cwd, revision, base, paths, context, cancel).await
                    }
                    None => crate::git::working_diff(cwd, paths, detail, cancel).await,
                }?;
                snapshot.view.set_wake(wake);
                Ok(Snapshot::from(snapshot))
            }))
        },
    )?;
    let s = Arc::clone(shared);
    git.private_live_only_fn(
        "__change",
        &["diff", "first", "last", "action"],
        move |_, (diff, first, last, action): (LuaDiff, usize, usize, String)| -> LuaResult<u64> {
            let start = first
                .checked_sub(1)
                .ok_or_else(|| LuaError::external("invalid diff file index"))?;
            let files = &diff.view.diff.files;
            if start >= last || last > files.len() {
                return Err(LuaError::external("invalid diff file range"));
            }
            if files[start].section != files[last - 1].section {
                return Err(LuaError::external(
                    "index selection must belong to one section",
                ));
            }
            let action = change_action(&action)?;
            start_change(&s, diff, move |root, diff, cancel| async move {
                let files = &diff.view.diff.files[start..last];
                match action {
                    HunkAction::Index(action) => {
                        crate::git::update_index(root, files, action, cancel).await
                    }
                    HunkAction::Discard => crate::git::discard(root, files, cancel).await,
                }
            })
        },
    )?;
    let s = Arc::clone(shared);
    git.private_live_only_fn(
        "__change_hunks",
        &["diff", "first", "last", "action"],
        move |_, (diff, first, last, action): (LuaDiff, u64, u64, String)| -> LuaResult<u64> {
            let action = change_action(&action)?;
            let (first, last) = (first.saturating_sub(1), last.saturating_sub(1));
            let selection = diff.view.selection(first.min(last)..=first.max(last));
            start_change(&s, diff, move |root, diff, cancel| async move {
                let selection = selection.ok_or("no changes selected")?;
                crate::git::change_hunks(root, &diff.view.diff, &selection, action, cancel).await
            })
        },
    )?;
    Ok(())
}
