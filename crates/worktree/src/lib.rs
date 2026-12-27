pub mod file_stamp;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use smelt_text as text;

#[derive(Debug, Clone)]
pub struct WorktreeSpec<'a> {
    pub name: Option<&'a str>,
    pub base: Option<&'a str>,
    pub root: Option<&'a Path>,
}

#[derive(Debug, Clone)]
pub struct WorktreeInfo {
    pub name: String,
    pub branch: String,
    pub path: PathBuf,
    pub base: String,
    pub created: bool,
}

#[derive(Debug, Clone)]
pub struct ManagedWorktreeInfo {
    pub name: String,
    pub branch: String,
    pub path: PathBuf,
    pub base: String,
    pub current: bool,
}

#[derive(Debug, Clone)]
pub struct ProjectContext {
    pub project_name: String,
    pub active_root: PathBuf,
    pub branch: String,
    pub default_base: String,
    pub default_base_path: Option<PathBuf>,
    pub managed_worktree: bool,
    pub worktree_name: Option<String>,
    pub base_path: Option<PathBuf>,
    pub repository_key: Option<PathBuf>,
    pub allowed_roots: Vec<PathBuf>,
}

impl ProjectContext {
    /// Apply the final config without repeating Git discovery.
    pub fn set_worktree_root(&mut self, root: Option<&Path>) {
        self.managed_worktree = is_managed_worktree_path(&self.active_root, root);
        self.worktree_name = self
            .managed_worktree
            .then(|| self.branch.clone())
            .filter(|name| !name.is_empty());
    }

    /// The root of the repository's main worktree, when this is a linked one.
    pub fn main_root(&self) -> Option<PathBuf> {
        main_worktree(self.repository_key.as_deref()?).filter(|main| *main != self.active_root)
    }

    /// The name of the linked worktree, if this is one: its branch if smelt
    /// manages it, or else its directory.
    pub fn linked_worktree(&self) -> Option<String> {
        self.worktree_name.clone().or_else(|| {
            self.main_root()?;
            path_name(&self.active_root)
        })
    }

    /// A managed worktree's path as shown to the user, from the project's
    /// root or home. Empty outside a managed worktree.
    pub fn display_path(&self, home: &Path) -> String {
        if !self.managed_worktree {
            return String::new();
        }
        let in_project = self
            .base_path
            .as_deref()
            .and_then(|base| self.active_root.strip_prefix(base).ok());
        match in_project {
            Some(suffix) => suffix.display().to_string(),
            None => smelt_paths::collapse_tilde_from(&self.active_root, home)
                .display()
                .to_string(),
        }
    }
}

#[derive(Debug, Clone)]
struct GitWorktree {
    path: PathBuf,
    branch: Option<String>,
}

#[derive(Debug, Clone)]
enum ResolvedWorktreeRoot {
    RepoLocal(PathBuf),
    External(PathBuf),
}

const ADJECTIVES: &[&str] = &[
    "amber", "ancient", "arctic", "autumn", "bold", "brave", "bright", "calm", "cedar", "clear",
    "clever", "cobalt", "cosmic", "crimson", "daring", "dawn", "deep", "eager", "ember", "fabled",
    "fast", "fierce", "forest", "gentle", "golden", "grand", "green", "hidden", "honest", "icy",
    "iron", "jade", "keen", "kind", "lively", "lunar", "misty", "modern", "nimble", "noble",
    "opal", "orange", "quiet", "rapid", "red", "river", "royal", "ruby", "sage", "silent",
    "silver", "solar", "steady", "stone", "swift", "tidal", "true", "velvet", "vivid", "warm",
    "wild", "winter", "wise",
];

const NOUNS: &[&str] = &[
    "anchor", "badger", "beacon", "bison", "bridge", "brook", "canyon", "cedar", "comet", "coral",
    "crane", "delta", "ember", "falcon", "field", "fjord", "forest", "harbor", "heron", "island",
    "jaguar", "lantern", "maple", "meadow", "meteor", "otter", "owl", "panda", "pine", "prairie",
    "quartz", "raven", "reef", "ridge", "river", "rocket", "sable", "salmon", "shadow", "sparrow",
    "spring", "summit", "sunset", "thicket", "tiger", "valley", "violet", "voyage", "willow",
    "wolf", "zephyr",
];

pub fn sanitize_name(input: &str) -> Option<String> {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in text::trim_whitespace(input)
        .chars()
        .flat_map(char::to_lowercase)
    {
        let dash = ch.is_whitespace() || matches!(ch, '-' | '_' | '.' | '/');
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_dash = false;
        } else if dash && !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 64 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() || out == "." || out == ".." {
        None
    } else {
        Some(out)
    }
}

pub fn generated_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seed = nanos ^ ((std::process::id() as u64) << 32);
    let a = ADJECTIVES[(seed as usize) % ADJECTIVES.len()];
    let b = ADJECTIVES[((seed >> 11) as usize) % ADJECTIVES.len()];
    let n = NOUNS[((seed >> 22) as usize) % NOUNS.len()];
    format!("{a}-{b}-{n}")
}

