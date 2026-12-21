mod filters;
mod scan;
mod tree;
mod watch;

pub use filters::{Batch, Candidate};

use crate::fs_watch::{wait_for_change, Signal as WorkerMsg};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::{mpsc, Arc, RwLock};
use std::time::{Duration, Instant};

use filters::Filters;
use scan::scan_project;
use smelt_tools::file_rules::FileRules;
use tree::Tree;
use watch::{start_watcher, watch_budget, WorkspaceWatcher};

const RESCAN_DEBOUNCE: Duration = Duration::from_millis(150);
/// How long a new interactive search may block the caller. Typical indexes
/// rank well inside this, so results land in the same frame; larger ones
/// answer later through the worker.
const INLINE_SEARCH_BUDGET: Duration = Duration::from_millis(8);
/// How deep a root that holds the home directory, or `/`, is indexed.
const SHALLOW_SCAN_DEPTH: usize = 3;
/// How old an unwatched index may get before a search rescans it.
const UNWATCHED_RESCAN_AFTER: Duration = Duration::from_secs(3);

#[derive(Debug)]
pub struct WorkspaceFiles {
    rules: Arc<FileRules>,
    filters: Filters,
    projects: HashMap<(PathBuf, SearchSource), ProjectSearch>,
    roots: HashMap<PathBuf, PathBuf>,
    git_roots: HashSet<PathBuf>,
    search_workers: HashMap<PathBuf, SearchWorker>,
    /// Children with independent indexes are excluded before ranking and paging.
    nested: HashMap<PathBuf, Vec<PathBuf>>,
    /// File paths of each project, by the entries they came from.
    file_lists: HashMap<(PathBuf, SearchSource), ListedFiles>,
    /// When each path was last chosen, by project, as a count of choices.
    accepted: HashMap<PathBuf, Arc<HashMap<String, u64>>>,
    accept_tick: u64,
    /// Directory watches each project may hold.
    watch_budget: usize,
    /// How long an interactive search may block; `None` waits for indexing
    /// and ranking to finish.
    inline_budget: Option<Duration>,
}

#[derive(Debug)]
struct ProjectSearch {
    root: PathBuf,
    state: SharedProjectState,
    worker_tx: mpsc::Sender<WorkerMsg>,
    _watcher: Option<WorkspaceWatcher>,
}

/// What a project's worker and watcher index.
#[derive(Clone, Debug)]
struct ProjectSpec {
    root: PathBuf,
    kind: ProjectKind,
    rules: Arc<FileRules>,
}

