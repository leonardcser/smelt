//! Explicit workspace membership. A checkout is identified by its canonical
//! root, not its display name, shared Git directory or permission roots.
use crate::permissions::WorkspaceRoots;
use crate::{Core, SessionCore};
use smelt_worktree::ProjectContext;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct Projects {
    active: Arc<ProjectContext>,
    // Remembering the session origin grants navigation, not membership.
    origin: Option<PathBuf>,
    // Empty until the first attachment. Navigating never adds members.
    members: Vec<Arc<ProjectContext>>,
    // Saved roots that were gone on resume, kept so they attach again later.
    unavailable: Vec<String>,
    roots: WorkspaceRoots,
}

/// The projects attached to a saved session, looked up on disk.
#[derive(Debug, Default)]
pub struct SavedProjects {
    available: Vec<ProjectContext>,
    unavailable: Vec<String>,
}

impl SavedProjects {
    /// Runs Git for each root, so call it off the UI thread.
    pub fn find(roots: &[String]) -> Self {
        let mut found = Self::default();
        for root in roots {
            let path = Path::new(root);
            // A root that now leads elsewhere is not the project the user attached.
            let project = WorkspaceChange::Attach
                .resolve(path.into())
                .ok()
                .filter(|update| update.path == path)
                .and_then(|_| project_at(path, None).ok());
            match project {
                Some(project) => found.available.push(project),
                None => found.unavailable.push(root.clone()),
            }
        }
        found
    }

    /// What to tell the user about the projects that are gone.
    pub fn warning(&self) -> Option<String> {
        (!self.unavailable.is_empty()).then(|| {
            format!(
                "attached project unavailable: {}",
                self.unavailable.join(", ")
            )
        })
    }
}

/// The project whose root is `path`.
fn project_at(path: &Path, worktree_root: Option<&Path>) -> Result<ProjectContext, String> {
    let project = smelt_worktree::project_context(path, worktree_root);
    if project.active_root != path {
        return Err(format!(
            "attach the project root: {}",
            project.active_root.display()
        ));
    }
    Ok(project)
}

/// A working directory where no work can run, because it was deleted or never
/// opened. Callers suggest the replacement but never move there on their own:
/// work meant for a deleted worktree must not land in another checkout.
#[derive(Debug, PartialEq, Eq)]
pub struct UnavailableDirectory {
    pub path: PathBuf,
    pub replacement: Option<PathBuf>,
}

impl std::fmt::Display for UnavailableDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "working directory unavailable: {}", self.path.display())
    }
}

impl Projects {
    pub fn new(active: ProjectContext) -> Self {
        let mut projects = Self {
            origin: Some(active.active_root.clone()),
            active: Arc::new(active),
            members: Vec::new(),
            unavailable: Vec::new(),
            roots: WorkspaceRoots::default(),
        };
        projects.find_roots();
        projects
    }

    /// Where tools may work, as the disk was when the projects last changed.
    pub fn roots(&self) -> &WorkspaceRoots {
        &self.roots
    }

    fn find_roots(&mut self) {
        self.roots = WorkspaceRoots::of(self);
    }

    pub fn active(&self) -> &ProjectContext {
        &self.active
    }

    /// Describe the unavailable `path`, with the directory to use instead: its
    /// base checkout, or else the repository or directory that contained it.
    pub fn unavailable_directory(&self, path: PathBuf) -> UnavailableDirectory {
        let base = self
            .active
            .base_path
            .as_ref()
            .filter(|base| path.starts_with(&self.active.active_root) && base.is_dir());
        let replacement = if path.is_dir() {
            Some(path.clone())
        } else if let Some(base) = base {
            Some(base.clone())
        } else {
            path.ancestors().find(|dir| dir.is_dir()).map(|dir| {
                smelt_worktree::repository_root(dir).unwrap_or_else(|| dir.to_path_buf())
            })
        };
        UnavailableDirectory { path, replacement }
    }