pub fn enter_or_create(cwd: &Path, spec: WorktreeSpec<'_>) -> Result<WorktreeInfo, String> {
    let not_in_repo = || "not in a git repository".to_string();
    let root = managed_repo(cwd).ok_or_else(not_in_repo)?;
    // `HEAD` as the base means the checkout around `cwd`.
    let checkout = repository_root(cwd).ok_or_else(not_in_repo)?;
    let requested = match spec.name {
        Some(name) => {
            Some(sanitize_name(name).ok_or_else(|| format!("invalid worktree name: {name:?}"))?)
        }
        None => None,
    };
    let base_name = requested.unwrap_or_else(generated_name);
    let default_base = default_base_ref(&checkout);
    let base = text::trim_whitespace(spec.base.unwrap_or(&default_base));
    let base = if base.is_empty() {
        default_base.as_str()
    } else {
        base
    };

    let resolved_root = resolve_worktree_root(spec.root)?;
    ensure_worktrees_excluded(&root, &resolved_root);
    let dir = worktree_parent_dir(&root, &resolved_root);
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;

    for attempt in 0..1000 {
        let name = if attempt == 0 {
            base_name.clone()
        } else {
            format!("{base_name}-{attempt}")
        };
        let path = dir.join(&name);
        let branch = name.clone();

        if path.exists() {
            if is_git_worktree(&path) {
                return Ok(WorktreeInfo {
                    name,
                    branch: current_branch(&path).unwrap_or(branch),
                    path,
                    base: base.to_string(),
                    created: false,
                });
            }
            if spec.name.is_some() {
                return Err(format!(
                    "{} already exists and is not a git worktree",
                    path.display()
                ));
            }
            continue;
        }

        let branch_exists = git_success(
            &root,
            [
                "rev-parse",
                "--verify",
                format!("refs/heads/{branch}").as_str(),
            ],
        );
        if spec.name.is_none() && branch_exists {
            continue;
        }
        let mut args: Vec<String> = vec!["worktree".into(), "add".into()];
        if !branch_exists {
            args.push("-b".into());
            args.push(branch.clone());
        }
        args.push(path.display().to_string());
        args.push(if branch_exists {
            branch.clone()
        } else {
            base.to_string()
        });

        match git_output(&checkout, args.iter().map(String::as_str)) {
            Ok(()) => {
                return Ok(WorktreeInfo {
                    name,
                    branch,
                    path,
                    base: base.to_string(),
                    created: true,
                });
            }
            Err(_) if spec.name.is_none() && branch_exists => continue,
            Err(e) => return Err(e),
        }
    }

    Err(format!(
        "could not find an unused worktree name for {base_name}"
    ))
}

pub fn list_managed(cwd: &Path, root: Option<&Path>) -> Result<Vec<ManagedWorktreeInfo>, String> {
    let active_root = worktree_root(cwd)?;
    let active_root = std::fs::canonicalize(&active_root).unwrap_or(active_root);
    let base = default_base_ref(&active_root);
    let mut out = Vec::new();

    for wt in git_worktrees(&active_root)? {
        let path = std::fs::canonicalize(&wt.path).unwrap_or(wt.path);
        if !is_managed_worktree_path(&path, root) {
            continue;
        }
        let branch = wt
            .branch
            .or_else(|| current_branch(&path))
            .unwrap_or_else(|| "HEAD".to_string());
        let name = path_name(&path).unwrap_or_else(|| branch.clone());
        out.push(ManagedWorktreeInfo {
            name,
            branch,
            current: path == active_root,
            path,
            base: base.clone(),
        });
    }

    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// A [`ProjectContext`] with stamps of every file its discovery read, so it can
/// be reused until Git metadata changes instead of running Git again.
#[derive(Debug, Clone)]
pub struct ProjectSnapshot {
    pub context: ProjectContext,
    inputs: file_stamp::FileStamps,
}

/// What Git reports about the repository around a directory. It does not
/// depend on the managed worktree root, so it can be read before settings load.
#[derive(Debug, Clone)]
struct GitFacts {
    repository_key: Option<PathBuf>,
    /// `git rev-parse --show-toplevel`, absent outside a work tree.
    toplevel: Option<PathBuf>,
    active_root: PathBuf,
    branch: String,
    base: String,
    worktrees: Vec<GitWorktree>,
    inputs: file_stamp::FileStamps,
}

/// The last Git facts, by the directory they describe.
static LAST_FACTS: std::sync::Mutex<Option<(PathBuf, GitFacts)>> = std::sync::Mutex::new(None);

impl ProjectSnapshot {
    /// The project around `cwd`. Startup and refreshes ask repeatedly, so the
    /// last Git facts are reused while its Git metadata is unchanged.
    pub fn discover(cwd: &Path, root: Option<&Path>) -> Self {
        let facts = cached_git_facts(cwd);
        Self {
            context: project_context_from(root, &facts),
            inputs: facts.inputs,
        }
    }

    /// Reads the Git facts of `cwd` on a background thread, so a later
    /// [`discover`](Self::discover) of the same directory finds them ready.
    pub fn prefetch(cwd: PathBuf) {
        let _ = std::thread::Builder::new()
            .name("smelt-project".into())
            .spawn(move || {
                cached_git_facts(&cwd);
            });
    }

    /// Whether discovery would still produce this context, so it can be used
    /// instead of running Git again.
    pub fn is_reusable(&self) -> bool {
        self.inputs.is_reusable()
    }
}

/// The top of the Git work tree around `cwd`, from the same discovery as the
/// project context.
pub fn repository_root(cwd: &Path) -> Option<PathBuf> {
    cached_git_facts(cwd).toplevel
}

/// The roots of the linked worktree around `cwd` and of its repository's
/// main worktree, as `(linked, main)`. `None` in the main worktree, in a
/// bare or submodule repository, and outside Git.
pub fn linked_worktree_roots(cwd: &Path) -> Option<(PathBuf, PathBuf)> {
    let facts = cached_git_facts(cwd);
    let main = main_worktree(facts.repository_key.as_deref()?)?;
    let linked = facts.toplevel?;
    let linked = std::fs::canonicalize(&linked).unwrap_or(linked);
    (linked != main).then_some((linked, main))
}

/// The main worktree of the repository whose shared Git directory is `common`.
/// `None` for a bare or submodule repository.
fn main_worktree(common: &Path) -> Option<PathBuf> {
    (common.file_name()? == ".git").then(|| common.parent().map(Path::to_path_buf))?
}

/// The directory that holds the managed worktrees `enter_or_create` makes
/// from `cwd` with `root`, or `None` outside a Git work tree or for an
/// invalid `root`.
pub fn managed_dir(cwd: &Path, root: Option<&Path>) -> Option<PathBuf> {
    let repo = managed_repo(cwd)?;
    let resolved = resolve_worktree_root(root).ok()?;
    Some(worktree_parent_dir(&repo, &resolved))
}

/// The checkout that holds the managed worktrees made from `cwd`: the main
/// worktree, so worktrees made inside one another never nest. `None` when it
/// is too broad to be a workspace.
fn managed_repo(cwd: &Path) -> Option<PathBuf> {
    linked_worktree_roots(cwd)
        .map(|(_, main)| main)
        .or_else(|| repository_root(cwd))
        .and_then(smelt_paths::workspace_boundary)
}

/// Holds the lock while Git runs, so a discovery that starts during a
/// prefetch waits for its result instead of running Git again. Callers name
/// the same directory in different forms, so the canonical path is the key.
fn cached_git_facts(cwd: &Path) -> GitFacts {
    let key = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut last = LAST_FACTS
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if let Some((last_key, facts)) = last.as_ref() {
        if *last_key == key && facts.inputs.is_reusable() {
            return facts.clone();
        }
    }
    let facts = read_git_facts(cwd);
    *last = Some((key, facts.clone()));
    facts
}

fn read_git_facts(cwd: &Path) -> GitFacts {
    let mut inputs = file_stamp::FileStamps::default();
    // A repository or worktree link appearing in any ancestor changes
    // which repository owns `cwd`.
    for dir in cwd.ancestors() {
        inputs.track_kind(dir.join(".git"));
    }
    let repository_key = git_common_dir(cwd);
    if let Some(common) = &repository_key {
        track_git_metadata(&mut inputs, common);
    }
    // Outside a repository every other Git query fails, so none runs.
    let in_repository = repository_key.is_some();
    let toplevel = in_repository.then(|| worktree_root(cwd).ok()).flatten();
    let active_root = toplevel
        .clone()
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
        .unwrap_or_else(|| std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf()));
    let (branch, base, worktrees) = if in_repository {
        (
            current_branch(&active_root).unwrap_or_default(),
            default_base_ref(&active_root),
            git_worktrees(&active_root).unwrap_or_default(),
        )
    } else {
        (String::new(), "HEAD".to_string(), Vec::new())
    };
    GitFacts {
        repository_key,
        toplevel,
        active_root,
        branch,
        base,
        worktrees,
        inputs,
    }
}

