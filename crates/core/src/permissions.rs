//! Permission state that the Lua policy reads: the workspace roots, where
//! session artifacts live, path rules, and what the user approved for this
//! session. The policy itself lives in `smelt.permissions.check`.
//!
//! A path rule says what may happen at a path, the same way in every mode:
//! - `allow`: like the workspace. Reads run, writes need `write`.
//! - `read`: reads run, writes need `full`.
//! - `ask`: reads and writes need `full`.
//! - `deny`: never, even at `full`.
//!
//! A path with no rule may be read; writing it needs `full`. The rule that
//! names the closest ancestor of a path (or the path itself) wins.

use smelt_sandbox::Reach;
use smelt_tools::file_rules::{FileRules, RootedRules};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use protocol::Access;

pub use protocol::session::DirectoryAccess;

/// The roots of the attached projects, where tools may work.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceRoots {
    /// Where the session started.
    origin: Option<PathBuf>,
    /// Canonical. Tools may write beneath them.
    allowed: Vec<PathBuf>,
    /// Searched for the files that glob rules match.
    scanned: Vec<PathBuf>,
}

impl WorkspaceRoots {
    pub(crate) fn of(projects: &crate::projects::Projects) -> Self {
        let mut roots = Self {
            origin: projects.origin().map(Path::to_owned),
            ..Self::default()
        };
        for project in projects.iter() {
            roots.scanned.push(project.active_root.clone());
            for root in project
                .allowed_roots
                .iter()
                .chain([&project.active_root])
                .chain(&project.repository_key)
            {
                if let Ok(path) = root.canonicalize() {
                    if path == *root && !roots.allowed.contains(&path) {
                        roots.allowed.push(path);
                    }
                }
            }
        }
        roots
    }

    /// The roots that tools may write beneath, canonical.
    pub fn allowed(&self) -> &[PathBuf] {
        &self.allowed
    }
}

/// What the user approved for this session, and the places of smelt itself.
#[derive(Debug, Default)]
pub struct Permissions {
    directories: BTreeMap<PathBuf, DirectoryAccess>,
    artifacts: Option<PathBuf>,
    credentials: Option<PathBuf>,
    approvals: HashMap<String, Access>,
    path_approvals: Vec<(PathBuf, Access)>,
}

impl Permissions {
    /// Permissions that treat `dir`, where smelt keeps its logins, as `ask`.
    pub fn with_credentials(dir: PathBuf) -> Self {
        Self {
            credentials: Some(dir),
            ..Self::default()
        }
    }

    /// The rules for `mode` in `workspace`: those of `rules` that apply in `cwd`
    /// and the other projects, plus the implicit ones.
    pub fn resolve_rules(
        &self,
        workspace: &WorkspaceRoots,
        rules: &RuleSet,
        mode: &str,
        cwd: &Path,
        home: &Path,
    ) -> Result<PathRules, String> {
        let mut explicit = rules.resolve(mode, cwd, home)?;
        if workspace.scanned.len() > 1 {
            for root in workspace.scanned.iter().filter(|root| *root != cwd) {
                explicit.extend(rules.resolve_for(mode, root, home, true)?);
            }
        }
        Ok(self.rules(workspace, explicit))
    }

    pub fn tool_approvals(&self) -> &HashMap<String, Access> {
        &self.approvals
    }

    pub fn path_approvals(&self) -> &[(PathBuf, Access)] {
        &self.path_approvals
    }

    pub fn directories(&self) -> &BTreeMap<PathBuf, DirectoryAccess> {
        &self.directories
    }

    pub fn grant_directory(&mut self, path: PathBuf, access: DirectoryAccess) {
        self.directories.insert(path, access);
    }

    pub fn revoke_directory(&mut self, path: &Path) -> bool {
        self.directories.remove(path).is_some()
    }

    /// Treat everything beneath `dir` as session artifacts, such as plans.
    /// Writing them needs only `read` access.
    pub fn set_artifacts(&mut self, dir: PathBuf) {
        self.artifacts = Some(dir);
    }

    /// The rules for one mode: `explicit` ones, plus `allow` for the
    /// workspace, the temp directories and the session artifacts, `ask` for
    /// smelt's own credentials, and the directories approved this session.
    pub fn rules(&self, workspace: &WorkspaceRoots, explicit: Vec<PathRule>) -> PathRules {
        let implicit = workspace
            .allowed
            .iter()
            .cloned()
            .chain(temp_dirs())
            .chain(self.artifacts.clone())
            .map(|path| PathRule::path(path, Rule::Allow, Layer::Implicit))
            .chain(self.directories.iter().map(|(path, access)| {
                let rule = match access {
                    DirectoryAccess::Read => Rule::Read,
                    DirectoryAccess::Write => Rule::Allow,
                };
                PathRule::path(path.clone(), rule, Layer::Implicit)
            }))
            .chain(
                self.credentials
                    .clone()
                    .map(|dir| PathRule::path(dir, Rule::Ask, Layer::Implicit)),
            );
        PathRules {
            rules: implicit.chain(explicit).collect(),
            origin: workspace.origin.clone(),
            artifacts: self.artifacts.clone(),
            approved: self.path_approvals.clone(),
            roots: workspace
                .allowed
                .iter()
                .chain(self.directories.keys())
                .cloned()
                .collect(),
            scan_roots: workspace
                .scanned
                .iter()
                .chain(self.directories.keys())
                .cloned()
                .collect(),
        }
    }

