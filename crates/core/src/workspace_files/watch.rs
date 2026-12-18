//! Keeps an index current: watches the directories its tree covers and the
//! git index, and asks the project worker to scan again when they change.

use super::{ProjectSpec, SharedProjectState, Tree, WatchState};
use crate::fs_watch::Signal as WorkerMsg;
use notify::{Config as NotifyConfig, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

/// Directory watches a project may hold where the OS limit is unknown.
const DEFAULT_WATCH_BUDGET: usize = 32_768;
/// Fraction of the per-user inotify limit a project may hold, so one large
/// tree cannot starve other watchers of this user.
const WATCH_BUDGET_DIVISOR: usize = 4;
const INOTIFY_MAX_USER_WATCHES: &str = "/proc/sys/fs/inotify/max_user_watches";

#[derive(Debug)]
pub(super) struct WorkspaceWatcher {
    tx: mpsc::Sender<WatcherCommand>,
}

#[derive(Debug)]
enum WatcherCommand {
    WatchDir(PathBuf),
    Forget(PathBuf),
    Shutdown,
}

impl Drop for WorkspaceWatcher {
    fn drop(&mut self) {
        let _ = self.tx.send(WatcherCommand::Shutdown);
    }
}

pub(super) fn start_watcher(
    spec: ProjectSpec,
    budget: usize,
    tx: mpsc::Sender<WorkerMsg>,
    state: SharedProjectState,
) -> Option<WorkspaceWatcher> {
    let (watch_tx, watch_rx) = mpsc::channel();
    let manager_tx = watch_tx.clone();
    std::thread::Builder::new()
        .name("smelt-workspace-watcher".into())
        .spawn(move || run_watcher(spec, budget, tx, state, manager_tx, watch_rx))
        .ok()?;
    Some(WorkspaceWatcher { tx: watch_tx })
}

fn git_index_path(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let contents = std::fs::read_to_string(dot_git).ok()?;
        root.join(contents.trim().strip_prefix("gitdir: ")?)
    };
    Some(std::fs::canonicalize(git_dir).ok()?.join("index"))
}

/// Directory watches a project may hold: a share of the per-user inotify
/// limit where the OS has one.
pub(super) fn watch_budget() -> usize {
    std::fs::read_to_string(INOTIFY_MAX_USER_WATCHES)
        .ok()
        .and_then(|max| max.trim().parse::<usize>().ok())
        .map_or(DEFAULT_WATCH_BUDGET, |max| max / WATCH_BUDGET_DIVISOR)
}

fn run_watcher(
    spec: ProjectSpec,
    budget: usize,
    worker_tx: mpsc::Sender<WorkerMsg>,
    state: SharedProjectState,
    watch_tx: mpsc::Sender<WatcherCommand>,
    watch_rx: mpsc::Receiver<WatcherCommand>,
) {
    let tree = spec.watched_tree();
    let root = spec.root;
    let index = git_index_path(&root);
    let watch_index = index.clone();
    let mut coverage = tree.clone().map(|tree| TreeCoverage::new(tree, budget));
    let recursive = matches!(coverage, Some(TreeCoverage::Recursive));
    let watched_dirs = tree.clone().filter(|_| !recursive);
    let mut tree_events = tree.map(|tree| TreeEvents::new(tree, recursive));
    let event_worker_tx = worker_tx.clone();
    let mut watcher = match RecommendedWatcher::new(
        move |res: notify::Result<notify::Event>| {
            let Ok(event) = res else { return };
            let index_changed = !matches!(event.kind, EventKind::Access(_))
                && watch_index
                    .as_ref()
                    .is_some_and(|index| event.paths.contains(index));
            let tree_changed = tree_events
                .as_mut()
                .is_some_and(|events| events.relevant(&event));
            if index_changed || tree_changed {
                let _ = event_worker_tx.send(WorkerMsg::Changed);
            }
            if let Some(tree) = &watched_dirs {
                forward_directory_changes(tree, &event, &watch_tx);
            }
        },
        NotifyConfig::default(),
    ) {
        Ok(watcher) => watcher,
        Err(err) => return stop_watching(&state, &root, &err.to_string()),
    };

    // Watch the directory because Git replaces index through an atomic rename.
    let index_watched = index
        .as_ref()
        .and_then(|path| path.parent())
        .is_some_and(|dir| watcher.watch(dir, RecursiveMode::NonRecursive).is_ok());
    let started = match &mut coverage {
        Some(TreeCoverage::Recursive) => watcher
            .watch(&root, RecursiveMode::Recursive)
            .map_err(|err| err.to_string()),
        Some(TreeCoverage::Dirs(tree)) => tree.add(&mut watcher, &root).map(|_| ()),
        None if index_watched => Ok(()),
        None => Err("git index is not watchable".to_string()),
    };
    if let Err(reason) = started {
        return stop_watching(&state, &root, &reason);
    }
    if let Ok(mut state) = state.write() {
        state.watch = WatchState::Watching;
    }

    while let Ok(command) = watch_rx.recv() {
        match (command, coverage.as_mut()) {
            (WatcherCommand::WatchDir(path), Some(TreeCoverage::Dirs(tree))) => {
                match tree.add(&mut watcher, &path) {
                    Ok(true) => {
                        // The creation event may have triggered a scan before the new
                        // watches were installed. Pick up writes missed in that gap.
                        let _ = worker_tx.send(WorkerMsg::Changed);
                    }
                    Ok(false) => {}
                    Err(reason) => return stop_watching(&state, &root, &reason),
                }
            }
            (WatcherCommand::Forget(path), Some(TreeCoverage::Dirs(tree))) => tree.forget(&path),
            (WatcherCommand::Shutdown, _) => break,
            (WatcherCommand::WatchDir(_) | WatcherCommand::Forget(_), _) => {}
        }
    }
}