/// The repository files project discovery reads: checked-out branches, the
/// default base refs, and the worktree list. Reftable repositories keep refs
/// in table lists instead of ref files.
fn track_git_metadata(inputs: &mut file_stamp::FileStamps, common: &Path) {
    for file in ["HEAD", "config", "packed-refs", "reftable/tables.list"] {
        inputs.track(common.join(file));
    }
    for branch in DEFAULT_BASE_BRANCHES {
        inputs.track(common.join("refs/heads").join(branch));
    }
    let worktrees = common.join("worktrees");
    inputs.track(worktrees.clone());
    for entry in fs::read_dir(&worktrees).into_iter().flatten().flatten() {
        let dir = entry.path();
        for file in ["HEAD", "gitdir", "reftable/tables.list"] {
            inputs.track(dir.join(file));
        }
    }
}

pub fn project_context(cwd: &Path, root: Option<&Path>) -> ProjectContext {
    ProjectSnapshot::discover(cwd, root).context
}

/// The project a directory belongs to, as a session list groups it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// The main checkout, or the directory itself outside Git.
    pub project: PathBuf,
    pub project_name: String,
    /// The linked worktree's directory name, inside one.
    pub worktree: Option<String>,
    /// Whether the directory and its checkout are still present.
    pub exists: bool,
}

impl Place {
    fn new(project: &Path, worktree: Option<String>, exists: bool) -> Self {
        let project = fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
        let project_name = path_name(&project).unwrap_or_else(|| project.display().to_string());
        Self {
            project,
            project_name,
            worktree,
            exists,
        }
    }
}

/// Resolve each distinct directory once per session listing, without running Git.
pub struct Placer {
    root: Option<ResolvedWorktreeRoot>,
    current: PathBuf,
    bucket: Option<PathBuf>,
    seen: std::collections::HashMap<PathBuf, Place>,
}

impl Placer {
    pub fn new(cwd: &Path, root: Option<&Path>) -> Self {
        let root = resolve_worktree_root(root).ok();
        let here = place(cwd, root.as_ref());
        let current = here.project.clone();
        let bucket = match &root {
            Some(root @ ResolvedWorktreeRoot::External(_)) => {
                let path = worktree_parent_dir(&current, root);
                Some(fs::canonicalize(&path).unwrap_or(path))
            }
            _ => None,
        };
        Self {
            root,
            current,
            bucket,
            seen: [(cwd.to_owned(), here)].into(),
        }
    }

    /// The saved location and whether it belongs to the current project.
    pub fn lookup(&mut self, dir: &Path) -> (&Place, bool) {
        let place = self.seen.entry(dir.to_owned()).or_insert_with(|| {
            let mut location = place(dir, self.root.as_ref());
            // A deleted external checkout retains its repository's bucket.
            if !location.exists && self.bucket.as_ref() == Some(&location.project) {
                location = Place::new(&self.current, location.worktree, false);
            }
            location
        });
        (place, place.project == self.current)
    }
}