    /// Let `tool` run at up to `access` without asking, until the session ends.
    pub fn allow(&mut self, tool: &str, access: Access) {
        let level = self.approvals.entry(tool.to_string()).or_insert(access);
        *level = (*level).max(access);
    }

    /// Whether the user approved `tool` at `access` or more this session.
    pub fn allowed(&self, tool: &str, access: Access) -> bool {
        self.approvals
            .get(tool)
            .is_some_and(|level| *level >= access)
    }

    /// Let calls that touch only paths beneath `dir` run at up to `access`
    /// without asking, until the session ends. `dir` must be absolute.
    pub fn allow_path(&mut self, dir: &Path, access: Access) {
        let dir = real_path(dir);
        match self
            .path_approvals
            .iter_mut()
            .find(|(path, _)| *path == dir)
        {
            Some((_, level)) => *level = (*level).max(access),
            None => self.path_approvals.push((dir, access)),
        }
    }

    /// Whether the user approved a directory holding `path` at `access` or
    /// more this session. `path` must be absolute.
    pub fn allowed_path(&self, path: &Path, access: Access) -> bool {
        let path = real_path(path);
        self.path_approvals
            .iter()
            .any(|(dir, level)| path.starts_with(dir) && *level >= access)
    }

    /// Forget every session approval, for tools and for paths.
    pub fn clear_approvals(&mut self) {
        self.approvals.clear();
        self.path_approvals.clear();
        self.directories.clear();
    }
}

/// What a path rule allows; see the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    Allow,
    Read,
    Ask,
    Deny,
}

impl Rule {
    pub fn parse(rule: &str) -> Option<Self> {
        match rule {
            "allow" => Some(Self::Allow),
            "read" => Some(Self::Read),
            "ask" => Some(Self::Ask),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Read => "read",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }
}

/// What a call does with a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    Read,
    Write,
    Navigate,
}

impl Intent {
    /// Navigation changes the writable workspace, so policy hooks see a write.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write | Self::Navigate => "write",
        }
    }
}

/// The path rules set with `smelt.permissions.paths`: one layer for every
/// mode, and one per mode. Patterns stay as written, so relative ones follow
/// the project when it changes.
#[derive(Debug, Clone, Default)]
pub struct RuleSet {
    global: BTreeMap<String, Rule>,
    modes: HashMap<String, BTreeMap<String, Rule>>,
}

impl RuleSet {
    /// The layer for `mode`, or the one for every mode.
    pub fn layer_mut(&mut self, mode: Option<&str>) -> &mut BTreeMap<String, Rule> {
        match mode {
            Some(mode) => self.modes.entry(mode.to_string()).or_default(),
            None => &mut self.global,
        }
    }

    /// Repeat relative protections, never write exceptions, across checkouts.
    pub fn resolve(&self, mode: &str, cwd: &Path, home: &Path) -> Result<Vec<PathRule>, String> {
        self.resolve_for(mode, cwd, home, false)
    }

    fn resolve_for(
        &self,
        mode: &str,
        cwd: &Path,
        home: &Path,
        protections_only: bool,
    ) -> Result<Vec<PathRule>, String> {
        let mut rules = Vec::new();
        for (entries, layer) in [
            (Some(&self.global), Layer::Global),
            (self.modes.get(mode), Layer::Mode),
        ] {
            for (pattern, rule) in entries.into_iter().flatten() {
                if protections_only
                    && (*rule == Rule::Allow
                        || pattern.starts_with('~')
                        || pattern.starts_with("**")
                        || Path::new(pattern).is_absolute())
                {
                    continue;
                }
                rules.push(PathRule::parse(pattern, *rule, layer, cwd, home)?);
            }
        }
        Ok(rules)
    }
}

/// Where a rule comes from. At the same depth a later layer wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Layer {
    /// The workspace, the temp directories, the session artifacts and
    /// smelt's own credentials.
    Implicit,
    /// Rules for every mode.
    Global,
    /// Rules for the current mode only.
    Mode,
}