impl ProjectSpec {
    /// The tree the watcher covers, or `None` when only the git index (or
    /// nothing) is watched.
    fn watched_tree(&self) -> Option<Tree> {
        match self.kind {
            ProjectKind::Git => Some(Tree::new(&self.root, &self.rules, true)),
            ProjectKind::Filesystem => Some(Tree::new(&self.root, &self.rules, false)),
            ProjectKind::GitTracked
            | ProjectKind::Shallow
            | ProjectKind::Directories
            | ProjectKind::Checkouts => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProjectKind {
    Git,
    GitTracked,
    Filesystem,
    /// A non-git root that holds the home directory, or `/`: indexed to
    /// `SHALLOW_SCAN_DEPTH` and never watched.
    Shallow,
    /// Directories to `DIRECTORY_SCAN_DEPTH`, never watched.
    Directories,
    /// Git checkouts to `DIRECTORY_SCAN_DEPTH`, never watched.
    Checkouts,
}

impl ProjectKind {
    /// Whether a watcher keeps the index current. Otherwise searches rescan
    /// it when stale.
    fn watched(self) -> bool {
        match self {
            ProjectKind::Git | ProjectKind::GitTracked | ProjectKind::Filesystem => true,
            ProjectKind::Shallow | ProjectKind::Directories | ProjectKind::Checkouts => false,
        }
    }

    fn scan_depth(self) -> Option<usize> {
        (self == ProjectKind::Shallow).then_some(SHALLOW_SCAN_DEPTH)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchState {
    /// The watcher is still adding its watches.
    Starting,
    Watching,
    /// No watcher keeps the index current, so searches rescan it when stale.
    Off,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SearchSource {
    #[default]
    Workspace,
    Git,
    /// Directories below the root. Hidden ones are listed but not entered.
    Directories,
    /// Git checkouts below the root. Nothing inside a checkout is listed.
    Checkouts,
}

impl SearchSource {
    fn only_directories(self) -> bool {
        matches!(self, SearchSource::Directories | SearchSource::Checkouts)
    }
}

struct SearchWorker {
    tx: mpsc::Sender<SearchJob>,
    rx: mpsc::Receiver<SearchCompletion>,
    inline_budget: Option<Duration>,
    /// Set when the last search outran the budget, so waiting would only
    /// stall the caller.
    slow: bool,
    next_id: u64,
    pending: Option<PendingSearch>,
    completed: Option<SearchCompletion>,
}

#[derive(Clone, Debug)]
struct PendingSearch {
    id: u64,
    key: SearchKey,
}

#[derive(Clone, Debug)]
struct SearchJob {
    id: u64,
    key: SearchKey,
    snapshot: ProjectSnapshot,
}

#[derive(Clone, Debug)]
struct SearchCompletion {
    id: u64,
    key: SearchKey,
    response: SearchResponse,
    elapsed: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SearchKey {
    root: PathBuf,
    label: String,
    query: String,
    limit: usize,
    offset: usize,
    include_dirs: bool,
    source: SearchSource,
    generation: u64,
    judging: bool,
    accepted: Arc<HashMap<String, u64>>,
}

impl SearchKey {
    fn same_request(&self, other: &Self) -> bool {
        self.root == other.root
            && self.label == other.label
            && self.query == other.query
            && self.limit == other.limit
            && self.offset == other.offset
            && self.include_dirs == other.include_dirs
            && self.source == other.source
    }
}

impl fmt::Debug for SearchWorker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SearchWorker")
            .field("next_id", &self.next_id)
            .field("pending", &self.pending)
            .field(
                "completed",
                &self.completed.as_ref().map(|search| search.id),
            )
            .finish_non_exhaustive()
    }
}

impl Drop for ProjectSearch {
    fn drop(&mut self) {
        let _ = self.worker_tx.send(WorkerMsg::Shutdown);
    }
}

type SharedProjectState = Arc<RwLock<ProjectState>>;
type ListedFiles = (Arc<Vec<FileEntry>>, Arc<Vec<String>>);

#[derive(Debug)]
struct ProjectState {
    entries: Arc<Vec<FileEntry>>,
    files: usize,
    dirs: usize,
    scanned: usize,
    scanning: bool,
    watch: WatchState,
    /// When the last full scan was published, or `None` while a newer one is
    /// queued or running.
    scanned_at: Option<Instant>,
    warmup_complete: bool,
    last_error: Option<String>,
    generation: u64,
}

#[derive(Clone, Debug)]
struct FileEntry {
    path: String,
    /// Only stored when lowercase differs from the original path.
    lower_path: Option<Box<str>>,
    lower_file_name_start: usize,
    kind: ItemKind,
}

#[derive(Clone, Debug)]
struct ProjectSnapshot {
    entries: Arc<Vec<FileEntry>>,
    nested: Arc<[PathBuf]>,
    files: usize,
    dirs: usize,
    scanned: usize,
    scanning: bool,
    #[cfg(test)]
    watcher_ready: bool,
    warmup_complete: bool,
    last_error: Option<String>,
    generation: u64,
    /// The filters have yet to judge newer entries.
    judging: bool,
}

#[derive(Clone, Debug)]
pub struct SearchRequest {
    pub query: String,
    pub scope: SearchScope,
    pub limit: usize,
    pub offset: usize,
    pub include_dirs: bool,
    pub source: SearchSource,
}

#[derive(Clone, Debug, Default)]
pub struct SearchScope {
    roots: Vec<(PathBuf, String)>,
}

impl SearchScope {
    pub fn directory(root: PathBuf) -> Self {
        Self {
            roots: vec![(root, String::new())],
        }
    }

    pub fn workspace(projects: &crate::projects::Projects, source: SearchSource) -> Self {
        if !projects.is_multi() {
            return Self::directory(projects.active().active_root.clone());
        }
        Self {
            roots: projects
                .iter()
                .filter(|p| source != SearchSource::Git || p.repository_key.is_some())
                .map(|p| (p.active_root.clone(), projects.label(p)))
                .collect(),
        }
    }
}

/// Indexed files of one project, for searching their contents.
#[derive(Clone, Debug)]
pub struct FileList {
    pub root: PathBuf,
    /// Root-relative slash paths, sorted.
    pub files: Arc<Vec<String>>,
    /// Indexing is still running, so `files` may grow.
    pub scanning: bool,
}

#[derive(Clone, Debug)]
pub struct AcceptRequest {
    pub cwd: PathBuf,
    pub path: String,
}

#[derive(Clone, Debug, Default)]
pub struct SearchResponse {
    pub root: Option<PathBuf>,
    pub items: Vec<Item>,
    pub total_matched: usize,
    pub total_files: usize,
    pub total_dirs: usize,
    pub scanned: usize,
    pub scanning: bool,
    pub searching: bool,
    pub ready: bool,
    pub message: Option<String>,
}

#[cfg(test)]
#[derive(Clone, Debug, Default)]
pub struct WorkspaceFilesStatus {
    pub root: PathBuf,
    pub initialized: bool,
    pub files: usize,
    pub scanned: usize,
    pub scanning: bool,
    pub watcher_ready: bool,
    pub warmup_complete: bool,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub root: PathBuf,
    pub id: String,
    pub label: String,
    pub path: String,
    pub insert_text: String,
    pub kind: ItemKind,
    pub score: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemKind {
    File,
    Dir,
}

impl ItemKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ItemKind::File => "file",
            ItemKind::Dir => "dir",
        }
    }
}

impl ProjectState {
    fn new_scanning(kind: ProjectKind) -> Self {
        Self {
            entries: Arc::new(Vec::new()),
            files: 0,
            dirs: 0,
            scanned: 0,
            scanning: true,
            watch: if kind.watched() {
                WatchState::Starting
            } else {
                WatchState::Off
            },
            scanned_at: None,
            warmup_complete: false,
            last_error: None,
            generation: 0,
        }
    }
}

impl SearchWorker {
    fn new(inline_budget: Option<Duration>) -> Self {
        let (tx, rx) = spawn_search_worker();
        Self {
            tx,
            rx,
            inline_budget,
            slow: false,
            next_id: 0,
            pending: None,
            completed: None,
        }
    }

    fn request(&mut self, key: SearchKey, snapshot: ProjectSnapshot) -> SearchResponse {
        self.drain_completed();

        if let Some(completed) = &self.completed {
            if completed.key == key {
                return completed.response.clone();
            }
        }

        let has_pending = self
            .pending
            .as_ref()
            .map(|pending| pending.key == key)
            .unwrap_or(false);
        if !has_pending {
            self.next_id = self.next_id.saturating_add(1);
            let id = self.next_id;
            let job = SearchJob {
                id,
                key: key.clone(),
                snapshot: snapshot.clone(),
            };
            if self.tx.send(job).is_ok() {
                self.pending = Some(PendingSearch {
                    id,
                    key: key.clone(),
                });
                match self.inline_budget {
                    None => self.wait_pending(None),
                    // A zero budget never waits: `recv_timeout(0)` would still
                    // take a result the worker finished in the meantime.
                    Some(budget) if !self.slow && !budget.is_zero() => {
                        self.wait_pending(Some(budget));
                    }
                    Some(_) => {}
                }
                if let Some(completed) = &self.completed {
                    if completed.key == key {
                        return completed.response.clone();
                    }
                }
            }
        }

        if let Some(completed) = &self.completed {
            if completed.key.same_request(&key) {
                let mut response = completed.response.clone();
                response.scanning = snapshot.scanning;
                response.searching = true;
                response.ready = false;
                return response;
            }
        }

        SearchResponse {
            searching: true,
            message: Some("searching files…".into()),
            ..snapshot.response(&key.root)
        }
    }

    fn drain_completed(&mut self) {
        while let Ok(completed) = self.rx.try_recv() {
            self.complete(completed);
        }
    }

    fn wait_pending(&mut self, budget: Option<Duration>) {
        let deadline = budget.map(|budget| Instant::now() + budget);
        while self.pending.is_some() {
            let received = match deadline {
                Some(deadline) => self
                    .rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .ok(),
                None => self.rx.recv().ok(),
            };
            match received {
                Some(completed) => self.complete(completed),
                None => break,
            }
        }
    }

    fn complete(&mut self, completed: SearchCompletion) {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.id == completed.id)
        {
            self.pending = None;
        }
        self.slow = self
            .inline_budget
            .is_some_and(|budget| completed.elapsed > budget);
        self.completed = Some(completed);
    }
}

impl Default for WorkspaceFiles {
    fn default() -> Self {
        Self::new(PathBuf::new())
    }
}

impl WorkspaceFiles {
    pub fn new(_state_dir: PathBuf) -> Self {
        Self {
            rules: Arc::new(FileRules::generated()),
            filters: Filters::default(),
            projects: HashMap::new(),
            roots: HashMap::new(),
            git_roots: HashSet::new(),
            search_workers: HashMap::new(),
            nested: HashMap::new(),
            accepted: HashMap::new(),
            accept_tick: 0,
            file_lists: HashMap::new(),
            watch_budget: watch_budget(),
            inline_budget: Some(INLINE_SEARCH_BUDGET),
        }
    }

    /// Set how long an interactive search may block its caller. `None` waits
    /// for indexing and ranking to finish, so results do not depend on
    /// machine load.
    pub fn set_inline_budget(&mut self, budget: Option<Duration>) {
        self.inline_budget = budget;
        for worker in self.search_workers.values_mut() {
            worker.inline_budget = budget;
        }
    }

    /// How long an interactive search may block its caller.
    pub fn inline_budget(&self) -> Option<Duration> {
        self.inline_budget
    }

    /// Set what the indexes look at and the ids of the filters in force. New
    /// rules drop the indexes, so the next search scans again.
    pub fn configure(&mut self, rules: &Arc<FileRules>, filters: Vec<u64>) {
        let rescan = self.rules != *rules;
        if !rescan && self.filters.ids() == filters {
            return;
        }
        if rescan {
            self.rules = Arc::clone(rules);
            self.projects.clear();
        }
        self.filters = Filters::new(filters);
        // A new index counts its generations from zero again, and verdicts
        // change none, so the results so far could pass for new ones.
        self.search_workers.clear();
    }

    /// The next indexed paths in `scope` for the filters to judge. Hand them
    /// back to `record_batch`. Until there are none, searches return earlier
    /// results and report `scanning`.
    pub fn next_batch(
        &mut self,
        scope: &SearchScope,
        source: SearchSource,
    ) -> Result<Option<Batch>, String> {
        for (cwd, _) in &scope.roots {
            let root = self.index_root(cwd, source);
            let entries = self.scanned(&root, source)?.entries()?;
            let batch = self.filters.next_batch(&(root, source), &entries);
            if batch.is_some() {
                return Ok(batch);
            }
        }
        Ok(None)
    }

    /// Remember a judged batch. Returns an error of the filters to report.
    pub fn record_batch(&mut self, batch: Batch) -> Option<String> {
        self.filters.record(batch)
    }

    pub fn warmup(&mut self, cwd: &Path) -> Result<(), String> {
        let root = self.workspace_root(cwd);
        self.ensure_project(&root, SearchSource::Workspace)
    }

    /// Drop detached indexes and watches. Keep indexing lazy until first use.
    pub fn retain_projects(&mut self, members: &crate::projects::Projects) {
        let warm = !self.projects.is_empty();
        let mut nested = HashMap::<PathBuf, Vec<PathBuf>>::new();
        for member in members.iter() {
            let root = &member.active_root;
            if let Some(parent) = root.parent().and_then(|path| members.owner(path)) {
                nested
                    .entry(parent.active_root.clone())
                    .or_default()
                    .push(root.clone());
            }
        }
        for paths in nested.values_mut() {
            paths.sort();
        }
        let keep = |root: &Path| {
            members.iter().any(|p| p.active_root == root)
                && nested.get(root) == self.nested.get(root)
        };
        self.projects.retain(|(root, _), _| keep(root));
        self.file_lists.retain(|(root, _), _| keep(root));
        self.search_workers.retain(|root, _| keep(root));
        self.filters.retain(keep);
        self.nested = nested;
        if warm {
            let _ = self.warmup(&members.active().active_root);
        }
    }

    pub fn search(&mut self, request: SearchRequest) -> Result<SearchResponse, String> {
        self.search_with(request, |_, key, snapshot| {
            search_snapshot_response(&key, &snapshot)
        })
    }

    pub fn search_interactive(&mut self, request: SearchRequest) -> Result<SearchResponse, String> {
        self.search_with(request, |files, key, snapshot| {
            let budget = files.inline_budget;
            files
                .search_workers
                .entry(key.root.clone())
                .or_insert_with(|| SearchWorker::new(budget))
                .request(key, snapshot)
        })
    }

    fn search_with(
        &mut self,
        request: SearchRequest,
        mut search: impl FnMut(&mut Self, SearchKey, ProjectSnapshot) -> SearchResponse,
    ) -> Result<SearchResponse, String> {
        let _perf = smelt_perf::perf::begin("workspace_files:search");
        let mut result = SearchResponse {
            ready: true,
            ..Default::default()
        };
        let roots = &request.scope.roots;
        let query = smelt_buffer::text::trim_whitespace(&request.query);
        // The longest project prefix wins. `./` keeps an ordinary relative
        // directory searchable even if its name also identifies a project.
        let qualified = roots
            .iter()
            .filter(|(_, label)| !label.is_empty())
            .filter_map(|(root, label)| Some((root, query.strip_prefix(label)?.strip_prefix('/')?)))
            .min_by_key(|(_, rest)| rest.len());
        let single = roots.len() == 1;
        for (cwd, label) in roots {
            let query = match qualified {
                Some((root, _)) if root != cwd => continue,
                Some((_, rest)) => rest,
                None => query.strip_prefix("./").unwrap_or(query),
            };
            let root = self.index_root(cwd, request.source);
            let snapshot = self.index_snapshot(&root, request.source)?;
            let accepted = self.accepted.get(&root).cloned().unwrap_or_default();
            let key = SearchKey {
                root,
                label: label.clone(),
                query: query.to_owned(),
                offset: if single { request.offset } else { 0 },
                limit: if single {
                    request.limit
                } else {
                    request.offset.saturating_add(request.limit)
                },
                include_dirs: request.include_dirs || request.source.only_directories(),
                source: request.source,
                generation: snapshot.generation,
                judging: snapshot.judging,
                accepted,
            };
            let part = search(self, key, snapshot);
            if single {
                return Ok(part);
            }
            result.total_files += part.total_files;
            result.total_dirs += part.total_dirs;
            result.total_matched += part.total_matched;
            result.scanned += part.scanned;
            result.ready &= part.ready;
            result.scanning |= part.scanning;
            result.searching |= part.searching;
            if !part.ready {
                result.message = part.message;
            }
            result.items.extend(part.items);
        }
        result
            .items
            .sort_by_key(|item| std::cmp::Reverse(item.score));
        result.items = result
            .items
            .into_iter()
            .skip(request.offset)
            .take(request.limit)
            .collect();
        Ok(result)
    }

    pub fn project_files(
        &mut self,
        scope: &SearchScope,
        source: SearchSource,
    ) -> Result<(Vec<smelt_transcript::code_search::FileGroup>, bool), String> {
        let mut groups = Vec::new();
        let mut scanning = false;
        for (root, label) in &scope.roots {
            let list = self.files(root, source)?;
            scanning |= list.scanning;
            groups.push(smelt_transcript::code_search::FileGroup {
                root: list.root,
                label: label.clone(),
                paths: list.files,
            });
        }
        Ok((groups, scanning))
    }

    pub fn files(&mut self, cwd: &Path, source: SearchSource) -> Result<FileList, String> {
        let root = self.index_root(cwd, source);
        let snapshot = self.index_snapshot(&root, source)?;
        let key = (root, source);
        let files = match self.file_lists.get(&key) {
            Some((entries, files)) if Arc::ptr_eq(entries, &snapshot.entries) => Arc::clone(files),
            _ => {
                let files: Arc<Vec<String>> = Arc::new(
                    snapshot
                        .entries
                        .iter()
                        .filter(|entry| entry.kind == ItemKind::File)
                        .map(|entry| entry.path.clone())
                        .collect(),
                );
                self.file_lists.insert(
                    key.clone(),
                    (Arc::clone(&snapshot.entries), Arc::clone(&files)),
                );
                files
            }
        };
        Ok(FileList {
            root: self.projects[&key].root.clone(),
            files,
            scanning: snapshot.scanning || !snapshot.warmup_complete,
        })
    }

    pub fn accept(&mut self, request: AcceptRequest) -> Result<(), String> {
        let root = self.workspace_root(&request.cwd);
        let relative = safe_relative_path(&request.path)?;
        let path = slash_path(&relative).ok_or_else(|| "file accept path is empty".to_string())?;
        self.accept_tick += 1;
        Arc::make_mut(self.accepted.entry(root).or_default()).insert(path, self.accept_tick);
        Ok(())
    }

    #[cfg(test)]
    pub fn status(&mut self, cwd: &Path) -> Result<WorkspaceFilesStatus, String> {
        let root = self.workspace_root(cwd);
        self.ensure_project(&root, SearchSource::Workspace)?;
        let project = self
            .projects
            .get(&(root.clone(), SearchSource::Workspace))
            .ok_or_else(|| "workspace files project was not initialized".to_string())?;
        let snapshot = project.snapshot()?;
        Ok(WorkspaceFilesStatus {
            root: project.root.clone(),
            initialized: true,
            files: snapshot.files,
            scanned: snapshot.scanned,
            scanning: snapshot.scanning,
            watcher_ready: snapshot.watcher_ready,
            warmup_complete: snapshot.warmup_complete,
        })
    }

    #[cfg(test)]
    pub fn rescan(&mut self, cwd: &Path) -> Result<(), String> {
        let root = self.workspace_root(cwd);
        self.ensure_project(&root, SearchSource::Workspace)?;
        for ((project_root, _), project) in &self.projects {
            if project_root != &root {
                continue;
            }
            if let Ok(mut state) = project.state.write() {
                state.scanning = true;
                state.last_error = None;
            }
            project
                .worker_tx
                .send(WorkerMsg::Changed)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn index_snapshot(
        &mut self,
        root: &Path,
        source: SearchSource,
    ) -> Result<ProjectSnapshot, String> {
        let _perf = smelt_perf::perf::begin("workspace_files:snapshot");
        let snapshot = self.scanned(root, source)?.snapshot()?;
        let nested = self.nested.get(root).map_or(&[][..], Vec::as_slice);
        let key = (root.to_owned(), source);
        Ok(self.filters.view(&key, snapshot, nested))
    }

    /// The index of `root`, scanned when the inline budget waits for it.
    fn scanned(&mut self, root: &Path, source: SearchSource) -> Result<&ProjectSearch, String> {
        self.ensure_project(root, source)?;
        let project = &self.projects[&(root.to_owned(), source)];
        project.refresh_if_unwatched();
        if self.inline_budget.is_none() {
            project.wait_until_scanned()?;
        }
        Ok(project)
    }

    fn ensure_project(&mut self, root: &Path, source: SearchSource) -> Result<(), String> {
        let key = (root.to_path_buf(), source);
        if self.projects.contains_key(&key) {
            return Ok(());
        }

        let kind = match source {
            SearchSource::Git => ProjectKind::GitTracked,
            SearchSource::Directories => ProjectKind::Directories,
            SearchSource::Checkouts => ProjectKind::Checkouts,
            SearchSource::Workspace if self.git_roots.contains(root) => ProjectKind::Git,
            SearchSource::Workspace if smelt_paths::is_broad_root(root) => ProjectKind::Shallow,
            SearchSource::Workspace => ProjectKind::Filesystem,
        };
        let state = Arc::new(RwLock::new(ProjectState::new_scanning(kind)));
        let spec = ProjectSpec {
            root: root.to_path_buf(),
            kind,
            rules: Arc::clone(&self.rules),
        };
        let worker_tx = spawn_project_worker(spec.clone(), Arc::clone(&state));
        let watcher = if kind.watched() {
            start_watcher(
                spec,
                self.watch_budget,
                worker_tx.clone(),
                Arc::clone(&state),
            )
        } else {
            None
        };
        self.projects.insert(
            key,
            ProjectSearch {
                root: root.to_path_buf(),
                state,
                worker_tx,
                _watcher: watcher,
            },
        );
        Ok(())
    }

    /// Where the index that holds `cwd` starts.
    fn index_root(&mut self, cwd: &Path, source: SearchSource) -> PathBuf {
        if source.only_directories() {
            normalize_cwd(cwd)
        } else {
            self.workspace_root(cwd)
        }
    }

    fn workspace_root(&mut self, cwd: &Path) -> PathBuf {
        let cwd = normalize_cwd(cwd);
        if let Some(root) = self.roots.get(&cwd) {
            return root.clone();
        }
        let root = if let Some(root) =
            smelt_worktree::repository_root(&cwd).and_then(smelt_paths::workspace_boundary)
        {
            self.git_roots.insert(root.clone());
            root
        } else {
            cwd.clone()
        };
        self.roots.insert(cwd, root.clone());
        root
    }
}

impl ProjectSearch {
    /// Queue a rescan of an unwatched index whose last scan is stale.
    fn refresh_if_unwatched(&self) {
        let Ok(mut state) = self.state.write() else {
            return;
        };
        let stale = state.watch == WatchState::Off
            && state
                .scanned_at
                .is_some_and(|at| at.elapsed() >= UNWATCHED_RESCAN_AFTER);
        if stale {
            state.scanned_at = None;
            state.scanning = true;
            let _ = self.worker_tx.send(WorkerMsg::Changed);
        }
    }

    fn wait_until_scanned(&self) -> Result<(), String> {
        while self.state.read().map_err(|e| e.to_string())?.scanning {
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    fn entries(&self) -> Result<Arc<Vec<FileEntry>>, String> {
        let state = self.state.read().map_err(|e| e.to_string())?;
        Ok(Arc::clone(&state.entries))
    }

    fn snapshot(&self) -> Result<ProjectSnapshot, String> {
        let state = self.state.read().map_err(|e| e.to_string())?;
        Ok(ProjectSnapshot {
            entries: Arc::clone(&state.entries),
            nested: Arc::default(),
            files: state.files,
            dirs: state.dirs,
            scanned: state.scanned,
            scanning: state.scanning,
            #[cfg(test)]
            watcher_ready: state.watch == WatchState::Watching,
            warmup_complete: state.warmup_complete,
            last_error: state.last_error.clone(),
            generation: state.generation,
            judging: false,
        })
    }
}

fn search_matches(request: &SearchKey, snapshot: &ProjectSnapshot) -> (Vec<Item>, usize) {
    smelt_perf::perf::record_value("workspace_files:entries", snapshot.entries.len() as u64);
    if let Some(item) = exact_path_item(request, snapshot) {
        let items = (request.offset == 0 && request.limit > 0).then_some(item);
        return (items.into_iter().collect(), 1);
    }

    let ranked = {
        let _perf = smelt_perf::perf::begin("workspace_files:rank");
        rank_entries_window(
            &request.query,
            &snapshot.entries,
            request.include_dirs,
            &request.accepted,
            request.offset,
            request.limit,
        )
    };
    smelt_perf::perf::record_value("workspace_files:matches", ranked.total as u64);
    let items = {
        let _perf = smelt_perf::perf::begin("workspace_files:items");
        ranked
            .entries
            .into_iter()
            .map(|(index, score)| {
                let entry = &snapshot.entries[index];
                search_item(
                    &request.root,
                    &request.label,
                    entry.kind,
                    entry.path.clone(),
                    score,
                )
            })
            .collect()
    };
    (items, ranked.total)
}

fn search_snapshot_response(request: &SearchKey, snapshot: &ProjectSnapshot) -> SearchResponse {
    let (items, total_matched) = search_matches(request, snapshot);
    let ready = snapshot.warmup_complete
        && !snapshot.scanning
        && (snapshot.last_error.is_none() || !snapshot.entries.is_empty() || !items.is_empty());
    let message = snapshot.last_error.clone().or_else(|| {
        items.is_empty().then(|| {
            if snapshot.scanning {
                "indexing workspace…"
            } else {
                "no matches"
            }
            .to_owned()
        })
    });
    SearchResponse {
        items,
        total_matched,
        ready,
        message,
        ..snapshot.response(&request.root)
    }
}

impl ProjectSnapshot {
    fn response(&self, root: &Path) -> SearchResponse {
        SearchResponse {
            root: Some(root.to_owned()),
            total_files: self.files,
            total_dirs: self.dirs,
            scanned: self.scanned,
            scanning: self.scanning,
            ..Default::default()
        }
    }
}

fn spawn_search_worker() -> (mpsc::Sender<SearchJob>, mpsc::Receiver<SearchCompletion>) {
    let (job_tx, job_rx) = mpsc::channel::<SearchJob>();
    let (completion_tx, completion_rx) = mpsc::channel::<SearchCompletion>();
    std::thread::spawn(move || {
        while let Ok(mut job) = job_rx.recv() {
            // Only the newest query matters; skip any superseded while ranking.
            while let Ok(next) = job_rx.try_recv() {
                job = next;
            }
            let started = Instant::now();
            let response = search_snapshot_response(&job.key, &job.snapshot);
            if completion_tx
                .send(SearchCompletion {
                    id: job.id,
                    key: job.key,
                    response,
                    elapsed: started.elapsed(),
                })
                .is_err()
            {
                break;
            }
        }
    });
    (job_tx, completion_rx)
}

fn spawn_project_worker(spec: ProjectSpec, state: SharedProjectState) -> mpsc::Sender<WorkerMsg> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        scan_project(&spec, &state);
        while wait_for_change(&rx, RESCAN_DEBOUNCE) {
            scan_project(&spec, &state);
        }
    });
    tx
}

#[derive(Debug)]
struct RankedEntries {
    total: usize,
    entries: Vec<(usize, i32)>,
}

#[cfg(test)]
fn rank_entries(
    query: &str,
    entries: &[FileEntry],
    include_dirs: bool,
    accepted: &HashMap<String, u64>,
) -> Vec<(usize, i32)> {
    rank_entries_window(query, entries, include_dirs, accepted, 0, usize::MAX).entries
}

fn rank_entries_window(
    query: &str,
    entries: &[FileEntry],
    include_dirs: bool,
    accepted: &HashMap<String, u64>,
    offset: usize,
    limit: usize,
) -> RankedEntries {
    let query = smelt_buffer::text::trim_whitespace(query);
    let mut ranked = if query.is_empty() {
        entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| include_dirs || entry.kind == ItemKind::File)
            .map(|(index, entry)| (index, empty_query_score(entry, accepted)))
            .collect::<Vec<_>>()
    } else {
        let mut query_key = QueryKey::new(query);
        let _perf = smelt_perf::perf::begin("workspace_files:fuzzy_match");
        entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| include_dirs || entry.kind == ItemKind::File)
            .filter_map(|(index, entry)| {
                let score = query_key.score(entry)?;
                Some((index, adjusted_score(entry, score, &query_key, accepted)))
            })
            .collect::<Vec<_>>()
    };
    let total = ranked.len();
    {
        let _perf = smelt_perf::perf::begin("workspace_files:sort");
        trim_ranked_window(&mut ranked, entries, query.is_empty(), offset, limit);
    }
    RankedEntries {
        total,
        entries: ranked,
    }
}

fn trim_ranked_window(
    ranked: &mut Vec<(usize, i32)>,
    entries: &[FileEntry],
    empty_query: bool,
    offset: usize,
    limit: usize,
) {
    let top = offset.saturating_add(limit).min(ranked.len());
    if top == 0 {
        ranked.clear();
        return;
    }
    if top < ranked.len() {
        ranked.select_nth_unstable_by(top, |a, b| compare_ranked(a, b, entries, empty_query));
        ranked.truncate(top);
    }
    ranked.sort_by(|a, b| compare_ranked(a, b, entries, empty_query));
    if offset >= ranked.len() {
        ranked.clear();
    } else if offset > 0 {
        ranked.drain(..offset);
    }
    ranked.truncate(limit);
}

fn compare_ranked(
    a: &(usize, i32),
    b: &(usize, i32),
    entries: &[FileEntry],
    empty_query: bool,
) -> Ordering {
    let a_entry = &entries[a.0];
    let b_entry = &entries[b.0];
    let ordering = b.1.cmp(&a.1);
    if empty_query {
        ordering
            .then_with(|| a_entry.path.cmp(&b_entry.path))
            .then_with(|| kind_rank(a_entry.kind).cmp(&kind_rank(b_entry.kind)))
    } else {
        ordering
            .then_with(|| a_entry.path.len().cmp(&b_entry.path.len()))
            .then_with(|| a_entry.path.cmp(&b_entry.path))
            .then_with(|| kind_rank(a_entry.kind).cmp(&kind_rank(b_entry.kind)))
    }
}

/// The query as the exact/prefix bonuses compare it: lowercased unless the
/// matcher's casing makes this query case-sensitive, so bonuses never
/// disagree with what the matcher accepted.
struct QueryKey {
    text: String,
    matcher: Option<crate::fuzzy::Matcher>,
    respect_case: bool,
}

impl QueryKey {
    fn new(query: &str) -> Self {
        let casing = crate::fuzzy::CaseMatching::Smart;
        let respect_case = crate::fuzzy::respects_case(casing, query);
        let text = if respect_case {
            query.to_owned()
        } else {
            query.to_lowercase()
        };
        let matcher = (!query.contains(char::is_whitespace))
            .then(|| crate::fuzzy::Matcher::new(query, casing));
        Self {
            text,
            matcher,
            respect_case,
        }
    }