/// Prefer the nearest checkout, falling back to managed paths for deleted worktrees.
fn place(dir: &Path, root: Option<&ResolvedWorktreeRoot>) -> Place {
    let exists = dir.is_dir();
    for top in dir.ancestors() {
        let marker = top.join(".git");
        if let Ok(meta) = marker.metadata() {
            if meta.is_file() {
                if let Some(place) = linked_place(top, &marker, exists) {
                    return place;
                }
            }
            return Place::new(top, None, exists);
        }

        // Stop at a missing managed checkout before reaching its parent's .git.
        let Some(root) = root else { continue };
        // Check the bucket shape before resolving external path aliases.
        let bucket = top.parent().and_then(repo_bucket_name);
        let external = matches!(root, ResolvedWorktreeRoot::External(_));
        if external && bucket.is_none() {
            continue;
        }
        if let Some(project) = root.project_for_checkout(top) {
            let mut place = Place::new(project, path_name(top), false);
            if let Some(name) = bucket.filter(|_| external) {
                place.project_name = name.to_owned();
            }
            return place;
        }
    }
    Place::new(dir, None, exists)
}

/// A linked checkout's `.git` points into `<common>/worktrees/<id>`.
fn linked_place(top: &Path, marker: &Path, exists: bool) -> Option<Place> {
    let text = fs::read_to_string(marker).ok()?;
    let gitdir = top.join(text.trim().strip_prefix("gitdir:")?.trim());
    let common = gitdir
        .parent()
        .filter(|p| p.ends_with("worktrees"))?
        .parent()?;
    let main = if common.ends_with(".git") {
        common.parent()?
    } else {
        common
    };
    Some(Place::new(main, path_name(top), exists && gitdir.is_dir()))
}

fn project_context_from(root: Option<&Path>, facts: &GitFacts) -> ProjectContext {
    let GitFacts {
        repository_key,
        active_root,
        branch,
        base,
        worktrees,
        ..
    } = facts;
    let default_base_path =
        find_branch_worktree(worktrees, base).map(|p| std::fs::canonicalize(&p).unwrap_or(p));
    let base_path = default_base_path
        .clone()
        .or_else(|| repository_key.as_deref().and_then(common_dir_repo_root))
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p));
    let managed_worktree = is_managed_worktree_path(active_root, root);
    let project_root = base_path.as_deref().unwrap_or(active_root.as_path());
    let project_name = path_name(project_root)
        .or_else(|| path_name(active_root))
        .unwrap_or_else(|| active_root.display().to_string());

    let mut allowed_roots = Vec::new();
    for wt in worktrees {
        push_unique_path(&mut allowed_roots, wt.path.clone());
    }
    push_unique_path(&mut allowed_roots, active_root.clone());
    if let Some(base_path) = base_path.clone() {
        push_unique_path(&mut allowed_roots, base_path);
    }

    ProjectContext {
        project_name,
        active_root: active_root.clone(),
        branch: branch.clone(),
        default_base: base.clone(),
        default_base_path,
        managed_worktree,
        worktree_name: managed_worktree
            .then(|| branch.clone())
            .filter(|name| !name.is_empty()),
        base_path,
        repository_key: repository_key.clone(),
        allowed_roots,
    }
}

fn path_name(path: &Path) -> Option<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

fn push_unique_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    let normalized = std::fs::canonicalize(&path).unwrap_or(path);
    if !paths.iter().any(|existing| {
        std::fs::canonicalize(existing).unwrap_or_else(|_| existing.clone()) == normalized
    }) {
        paths.push(normalized);
    }
}

fn is_git_worktree(path: &Path) -> bool {
    git_success(path, ["rev-parse", "--is-inside-work-tree"])
}

fn trim_lossy(bytes: &[u8]) -> String {
    let value = String::from_utf8_lossy(bytes);
    text::trim_whitespace(&value).to_owned()
}

fn current_branch(path: &Path) -> Option<String> {
    git_stdout(path, ["rev-parse", "--abbrev-ref", "HEAD"])
        .ok()
        .filter(|branch| branch != "HEAD" && !branch.is_empty())
}

fn git_success<const N: usize>(cwd: &Path, args: [&str; N]) -> bool {
    Command::new("git")
        .args(args)
        .current_dir(cwd)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn git_output<'a>(cwd: &Path, args: impl IntoIterator<Item = &'a str>) -> Result<(), String> {
    git_command(cwd, args, std::iter::empty::<(&str, &str)>()).map(|_| ())
}

fn git_stdout<'a>(cwd: &Path, args: impl IntoIterator<Item = &'a str>) -> Result<String, String> {
    git_command(cwd, args, std::iter::empty::<(&str, &str)>()).map(|out| trim_lossy(&out.stdout))
}

fn git_command<'a, 'b>(
    cwd: &Path,
    args: impl IntoIterator<Item = &'a str>,
    env: impl IntoIterator<Item = (&'b str, &'b str)>,
) -> Result<std::process::Output, String> {
    let mut command = Command::new("git");
    command.args(args).current_dir(cwd);
    for (k, v) in env {
        command.env(k, v);
    }
    let output = command.output().map_err(|e| format!("git: {e}"))?;
    if output.status.success() {
        return Ok(output);
    }
    let stderr = trim_lossy(&output.stderr);
    let stdout = trim_lossy(&output.stdout);
    Err(if stderr.is_empty() { stdout } else { stderr })
}

fn worktree_root(cwd: &Path) -> Result<PathBuf, String> {
    git_stdout(cwd, ["rev-parse", "--show-toplevel"]).map(PathBuf::from)
}

/// Branches tried in order as the default base. Project snapshots track their
/// refs, so a change here changes what invalidates a snapshot.
const DEFAULT_BASE_BRANCHES: [&str; 2] = ["main", "master"];