#[derive(Debug, Clone)]
enum Pattern {
    Path(PathBuf),
    Glob(globset::GlobMatcher),
}

/// One path rule, resolved to an absolute path or glob.
#[derive(Debug, Clone)]
pub struct PathRule {
    pattern: Pattern,
    source_len: usize,
    rule: Rule,
    layer: Layer,
}

impl PathRule {
    /// Parse `pattern`: `~` expands to `home`, a pattern that starts with
    /// `**` matches anywhere, and anything else resolves against `cwd`.
    /// `*`, `?` and `[...]` make it a glob. `*` and `?` stay within one path
    /// component; `**` spans directories.
    pub fn parse(
        pattern: &str,
        rule: Rule,
        layer: Layer,
        cwd: &Path,
        home: &Path,
    ) -> Result<Self, String> {
        let source_len = pattern.len();
        let absolute = if pattern.starts_with("**") {
            format!("/{pattern}")
        } else {
            smelt_paths::path::resolve_from(pattern, cwd, home)
                .to_string_lossy()
                .into_owned()
        };
        let pattern = if absolute.contains(['*', '?', '[']) {
            globset::GlobBuilder::new(&absolute)
                .literal_separator(true)
                .backslash_escape(false)
                .build()
                .map(|glob| Pattern::Glob(glob.compile_matcher()))
                .map_err(|error| format!("invalid path pattern `{pattern}`: {error}"))?
        } else {
            Pattern::Path(real_path(Path::new(&absolute)))
        };
        Ok(Self {
            pattern,
            source_len,
            rule,
            layer,
        })
    }

    fn path(path: PathBuf, rule: Rule, layer: Layer) -> Self {
        Self {
            source_len: path.as_os_str().len(),
            pattern: Pattern::Path(real_path(&path)),
            rule,
            layer,
        }
    }

    /// How closely this rule matches `path`: the depth of the ancestor (or
    /// the path itself) it names, then its layer, then the pattern length.
    fn closeness(&self, path: &Path) -> Option<(usize, Layer, usize)> {
        let depth = match &self.pattern {
            Pattern::Path(prefix) => path
                .starts_with(prefix)
                .then(|| prefix.components().count())?,
            Pattern::Glob(glob) => path
                .ancestors()
                .find(|ancestor| glob.is_match(ancestor))
                .map(|ancestor| ancestor.components().count())?,
        };
        Some((depth, self.layer, self.source_len))
    }
}

/// The path rules for one mode, with the directories approved this
/// session.
#[derive(Debug, Clone, Default)]
pub struct PathRules {
    origin: Option<PathBuf>,
    rules: Vec<PathRule>,
    artifacts: Option<PathBuf>,
    approved: Vec<(PathBuf, Access)>,
    /// The workspace roots, canonical.
    roots: Vec<PathBuf>,
    /// Where the sandbox looks for files that glob rules hide: the
    /// project unless set with [`PathRules::scanning`].
    scan_roots: Vec<PathBuf>,
}

impl PathRules {
    /// The rule for `path`, if any rule names it or an ancestor. `path`
    /// must be absolute; symlinks in it are resolved first.
    pub fn rule(&self, path: &Path) -> Option<Rule> {
        self.closest(&real_path(path)).map(|(_, rule)| rule)
    }

    /// The closest rule for the real path `path`, with the depth it names.
    fn closest(&self, path: &Path) -> Option<(usize, Rule)> {
        self.rules
            .iter()
            .filter_map(|rule| rule.closeness(path).map(|key| (key, rule.rule)))
            .max_by_key(|(key, _)| *key)
            .map(|((depth, ..), rule)| (depth, rule))
    }

    /// The scope a session approval for `path` covers: what its `ask` or `read`
    /// rule names (`~/.aws`, or the `.env` file itself), or else the
    /// directory that holds it. `None` for a `deny` path.
    pub fn scope(&self, path: &Path) -> Option<PathBuf> {
        let path = real_path(path);
        match self.closest(&path) {
            Some((_, Rule::Deny)) => None,
            Some((depth, Rule::Ask | Rule::Read)) => Some(path.components().take(depth).collect()),
            _ if path.is_dir() => Some(path),
            _ => path.parent().map(Path::to_path_buf),
        }
    }

    /// The access a call needs to read or write `path`, or `None` when a
    /// `deny` rule forbids it. Writing a session artifact needs only `read`.
    pub fn need(&self, path: &Path, intent: Intent) -> Option<Access> {
        let path = real_path(path);
        let rule = self.closest(&path).map(|(_, rule)| rule);
        let artifact = || {
            self.artifacts
                .as_deref()
                .is_some_and(|dir| path.starts_with(real_path(dir)))
        };
        Some(match (rule, intent) {
            (Some(Rule::Deny), _) => return None,
            (Some(Rule::Ask), _) => Access::Full,
            (Some(Rule::Allow), Intent::Write) if artifact() => Access::Read,
            (Some(Rule::Allow), Intent::Write | Intent::Navigate) => Access::Write,
            (None, Intent::Navigate) if self.returns_to_origin(&path) => Access::Write,
            (Some(Rule::Allow | Rule::Read) | None, Intent::Read) => Access::Read,
            (Some(Rule::Read) | None, Intent::Write | Intent::Navigate) => Access::Full,
        })
    }