    fn score(&mut self, entry: &FileEntry) -> Option<i32> {
        if let Some(matcher) = &mut self.matcher {
            return matcher.score(&entry.path).map(i32::from);
        }
        // Every term must occur somewhere in the path. Prefer results with
        // more terms in the basename, then apply the usual phrase bonuses.
        let (path, name) = self.fields(entry);
        let mut score = 0;
        for word in self.text.split_whitespace() {
            if name.contains(word) {
                score += 1_000;
            } else if !path.contains(word) {
                return None;
            }
        }
        Some(score)
    }

    fn fields<'a>(&self, entry: &'a FileEntry) -> (&'a str, &'a str) {
        if self.respect_case {
            (&entry.path, entry.file_name())
        } else {
            entry.lower_path_and_name()
        }
    }
}

fn adjusted_score(
    entry: &FileEntry,
    base_score: i32,
    query: &QueryKey,
    accepted: &HashMap<String, u64>,
) -> i32 {
    let mut score = base_score;
    let (path, file_name) = query.fields(entry);
    let query = query.text.as_str();

    if path == query {
        score += 50_000;
    }
    if file_name == query {
        score += 30_000;
    }
    if path.starts_with(query) {
        score += 15_000;
    }
    if file_name.starts_with(query) {
        score += 10_000;
    } else if file_name.contains(query) {
        score += 7_500;
    }
    if path
        .split('/')
        .any(|component| component.starts_with(query))
    {
        score += 5_000;
    }
    if let Some(rank) = accepted.get(&entry.path) {
        score += (*rank).min(50_000) as i32;
    }
    if entry.kind == ItemKind::Dir {
        score -= 50;
    }
    score -= (entry.path.len() as i32).min(2_000);
    score
}