fn default_base_ref(root: &Path) -> String {
    DEFAULT_BASE_BRANCHES
        .into_iter()
        .find(|branch| {
            git_success(
                root,
                [
                    "rev-parse",
                    "--verify",
                    format!("refs/heads/{branch}").as_str(),
                ],
            )
        })
        .unwrap_or("HEAD")
        .into()
}

fn resolve_worktree_root(root: Option<&Path>) -> Result<ResolvedWorktreeRoot, String> {
    let raw = root
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new(".worktrees"));
    let expanded = smelt_paths::path::expand(raw)
        .map_err(|e| format!("invalid worktree_root {:?}: {e}", raw.display().to_string()))?;
    if expanded.is_absolute() {
        if expanded.parent().is_none() {
            return Err(format!(
                "invalid worktree_root {:?}: external root may not be filesystem root",
                raw.display().to_string()
            ));
        }
        return Ok(ResolvedWorktreeRoot::External(expanded));
    }
    if expanded == Path::new(".") {
        return Err(format!(
            "invalid worktree_root {:?}: relative root may not be repository root",
            raw.display().to_string()
        ));
    }
    if expanded
        .components()
        .next()
        .is_some_and(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "invalid worktree_root {:?}: relative root may not escape the repository",
            raw.display().to_string()
        ));
    }
    Ok(ResolvedWorktreeRoot::RepoLocal(expanded))
}

fn worktree_parent_dir(repo_root: &Path, root: &ResolvedWorktreeRoot) -> PathBuf {
    match root {
        ResolvedWorktreeRoot::RepoLocal(path) => repo_root.join(path),
        ResolvedWorktreeRoot::External(path) => path.join(repo_bucket(repo_root)),
    }
}

const BUCKET_HASH_LEN: usize = 12;

fn repo_bucket(repo_root: &Path) -> String {
    let canonical = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let name = canonical
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(sanitize_name)
        .unwrap_or_else(|| "repo".to_string());
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    let hash = smelt_text::hex_lower(&hasher.finalize());
    format!("{name}-{}", &hash[..BUCKET_HASH_LEN])
}