/// How a watcher follows a project tree. FSEvents follows a whole tree from
/// one path, and every path costs it file descriptors, so macOS watches the
/// root recursively. inotify needs a watch per directory, so other platforms
/// add one per directory, within a budget.
enum TreeCoverage {
    Recursive,
    Dirs(Box<WatchedTree>),
}

impl TreeCoverage {
    fn new(tree: Tree, budget: usize) -> Self {
        if cfg!(target_os = "macos") {
            Self::Recursive
        } else {
            Self::Dirs(Box::new(WatchedTree::new(tree, budget)))
        }
    }
}

/// Give up on watching `root`: the caller drops the watcher, which frees all
/// its OS watches, and searches rescan the index when it gets stale.
fn stop_watching(state: &SharedProjectState, root: &Path, reason: &str) {
    protocol::log::entry(
        protocol::log::Level::Warn,
        "workspace_watch_stopped",
        &serde_json::json!({ "root": root, "reason": reason }),
    );
    if let Ok(mut state) = state.write() {
        state.watch = WatchState::Off;
    }
}

/// Ask the watcher thread to cover new directories and forget removed ones.
fn forward_directory_changes(
    tree: &Tree,
    event: &notify::Event,
    tx: &mpsc::Sender<WatcherCommand>,
) {
    use notify::event::RemoveKind;
    match event.kind {
        EventKind::Create(_) | EventKind::Modify(_) => {
            for path in &event.paths {
                if path.is_dir() && tree.admits(path, true) {
                    let _ = tx.send(WatcherCommand::WatchDir(path.clone()));
                }
            }
        }
        EventKind::Remove(RemoveKind::File) => {}
        EventKind::Remove(_) => {
            for path in &event.paths {
                let _ = tx.send(WatcherCommand::Forget(path.clone()));
            }
        }
        _ => {}
    }
}

/// The directories a project watches, held within a budget so one large
/// tree cannot exhaust the OS watch limit.
struct WatchedTree {
    tree: Tree,
    budget: usize,
    dirs: HashSet<PathBuf>,
}

impl WatchedTree {
    fn new(tree: Tree, budget: usize) -> Self {
        Self {
            tree,
            budget,
            dirs: HashSet::new(),
        }
    }

    /// Watch `start` and its descendants. On error the caller drops the
    /// watcher, releasing all watches and switching to periodic rescans.
    fn add(&mut self, watcher: &mut RecommendedWatcher, start: &Path) -> Result<bool, String> {
        if self.dirs.contains(start) || !self.tree.covers_dir(start) {
            return Ok(false);
        }
        let previous_count = self.dirs.len();
        // Watch each parent before listing its children. A directory created
        // during the walk is then either listed or reported by the watcher.
        for dir in self.tree.dirs(start) {
            if self.dirs.contains(&dir) {
                continue;
            }
            if self.dirs.len() >= self.budget {
                return Err(format!("more than {} directories to watch", self.budget));
            }
            match watcher.watch(&dir, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    self.dirs.insert(dir);
                }
                Err(err) if matches!(err.kind, notify::ErrorKind::MaxFilesWatch) => {
                    return Err(err.to_string());
                }
                Err(err) if dir == self.tree.root() => return Err(err.to_string()),
                // The directory vanished or is unreadable; nothing to watch.
                Err(_) => {}
            }
        }
        Ok(self.dirs.len() > previous_count)
    }

    fn forget(&mut self, dir: &Path) {
        self.dirs.remove(dir);
    }
}

/// Which events of a watched tree change its index.
struct TreeEvents {
    tree: Tree,
    /// Whether each directory is one Git ignores, by path. Set when the watch
    /// covers the whole tree, so the events of ignored directories arrive and
    /// are dropped here; a watch per directory never covers them. Removed
    /// directories are forgotten.
    ignored_dirs: Option<HashMap<PathBuf, bool>>,
}

impl TreeEvents {
    fn new(tree: Tree, recursive: bool) -> Self {
        Self {
            ignored_dirs: (recursive && tree.git_ignore()).then(HashMap::new),
            tree,
        }
    }