    fn returns_to_origin(&self, path: &Path) -> bool {
        self.origin.as_deref().is_some_and(|origin| {
            // A nested checkout is a separate workspace even beneath the origin.
            path.starts_with(origin)
                && smelt_worktree::project_context(path, None).active_root == origin
        })
    }

    /// Search for files that glob rules hide under `root` instead of the
    /// project, for a command that reads only beneath `root`.
    pub fn scanning(mut self, root: &Path) -> Self {
        self.scan_roots = vec![real_path(root)];
        self
    }

    /// Whether a call at `access` may read `path`.
    pub fn may_read(&self, path: &Path, access: Access) -> bool {
        self.need(path, Intent::Read)
            .is_some_and(|need| need <= access)
    }

    /// The sandbox for a command at `access`. `None` runs it unconfined:
    /// `full` with nothing to hide.
    ///
    /// - `read` may write the temp directories, except a workspace inside one.
    /// - `write` may also write the workspace, `allow` paths and directories
    ///   approved at `write` or more. An `ask` path approved at `read` stays
    ///   read-only.
    /// - `full` may write anywhere.
    ///
    /// The paths a call at `access` may not read are hidden: `deny` paths,
    /// and `ask` paths below `full` unless approved. Glob rules hide the
    /// files they match in the project when the command starts.
    pub fn sandbox(&self, access: Access) -> Option<smelt_sandbox::Policy> {
        let mut policy = smelt_sandbox::Policy {
            write_elsewhere: access == Access::Full,
            ..Default::default()
        };
        // Reach changes only at a path that a rule or an approval names, so
        // these entries decide it for every path.
        let named = self.rules.iter().filter_map(|rule| match &rule.pattern {
            Pattern::Path(path) => Some(path),
            Pattern::Glob(_) => None,
        });
        for path in named.chain(self.approved.iter().map(|(dir, _)| dir)) {
            policy.restrict(path.clone(), self.reach(path, access));
        }
        for path in self.glob_matches(access) {
            let reach = self.reach(&path, access);
            // An entry for a link applies to its target, so a link can only
            // hide it.
            if reach == Reach::Hidden || !path.is_symlink() {
                policy.restrict(real_path(&path), reach);
            }
        }
        let confines = access < Access::Full || policy.paths.values().any(|r| *r == Reach::Hidden);
        confines.then_some(policy)
    }

    /// What a command at `access` may do with the real path `path`.
    fn reach(&self, path: &Path, access: Access) -> Reach {
        let rule = self.closest(path).map(|(_, rule)| rule);
        let approved = self
            .approved
            .iter()
            .filter(|(dir, _)| path.starts_with(dir))
            .map(|(_, level)| *level)
            .max();
        let readable = rule != Some(Rule::Ask) || approved.is_some();
        let writable = rule == Some(Rule::Allow) || approved >= Some(Access::Write);
        match access {
            // An approval never opens a `deny` path.
            _ if rule == Some(Rule::Deny) => Reach::Hidden,
            Access::Full => Reach::Write,
            _ if !readable => Reach::Hidden,
            Access::Write if writable => Reach::Write,
            Access::Read if writable && self.is_scratch(path) => Reach::Write,
            _ => Reach::Read,
        }
    }

    /// Whether `path` is in a temp directory and not in a workspace inside it.
    fn is_scratch(&self, path: &Path) -> bool {
        let depth = |dirs: &[PathBuf]| {
            dirs.iter()
                .filter(|dir| path.starts_with(dir))
                .map(|dir| dir.components().count())
                .max()
        };
        let temp: Vec<PathBuf> = temp_dirs().iter().map(|dir| real_path(dir)).collect();
        depth(&temp) > depth(&self.roots)
    }