fn repo_bucket_name(path: &Path) -> Option<&str> {
    let (name, hash) = path.file_name()?.to_str()?.rsplit_once('-')?;
    (hash.len() == BUCKET_HASH_LEN && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some(name)
}

impl ResolvedWorktreeRoot {
    /// Main checkout for a local layout, repository bucket for an external one.
    fn project_for_checkout<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        let parent = path.parent()?;
        match self {
            Self::RepoLocal(root) if parent.ends_with(root) => {
                parent.ancestors().nth(root.components().count())
            }
            Self::External(root) => {
                // A checkout or its bucket can be gone. Only the external root
                // must resolve when Git and the setting use different aliases.
                let base = parent.parent()?;
                if base == root || fs::canonicalize(base).ok()? == fs::canonicalize(root).ok()? {
                    Some(parent)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

fn is_managed_worktree_path(path: &Path, root: Option<&Path>) -> bool {
    resolve_worktree_root(root).is_ok_and(|root| root.project_for_checkout(path).is_some())
}

fn git_worktrees(cwd: &Path) -> Result<Vec<GitWorktree>, String> {
    let out = git_stdout(cwd, ["worktree", "list", "--porcelain"])?;
    let mut worktrees = Vec::new();
    let mut path: Option<PathBuf> = None;
    let mut branch: Option<String> = None;

    let push = |worktrees: &mut Vec<GitWorktree>,
                path: &mut Option<PathBuf>,
                branch: &mut Option<String>| {
        if let Some(path) = path.take() {
            worktrees.push(GitWorktree {
                path,
                branch: branch.take(),
            });
        }
    };

    for line in out.lines() {
        if line.trim().is_empty() {
            push(&mut worktrees, &mut path, &mut branch);
        } else if let Some(rest) = line.strip_prefix("worktree ") {
            push(&mut worktrees, &mut path, &mut branch);
            path = Some(PathBuf::from(rest));
        } else if let Some(rest) = line.strip_prefix("branch refs/heads/") {
            branch = Some(rest.to_string());
        }
    }
    push(&mut worktrees, &mut path, &mut branch);
    Ok(worktrees)
}

/// Canonical Git directory shared by all linked worktrees of this repository.
pub fn git_common_dir(cwd: &Path) -> Option<PathBuf> {
    let raw = git_stdout(cwd, ["rev-parse", "--git-common-dir"]).ok()?;
    let path = PathBuf::from(raw);
    let path = if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    };
    Some(std::fs::canonicalize(&path).unwrap_or(path))
}

fn common_dir_repo_root(common: &Path) -> Option<PathBuf> {
    if common.file_name().and_then(|name| name.to_str()) == Some(".git") {
        common.parent().map(Path::to_path_buf)
    } else {
        common
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
    }
}

fn find_branch_worktree(worktrees: &[GitWorktree], branch: &str) -> Option<PathBuf> {
    worktrees
        .iter()
        .find(|wt| wt.branch.as_deref() == Some(branch))
        .map(|wt| wt.path.clone())
}

fn ensure_worktrees_excluded(root: &Path, worktree_root: &ResolvedWorktreeRoot) {
    let ResolvedWorktreeRoot::RepoLocal(worktree_root) = worktree_root else {
        return;
    };
    let Some(git_dir) = git_common_dir(root) else {
        return;
    };
    let info = git_dir.join("info");
    let exclude = info.join("exclude");
    let _ = fs::create_dir_all(&info);
    let existing = fs::read_to_string(&exclude).unwrap_or_default();
    let pattern = format!("{}/", worktree_root.display());
    if existing.lines().any(|line| line.trim() == pattern) {
        return;
    }
    let mut next = existing;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    next.push_str(&pattern);
    next.push('\n');
    let _ = fs::write(exclude, next);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(cwd: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?} failed");
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["branch", "-M", "main"]);
        git(dir.path(), &["config", "user.email", "test@example.com"]);
        git(dir.path(), &["config", "user.name", "Test"]);
        fs::write(dir.path().join("README.md"), "hello\n").unwrap();
        git(dir.path(), &["add", "README.md"]);
        git(dir.path(), &["commit", "-q", "-m", "init"]);
        dir
    }

    #[test]
    fn display_path_is_relative_to_the_project_root() {
        let context = ProjectContext {
            project_name: "smelt".into(),
            active_root: "/home/dev/smelt/.worktrees/test".into(),
            branch: "test".into(),
            default_base: "main".into(),
            default_base_path: Some("/home/dev/smelt".into()),
            managed_worktree: true,
            worktree_name: Some("test".into()),
            base_path: Some("/home/dev/smelt".into()),
            repository_key: Some("/home/dev/smelt/.git".into()),
            allowed_roots: Vec::new(),
        };
        assert_eq!(
            context.display_path(Path::new("/home/dev")),
            ".worktrees/test"
        );
    }

    #[test]
    fn sanitize_lowercases_and_dash_separates() {
        assert_eq!(
            sanitize_name("My New Feature"),
            Some("my-new-feature".into())
        );
        assert_eq!(sanitize_name("../Bad/Name!!"), Some("bad-name".into()));
    }

    #[test]
    fn sanitize_rejects_empty_names() {
        assert_eq!(sanitize_name("!!!"), None);
        assert_eq!(sanitize_name("   "), None);
    }

    #[test]
    fn enter_or_create_creates_safe_named_worktree() {
        let repo = repo();
        let info = enter_or_create(
            repo.path(),
            WorktreeSpec {
                name: Some("My Feature"),
                base: None,
                root: None,
            },
        )
        .unwrap();
        assert_eq!(info.name, "my-feature");
        assert_eq!(info.branch, "my-feature");
        assert!(info.created);
        assert!(info.path.ends_with(".worktrees/my-feature"));
        assert!(info.path.join("README.md").exists());
        assert!(fs::read_to_string(repo.path().join(".git/info/exclude"))
            .unwrap()
            .contains(".worktrees/"));
    }

    #[test]
    fn linked_worktree_roots_pairs_linked_and_main_roots() {
        let repo = repo();
        let main = fs::canonicalize(repo.path()).unwrap();
        let linked = main.join(".worktrees/feature");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                ".worktrees/feature",
            ],
        );
        let nested = linked.join("src");
        fs::create_dir_all(&nested).unwrap();

        assert_eq!(
            linked_worktree_roots(&nested),
            Some((linked.clone(), main.clone()))
        );
        assert_eq!(linked_worktree_roots(&main), None);
        assert_eq!(linked_worktree_roots(main.parent().unwrap()), None);
    }

    #[test]
    fn managed_dir_is_where_enter_or_create_puts_worktrees() {
        let repo = repo();
        let external = tempfile::tempdir().unwrap();
        for (name, root) in [("local", None), ("external", Some(external.path()))] {
            let info = enter_or_create(
                repo.path(),
                WorktreeSpec {
                    name: Some(name),
                    base: None,
                    root,
                },
            )
            .unwrap();
            let dir = managed_dir(repo.path(), root).unwrap();
            assert_eq!(
                fs::canonicalize(info.path.parent().unwrap()).unwrap(),
                fs::canonicalize(dir).unwrap()
            );
        }
        assert_eq!(managed_dir(repo.path(), Some(Path::new(".."))), None);
    }

    #[test]
    fn worktree_made_inside_another_sits_beside_it() {
        let repo = repo();
        let create = |cwd: &Path, name| {
            let spec = WorktreeSpec {
                name: Some(name),
                base: Some("HEAD"),
                root: None,
            };
            enter_or_create(cwd, spec).unwrap()
        };
        let first = create(repo.path(), "first");
        fs::write(first.path.join("notes.md"), "notes\n").unwrap();
        git(&first.path, &["add", "notes.md"]);
        git(&first.path, &["commit", "-q", "-m", "notes"]);

        let second = create(&first.path, "second");
        assert_eq!(second.path.parent(), first.path.parent());
        assert!(second.path.join("notes.md").exists());
    }

    #[test]
    fn enter_or_create_rejects_invalid_explicit_name() {
        let repo = repo();
        let err = enter_or_create(
            repo.path(),
            WorktreeSpec {
                name: Some("!!!"),
                base: None,
                root: None,
            },
        )
        .unwrap_err();
        assert!(err.contains("invalid worktree name"));
    }

    #[test]
    fn worktree_root_rejects_relative_escape() {
        assert!(resolve_worktree_root(Some(Path::new("..")))
            .unwrap_err()
            .contains("may not escape"));
        assert!(resolve_worktree_root(Some(Path::new("../worktrees")))
            .unwrap_err()
            .contains("may not escape"));
    }

    #[test]
    fn worktree_root_normalizes_safe_relative_parent_components() {
        let root = resolve_worktree_root(Some(Path::new("foo/../worktrees"))).unwrap();
        assert!(
            matches!(root, ResolvedWorktreeRoot::RepoLocal(ref p) if p == Path::new("worktrees"))
        );
    }

    #[test]
    fn worktree_root_expands_env_vars() {
        let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        environment.set_var("SMELT_WORKTREE_ROOT_TEST", "/tmp/smelt-worktrees");
        let root =
            resolve_worktree_root(Some(Path::new("$SMELT_WORKTREE_ROOT_TEST/nested"))).unwrap();
        assert!(
            matches!(root, ResolvedWorktreeRoot::External(ref p) if p == Path::new("/tmp/smelt-worktrees/nested"))
        );
    }

    #[test]
    fn worktree_root_errors_for_missing_env_vars() {
        let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        environment.remove_var("SMELT_WORKTREE_ROOT_TEST_MISSING");
        let err = resolve_worktree_root(Some(Path::new("$SMELT_WORKTREE_ROOT_TEST_MISSING")))
            .unwrap_err();
        assert!(err.contains("SMELT_WORKTREE_ROOT_TEST_MISSING"));
    }

    #[test]
    fn worktree_root_rejects_filesystem_root() {
        assert!(resolve_worktree_root(Some(Path::new("/")))
            .unwrap_err()
            .contains("filesystem root"));
    }

    #[test]
    fn enter_or_create_uses_custom_relative_root() {
        let repo = repo();
        let custom_root = Path::new(".agent/worktrees");
        let info = enter_or_create(
            repo.path(),
            WorktreeSpec {
                name: Some("Feature"),
                base: None,
                root: Some(custom_root),
            },
        )
        .unwrap();

        assert!(info.path.ends_with(".agent/worktrees/feature"));
        assert!(project_context(&info.path, Some(custom_root)).managed_worktree);
        assert!(fs::read_to_string(repo.path().join(".git/info/exclude"))
            .unwrap()
            .contains(".agent/worktrees/"));
    }

    #[test]
    fn enter_or_create_uses_repo_bucket_for_absolute_root() {
        let repo = repo();
        let external = tempfile::tempdir().unwrap();
        let info = enter_or_create(
            repo.path(),
            WorktreeSpec {
                name: Some("Feature"),
                base: None,
                root: Some(external.path()),
            },
        )
        .unwrap();

        assert!(info.path.starts_with(external.path()));
        assert_eq!(info.path.parent().unwrap().parent(), Some(external.path()));
        assert!(info.path.ends_with("feature"));
        assert!(project_context(&info.path, Some(external.path())).managed_worktree);

        let mut places = Placer::new(&info.path, Some(external.path()));
        let gone = info.path.with_file_name("old-idea").join("src");
        let (placed, current) = places.lookup(&gone);
        assert!(current);
        assert_eq!(placed.project, fs::canonicalize(repo.path()).unwrap());
        assert_eq!(placed.worktree.as_deref(), Some("old-idea"));
        assert!(!placed.exists);
    }

    /// Backdate every file under `dir`, as if the repository had been idle.
    /// Files git removes mid-walk, such as lock files, are skipped.
    fn settle(dir: &Path) {
        let old = SystemTime::now() - std::time::Duration::from_secs(60);
        let mut pending = vec![dir.to_path_buf()];
        while let Some(path) = pending.pop() {
            if path.is_dir() {
                if let Ok(entries) = fs::read_dir(&path) {
                    pending.extend(entries.flatten().map(|e| e.path()));
                }
            }
            if let Ok(file) = fs::File::open(&path) {
                let _ = file.set_modified(old);
            }
        }
    }

    #[test]
    fn project_snapshot_is_reused_until_git_metadata_changes() {
        let repo = repo();
        settle(&repo.path().join(".git"));
        let snapshot = ProjectSnapshot::discover(repo.path(), None);
        assert!(snapshot.is_reusable());

        fs::write(repo.path().join("notes.txt"), "untracked\n").unwrap();
        git(repo.path(), &["status", "--short"]);
        assert!(snapshot.is_reusable(), "work in the tree keeps the context");

        git(repo.path(), &["checkout", "-q", "-b", "feature"]);
        assert!(
            !snapshot.is_reusable(),
            "a branch switch changes the context"
        );

        settle(&repo.path().join(".git"));
        let snapshot = ProjectSnapshot::discover(repo.path(), None);
        assert_eq!(snapshot.context.branch, "feature");
        assert!(snapshot.is_reusable());

        let sibling = tempfile::tempdir().unwrap();
        let worktree = sibling.path().join("other");
        git(
            repo.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "other",
                worktree.to_str().unwrap(),
            ],
        );
        assert!(
            !snapshot.is_reusable(),
            "a new worktree changes the context"
        );
    }

    #[test]
    fn project_snapshot_notices_branch_switch_in_reftable_repository() {
        let repo = tempfile::tempdir().unwrap();
        let reftable = Command::new("git")
            .args(["init", "-q", "--ref-format=reftable", "-b", "main"])
            .current_dir(repo.path())
            .status()
            .is_ok_and(|status| status.success());
        if !reftable {
            // Git before 2.45 has no reftable backend.
            return;
        }
        git(
            repo.path(),
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=Test",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        settle(&repo.path().join(".git"));
        let snapshot = ProjectSnapshot::discover(repo.path(), None);
        assert!(snapshot.is_reusable());

        git(repo.path(), &["checkout", "-q", "-b", "feature"]);
        assert!(!snapshot.is_reusable());
        assert_eq!(
            ProjectSnapshot::discover(repo.path(), None).context.branch,
            "feature"
        );
    }

    #[test]
    fn project_snapshot_notices_repository_created_in_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a/b");
        fs::create_dir_all(&nested).unwrap();
        let snapshot = ProjectSnapshot::discover(&nested, None);
        assert!(snapshot.is_reusable());

        git(dir.path(), &["init", "-q"]);
        assert!(!snapshot.is_reusable());
    }

    #[test]
    fn project_context_for_non_git_directory_has_no_branch() {
        let dir = tempfile::tempdir().unwrap();

        let ctx = project_context(dir.path(), None);

        assert_eq!(
            ctx.project_name,
            dir.path().file_name().unwrap().to_string_lossy().as_ref()
        );
        assert_eq!(ctx.branch, "");
        assert!(!ctx.managed_worktree);
        assert_eq!(ctx.worktree_name, None);
    }

    #[test]
    fn managed_project_context_uses_base_project_name() {
        let repo = repo();
        let info = enter_or_create(
            repo.path(),
            WorktreeSpec {
                name: Some("Feature"),
                base: Some("main"),
                root: None,
            },
        )
        .unwrap();

        let mut ctx = project_context(&info.path, Some(Path::new("other-root")));
        assert!(!ctx.managed_worktree);
        ctx.set_worktree_root(None);
        assert_eq!(ctx.default_base, "main");
        let repo_path = std::fs::canonicalize(repo.path()).unwrap();
        assert_eq!(ctx.base_path.as_deref(), Some(repo_path.as_path()));

        assert_eq!(
            ctx.project_name,
            repo.path().file_name().unwrap().to_string_lossy().as_ref()
        );
        assert_eq!(ctx.branch, "feature");
        assert!(ctx.managed_worktree);
        assert_eq!(ctx.worktree_name.as_deref(), Some("feature"));
        assert!(ctx
            .allowed_roots
            .iter()
            .any(|path| path == &std::fs::canonicalize(repo.path()).unwrap()));
        assert!(ctx
            .allowed_roots
            .iter()
            .any(|path| path == &std::fs::canonicalize(&info.path).unwrap()));
    }

    #[test]
    fn project_context_allows_non_managed_git_worktree_family() {
        let repo = repo();
        let sibling = tempfile::tempdir().unwrap();
        let worktree_path = sibling.path().join("feature-tree");
        git(
            repo.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                worktree_path.to_str().unwrap(),
            ],
        );

        let ctx = project_context(&worktree_path, None);
        let main_ctx = project_context(repo.path(), None);

        assert_eq!(ctx.repository_key, main_ctx.repository_key);
        assert_eq!(
            ctx.repository_key.as_deref(),
            Some(
                std::fs::canonicalize(repo.path().join(".git"))
                    .unwrap()
                    .as_path()
            )
        );
        assert_ne!(ctx.repository_key, ctx.base_path);
        assert_eq!(
            ctx.project_name,
            repo.path().file_name().unwrap().to_string_lossy().as_ref()
        );
        assert_eq!(ctx.branch, "feature");
        assert!(!ctx.managed_worktree);
        assert_eq!(ctx.worktree_name, None);
        assert_eq!(ctx.linked_worktree().as_deref(), Some("feature-tree"));
        assert_eq!(main_ctx.linked_worktree(), None);
        assert!(ctx
            .allowed_roots
            .iter()
            .any(|path| path == &std::fs::canonicalize(repo.path()).unwrap()));
        assert!(ctx
            .allowed_roots
            .iter()
            .any(|path| path == &std::fs::canonicalize(&worktree_path).unwrap()));
    }

    #[test]
    fn place_groups_linked_worktrees_and_subdirectories_with_their_checkout() {
        let repo = repo();
        let main = fs::canonicalize(repo.path()).unwrap();
        let nested = main.join("src/deep");
        fs::create_dir_all(&nested).unwrap();
        let linked = main.join(".worktrees/feature");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                linked.to_str().unwrap(),
            ],
        );
        fs::create_dir_all(linked.join("src")).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let elsewhere = outside.path().join("hotfix");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "hotfix",
                elsewhere.to_str().unwrap(),
            ],
        );

        let name = main.file_name().unwrap().to_string_lossy().into_owned();
        let at = |worktree: Option<&str>| Place {
            project: main.clone(),
            project_name: name.clone(),
            worktree: worktree.map(str::to_string),
            exists: true,
        };
        let mut places = Placer::new(&nested, None);
        assert_eq!(places.lookup(&main), (&at(None), true));
        assert_eq!(places.lookup(&nested), (&at(None), true));
        assert_eq!(
            places.lookup(&linked.join("src")),
            (&at(Some("feature")), true)
        );
        assert_eq!(places.lookup(&elsewhere), (&at(Some("hotfix")), true));

        let nested_repo = linked.join("vendor");
        fs::create_dir_all(nested_repo.join(".git")).unwrap();
        let (placed, current) = places.lookup(&nested_repo);
        assert!(!current);
        assert_eq!(placed.project, nested_repo);
        assert_eq!(placed.worktree, None);
    }

    #[test]
    fn place_names_managed_worktrees_by_path_once_git_forgets_them() {
        let repo = repo();
        let main = fs::canonicalize(repo.path()).unwrap();
        let stale = main.join(".worktrees/stale");
        fs::create_dir_all(&stale).unwrap();
        let mut places = Placer::new(&main, None);
        let (placed, current) = places.lookup(&stale);
        assert!(current);
        assert_eq!(placed.project, main);
        assert_eq!(placed.worktree.as_deref(), Some("stale"));
        assert!(!placed.exists);

        let gone = Path::new("/nowhere/app/.worktrees/old-idea/src");
        assert_eq!(
            places.lookup(gone).0,
            &Place {
                project: PathBuf::from("/nowhere/app"),
                project_name: "app".into(),
                worktree: Some("old-idea".into()),
                exists: false,
            }
        );
        let external = Path::new("/nowhere/trees/app-0123456789ab/old-idea");
        let mut places = Placer::new(&main, Some(Path::new("/nowhere/trees")));
        let (placed, current) = places.lookup(external);
        assert!(!current);
        assert_eq!(
            placed,
            &Place {
                project: PathBuf::from("/nowhere/trees/app-0123456789ab"),
                project_name: "app".into(),
                worktree: Some("old-idea".into()),
                exists: false,
            }
        );
    }

    #[test]
    fn place_outside_git_is_the_directory_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = fs::canonicalize(dir.path()).unwrap();
        let placed = place(&path, None);
        assert_eq!(placed.project, path);
        assert_eq!(placed.worktree, None);
        assert!(placed.exists);
    }
}