fn empty_query_score(entry: &FileEntry, accepted: &HashMap<String, u64>) -> i32 {
    let mut score = accepted
        .get(&entry.path)
        .map(|rank| (*rank).min(50_000) as i32)
        .unwrap_or_default();
    if entry.kind == ItemKind::Dir {
        score -= 1;
    }
    score
}

fn search_item(root: &Path, project: &str, kind: ItemKind, path: String, score: i32) -> Item {
    let relative = match kind {
        ItemKind::File => path.clone(),
        ItemKind::Dir => format!("{}/", path.trim_end_matches('/')),
    };
    let (label, insert_text) = if project.is_empty() {
        (relative.clone(), relative)
    } else {
        (
            format!("{project}/{relative}"),
            root.join(relative).to_string_lossy().into_owned(),
        )
    };
    Item {
        root: root.to_owned(),
        id: format!("{}:{}:{path}", root.display(), kind.as_str()),
        label,
        path,
        insert_text,
        kind,
        score,
    }
}

fn exact_path_item(key: &SearchKey, snapshot: &ProjectSnapshot) -> Option<Item> {
    // Directories share names, so an exact match must not hide the others.
    if key.query.is_empty() || key.query.contains("://") || key.source.only_directories() {
        return None;
    }
    let relative = safe_relative_path(&key.query).ok()?;
    let path = slash_path(&relative)?;
    let full_path = key.root.join(&relative);
    if snapshot
        .nested
        .iter()
        .any(|child| full_path.starts_with(child))
    {
        return None;
    }
    if key.source == SearchSource::Git {
        snapshot
            .entries
            .binary_search_by(|entry| entry.path.cmp(&path))
            .ok()?;
    }
    let kind = if full_path.is_file() {
        ItemKind::File
    } else if key.include_dirs && full_path.is_dir() {
        ItemKind::Dir
    } else {
        return None;
    };
    Some(search_item(&key.root, &key.label, kind, path, i32::MAX))
}

impl FileEntry {
    fn new(path: String, kind: ItemKind) -> Self {
        let lower_path = path
            .bytes()
            .any(|b| b.is_ascii_uppercase() || !b.is_ascii())
            .then(|| path.to_lowercase().into_boxed_str())
            .filter(|lower| **lower != path);
        let lower_file_name_start = lower_path
            .as_deref()
            .unwrap_or(&path)
            .rfind('/')
            .map_or(0, |idx| idx + 1);
        Self {
            path,
            lower_path,
            lower_file_name_start,
            kind,
        }
    }

    fn lower_path_and_name(&self) -> (&str, &str) {
        let path = self.lower_path.as_deref().unwrap_or(&self.path);
        (
            path,
            smelt_buffer::text::slice(path, self.lower_file_name_start..path.len()),
        )
    }

    fn file_name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

fn trim_path_input(path: &str) -> &str {
    let path = smelt_buffer::text::trim_whitespace(path);
    let end = smelt_buffer::cell_width::grapheme_indices(path)
        .rev()
        .take_while(|(_, grapheme)| *grapheme == "/")
        .map(|(start, _)| start)
        .last()
        .unwrap_or(path.len());
    &path[..end]
}

fn safe_relative_path(path: &str) -> Result<PathBuf, String> {
    let trimmed = trim_path_input(path);
    if trimmed.is_empty() {
        return Err("file accept path is empty".to_string());
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err("file accept path must be relative to the workspace".to_string());
    }

    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err("file accept path must not contain `..`".to_string());
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err("file accept path must be relative to the workspace".to_string());
            }
        }
    }
    if relative.as_os_str().is_empty() {
        return Err("file accept path is empty".to_string());
    }
    Ok(relative)
}

fn relative_slash_path(root: &Path, path: &Path) -> Option<String> {
    slash_path(path.strip_prefix(root).ok()?)
}