    /// The files and directories under the scan roots that match a glob rule
    /// which restricts a call at `access`. Folders that git ignores are
    /// skipped, but ignored files in the other folders (such as `.env`) are
    /// found. The home directory and `/` are too big to search, so nothing is
    /// found there.
    fn glob_matches(&self, access: Access) -> Vec<PathBuf> {
        let mut restricting = globset::GlobSetBuilder::new();
        for rule in &self.rules {
            match (&rule.pattern, rule.rule) {
                (Pattern::Glob(glob), Rule::Deny) => {
                    restricting.add(glob.glob().clone());
                }
                (Pattern::Glob(glob), Rule::Ask | Rule::Read) if access < Access::Full => {
                    restricting.add(glob.glob().clone());
                }
                _ => {}
            }
        }
        match restricting.build() {
            Ok(globs) if !globs.is_empty() => self
                .scan_roots
                .iter()
                .filter(|root| !smelt_paths::is_broad_root(root))
                .flat_map(|root| scan_globs(root, &globs))
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// The files and directories at or under `root` that match `globs`.
fn scan_globs(root: &Path, globs: &globset::GlobSet) -> Vec<PathBuf> {
    // `ignore` skips ignored files, so read each walked directory again
    // to find ignored files such as `.env`. The walk runs on every core.
    // What the user hides from searches is still scanned.
    let version_control = RootedRules::new(root, Arc::new(FileRules::version_control()));
    let matches: Vec<PathBuf> = globs
        .is_match(root)
        .then(|| root.to_path_buf())
        .into_iter()
        .collect();
    let matches = std::sync::Mutex::new(matches);
    ignore::WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        // Ignore rules above the root may ignore the root itself.
        .parents(false)
        .filter_entry(move |entry| {
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            version_control.admits(entry.path(), is_dir)
        })
        .build_parallel()
        .run(|| {
            Box::new(|entry| {
                let Ok(entry) = entry else {
                    return ignore::WalkState::Continue;
                };
                if !entry.file_type().is_some_and(|kind| kind.is_dir()) {
                    return ignore::WalkState::Continue;
                }
                let Ok(children) = std::fs::read_dir(entry.path()) else {
                    return ignore::WalkState::Continue;
                };
                let found: Vec<PathBuf> = children
                    .flatten()
                    .map(|child| child.path())
                    .filter(|path| globs.is_match(path))
                    .collect();
                if !found.is_empty() {
                    matches
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .extend(found);
                }
                ignore::WalkState::Continue
            })
        });
    matches
        .into_inner()
        .unwrap_or_else(|error| error.into_inner())
}

/// Scratch directories that every sandboxed command may write, even at
/// `read` access: heredocs, `mktemp`, `sort` and compilers need them. On
/// macOS this adds the per-user temp and cache directories, which clang and
/// `xcrun` write.
pub fn temp_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![std::env::temp_dir(), PathBuf::from("/tmp")];
    dirs.extend(platform_temp_dirs());
    dirs
}

#[cfg(target_os = "macos")]
fn platform_temp_dirs() -> Vec<PathBuf> {
    [
        libc::_CS_DARWIN_USER_TEMP_DIR,
        libc::_CS_DARWIN_USER_CACHE_DIR,
    ]
    .into_iter()
    .filter_map(darwin_dir)
    .collect()
}

#[cfg(not(target_os = "macos"))]
fn platform_temp_dirs() -> Vec<PathBuf> {
    Vec::new()
}

/// The directory `confstr` reports for `name`.
#[cfg(target_os = "macos")]
fn darwin_dir(name: libc::c_int) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut buf = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: `buf` is writable for `buf.len()` bytes.
    let len = unsafe { libc::confstr(name, buf.as_mut_ptr().cast(), buf.len()) };
    if len == 0 || len > buf.len() {
        return None;
    }
    buf.truncate(len - 1);
    Some(PathBuf::from(std::ffi::OsString::from_vec(buf)))
}

/// Canonicalize the longest existing ancestor of `path` and append the
/// rest, so a symlink cannot point a rule's path somewhere else.
fn real_path(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        if let Ok(real) = std::fs::canonicalize(current) {
            return missing.iter().rev().fold(real, |acc, part| acc.join(part));
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_os_string());
                current = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(workspace: &Path, explicit: &[(&str, Rule, Layer)]) -> PathRules {
        let roots = WorkspaceRoots {
            allowed: vec![workspace.canonicalize().unwrap()],
            ..Default::default()
        };
        let home = Path::new("/home/user");
        let explicit = explicit
            .iter()
            .map(|(pattern, rule, layer)| {
                PathRule::parse(pattern, *rule, *layer, workspace, home).unwrap()
            })
            .collect();
        Permissions::default().rules(&roots, explicit)
    }

    #[test]
    fn returning_to_the_origin_only_grants_navigation_within_that_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().canonicalize().unwrap();
        let child = origin.join("src");
        let nested = origin.join("nested");
        std::fs::create_dir(&child).unwrap();
        for root in [&origin, &nested] {
            assert!(std::process::Command::new("git")
                .args(["init", "-q"])
                .arg(root)
                .status()
                .unwrap()
                .success());
        }
        // Isolate the navigation policy from the implicit temp directory grant.
        let mut policy = PathRules {
            origin: Some(origin.clone()),
            ..Default::default()
        };
        assert_eq!(policy.need(&origin, Intent::Navigate), Some(Access::Write));
        assert_eq!(policy.need(&child, Intent::Navigate), Some(Access::Write));
        assert_eq!(policy.need(&child, Intent::Write), Some(Access::Full));
        assert_eq!(policy.need(&nested, Intent::Navigate), Some(Access::Full));
        for (rule, need) in [
            (Rule::Read, Some(Access::Full)),
            (Rule::Ask, Some(Access::Full)),
            (Rule::Deny, None),
        ] {
            policy.rules = vec![PathRule::path(origin.clone(), rule, Layer::Implicit)];
            assert_eq!(policy.need(&child, Intent::Navigate), need);
        }
    }