    pub(crate) fn origin(&self) -> Option<&Path> {
        self.origin.as_deref()
    }

    pub fn is_multi(&self) -> bool {
        self.iter().nth(1).is_some()
    }

    pub fn iter(&self) -> impl Iterator<Item = &ProjectContext> {
        std::iter::once(self.active()).chain(
            self.members
                .iter()
                .map(Arc::as_ref)
                .filter(|p| p.active_root != self.active.active_root),
        )
    }

    /// Linked worktrees share a project name. Use the shortest unique checkout
    /// suffix when that name alone would be ambiguous.
    pub fn label(&self, project: &ProjectContext) -> String {
        let others = || self.iter().filter(|p| p.active_root != project.active_root);
        if !others().any(|p| p.project_name == project.project_name) {
            return project.project_name.clone();
        }
        for parent in project.active_root.ancestors().skip(1) {
            let suffix = project.active_root.strip_prefix(parent).unwrap();
            if !others().any(|p| {
                p.active_root.ends_with(suffix)
                    || (p.project_name != project.project_name
                        && suffix == Path::new(&p.project_name))
            }) {
                return suffix
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/");
            }
        }
        project.active_root.display().to_string()
    }

    /// Roots of the attached projects, to save with the session. Includes the
    /// unavailable ones.
    pub fn attached_roots(&self) -> Vec<String> {
        self.members
            .iter()
            .filter_map(|p| p.active_root.to_str().map(str::to_owned))
            .chain(self.unavailable.iter().cloned())
            .collect()
    }

    pub fn owner(&self, path: &Path) -> Option<&ProjectContext> {
        self.iter()
            .filter(|p| path.starts_with(&p.active_root))
            .max_by_key(|p| p.active_root.components().count())
    }

    fn activate(&mut self, project: ProjectContext) {
        self.active = Arc::new(project);
        if let Some(member) = self
            .members
            .iter_mut()
            .find(|p| p.active_root == self.active.active_root)
        {
            *member = Arc::clone(&self.active);
        }
        self.find_roots();
    }

    fn attach(&mut self, project: ProjectContext) -> bool {
        self.forget_unavailable(&project.active_root);
        if self
            .members
            .iter()
            .any(|p| p.active_root == project.active_root)
        {
            return false;
        }
        if self.active.active_root == project.active_root {
            if self.members.is_empty() {
                return false;
            }
            self.members.push(Arc::clone(&self.active));
        } else {
            if self.members.is_empty() {
                self.members.push(Arc::clone(&self.active));
            }
            self.members.push(Arc::new(project));
        }
        self.find_roots();
        true
    }

    /// Attaches the projects of another session, which starts at the active one.
    fn replace_members(&mut self, saved: SavedProjects, worktree_root: &Path) {
        self.origin = Some(self.active.active_root.clone());
        self.members = saved
            .available
            .into_iter()
            .map(|mut project| {
                project.set_worktree_root(Some(worktree_root));
                Arc::new(project)
            })
            .collect();
        self.unavailable = saved.unavailable;
        self.find_roots();
    }

    /// Returns whether `root` was unavailable.
    fn forget_unavailable(&mut self, root: &Path) -> bool {
        let before = self.unavailable.len();
        self.unavailable.retain(|other| Path::new(other) != root);
        self.unavailable.len() != before
    }