fn slash_path(path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().to_string()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn kind_rank(kind: ItemKind) -> u8 {
    match kind {
        ItemKind::Dir => 0,
        ItemKind::File => 1,
    }
}

fn normalize_cwd(cwd: &Path) -> PathBuf {
    if !cwd.is_absolute() {
        return cwd.to_path_buf();
    }
    std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_git(dir: &Path, args: &[&str]) -> bool {
        std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    pub(super) fn init_git(dir: &Path) -> bool {
        run_git(dir, &["init", "--quiet"])
    }

    fn tracked_request(root: &Path) -> SearchRequest {
        SearchRequest {
            query: String::new(),
            scope: SearchScope::directory(root.to_path_buf()),
            limit: 2,
            offset: 0,
            include_dirs: true,
            source: SearchSource::Git,
        }
    }

    fn wait_for_search(
        files: &mut WorkspaceFiles,
        request: &SearchRequest,
        total: usize,
    ) -> SearchResponse {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let response = files.search_interactive(request.clone()).unwrap();
            if response.ready && response.total_files == total {
                return response;
            }
            assert!(
                Instant::now() < deadline,
                "search did not settle: {response:#?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn tracked_search_is_bounded_separate_and_index_authoritative() {
        let project = tempfile::tempdir().unwrap();
        assert!(init_git(project.path()));
        std::fs::create_dir(project.path().join("target")).unwrap();
        for path in [
            "alpha.rs",
            "deleted.rs",
            "target/ignored.rs",
            "untracked.rs",
        ] {
            std::fs::write(project.path().join(path), "fn source() {}\n").unwrap();
        }
        std::fs::write(project.path().join(".gitignore"), "target/\n").unwrap();
        assert!(run_git(
            project.path(),
            &["add", "-f", "alpha.rs", "deleted.rs", "target/ignored.rs"]
        ));
        std::fs::remove_file(project.path().join("deleted.rs")).unwrap();
        let mut files = WorkspaceFiles::default();
        files.warmup(project.path()).unwrap();
        let mut request = tracked_request(project.path());
        let response = wait_for_search(&mut files, &request, 3);
        assert_eq!(response.total_matched, 3);
        assert_eq!(response.items.len(), 2);
        assert_eq!(response.total_dirs, 0);
        assert_eq!(files.projects.len(), 2);
        request.offset = 2;
        assert_eq!(wait_for_search(&mut files, &request, 3).items.len(), 1);
        request.offset = 0;
        for query in ["deleted.rs", "target/ignored.rs"] {
            request.query = query.to_string();
            let response = wait_for_search(&mut files, &request, 3);
            assert_eq!(response.items[0].path, query);
        }
        request.query = "untracked.rs".to_string();
        assert!(wait_for_search(&mut files, &request, 3).items.is_empty());
        request.source = SearchSource::Workspace;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let response = files.search_interactive(request.clone()).unwrap();
            if response.ready {
                assert_eq!(response.items[0].path, "untracked.rs");
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn tracked_search_outside_git_reports_error() {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("untracked.rs"), "").unwrap();
        let mut files = WorkspaceFiles::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let response = files
                .search_interactive(tracked_request(project.path()))
                .unwrap();
            if !response.scanning && !response.searching {
                assert!(!response.ready && response.items.is_empty());
                assert!(response.message.unwrap().contains("git ls-files failed"));
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn git_index_watcher_refreshes_normal_and_linked_worktrees() {
        for linked in [false, true] {
            let project = tempfile::tempdir().unwrap();
            assert!(init_git(project.path()));
            assert!(run_git(
                project.path(),
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "--allow-empty",
                    "-qm",
                    "fixture"
                ]
            ));
            let linked_dir = project.path().join("linked");
            let root = if linked {
                assert!(run_git(
                    project.path(),
                    &["worktree", "add", "--detach", linked_dir.to_str().unwrap()]
                ));
                &linked_dir
            } else {
                project.path()
            };
            std::fs::write(root.join(".gitignore"), "*.rs\n").unwrap();
            std::fs::write(root.join("added.rs"), "fn added() {}\n").unwrap();
            let mut files = WorkspaceFiles::default();
            let request = tracked_request(root);
            let workspace_request = SearchRequest {
                source: SearchSource::Workspace,
                ..request.clone()
            };
            wait_for_search(&mut files, &request, 0);
            wait_for_search(&mut files, &workspace_request, 1);
            let deadline = Instant::now() + Duration::from_secs(10);
            for source in [SearchSource::Git, SearchSource::Workspace] {
                let key = (normalize_cwd(root), source);
                while !files.projects[&key].snapshot().unwrap().watcher_ready {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            // No source-tree event occurs: both catalogs must observe the index rename.
            assert!(run_git(root, &["add", "-f", "added.rs"]));
            assert_eq!(
                wait_for_search(&mut files, &request, 1).items[0].path,
                "added.rs"
            );
            assert_eq!(
                wait_for_search(&mut files, &workspace_request, 2).total_matched,
                2
            );
            assert!(run_git(root, &["rm", "--cached", "-f", "added.rs"]));
            assert!(wait_for_search(&mut files, &request, 0).items.is_empty());
            assert_eq!(
                wait_for_search(&mut files, &workspace_request, 1).items[0].path,
                ".gitignore"
            );
            std::fs::write(root.join("rescanned.rs"), "").unwrap();
            assert!(run_git(root, &["add", "-f", "rescanned.rs"]));
            files.rescan(root).unwrap();
            assert_eq!(
                wait_for_search(&mut files, &request, 1).items[0].path,
                "rescanned.rs"
            );
        }
    }

    #[test]
    fn safe_relative_path_rejects_workspace_escape() {
        assert_eq!(
            safe_relative_path("src/main.rs").unwrap(),
            PathBuf::from("src/main.rs")
        );
        assert_eq!(
            safe_relative_path("./src/main.rs").unwrap(),
            PathBuf::from("src/main.rs")
        );
        assert_eq!(safe_relative_path("src/").unwrap(), PathBuf::from("src"));
        assert_eq!(trim_path_input("src/\u{301}/"), "src/\u{301}");
        assert_eq!(trim_path_input(" \u{301}src"), " \u{301}src");
        assert_eq!(trim_path_input("src\u{600} "), "src\u{600} ");
        assert!(safe_relative_path("/tmp/main.rs").is_err());
        assert!(safe_relative_path("../main.rs").is_err());
        assert!(safe_relative_path("src/../main.rs").is_err());
        assert!(safe_relative_path("").is_err());
    }

    #[test]
    fn search_item_uses_trailing_slash_for_directory_insert_text() {
        let item = search_item(Path::new("/app"), "", ItemKind::Dir, "src".to_string(), 1);
        assert_eq!(item.path, "src");
        assert_eq!(item.label, "src/");
        assert_eq!(item.insert_text, "src/");
    }

    #[test]
    fn rank_entries_finds_fuzzy_file_matches() {
        let entries = vec![
            FileEntry::new("src/lib.rs".to_string(), ItemKind::File),
            FileEntry::new("docs/readme.md".to_string(), ItemKind::File),
            FileEntry::new("crates/core/src/lua/api/fs.rs".to_string(), ItemKind::File),
        ];
        let ranked = rank_entries("fs", &entries, true, &HashMap::new());
        assert_eq!(entries[ranked[0].0].path, "crates/core/src/lua/api/fs.rs");
    }

    #[test]
    fn file_words_can_span_directories_in_either_order_and_prefer_the_name() {
        let entries = [
            "lua/resume/dialog.rs",
            "lua/dialog/resume.rs",
            "lua/dialog.rs",
            "resume.rs",
        ]
        .map(|path| FileEntry::new(path.into(), ItemKind::File));
        for query in ["lua resume", "resume lua"] {
            let ranked = rank_entries(query, &entries, false, &HashMap::new());
            assert_eq!(ranked.iter().map(|(i, _)| *i).collect::<Vec<_>>(), [1, 0]);
        }
    }

    #[test]
    fn file_only_pages_exclude_directories_before_ranking() {
        let entries = [
            FileEntry::new("main".into(), ItemKind::Dir),
            FileEntry::new("src/main.rs".into(), ItemKind::File),
            FileEntry::new("src/main".into(), ItemKind::Dir),
            FileEntry::new("İ/Main.rs".into(), ItemKind::File),
        ];
        let accepted = HashMap::from([("src/main.rs".into(), 50_000)]);
        let page = rank_entries_window("main", &entries, false, &accepted, 1, 1);
        assert_eq!(page.total, 2);
        assert_eq!(page.entries.len(), 1);
        let entry = &entries[page.entries[0].0];
        assert_eq!(entry.path, "İ/Main.rs");
        assert_eq!(entry.lower_path_and_name().1, "main.rs");
    }

    #[test]
    fn rank_entries_is_case_insensitive_for_lowercase_queries() {
        let entries = vec![
            FileEntry::new("README.md".to_string(), ItemKind::File),
            FileEntry::new("docs/readme.rs".to_string(), ItemKind::File),
        ];
        let ranked = rank_entries("readme", &entries, true, &HashMap::new());
        assert_eq!(ranked.len(), 2);
    }

    #[test]
    fn rank_entries_respects_case_once_query_has_uppercase() {
        let entries = vec![
            FileEntry::new("docs/readme.rs".to_string(), ItemKind::File),
            FileEntry::new("README.md".to_string(), ItemKind::File),
            FileEntry::new("src/ReadMe/mod.rs".to_string(), ItemKind::File),
        ];
        let ranked = rank_entries("README", &entries, true, &HashMap::new());
        let paths: Vec<_> = ranked
            .iter()
            .map(|(i, _)| entries[*i].path.as_str())
            .collect();
        assert_eq!(paths, ["README.md"]);
    }

    #[test]
    fn case_sensitive_query_earns_bonuses_only_on_exact_case() {
        let query = QueryKey::new("Cargo");
        let exact = FileEntry::new("Cargo.toml".to_string(), ItemKind::File);
        let other = FileEntry::new("cargo/Cxargo.toml".to_string(), ItemKind::File);
        let accepted = HashMap::new();
        let exact_score = adjusted_score(&exact, 0, &query, &accepted);
        let other_score = adjusted_score(&other, 0, &query, &accepted);
        assert!(
            exact_score > 10_000,
            "file-name prefix bonus applies: {exact_score}"
        );
        assert!(
            other_score < 0,
            "lowercase `cargo/` earns no bonus: {other_score}"
        );
    }

    #[test]
    fn new_project_state_reports_scanning_before_worker_publishes() {
        let state = ProjectState::new_scanning(ProjectKind::Filesystem);
        assert!(state.scanning);
        assert!(!state.warmup_complete);
        assert_eq!(state.watch, WatchState::Starting);
        assert_eq!(
            ProjectState::new_scanning(ProjectKind::Shallow).watch,
            WatchState::Off
        );
    }

    #[test]
    fn shallow_scan_stops_at_depth_limit() {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join("a/b/c")).unwrap();
        std::fs::write(project.path().join("a/b/near.rs"), "").unwrap();
        std::fs::write(project.path().join("a/b/c/deep.rs"), "").unwrap();
        let kind = ProjectKind::Shallow;
        let state = Arc::new(RwLock::new(ProjectState::new_scanning(kind)));
        let spec = ProjectSpec {
            root: project.path().to_path_buf(),
            kind,
            rules: Arc::new(FileRules::generated()),
        };
        scan_project(&spec, &state);
        let state = state.read().unwrap();
        let paths: Vec<_> = state.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"a/b/near.rs"), "{paths:?}");
        assert!(!paths.contains(&"a/b/c/deep.rs"), "{paths:?}");
    }

    #[test]
    fn directory_sources_list_checkouts_or_every_directory() {
        let home = tempfile::tempdir().unwrap();
        for dir in [
            "app",
            "code/app/.git",
            "code/app/src/vendor/.git",
            "code/notes",
            ".dotfiles/.git",
            ".cache/deep",
            "code/web/node_modules/pkg",
            "code/build/.git",
            "code/build/src",
        ] {
            std::fs::create_dir_all(home.path().join(dir)).unwrap();
        }
        std::fs::write(home.path().join("code/app.txt"), "").unwrap();
        let mut files = WorkspaceFiles::default();
        files.set_inline_budget(None);
        let mut paths_in = |root: &Path, source, query: &str| {
            let response = files
                .search_interactive(SearchRequest {
                    query: query.into(),
                    scope: SearchScope::directory(root.to_path_buf()),
                    limit: 50,
                    offset: 0,
                    include_dirs: false,
                    source,
                })
                .unwrap();
            let paths = response.items.into_iter().map(|item| item.path);
            paths.collect::<Vec<_>>()
        };
        // A root inside a checkout is searched as given.
        let inside = home.path().join("code/app/src");
        assert_eq!(paths_in(&inside, SearchSource::Directories, ""), ["vendor"]);
        assert_eq!(paths_in(&inside, SearchSource::Checkouts, ""), ["vendor"]);

        let mut paths = |source, query: &str| paths_in(home.path(), source, query);
        assert_eq!(
            paths(SearchSource::Checkouts, ""),
            [".dotfiles", "code/app", "code/build"]
        );
        assert_eq!(
            paths(SearchSource::Directories, ""),
            [
                ".cache",
                ".dotfiles",
                "app",
                "code",
                "code/app",
                "code/app/src",
                "code/app/src/vendor",
                "code/build",
                "code/build/src",
                "code/notes",
                "code/web",
            ]
        );
        let matches = paths(SearchSource::Directories, "app");
        assert_eq!(matches[..2], ["app", "code/app"]);
    }

    #[test]
    fn watcher_covers_directories_created_after_start() {
        let project = tempfile::tempdir().unwrap();
        let mut files = WorkspaceFiles::default();
        let request = SearchRequest {
            query: "fresh".to_string(),
            scope: SearchScope::directory(project.path().to_path_buf()),
            limit: 20,
            offset: 0,
            include_dirs: false,
            source: SearchSource::Workspace,
        };
        wait_for_search(&mut files, &request, 0);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !files.status(project.path()).unwrap().watcher_ready {
            assert!(Instant::now() < deadline, "watcher did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::create_dir_all(project.path().join("new/inner")).unwrap();
        std::fs::write(project.path().join("new/inner/first.rs"), "").unwrap();
        wait_for_search(&mut files, &request, 1);
        std::fs::write(project.path().join("new/inner/fresh.rs"), "").unwrap();
        let response = wait_for_search(&mut files, &request, 2);
        assert_eq!(response.items[0].path, "new/inner/fresh.rs");
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn project_over_watch_budget_rescans_on_search() {
        let project = tempfile::tempdir().unwrap();
        for dir in ["a", "b", "c"] {
            std::fs::create_dir(project.path().join(dir)).unwrap();
        }
        let mut files = WorkspaceFiles {
            watch_budget: 2,
            ..WorkspaceFiles::default()
        };
        let request = SearchRequest {
            query: "late".to_string(),
            scope: SearchScope::directory(project.path().to_path_buf()),
            limit: 20,
            offset: 0,
            include_dirs: false,
            source: SearchSource::Workspace,
        };
        wait_for_search(&mut files, &request, 0);
        let key = (normalize_cwd(project.path()), SearchSource::Workspace);
        let deadline = Instant::now() + Duration::from_secs(10);
        while files.projects[&key].state.read().unwrap().watch != WatchState::Off {
            assert!(Instant::now() < deadline, "watcher did not stop");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!files.status(project.path()).unwrap().watcher_ready);

        std::fs::write(project.path().join("a/late.rs"), "").unwrap();
        files.projects[&key].state.write().unwrap().scanned_at =
            Instant::now().checked_sub(UNWATCHED_RESCAN_AFTER);
        let response = wait_for_search(&mut files, &request, 1);
        assert_eq!(response.items[0].path, "a/late.rs");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn macos_watches_a_tree_of_any_size_with_one_path() {
        let project = tempfile::tempdir().unwrap();
        for dir in ["a", "b", "c"] {
            std::fs::create_dir(project.path().join(dir)).unwrap();
        }
        let mut files = WorkspaceFiles {
            watch_budget: 2,
            ..WorkspaceFiles::default()
        };
        let request = SearchRequest {
            query: "late".to_string(),
            scope: SearchScope::directory(project.path().to_path_buf()),
            limit: 20,
            offset: 0,
            include_dirs: false,
            source: SearchSource::Workspace,
        };
        wait_for_search(&mut files, &request, 0);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !files.status(project.path()).unwrap().watcher_ready {
            assert!(Instant::now() < deadline, "watcher did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::write(project.path().join("a/late.rs"), "").unwrap();
        let response = wait_for_search(&mut files, &request, 1);
        assert_eq!(response.items[0].path, "a/late.rs");
    }

    #[test]
    fn focus_drops_other_roots_and_warms_the_new_one() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let mut files = WorkspaceFiles::default();
        let members =
            |root| crate::projects::Projects::new(smelt_worktree::project_context(root, None));
        files.retain_projects(&members(first.path()));
        assert!(files.projects.is_empty(), "focus alone does not index");

        files.warmup(first.path()).unwrap();
        files.files(first.path(), SearchSource::Git).unwrap();
        files.retain_projects(&members(second.path()));
        let roots: Vec<_> = files.projects.keys().cloned().collect();
        assert_eq!(
            roots,
            [(normalize_cwd(second.path()), SearchSource::Workspace)]
        );
        assert!(files.file_lists.is_empty());
    }

    #[test]
    fn interactive_search_worker_starts_only_on_demand() {
        let project = tempfile::tempdir().unwrap();
        let mut files = WorkspaceFiles::default();
        assert!(files.search_workers.is_empty());
        files.warmup(project.path()).unwrap();
        assert!(files.search_workers.is_empty());
        wait_until_ready(&mut files, project.path());
        let request = SearchRequest {
            query: String::new(),
            scope: SearchScope::directory(project.path().to_path_buf()),
            limit: 20,
            offset: 0,
            include_dirs: false,
            source: SearchSource::Workspace,
        };
        files.search(request.clone()).unwrap();
        assert!(files.search_workers.is_empty());
        files.search_interactive(request).unwrap();
        assert_eq!(files.search_workers.len(), 1);
    }

    #[test]
    fn warmup_starts_background_scan() {
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("main.rs"), "").unwrap();

        let mut files = WorkspaceFiles::new(state.path().to_path_buf());
        files.warmup(project.path()).unwrap();
        assert_eq!(files.projects.len(), 1);
        wait_until_ready(&mut files, project.path());
    }

    #[test]
    fn scanner_finds_files_outside_git_repo() {
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        std::fs::write(project.path().join("src/main.rs"), "fn main() {}\n").unwrap();

        let mut files = WorkspaceFiles::new(state.path().to_path_buf());
        wait_until_ready(&mut files, project.path());
        let response = files
            .search(SearchRequest {
                query: "main".to_string(),
                scope: SearchScope::directory(project.path().to_path_buf()),
                limit: 20,
                offset: 0,
                include_dirs: false,
                source: SearchSource::Workspace,
            })
            .unwrap();

        assert!(
            response.items.iter().any(|item| item.path == "src/main.rs"),
            "response: {response:#?}"
        );
    }

    #[test]
    fn scanner_includes_hidden_project_files() {
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join(".github/workflows")).unwrap();
        std::fs::write(project.path().join(".github/workflows/ci.yml"), "").unwrap();

        let mut files = WorkspaceFiles::new(state.path().to_path_buf());
        wait_until_ready(&mut files, project.path());
        let response = files
            .search(SearchRequest {
                query: "ci".to_string(),
                scope: SearchScope::directory(project.path().to_path_buf()),
                limit: 20,
                offset: 0,
                include_dirs: false,
                source: SearchSource::Workspace,
            })
            .unwrap();

        assert!(
            response
                .items
                .iter()
                .any(|item| item.path == ".github/workflows/ci.yml"),
            "response: {response:#?}"
        );
    }

    #[test]
    fn git_scan_includes_tracked_files_inside_ignored_directories() {
        let project = tempfile::tempdir().unwrap();
        if !init_git(project.path()) {
            return;
        }
        let state = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join(".gitignore"), "tasks/\n").unwrap();
        std::fs::create_dir_all(project.path().join("roles/developer/tasks")).unwrap();
        std::fs::write(
            project.path().join("roles/developer/tasks/main.yml"),
            "---\n",
        )
        .unwrap();
        assert!(run_git(
            project.path(),
            &["add", "-f", "roles/developer/tasks/main.yml"]
        ));

        let mut files = WorkspaceFiles::new(state.path().to_path_buf());
        wait_until_ready(&mut files, project.path());
        for query in ["tasks", "main"] {
            let response = files
                .search(SearchRequest {
                    query: query.to_string(),
                    scope: SearchScope::directory(project.path().to_path_buf()),
                    limit: 20,
                    offset: 0,
                    include_dirs: false,
                    source: SearchSource::Workspace,
                })
                .unwrap();

            assert!(
                response
                    .items
                    .iter()
                    .any(|item| item.path == "roles/developer/tasks/main.yml"),
                "query {query:?} response: {response:#?}"
            );
        }
    }

    #[test]
    fn git_scan_includes_untracked_nonignored_files() {
        let project = tempfile::tempdir().unwrap();
        if !init_git(project.path()) {
            return;
        }
        let state = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        std::fs::write(project.path().join("src/new_file.rs"), "fn main() {}\n").unwrap();

        let mut files = WorkspaceFiles::new(state.path().to_path_buf());
        wait_until_ready(&mut files, project.path());
        let response = files
            .search(SearchRequest {
                query: "new_file".to_string(),
                scope: SearchScope::directory(project.path().to_path_buf()),
                limit: 20,
                offset: 0,
                include_dirs: false,
                source: SearchSource::Workspace,
            })
            .unwrap();

        assert!(
            response
                .items
                .iter()
                .any(|item| item.path == "src/new_file.rs"),
            "response: {response:#?}"
        );
    }

    #[test]
    fn git_scan_prunes_skipped_dirs() {
        let project = tempfile::tempdir().unwrap();
        if !init_git(project.path()) {
            return;
        }
        let state = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join("target/debug")).unwrap();
        std::fs::write(project.path().join("target/debug/generated.log"), "noise\n").unwrap();
        std::fs::write(project.path().join("target/kept.txt"), "tracked\n").unwrap();
        assert!(run_git(project.path(), &["add", "-f", "target/kept.txt"]));

        let mut files = WorkspaceFiles::new(state.path().to_path_buf());
        wait_until_ready(&mut files, project.path());
        let generated = files
            .search(SearchRequest {
                query: "generated".to_string(),
                scope: SearchScope::directory(project.path().to_path_buf()),
                limit: 20,
                offset: 0,
                include_dirs: false,
                source: SearchSource::Workspace,
            })
            .unwrap();
        assert!(generated.items.is_empty(), "response: {generated:#?}");

        let tracked = files
            .search(SearchRequest {
                query: "kept".to_string(),
                scope: SearchScope::directory(project.path().to_path_buf()),
                limit: 20,
                offset: 0,
                include_dirs: false,
                source: SearchSource::Workspace,
            })
            .unwrap();
        assert!(tracked.items.is_empty(), "response: {tracked:#?}");
    }

    #[test]
    fn ignored_untracked_files_require_exact_path() {
        let project = tempfile::tempdir().unwrap();
        if !init_git(project.path()) {
            return;
        }
        let state = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join(".gitignore"), "ignored/\n").unwrap();
        std::fs::create_dir_all(project.path().join("ignored")).unwrap();
        std::fs::write(project.path().join("ignored/secret.txt"), "secret\n").unwrap();

        let mut files = WorkspaceFiles::new(state.path().to_path_buf());
        wait_until_ready(&mut files, project.path());
        let fuzzy = files
            .search(SearchRequest {
                query: "secret".to_string(),
                scope: SearchScope::directory(project.path().to_path_buf()),
                limit: 20,
                offset: 0,
                include_dirs: false,
                source: SearchSource::Workspace,
            })
            .unwrap();
        assert!(fuzzy.items.is_empty(), "response: {fuzzy:#?}");

        let exact = files
            .search(SearchRequest {
                query: "ignored/secret.txt".to_string(),
                scope: SearchScope::directory(project.path().to_path_buf()),
                limit: 20,
                offset: 0,
                include_dirs: false,
                source: SearchSource::Workspace,
            })
            .unwrap();
        assert_eq!(exact.items[0].path, "ignored/secret.txt");
    }

    #[test]
    fn non_git_scan_ignores_gitignore_files() {
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join(".gitignore"), "tasks/\n").unwrap();
        std::fs::create_dir_all(project.path().join("roles/developer/tasks")).unwrap();
        std::fs::write(
            project.path().join("roles/developer/tasks/main.yml"),
            "---\n",
        )
        .unwrap();

        let mut files = WorkspaceFiles::new(state.path().to_path_buf());
        wait_until_ready(&mut files, project.path());
        let response = files
            .search(SearchRequest {
                query: "main".to_string(),
                scope: SearchScope::directory(project.path().to_path_buf()),
                limit: 20,
                offset: 0,
                include_dirs: false,
                source: SearchSource::Workspace,
            })
            .unwrap();

        assert!(
            response
                .items
                .iter()
                .any(|item| item.path == "roles/developer/tasks/main.yml"),
            "response: {response:#?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn scanner_follows_workspace_symlinked_directories() {
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join("shared/tasks")).unwrap();
        std::fs::write(project.path().join("shared/tasks/main.yml"), "---\n").unwrap();
        std::fs::create_dir_all(project.path().join("roles/developer")).unwrap();
        std::os::unix::fs::symlink(
            project.path().join("shared/tasks"),
            project.path().join("roles/developer/tasks"),
        )
        .unwrap();

        let mut files = WorkspaceFiles::new(state.path().to_path_buf());
        wait_until_ready(&mut files, project.path());
        for query in ["tasks", "main"] {
            let response = files
                .search(SearchRequest {
                    query: query.to_string(),
                    scope: SearchScope::directory(project.path().to_path_buf()),
                    limit: 20,
                    offset: 0,
                    include_dirs: false,
                    source: SearchSource::Workspace,
                })
                .unwrap();

            assert!(
                response
                    .items
                    .iter()
                    .any(|item| item.path == "roles/developer/tasks/main.yml"),
                "query {query:?} response: {response:#?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn scanner_skips_symlinked_directories_outside_workspace() {
        let project = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("leaked.yml"), "---\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), project.path().join("outside")).unwrap();

        let mut files = WorkspaceFiles::new(state.path().to_path_buf());
        wait_until_ready(&mut files, project.path());
        let response = files
            .search(SearchRequest {
                query: "leaked".to_string(),
                scope: SearchScope::directory(project.path().to_path_buf()),
                limit: 20,
                offset: 0,
                include_dirs: false,
                source: SearchSource::Workspace,
            })
            .unwrap();

        assert!(response.items.is_empty(), "response: {response:#?}");
    }

    #[test]
    fn search_finds_files_after_background_scan() {
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        std::fs::write(project.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(project.path().join("src/lib.rs"), "pub fn lib() {}\n").unwrap();
        std::fs::write(project.path().join("README.md"), "workspace\n").unwrap();

        let mut files = WorkspaceFiles::new(state.path().to_path_buf());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut last = None;

        let item = loop {
            let response = files
                .search(SearchRequest {
                    query: "main".to_string(),
                    scope: SearchScope::directory(project.path().to_path_buf()),
                    limit: 20,
                    offset: 0,
                    include_dirs: true,
                    source: SearchSource::Workspace,
                })
                .unwrap();
            if let Some(item) = response
                .items
                .iter()
                .find(|item| item.path == "src/main.rs")
                .cloned()
            {
                break item;
            }
            if std::time::Instant::now() >= deadline {
                panic!("timed out waiting for indexed file; last response: {last:#?}");
            }
            last = Some(response);
            std::thread::sleep(Duration::from_millis(25));
        };

        assert_eq!(item.kind, ItemKind::File);
        assert_eq!(item.label, "src/main.rs");
        assert_eq!(item.insert_text, "src/main.rs");

        let status = files.status(project.path()).unwrap();
        assert!(status.initialized);
        assert!(status.files >= 3, "status: {status:#?}");
        assert!(status.warmup_complete, "status: {status:#?}");
    }

    #[test]
    fn search_interactive_answers_within_the_inline_budget() {
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("main.rs"), "").unwrap();

        let mut files = WorkspaceFiles::new(state.path().to_path_buf());
        wait_until_ready(&mut files, project.path());
        files.search_workers.insert(
            normalize_cwd(project.path()),
            SearchWorker::new(Some(Duration::from_secs(5))),
        );
        let response = files
            .search_interactive(SearchRequest {
                query: "main".to_string(),
                scope: SearchScope::directory(project.path().to_path_buf()),
                limit: 20,
                offset: 0,
                include_dirs: false,
                source: SearchSource::Workspace,
            })
            .unwrap();
        assert!(!response.searching, "response: {response:#?}");
        assert!(
            response.items.iter().any(|item| item.path == "main.rs"),
            "response: {response:#?}"
        );
    }

    #[test]
    fn search_interactive_returns_pending_then_result() {
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        std::fs::write(project.path().join("src/main.rs"), "fn main() {}\n").unwrap();

        let mut files = WorkspaceFiles::new(state.path().to_path_buf());
        wait_until_ready(&mut files, project.path());
        files.search_workers.insert(
            normalize_cwd(project.path()),
            SearchWorker::new(Some(Duration::ZERO)),
        );

        let request = SearchRequest {
            query: "main".to_string(),
            scope: SearchScope::directory(project.path().to_path_buf()),
            limit: 20,
            offset: 0,
            include_dirs: true,
            source: SearchSource::Workspace,
        };
        let first = files.search_interactive(request.clone()).unwrap();
        assert!(first.searching, "first response: {first:#?}");
        assert!(first.items.is_empty(), "first response: {first:#?}");

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let response = files.search_interactive(request.clone()).unwrap();
            if !response.searching {
                assert!(
                    response.items.iter().any(|item| item.path == "src/main.rs"),
                    "response: {response:#?}"
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for interactive search"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn accept_promotes_recent_paths() {
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("alpha.rs"), "").unwrap();
        std::fs::write(project.path().join("zeta.rs"), "").unwrap();

        let mut files = WorkspaceFiles::new(state.path().to_path_buf());
        wait_until_ready(&mut files, project.path());
        files
            .accept(AcceptRequest {
                cwd: project.path().to_path_buf(),
                path: "zeta.rs".to_string(),
            })
            .unwrap();

        let response = files
            .search(SearchRequest {
                query: String::new(),
                scope: SearchScope::directory(project.path().to_path_buf()),
                limit: 10,
                offset: 0,
                include_dirs: false,
                source: SearchSource::Workspace,
            })
            .unwrap();
        assert_eq!(response.items[0].path, "zeta.rs");
    }

    #[test]
    fn rescan_finds_new_files() {
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("old.rs"), "").unwrap();

        let mut files = WorkspaceFiles::new(state.path().to_path_buf());
        wait_until_ready(&mut files, project.path());
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        std::fs::write(project.path().join("src/new_file.rs"), "").unwrap();
        files.rescan(project.path()).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let response = files
                .search(SearchRequest {
                    query: "new_file".to_string(),
                    scope: SearchScope::directory(project.path().to_path_buf()),
                    limit: 10,
                    offset: 0,
                    include_dirs: false,
                    source: SearchSource::Workspace,
                })
                .unwrap();
            if response
                .items
                .iter()
                .any(|item| item.path == "src/new_file.rs")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for rescan: {response:#?}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    #[ignore = "manual in-memory workspace file fuzzy-search benchmark; prefer `cargo xtask bench-file-search`"]
    fn workspace_file_search_benchmark_suite() {
        let runs = file_search_bench_runs();
        let entries_count = file_search_bench_entries();
        let include_dirs = file_search_bench_include_dirs();
        let queries = file_search_bench_queries();
        let entries = synthetic_file_entries(entries_count);

        eprintln!(
            "FILE_SEARCH_BENCH runs={runs} entries={} include_dirs={} queries={}",
            entries.len(),
            include_dirs,
            queries.join(",")
        );
        eprintln!(
            "| query          | matched | first path                                           |   total ms |    rank ms |   items ms |"
        );
        eprintln!(
            "|----------------|---------|------------------------------------------------------|------------|------------|------------|"
        );

        for query in queries {
            let _warmup = run_file_search_bench_sample(&entries, &query, include_dirs);
            let mut samples = Vec::with_capacity(runs);
            for run in 0..runs {
                let sample = run_file_search_bench_sample(&entries, &query, include_dirs);
                eprintln!(
                    "FILE_SEARCH_BENCH_SAMPLE query={} run={} entries={} matched={} first_path={} total_ms={:.3} rank_ms={:.3} items_ms={:.3} allocs={} bytes_allocated={} peak_bytes={}",
                    query,
                    run + 1,
                    entries.len(),
                    sample.matched,
                    sample.first_path,
                    sample.total_ms,
                    sample.rank_ms,
                    sample.items_ms,
                    sample.allocs,
                    sample.bytes_allocated,
                    sample.peak_bytes,
                );
                samples.push(sample);
            }
            print_file_search_bench_summary(&query, entries.len(), include_dirs, &samples);
        }
    }

    #[derive(Clone, Debug)]
    struct FileSearchBenchSample {
        matched: usize,
        first_path: String,
        total_ms: f64,
        rank_ms: f64,
        items_ms: f64,
        allocs: u64,
        bytes_allocated: u64,
        peak_bytes: usize,
    }

    use smelt_test_support::bench::Stats as BenchStats;

    fn file_search_bench_runs() -> usize {
        env_usize("SMELT_FILE_SEARCH_BENCH_RUNS", 10)
    }

    fn file_search_bench_entries() -> usize {
        env_usize("SMELT_FILE_SEARCH_BENCH_ENTRIES", 500_000)
    }

    fn file_search_bench_include_dirs() -> bool {
        std::env::var("SMELT_FILE_SEARCH_BENCH_INCLUDE_DIRS")
            .ok()
            .as_deref()
            != Some("0")
    }

    fn file_search_bench_queries() -> Vec<String> {
        std::env::var("SMELT_FILE_SEARCH_BENCH_QUERIES")
            .ok()
            .filter(|queries| !queries.trim().is_empty())
            .map(|queries| {
                queries
                    .split(',')
                    .map(str::trim)
                    .filter(|query| !query.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .filter(|queries| !queries.is_empty())
            .unwrap_or_else(|| {
                [
                    "main",
                    "widget",
                    "config",
                    "controller",
                    "bench",
                    "zzz_nomatch",
                ]
                .into_iter()
                .map(str::to_string)
                .collect()
            })
    }

    fn env_usize(name: &str, default: usize) -> usize {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(default)
    }

    fn synthetic_file_entries(count: usize) -> Vec<FileEntry> {
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let kind = if i % 25 == 0 {
                ItemKind::Dir
            } else {
                ItemKind::File
            };
            entries.push(FileEntry::new(synthetic_path(i, kind), kind));
        }
        entries
    }

    fn synthetic_path(i: usize, kind: ItemKind) -> String {
        if kind == ItemKind::Dir {
            return match i % 6 {
                0 => format!("crates/crate_{:04}/src/dir_{i:06}", i % 1_000),
                1 => format!("packages/app_{:04}/src/components/dir_{i:06}", i % 2_000),
                2 => format!("services/api_{:04}/controllers/dir_{i:06}", i % 1_500),
                3 => format!("docs/guide/section_{:04}/dir_{i:06}", i % 800),
                4 => format!("tests/fixtures/project_{:04}/dir_{i:06}", i % 1_200),
                _ => format!("home/library/cache/project_{:04}/dir_{i:06}", i % 5_000),
            };
        }
        match i % 8 {
            0 => format!("crates/crate_{:04}/src/main_{i:06}.rs", i % 1_000),
            1 => format!("crates/core/src/workspace/module_{i:06}.rs"),
            2 => format!(
                "packages/app_{:04}/src/components/Widget{i:06}.tsx",
                i % 2_000
            ),
            3 => format!(
                "packages/app_{:04}/src/config/environment_{i:06}.ts",
                i % 2_000
            ),
            4 => format!(
                "services/api_{:04}/controllers/UserController{i:06}.go",
                i % 1_500
            ),
            5 => format!("docs/guide/section_{:04}/benchmark_{i:06}.md", i % 800),
            6 => format!(
                "tests/fixtures/project_{:04}/snapshot_{i:06}.json",
                i % 1_200
            ),
            _ => format!("home/library/cache/tool/cache_entry_{i:06}.dat"),
        }
    }

    fn run_file_search_bench_sample(
        entries: &[FileEntry],
        query: &str,
        include_dirs: bool,
    ) -> FileSearchBenchSample {
        smelt_perf::alloc::set_enabled(true);
        let alloc_start = smelt_perf::alloc::snapshot();
        let total_start = std::time::Instant::now();
        let rank_start = std::time::Instant::now();
        let ranked = rank_entries_window(query, entries, include_dirs, &HashMap::new(), 0, 200);
        let rank_ms = elapsed_ms(rank_start.elapsed());
        let matched = ranked.total;

        let items_start = std::time::Instant::now();
        let items = ranked
            .entries
            .iter()
            .map(|(index, score)| {
                let entry = &entries[*index];
                search_item(
                    Path::new("/bench"),
                    "",
                    entry.kind,
                    entry.path.clone(),
                    *score,
                )
            })
            .collect::<Vec<_>>();
        std::hint::black_box(&items);
        let items_ms = elapsed_ms(items_start.elapsed());
        let total_ms = elapsed_ms(total_start.elapsed());
        let first_path = items
            .first()
            .map(|item| item.path.clone())
            .unwrap_or_else(|| "-".to_string());
        let alloc = smelt_perf::alloc::delta(alloc_start, smelt_perf::alloc::snapshot());
        smelt_perf::alloc::set_enabled(false);

        FileSearchBenchSample {
            matched,
            first_path,
            total_ms,
            rank_ms,
            items_ms,
            allocs: alloc.allocs,
            bytes_allocated: alloc.bytes_allocated,
            peak_bytes: alloc.peak_bytes,
        }
    }

    fn elapsed_ms(elapsed: std::time::Duration) -> f64 {
        elapsed.as_secs_f64() * 1_000.0
    }

    fn print_file_search_bench_summary(
        query: &str,
        entries: usize,
        include_dirs: bool,
        samples: &[FileSearchBenchSample],
    ) {
        let total = BenchStats::from(
            &samples
                .iter()
                .map(|sample| sample.total_ms)
                .collect::<Vec<_>>(),
        );
        let rank = BenchStats::from(
            &samples
                .iter()
                .map(|sample| sample.rank_ms)
                .collect::<Vec<_>>(),
        );
        let items = BenchStats::from(
            &samples
                .iter()
                .map(|sample| sample.items_ms)
                .collect::<Vec<_>>(),
        );
        let sample = &samples[0];
        eprintln!(
            "| {:<14} | {:>7} | {:<52} | {:>10} | {:>10} | {:>10} |",
            query,
            sample.matched,
            truncate(&sample.first_path, 52),
            total.display(),
            rank.display(),
            items.display(),
        );
        eprintln!(
            "FILE_SEARCH_BENCH_SUMMARY query={} runs={} entries={} include_dirs={} matched={} first_path={} total_mean_ms={:.3} total_stddev_ms={:.3} total_min_ms={:.3} total_max_ms={:.3} rank_mean_ms={:.3} rank_stddev_ms={:.3} items_mean_ms={:.3} items_stddev_ms={:.3} allocs={} bytes_allocated={} peak_bytes={}",
            query,
            samples.len(),
            entries,
            include_dirs,
            sample.matched,
            sample.first_path,
            total.mean,
            total.stddev,
            total.min,
            total.max,
            rank.mean,
            rank.stddev,
            items.mean,
            items.stddev,
            sample.allocs,
            sample.bytes_allocated,
            sample.peak_bytes,
        );
    }

    fn truncate(s: &str, max_len: usize) -> String {
        smelt_transcript::content::width::truncate_to_cells(s, max_len, "…")
    }

    fn wait_until_ready(files: &mut WorkspaceFiles, cwd: &Path) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let status = files.status(cwd).unwrap();
            if status.warmup_complete && !status.scanning {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for workspace file scan: {status:#?}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}