    #[test]
    fn approvals_cover_their_level_and_below() {
        let mut permissions = Permissions::default();
        permissions.allow("bash", Access::Write);
        assert!(permissions.allowed("bash", Access::Read));
        assert!(permissions.allowed("bash", Access::Write));
        assert!(!permissions.allowed("bash", Access::Full));
        assert!(!permissions.allowed("edit_file", Access::Read));

        permissions.allow("bash", Access::Read);
        assert!(permissions.allowed("bash", Access::Write));

        let dir = tempfile::tempdir().unwrap();
        permissions.allow_path(dir.path(), Access::Write);
        assert!(permissions.allowed_path(&dir.path().join("a/b"), Access::Write));
        assert!(!permissions.allowed_path(&dir.path().join("a"), Access::Full));
        assert!(!permissions.allowed_path(Path::new("/elsewhere"), Access::Read));

        permissions.clear_approvals();
        assert!(!permissions.allowed("bash", Access::Read));
        assert!(!permissions.allowed_path(&dir.path().join("a"), Access::Read));
    }

    #[test]
    fn directory_grants_respect_project_protections_and_session_reset() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut permissions = Permissions::default();
        permissions.grant_directory(root.clone(), DirectoryAccess::Read);
        assert_eq!(
            permissions
                .rules(&WorkspaceRoots::default(), vec![])
                .need(&root.join("file"), Intent::Write),
            Some(Access::Full)
        );
        permissions.grant_directory(root.clone(), DirectoryAccess::Write);
        let mut rules = RuleSet::default();
        rules.layer_mut(None).insert(".env".into(), Rule::Deny);
        let policy = permissions
            .resolve_rules(&WorkspaceRoots::default(), &rules, "write", &root, &root)
            .unwrap();
        assert_eq!(policy.need(&root.join(".env"), Intent::Read), None);
        assert_eq!(
            policy.need(&root.join("file"), Intent::Write),
            Some(Access::Write)
        );
        permissions.clear_approvals();
        assert!(permissions.directories().is_empty());
    }

    #[test]
    fn read_exceptions_are_visible_but_not_writable() {
        let workspace = tempfile::tempdir().unwrap();
        let ws = workspace.path().canonicalize().unwrap();
        let config = ws.join("private/config");
        std::fs::create_dir(ws.join("private")).unwrap();
        std::fs::write(&config, "config").unwrap();
        std::fs::write(ws.join("example.lock"), "data").unwrap();
        let rules = rules(
            &ws,
            &[
                ("private", Rule::Ask, Layer::Global),
                ("private/config", Rule::Read, Layer::Global),
                ("*.lock", Rule::Read, Layer::Global),
            ],
        )
        .scanning(&ws);
        assert_eq!(rules.need(&config, Intent::Read), Some(Access::Read));
        assert_eq!(rules.need(&config, Intent::Write), Some(Access::Full));
        assert_eq!(rules.scope(&config).as_ref(), Some(&config));
        assert!(!rules.may_read(&ws.join("private/key"), Access::Write));
        for access in [Access::Read, Access::Write] {
            let policy = rules.sandbox(access).unwrap();
            assert_eq!(policy.reach(&ws.join("private/key")), Reach::Hidden);
            assert_eq!(policy.reach(&config), Reach::Read);
            assert_eq!(policy.reach(&ws.join("example.lock")), Reach::Read);
        }
        assert!(rules.sandbox(Access::Full).is_none());
    }

    #[test]
    fn each_rule_sets_the_access_a_path_needs() {
        let workspace = tempfile::tempdir().unwrap();
        let ws = workspace.path();
        let rules = rules(
            ws,
            &[
                ("~/.aws", Rule::Ask, Layer::Global),
                ("~/.ssh", Rule::Deny, Layer::Global),
                ("~/dev/other", Rule::Allow, Layer::Global),
            ],
        );
        let need = |path: &str, intent| rules.need(Path::new(path), intent);
        assert_eq!(
            rules.need(&ws.join("src/a.rs"), Intent::Write),
            Some(Access::Write)
        );
        assert_eq!(
            need("/home/user/dev/other/a", Intent::Write),
            Some(Access::Write)
        );
        assert_eq!(need("/home/user/notes", Intent::Read), Some(Access::Read));
        assert_eq!(need("/home/user/notes", Intent::Write), Some(Access::Full));
        assert_eq!(
            need("/home/user/.aws/config", Intent::Read),
            Some(Access::Full)
        );
        assert_eq!(need("/home/user/.ssh/id", Intent::Read), None);
        assert_eq!(
            rules.need(&std::env::temp_dir().join("x"), Intent::Write),
            Some(Access::Write)
        );
    }

    #[test]
    fn the_closest_rule_wins() {
        let workspace = tempfile::tempdir().unwrap();
        let ws = workspace.path();
        let rules = rules(
            ws,
            &[
                ("~/.ssh", Rule::Ask, Layer::Global),
                ("~/.ssh/known_hosts", Rule::Allow, Layer::Global),
                ("**/.env", Rule::Ask, Layer::Global),
                ("**/.env.*", Rule::Ask, Layer::Global),
                ("**/.env.example", Rule::Allow, Layer::Global),
                ("~/.aws", Rule::Ask, Layer::Global),
                ("~/.aws", Rule::Deny, Layer::Mode),
            ],
        );
        let rule = |path: &str| rules.rule(Path::new(path));
        assert_eq!(rule("/home/user/.ssh/known_hosts"), Some(Rule::Allow));
        assert_eq!(rule("/home/user/.ssh/id"), Some(Rule::Ask));
        assert_eq!(rules.rule(&ws.join(".env")), Some(Rule::Ask));
        assert_eq!(rules.rule(&ws.join("app/.env.local")), Some(Rule::Ask));
        assert_eq!(rules.rule(&ws.join(".env.example")), Some(Rule::Allow));
        assert_eq!(rules.rule(&ws.join("src/env.rs")), Some(Rule::Allow));
        assert_eq!(rule("/home/user/.aws/config"), Some(Rule::Deny));
        assert_eq!(rule("/elsewhere"), None);

        let scope = |path: &str| rules.scope(Path::new(path));
        assert_eq!(
            scope("/home/user/.ssh/id"),
            Some(PathBuf::from("/home/user/.ssh"))
        );
        assert_eq!(scope("/home/user/.aws/config"), None);
        assert_eq!(
            rules.scope(&ws.join(".env")),
            Some(ws.canonicalize().unwrap().join(".env"))
        );
        assert_eq!(scope("/elsewhere/file"), Some(PathBuf::from("/elsewhere")));
    }

    #[test]
    fn plans_are_writable_at_read_access_and_logins_need_full_access() {
        let artifacts = tempfile::tempdir().unwrap();
        let credentials = tempfile::tempdir().unwrap();
        let mut permissions = Permissions::with_credentials(credentials.path().to_path_buf());
        permissions.set_artifacts(artifacts.path().to_path_buf());
        let rules = permissions.rules(&WorkspaceRoots::default(), Vec::new());
        assert_eq!(
            rules.need(&artifacts.path().join("plan.md"), Intent::Write),
            Some(Access::Read)
        );
        assert_eq!(
            rules.need(&credentials.path().join("codex.json"), Intent::Read),
            Some(Access::Full)
        );
    }

    #[test]
    fn the_sandbox_hides_what_the_access_cannot_read() {
        let workspace = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let aws = real_path(&home.path().join(".aws"));
        let ssh = real_path(&home.path().join(".ssh"));
        let ws = workspace.path().canonicalize().unwrap();
        let explicit = [
            (aws.to_str().unwrap(), Rule::Ask, Layer::Global),
            (ssh.to_str().unwrap(), Rule::Deny, Layer::Global),
        ];
        let rules = rules(&ws, &explicit);

        let temp = real_path(&std::env::temp_dir());
        let reach = |access| {
            let policy = rules.sandbox(access).unwrap();
            [&aws, &ssh, &ws, &temp, Path::new("/elsewhere")].map(|path| policy.reach(path))
        };
        use Reach::{Hidden, Read, Write};
        assert_eq!(reach(Access::Read), [Hidden, Hidden, Read, Write, Read]);
        assert_eq!(reach(Access::Write), [Hidden, Hidden, Write, Write, Read]);
        assert_eq!(reach(Access::Full), [Write, Hidden, Write, Write, Write]);

        assert!(self::rules(&ws, &[]).sandbox(Access::Full).is_none());
    }

    #[test]
    fn approvals_open_ask_paths_but_never_deny_paths() {
        let workspace = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let aws = real_path(&home.path().join(".aws"));
        let ssh = real_path(&home.path().join(".ssh"));
        let keys = ssh.join("keys");
        let roots = WorkspaceRoots {
            allowed: vec![workspace.path().canonicalize().unwrap()],
            ..Default::default()
        };
        let mut permissions = Permissions::default();
        permissions.allow_path(&aws, Access::Full);
        permissions.allow_path(&keys, Access::Full);
        let parse = |path: &Path, rule| {
            PathRule::parse(
                path.to_str().unwrap(),
                rule,
                Layer::Global,
                workspace.path(),
                home.path(),
            )
            .unwrap()
        };
        let rules = permissions.rules(
            &roots,
            vec![parse(&aws, Rule::Ask), parse(&ssh, Rule::Deny)],
        );

        let write = rules.sandbox(Access::Write).unwrap();
        assert_eq!(write.reach(&aws), Reach::Write);
        assert_eq!(write.reach(&ssh), Reach::Hidden);
        assert_eq!(write.reach(&keys), Reach::Hidden);
        assert!(!rules.may_read(&keys.join("id"), Access::Full));
    }

    #[test]
    fn glob_rules_hide_their_matches_in_the_project() {
        // Outside the temp directories, which are always "allow".
        let Some(workspace) = smelt_test_support::tempdir_outside(&temp_dirs()) else {
            eprintln!("skipped: no directory outside the temp directories");
            return;
        };
        let ws = workspace.path().canonicalize().unwrap();
        std::fs::create_dir_all(ws.join("app")).unwrap();
        std::fs::create_dir_all(ws.join("node_modules/pkg")).unwrap();
        std::fs::write(ws.join(".gitignore"), ".env\nnode_modules\n").unwrap();
        for file in [".env", "app/.env", ".env.example", "node_modules/pkg/.env"] {
            std::fs::write(ws.join(file), "").unwrap();
        }
        let roots = WorkspaceRoots {
            scanned: vec![ws.clone()],
            ..Default::default()
        };
        let parse =
            |pattern, rule| PathRule::parse(pattern, rule, Layer::Global, &ws, &ws).unwrap();
        let rules = Permissions::default().rules(
            &roots,
            vec![
                parse("**/.env*", Rule::Ask),
                parse("**/.env.example", Rule::Allow),
            ],
        );

        let policy = rules.sandbox(Access::Write).unwrap();
        let hidden: Vec<_> = policy
            .paths
            .iter()
            .filter(|(_, reach)| **reach == Reach::Hidden)
            .map(|(path, _)| path.clone())
            .collect();
        assert_eq!(hidden, vec![ws.join(".env"), ws.join("app/.env")]);
        assert!(rules.sandbox(Access::Full).is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_search_sandbox_skips_paths_the_rules_hide() {
        use smelt_tools::grep::{run, Mode, Options};
        if !smelt_tools::grep::rg_available() || smelt_sandbox::backend().is_err() {
            return;
        }
        // Outside the temp directories, which are always "allow".
        let Some(workspace) = smelt_test_support::tempdir_outside(&temp_dirs()) else {
            eprintln!("skipped: no directory outside the temp directories");
            return;
        };
        let ws = workspace.path().canonicalize().unwrap();
        std::fs::create_dir_all(ws.join("secrets")).unwrap();
        std::fs::create_dir_all(ws.join("app")).unwrap();
        std::fs::write(ws.join(".gitignore"), "*.key\n").unwrap();
        for file in [
            "secrets/notes",
            "id.key",
            "app/id.key",
            "public.key",
            "notes.txt",
        ] {
            std::fs::write(ws.join(file), "needle\n").unwrap();
        }

        let rule = |pattern, rule| PathRule::parse(pattern, rule, Layer::Global, &ws, &ws).unwrap();
        let rules = Permissions::default().rules(
            &WorkspaceRoots::default(),
            vec![
                rule("secrets", Rule::Ask),
                rule("**/*.key", Rule::Ask),
                rule("**/public.key", Rule::Allow),
            ],
        );
        let opts = Options {
            mode: Mode::FilesWithMatches,
            include_ignored: true,
            sandbox: rules.scanning(&ws).sandbox(Access::Read),
            ..Default::default()
        };
        let out = run(
            &smelt_tools::workspace::LocalWorkspace::new(),
            "needle",
            &ws,
            &ws,
            &opts,
        )
        .await
        .unwrap();
        let mut found: Vec<&str> = out
            .stdout
            .lines()
            .filter_map(|line| line.strip_prefix(ws.to_str().unwrap()))
            .collect();
        found.sort_unstable();
        assert_eq!(found, ["/notes.txt", "/public.key"], "{out:?}");
        assert_eq!(out.exit_code, 0, "{out:?}");
    }
}