    fn detach(&mut self, root: &Path) -> Result<(), String> {
        if self.forget_unavailable(root) {
            return Ok(());
        }
        if self.active.active_root == root {
            return Err("switch to another project before removing the active one".into());
        }
        let index = self
            .members
            .iter()
            .position(|p| p.active_root == root)
            .ok_or("project not attached")?;
        self.members.remove(index);
        if self.origin.as_deref() == Some(root) {
            self.origin = None;
        }
        if !self.is_multi() {
            self.members.clear();
        }
        self.find_roots();
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceChange {
    Attach,
    Detach,
    Grant(crate::permissions::DirectoryAccess),
    Revoke,
}

/// The exact operation and target used for both approval and application.
#[derive(PartialEq, Eq)]
pub struct WorkspaceUpdate {
    change: WorkspaceChange,
    pub path: PathBuf,
}

impl WorkspaceChange {
    pub(crate) fn resolve(self, path: PathBuf) -> Result<WorkspaceUpdate, String> {
        use WorkspaceChange::*;
        let path = match path.canonicalize() {
            Ok(path) => path,
            Err(_) if matches!(self, Detach | Revoke) => path,
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        if matches!(self, Attach | Grant(_))
            && (!path.is_dir() || smelt_paths::is_broad_root(&path))
        {
            return Err("choose a project directory below home or filesystem root".into());
        }
        Ok(WorkspaceUpdate { change: self, path })
    }
}

impl Core {
    pub fn resolve_workspace_update(
        &self,
        change: WorkspaceChange,
        path: &Path,
    ) -> Result<WorkspaceUpdate, String> {
        change.resolve(smelt_paths::path::resolve_from(
            path,
            self.env.cwd(),
            self.env.home(),
        ))
    }

    pub fn activate_project(&mut self, project: ProjectContext) {
        self.projects.activate(project);
        self.workspace_files.retain_projects(&self.projects);
    }

    /// Replace the attached projects with those of another session.
    pub fn reset_projects(&mut self, saved: SavedProjects) {
        let worktrees = Path::new(&self.config.settings.worktree_root);
        self.projects.replace_members(saved, worktrees);
        self.workspace_files.retain_projects(&self.projects);
    }
}

impl SessionCore {
    pub fn update_workspace(&mut self, update: WorkspaceUpdate) -> Result<(), String> {
        use WorkspaceChange::*;
        let WorkspaceUpdate { change, path } = update;
        match change {
            Attach => {
                let worktrees = Path::new(&self.config.settings.worktree_root);
                let project = project_at(&path, Some(worktrees))?;
                if !self.projects.attach(project) {
                    return Ok(());
                }
            }
            Detach => self.projects.detach(&path)?,
            Grant(access) => self.permissions.grant_directory(path, access),
            Revoke => {
                if !self.permissions.revoke_directory(&path) {
                    return Err("directory not granted".into());
                }
            }
        }
        if matches!(change, Attach | Detach) {
            let core = &mut **self;
            core.workspace_files.retain_projects(&core.projects);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_search_includes_members_but_not_their_common_parent() {
        use crate::workspace_files::{SearchSource, WorkspaceFiles};
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let [a, b, _] = ["app", "lib", "unrelated"].map(|name| {
            let root = base.join(name);
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("main.rs"), "").unwrap();
            smelt_worktree::project_context(&root, None)
        });
        let mut projects = Projects::new(a);
        projects.attach(b);
        let mut files = WorkspaceFiles::default();
        let start = std::time::Instant::now();
        loop {
            let scope =
                crate::workspace_files::SearchScope::workspace(&projects, SearchSource::Workspace);
            let (groups, scanning) = files
                .project_files(&scope, SearchSource::Workspace)
                .unwrap();
            if !scanning {
                assert_eq!(groups.len(), 2);
                for (group, name) in groups.iter().zip(["app", "lib"]) {
                    assert_eq!(group.root, base.join(name));
                    assert_eq!(group.paths.as_slice(), ["main.rs"]);
                }
                break;
            }
            assert!(start.elapsed() < std::time::Duration::from_secs(5));
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn nested_checkouts_have_distinct_results_before_paging() {
        use crate::workspace_files::{SearchRequest, SearchScope, SearchSource, WorkspaceFiles};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let child = root.join("child");
        std::fs::create_dir(&child).unwrap();
        for path in [&root, &child] {
            std::fs::write(path.join("main.rs"), "").unwrap();
        }
        let mut projects = Projects::new(smelt_worktree::project_context(&root, None));
        projects.attach(smelt_worktree::project_context(&child, None));
        let mut files = WorkspaceFiles::default();
        files.retain_projects(&projects);
        let source = SearchSource::Workspace;
        let scope = SearchScope::workspace(&projects, source);
        let start = std::time::Instant::now();
        for (offset, expected) in [root.clone(), child].into_iter().enumerate() {
            loop {
                let results = files
                    .search_interactive(SearchRequest {
                        scope: scope.clone(),
                        query: "main".into(),
                        limit: 1,
                        offset,
                        include_dirs: false,
                        source,
                    })
                    .unwrap();
                if results.ready && !results.searching {
                    assert_eq!(results.total_matched, 2);
                    assert_eq!(results.items[0].root, expected);
                    assert_eq!(results.items[0].path, "main.rs");
                    break;
                }
                assert!(start.elapsed() < std::time::Duration::from_secs(5));
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        let parent_label = projects.label(projects.active());
        let result = files
            .search(SearchRequest {
                scope,
                query: format!("{parent_label}/child/main.rs"),
                limit: 10,
                offset: 0,
                include_dirs: false,
                source,
            })
            .unwrap();
        assert!(
            result.items.is_empty(),
            "an exact path cannot bypass ownership"
        );
    }

    #[test]
    fn matching_project_names_have_distinct_searchable_labels() {
        use crate::workspace_files::{SearchRequest, SearchScope, SearchSource, WorkspaceFiles};
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let [a, b] = ["one", "two"].map(|name| {
            let root = base.join(name).join("app");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("main.rs"), "").unwrap();
            smelt_worktree::project_context(&root, None)
        });
        let mut projects = Projects::new(a);
        projects.attach(b);
        let labels: Vec<_> = projects.iter().map(|p| projects.label(p)).collect();
        assert_eq!(labels, ["one/app", "two/app"]);
        let source = SearchSource::Workspace;
        let result = WorkspaceFiles::default()
            .search(SearchRequest {
                query: "two/app/main.rs".into(),
                scope: SearchScope::workspace(&projects, source),
                offset: 0,
                limit: 10,
                source,
                include_dirs: false,
            })
            .unwrap();
        assert!(result.root.is_none());
        assert_eq!(result.items.len(), 1);
        assert_eq!(result.items[0].root, base.join("two/app"));
        assert_eq!(result.items[0].label, "two/app/main.rs");
        assert_eq!(
            Path::new(&result.items[0].insert_text),
            base.join("two/app/main.rs")
        );
    }

    #[test]
    fn navigating_away_preserves_attached_checkouts() {
        let dirs = [
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        ];
        let [a, b, c] = dirs
            .each_ref()
            .map(|d| smelt_worktree::project_context(d.path(), None));
        let mut projects = Projects::new(a.clone());
        projects.attach(b.clone());
        projects.activate(b.clone());
        assert_eq!(projects.active().active_root, b.active_root);
        projects.activate(c.clone());
        let fourth = tempfile::tempdir().unwrap();
        projects.attach(smelt_worktree::project_context(fourth.path(), None));
        projects.activate(a.clone());
        assert!(projects.owner(&c.active_root).is_none());
        assert_eq!(projects.origin(), Some(a.active_root.as_path()));
        assert_eq!(projects.iter().count(), 3);
        use crate::permissions::{Intent, Permissions, Rule, RuleSet};
        assert!(projects.roots().allowed().contains(&a.active_root));
        assert!(projects.roots().allowed().contains(&b.active_root));
        let mut rules = RuleSet::default();
        rules.layer_mut(None).insert(".env".into(), Rule::Deny);
        let policy = Permissions::default()
            .resolve_rules(
                projects.roots(),
                &rules,
                "write",
                &a.active_root,
                dirs[0].path(),
            )
            .unwrap();
        assert_eq!(policy.need(&b.active_root.join(".env"), Intent::Read), None);
        assert!(policy
            .need(&c.active_root.join(".env"), Intent::Read)
            .is_some());
        projects.activate(b);
        projects.detach(&a.active_root).unwrap();
        assert_eq!(projects.origin(), None);
    }
}