    fn relevant(&mut self, event: &notify::Event) -> bool {
        match event.kind {
            EventKind::Access(_) | EventKind::Modify(notify::event::ModifyKind::Metadata(_)) => {
                return false;
            }
            EventKind::Remove(_) => {
                if let Some(ignored_dirs) = &mut self.ignored_dirs {
                    for path in &event.paths {
                        ignored_dirs.remove(path);
                    }
                }
            }
            _ => {}
        }
        // A changed ignore file changes which files the index holds, and
        // which directories are ignored. Those in skipped or ignored
        // directories change neither.
        let ignore_changed = self.tree.git_ignore()
            && event.paths.iter().any(|path| {
                path.ends_with(".git/info/exclude")
                    || (path.file_name().is_some_and(|name| name == ".gitignore")
                        && self.relevant_path(path))
            });
        if ignore_changed {
            if let Some(ignored_dirs) = &mut self.ignored_dirs {
                ignored_dirs.clear();
            }
            return true;
        }
        event.paths.is_empty() || event.paths.iter().any(|path| self.relevant_path(path))
    }

    fn relevant_path(&mut self, path: &Path) -> bool {
        let as_file = self.tree.admits(path, false);
        let as_dir = self.tree.admits(path, true);
        let admitted = if as_file == as_dir || !path.is_dir() {
            as_file
        } else {
            as_dir
        };
        if !admitted {
            return false;
        }
        let Some(ignored_dirs) = &mut self.ignored_dirs else {
            return true;
        };
        let Ok(relative) = path.strip_prefix(self.tree.root()) else {
            return true;
        };
        // Check from the root down, so the first ignored directory ends the
        // check before anything below it is looked up.
        let mut dirs = relative.components();
        dirs.next_back();
        let mut dir = self.tree.root().to_path_buf();
        for component in dirs {
            dir.push(component);
            if is_ignored_dir(&self.tree, ignored_dirs, &dir) {
                return false;
            }
        }
        true
    }
}

/// Whether Git ignores the directory `dir`. Only existing directories are
/// remembered: a removed one may come back without being ignored.
fn is_ignored_dir(tree: &Tree, known: &mut HashMap<PathBuf, bool>, dir: &Path) -> bool {
    if let Some(&ignored) = known.get(dir) {
        return ignored;
    }
    if !dir.is_dir() {
        return false;
    }
    let ignored = tree.git_ignores(dir);
    known.insert(dir.to_path_buf(), ignored);
    ignored
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace_files::tests::init_git;
    use smelt_tools::file_rules::FileRules;
    use std::sync::Arc;

    #[test]
    fn watcher_ignores_changes_in_skipped_directories() {
        let root = PathBuf::from("/workspace");
        let tree = Tree::new(&root, &Arc::new(FileRules::generated()), false);
        let mut events = TreeEvents::new(tree, false);
        assert!(!events.relevant(&created(root.join("target/kept.txt"))));
        assert!(events.relevant(&created(root.join("src/main.rs"))));
    }

    fn created(path: PathBuf) -> notify::Event {
        notify::Event {
            kind: EventKind::Create(notify::event::CreateKind::File),
            paths: vec![path],
            attrs: Default::default(),
        }
    }

    #[test]
    fn recursive_git_watch_drops_events_of_ignored_directories() {
        let project = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        assert!(init_git(&root));
        std::fs::write(root.join(".gitignore"), "results/\n").unwrap();
        std::fs::create_dir_all(root.join("results/run")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let tree = Tree::new(&root, &Arc::new(FileRules::generated()), true);
        let mut events = TreeEvents::new(tree, true);
        assert!(!events.relevant(&created(root.join("results/run/log.txt"))));
        // The ignored directory ends the lookup before its subdirectories.
        let known = events.ignored_dirs.as_ref().unwrap();
        assert!(!known.contains_key(&root.join("results/run")));
        assert!(events.relevant(&created(root.join("src/main.rs"))));
        // Git reads no ignore files in ignored or skipped directories.
        assert!(!events.relevant(&created(root.join("results/.gitignore"))));
        assert!(!events.relevant(&created(root.join("target/.gitignore"))));
        // The files of a removed directory still change the index.
        assert!(events.relevant(&created(root.join("gone/main.rs"))));

        std::fs::write(root.join(".gitignore"), "").unwrap();
        assert!(events.relevant(&created(root.join(".gitignore"))));
        assert!(events.relevant(&created(root.join("results/run/log.txt"))));

        let exclude = root.join(".git/info/exclude");
        std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        std::fs::write(&exclude, "results/\n").unwrap();
        assert!(events.relevant(&created(exclude)));
        assert!(!events.relevant(&created(root.join("results/run/log.txt"))));

        // Removed directories are forgotten.
        std::fs::remove_dir_all(root.join("results")).unwrap();
        events.relevant(&notify::Event {
            kind: EventKind::Remove(notify::event::RemoveKind::Folder),
            paths: vec![root.join("results")],
            attrs: Default::default(),
        });
        assert!(events.ignored_dirs.unwrap().is_empty());
    }
}
