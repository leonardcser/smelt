//! Filesystem-driven `/reload` trigger. Watches the `.lua` files under
//! the config folders (user config, project `.smelt/`, runtime
//! overrides) and pushes a debounced wake-up signal into the TUI run loop,
//! which then schedules a config reload (`TuiApp::schedule_lua_config_reload`).
//!
//! Owned by `TuiApp` so the watches stay alive for the session and the drop
//! guard ends them on shutdown.

use notify::EventKind;
use smelt_core::fs_watch::{
    subscribe, wait_for_change, Signal as AutoReloadMsg, Subscription, Target,
};
use smelt_core::lua::runtime::{content_hash, LoadedFiles};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver as StdReceiver, Sender as StdSender};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

/// Debounce window: events arriving inside this interval are coalesced
/// into a single reload signal. Picked to swallow editor "save → swap
/// tempfile in place" bursts (vim's `:w` typically fires 2–4 events).
const DEBOUNCE: Duration = Duration::from_millis(250);

/// Handle returned by [`spawn`]. Dropping it asks the debouncer thread to
/// exit, which ends the watches.
pub struct AutoReloadHandle {
    tx: StdSender<AutoReloadMsg>,
    _worker: std::thread::JoinHandle<()>,
}

impl Drop for AutoReloadHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(AutoReloadMsg::Shutdown);
    }
}

pub(crate) type AutoReloadSetup = Option<(AutoReloadHandle, UnboundedReceiver<()>)>;
pub(crate) type AutoReloadSetupRx = tokio::sync::oneshot::Receiver<(u64, AutoReloadSetup)>;

pub(crate) struct AutoReloadController {
    pub(crate) handle: Option<AutoReloadHandle>,
    pub(crate) events: Option<UnboundedReceiver<()>>,
    pub(crate) setup: Option<AutoReloadSetupRx>,
    pub(crate) start_pending: bool,
    desired: Option<WatchPaths>,
    desired_revision: u64,
    /// What the committed Lua generation ran.
    loaded: LoadedFiles,
}

impl AutoReloadController {
    pub(crate) fn new(enabled: bool, paths: WatchPaths, loaded: LoadedFiles) -> Self {
        Self {
            handle: None,
            events: None,
            setup: None,
            start_pending: enabled,
            desired: enabled.then_some(paths),
            desired_revision: u64::from(enabled),
            loaded,
        }
    }

    pub(crate) fn set_desired(
        &mut self,
        enabled: bool,
        paths: WatchPaths,
        loaded: LoadedFiles,
    ) -> bool {
        self.loaded = loaded;
        let desired = enabled.then_some(paths);
        if self.desired == desired {
            return false;
        }
        self.desired_revision = self.desired_revision.wrapping_add(1);
        self.desired = desired;
        self.setup = None;
        self.events = None;
        self.handle = None;
        self.start_pending = enabled;
        true
    }

    pub(crate) fn start_setup(&mut self) {
        self.start_pending = false;
        if self.handle.is_some() || self.setup.is_some() {
            return;
        }
        let Some(paths) = self.desired.clone() else {
            return;
        };
        let revision = self.desired_revision;
        let loaded = self.loaded.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let _ = tx.send((revision, spawn(paths, &loaded)));
        });
        self.setup = Some(rx);
    }

    pub(crate) fn apply_setup(&mut self, revision: u64, setup: AutoReloadSetup) -> bool {
        self.setup = None;
        if revision != self.desired_revision || self.desired.is_none() {
            return false;
        }
        if let Some((handle, events)) = setup {
            self.handle = Some(handle);
            self.events = Some(events);
        }
        true
    }
}

/// Roots the auto-reloader watches. This intentionally covers Lua config
/// development only; prompt inputs (`AGENTS.md`, `SKILL.md`, command-backed
/// skill metadata in `commands/*.md`, and `--system-prompt`) are refreshed by
/// manual `/reload` so instruction changes remain explicit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchPaths {
    /// Every root that contributed to the committed Lua generation.
    pub roots: Vec<PathBuf>,
    /// `.smelt/` under cwd. When missing, the parent is watched
    /// non-recursively until the directory appears.
    pub project_config: Option<PathBuf>,
}

impl WatchPaths {
    pub fn from_manifest(mut roots: Vec<PathBuf>, target_cwd: Option<&Path>) -> Self {
        let project_config = target_cwd.map(|cwd| cwd.join(".smelt"));
        if let Some(project_config) = project_config.as_ref() {
            roots.push(project_config.clone());
        }
        roots.sort();
        roots.dedup();
        Self {
            roots,
            project_config,
        }
    }

    fn relevant_roots(&self) -> Vec<PathBuf> {
        self.roots.clone()
    }
}

/// The Lua config tree whose content can trigger an automatic reload. This is
/// separate from the watched paths: when `.smelt/` does not exist yet we
/// subscribe to its parent non-recursively, but only paths inside these roots
/// are config.
#[derive(Clone, Debug)]
struct ConfigWatchSet {
    roots: Vec<PathBuf>,
}

impl ConfigWatchSet {
    fn from_paths(paths: &WatchPaths) -> Self {
        Self {
            roots: paths.relevant_roots(),
        }
    }

    #[cfg(test)]
    fn from_roots(roots: Vec<PathBuf>) -> Self {
        Self { roots }
    }

    /// Cheap event-level prefilter. Passing this only means an event is worth
    /// checking after debounce; the snapshot decides whether config changed.
    fn event_may_affect_config(&self, event: &notify::Event) -> bool {
        if ignored_event_kind(&event.kind) {
            return false;
        }
        if event.paths.is_empty() {
            return true;
        }
        event.paths.iter().any(|p| self.path_may_affect_config(p))
    }

    fn path_may_affect_config(&self, path: &Path) -> bool {
        self.roots.iter().any(|root| {
            if root.starts_with(path) {
                return true;
            }
            if !path.starts_with(root) {
                return false;
            }
            path == root || path.is_dir() || is_lua_path(path)
        })
    }

    #[cfg(test)]
    fn is_lua_config_path(&self, path: &Path) -> bool {
        is_lua_path(path) && self.roots.iter().any(|root| path.starts_with(root))
    }
}

/// Content fingerprint of every Lua config file. Notify events are hints only;
/// this snapshot is the source of truth for whether reloadable config changed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ConfigSnapshot {
    files: LoadedFiles,
}

impl ConfigSnapshot {
    fn capture(watch_set: &ConfigWatchSet) -> Self {
        let mut files = LoadedFiles::new();
        for root in &watch_set.roots {
            collect_lua_files(root, &mut files);
        }
        Self { files }
    }
}

/// Converts debounced filesystem hints into real reload decisions by rescanning
/// the watch set and comparing it to the last accepted snapshot.
#[derive(Clone, Debug)]
struct AutoReloadFilter {
    watch_set: Arc<ConfigWatchSet>,
    snapshot: ConfigSnapshot,
    project_config: Option<PathBuf>,
    project_config_watched: bool,
}

impl AutoReloadFilter {
    fn new(watch_set: Arc<ConfigWatchSet>, project_config_watched: bool) -> Self {
        let snapshot = ConfigSnapshot::capture(&watch_set);
        let project_config = watch_set
            .roots
            .iter()
            .find(|path| path.file_name().and_then(|name| name.to_str()) == Some(".smelt"))
            .cloned();
        Self {
            watch_set,
            snapshot,
            project_config,
            project_config_watched,
        }
    }

    fn refresh_project_config_watch(&mut self, mut watch: impl FnMut(&Path) -> bool) {
        if self.project_config_watched {
            return;
        }
        let Some(path) = self.project_config.as_ref() else {
            return;
        };
        if path.is_dir() && watch(path) {
            self.project_config_watched = true;
        }
    }

    fn changed_since_last_scan(&mut self) -> bool {
        let next = ConfigSnapshot::capture(&self.watch_set);
        if next == self.snapshot {
            return false;
        }
        self.snapshot = next;
        true
    }
}

fn ignored_event_kind(kind: &EventKind) -> bool {
    matches!(kind, EventKind::Access(_))
        || matches!(
            kind,
            EventKind::Modify(notify::event::ModifyKind::Metadata(_))
        )
}

fn is_lua_path(path: &Path) -> bool {
    path.extension().and_then(|s| s.to_str()) == Some("lua")
}

fn collect_lua_files(path: &Path, files: &mut LoadedFiles) {
    let Ok(file_type) = fs::symlink_metadata(path).map(|m| m.file_type()) else {
        return;
    };
    if file_type.is_file() {
        if is_lua_path(path) {
            if let Some(hash) = file_hash(path) {
                files.insert(path.to_path_buf(), hash);
            }
        }
        return;
    }
    if !file_type.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        collect_lua_files(&entry.path(), files);
    }
}

fn file_hash(path: &Path) -> Option<u64> {
    fs::read(path).ok().map(|source| content_hash(&source))
}

/// The watches that report possible config changes to `tx`.
struct ConfigWatches {
    watch_set: Arc<ConfigWatchSet>,
    tx: StdSender<AutoReloadMsg>,
    subscriptions: Vec<Subscription>,
}

impl ConfigWatches {
    /// Watches `path` if it exists. Returns whether it does so now.
    fn add(&mut self, path: &Path, recursive: bool) -> bool {
        if !path.exists() {
            return false;
        }
        let target = Target {
            path: path.to_owned(),
            recursive,
            name: None,
        };
        let watch_set = Arc::clone(&self.watch_set);
        let tx = self.tx.clone();
        let subscribed = subscribe(target, move |event| {
            if watch_set.event_may_affect_config(event) {
                let _ = tx.send(AutoReloadMsg::Changed);
            }
        });
        match subscribed {
            Ok(subscription) => {
                self.subscriptions.push(subscription);
                true
            }
            Err(error) => {
                protocol::log::entry(
                    protocol::log::Level::Warn,
                    "auto_reload.watch_failed",
                    &serde_json::json!({ "path": path, "error": error.to_string() }),
                );
                false
            }
        }
    }
}

/// Start the watches and the debouncer. Returns the drop guard plus a
/// receiver that yields `()` each time a debounced filesystem change
/// warrants a reload, at once if a file changed since it was `loaded`.
pub fn spawn(
    paths: WatchPaths,
    loaded: &LoadedFiles,
) -> Option<(AutoReloadHandle, UnboundedReceiver<()>)> {
    let (raw_tx, raw_rx) = std::sync::mpsc::channel::<AutoReloadMsg>();
    let (signal_tx, signal_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

    let watch_set = Arc::new(ConfigWatchSet::from_paths(&paths));
    let mut watches = ConfigWatches {
        watch_set: Arc::clone(&watch_set),
        tx: raw_tx.clone(),
        subscriptions: Vec::new(),
    };
    for path in &paths.roots {
        if paths.project_config.as_ref() != Some(path) {
            watches.add(path, true);
        }
    }
    let mut project_config_watched = false;
    if let Some(path) = &paths.project_config {
        if path.exists() {
            project_config_watched = watches.add(path, true);
        } else if let Some(parent) = path.parent() {
            watches.add(parent, false);
        }
    }
    if watches.subscriptions.is_empty() {
        return None;
    }

    let filter = AutoReloadFilter::new(watch_set, project_config_watched);
    // The watches see every later change, but not one from before they started.
    if loaded
        .iter()
        .any(|(path, hash)| file_hash(path) != Some(*hash))
    {
        let _ = signal_tx.send(());
    }
    let worker = std::thread::Builder::new()
        .name("smelt-auto-reload".to_string())
        .spawn(move || {
            debounce_loop(raw_rx, signal_tx, filter, |path| watches.add(path, true));
        })
        .ok()?;

    Some((
        AutoReloadHandle {
            tx: raw_tx,
            _worker: worker,
        },
        signal_rx,
    ))
}

/// Keep only events that can plausibly affect Lua config behavior. Drops
/// metadata-only events (atime bumps from `cat`, permission probes from
/// editors) and prompt-input file events (`AGENTS.md`, `SKILL.md`, markdown
/// command skills, system-prompt files) so instruction changes remain explicit
/// through manual `/reload`.
#[cfg(test)]
fn relevant(event: &notify::Event, roots: &[PathBuf]) -> bool {
    ConfigWatchSet::from_roots(roots.to_vec()).event_may_affect_config(event)
}

#[cfg(test)]
fn relevant_path(path: &Path, roots: &[PathBuf]) -> bool {
    ConfigWatchSet::from_roots(roots.to_vec()).is_lua_config_path(path)
}

/// Coalesce a burst of raw events into a single signal. After the first
/// event arrives, wait for [`DEBOUNCE`] of silence before forwarding;
/// any event landing inside the window resets the timer.
fn debounce_loop(
    raw_rx: StdReceiver<AutoReloadMsg>,
    signal_tx: UnboundedSender<()>,
    mut filter: AutoReloadFilter,
    mut watch_project_config: impl FnMut(&Path) -> bool,
) {
    while wait_for_change(&raw_rx, DEBOUNCE) {
        filter.refresh_project_config_watch(&mut watch_project_config);
        if !filter.changed_since_last_scan() {
            continue;
        }
        if signal_tx.send(()).is_err() {
            return;
        }
    }
}

#[cfg(any(test, feature = "harness"))]
pub mod test_support {
    pub struct WatcherSetupControl {
        started: tokio::sync::oneshot::Receiver<()>,
        release: tokio::sync::oneshot::Sender<()>,
    }

    pub struct ControlledWatcherSetup<T> {
        result: T,
        started: tokio::sync::oneshot::Sender<()>,
        release: tokio::sync::oneshot::Receiver<()>,
    }

    pub fn controlled_watcher_setup<T>(
        result: T,
    ) -> (WatcherSetupControl, ControlledWatcherSetup<T>) {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        (
            WatcherSetupControl {
                started: started_rx,
                release: release_tx,
            },
            ControlledWatcherSetup {
                result,
                started: started_tx,
                release: release_rx,
            },
        )
    }

    impl WatcherSetupControl {
        pub async fn wait_started(self) -> tokio::sync::oneshot::Sender<()> {
            let _ = self.started.await;
            self.release
        }
    }

    impl<T> ControlledWatcherSetup<T> {
        pub async fn complete(self) -> T {
            let _ = self.started.send(());
            let _ = self.release.await;
            self.result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{DataChange, ModifyKind};
    use std::path::Path;

    fn roots() -> Vec<PathBuf> {
        vec![
            PathBuf::from("/home/me/.config/smelt"),
            PathBuf::from("/repo/.smelt"),
        ]
    }

    #[test]
    fn relevant_path_accepts_lua_under_config_roots() {
        let roots = roots();
        assert!(relevant_path(
            Path::new("/home/me/.config/smelt/plugins/foo.lua"),
            &roots
        ));
        assert!(relevant_path(
            Path::new("/repo/.smelt/commands/bar.lua"),
            &roots
        ));
    }

    #[test]
    fn relevant_path_rejects_prompt_inputs_and_unrelated_paths() {
        let roots = roots();
        assert!(!relevant_path(
            Path::new("/repo/.smelt/commands/bar.md"),
            &roots
        ));
        assert!(!relevant_path(Path::new("/proj/AGENTS.md"), &roots));
        assert!(!relevant_path(
            Path::new("/repo/.smelt/skills/x/SKILL.md"),
            &roots
        ));
        assert!(!relevant_path(Path::new("/repo/.smelt/foo.txt"), &roots));
        assert!(!relevant_path(Path::new("/repo/.smelt/notes.json"), &roots));
        assert!(!relevant_path(Path::new("/repo/src/plugin.lua"), &roots));
    }

    #[test]
    fn relevant_event_ignores_access_and_metadata_only_changes() {
        let access = notify::Event {
            kind: EventKind::Access(notify::event::AccessKind::Close(
                notify::event::AccessMode::Write,
            )),
            paths: vec![PathBuf::from("init.lua")],
            attrs: notify::event::EventAttributes::default(),
        };
        assert!(!relevant(&access, &roots()));

        let metadata = notify::Event {
            kind: EventKind::Modify(ModifyKind::Metadata(notify::event::MetadataKind::Any)),
            paths: vec![PathBuf::from("AGENTS.md")],
            attrs: notify::event::EventAttributes::default(),
        };
        assert!(!relevant(&metadata, &roots()));
    }

    #[test]
    fn relevant_event_accepts_rescan_and_relevant_path() {
        let rescan = notify::Event {
            kind: EventKind::Other,
            paths: Vec::new(),
            attrs: notify::event::EventAttributes::default(),
        };
        let roots = roots();
        assert!(relevant(&rescan, &roots));

        let data_change = notify::Event {
            kind: EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            paths: vec![PathBuf::from("/repo/.smelt/plugins/init.lua")],
            attrs: notify::event::EventAttributes::default(),
        };
        assert!(relevant(&data_change, &roots));
    }

    #[test]
    fn relevant_event_ignores_prompt_input_file_paths() {
        let agents = notify::Event {
            kind: EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            paths: vec![PathBuf::from("/repo/.smelt/AGENTS.md")],
            attrs: notify::event::EventAttributes::default(),
        };
        let skill = notify::Event {
            kind: EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            paths: vec![PathBuf::from("/repo/.smelt/skills/example/SKILL.md")],
            attrs: notify::event::EventAttributes::default(),
        };

        assert!(!relevant(&agents, &roots()));
        assert!(!relevant(&skill, &roots()));
    }

    #[test]
    fn snapshot_filter_rejects_replayed_unchanged_lua_events() {
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.lua");
        std::fs::write(&init, "one\n").unwrap();
        let watch_set = Arc::new(ConfigWatchSet::from_roots(vec![dir.path().to_path_buf()]));
        let mut filter = AutoReloadFilter::new(watch_set, false);

        assert!(!filter.changed_since_last_scan());

        std::fs::write(&init, "two\n").unwrap();
        assert!(filter.changed_since_last_scan());
        assert!(!filter.changed_since_last_scan());
    }

    #[test]
    fn snapshot_filter_handles_pathless_rescan_by_comparing_state() {
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.lua");
        std::fs::write(&init, "before\n").unwrap();
        let roots = vec![dir.path().to_path_buf()];
        let mut filter =
            AutoReloadFilter::new(Arc::new(ConfigWatchSet::from_roots(roots.clone())), false);
        let rescan = notify::Event {
            kind: EventKind::Other,
            paths: Vec::new(),
            attrs: notify::event::EventAttributes::default(),
        };

        assert!(relevant(&rescan, &roots));
        assert!(!filter.changed_since_last_scan());

        std::fs::write(&init, "after\n").unwrap();
        assert!(filter.changed_since_last_scan());
    }

    #[test]
    fn snapshot_filter_detects_new_project_config_directory() {
        let dir = tempfile::tempdir().unwrap();
        let project_config = dir.path().join(".smelt");
        let watch_set = Arc::new(ConfigWatchSet::from_roots(vec![project_config.clone()]));
        let mut filter = AutoReloadFilter::new(watch_set.clone(), false);
        let mkdir = notify::Event {
            kind: EventKind::Create(notify::event::CreateKind::Folder),
            paths: vec![project_config.clone()],
            attrs: notify::event::EventAttributes::default(),
        };

        assert!(watch_set.event_may_affect_config(&mkdir));
        assert!(!filter.changed_since_last_scan());

        std::fs::create_dir_all(&project_config).unwrap();
        let mut watched = false;
        filter.refresh_project_config_watch(|path| {
            watched = path == project_config;
            true
        });
        assert!(watched);
        assert!(filter.project_config_watched);
        std::fs::write(project_config.join("init.lua"), "created = true\n").unwrap();
        assert!(filter.changed_since_last_scan());
    }

    #[tokio::test]
    async fn watcher_reports_changes_since_the_config_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.lua");
        let paths = WatchPaths {
            roots: vec![dir.path().to_path_buf()],
            project_config: None,
        };
        let loaded = LoadedFiles::from([(init.clone(), content_hash(b"before = true\n"))]);

        std::fs::write(&init, "before = true\n").unwrap();
        let (_handle, mut rx) = spawn(paths.clone(), &loaded).expect("watcher starts");
        assert!(rx.try_recv().is_err(), "the loaded config is up to date");
        std::fs::write(&init, "after = true\n").unwrap();
        let change = smelt_test_support::wait::finish("a change while watching", rx.recv());
        assert!(change.await.is_some());

        let (_handle, mut rx) = spawn(paths, &loaded).expect("watcher starts");
        assert!(rx.try_recv().is_ok(), "the config changed before the watch");
    }

    #[tokio::test]
    async fn debounce_loop_coalesces_bursts() {
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.lua");
        std::fs::write(&init, "before\n").unwrap();
        let filter = AutoReloadFilter::new(
            Arc::new(ConfigWatchSet::from_roots(vec![dir.path().to_path_buf()])),
            true,
        );
        let (raw_tx, raw_rx) = std::sync::mpsc::channel();
        let (signal_tx, mut signal_rx) = tokio::sync::mpsc::unbounded_channel();
        let task = std::thread::spawn(move || {
            debounce_loop(raw_rx, signal_tx, filter, |_| false);
        });

        std::fs::write(&init, "after\n").unwrap();
        let changed = std::time::Instant::now();
        raw_tx.send(AutoReloadMsg::Changed).unwrap();
        raw_tx.send(AutoReloadMsg::Changed).unwrap();
        let signal = smelt_test_support::wait::finish("the reload signal", signal_rx.recv()).await;
        assert!(signal.is_some());
        assert!(changed.elapsed() >= DEBOUNCE);

        raw_tx.send(AutoReloadMsg::Shutdown).unwrap();
        task.join().unwrap();
        assert!(signal_rx.try_recv().is_err());
    }

    #[test]
    fn stale_setup_cannot_replace_newer_watcher_desired_paths() {
        let old_dir = tempfile::tempdir().unwrap();
        let new_dir = tempfile::tempdir().unwrap();
        let old_paths = WatchPaths {
            roots: vec![old_dir.path().to_path_buf()],
            project_config: None,
        };
        let new_paths = WatchPaths {
            roots: vec![new_dir.path().to_path_buf()],
            project_config: None,
        };
        let mut controller = AutoReloadController::new(true, old_paths.clone(), LoadedFiles::new());
        let old_revision = controller.desired_revision;
        let old_setup = spawn(old_paths, &LoadedFiles::new());

        assert!(controller.set_desired(true, new_paths, LoadedFiles::new()));
        assert!(!controller.apply_setup(old_revision, old_setup));
        assert!(controller.handle.is_none());
    }

    #[test]
    fn equal_watcher_desired_paths_do_not_restart_setup() {
        let dir = tempfile::tempdir().unwrap();
        let paths = WatchPaths {
            roots: vec![dir.path().to_path_buf()],
            project_config: None,
        };
        let mut controller = AutoReloadController::new(true, paths.clone(), LoadedFiles::new());
        let revision = controller.desired_revision;

        assert!(!controller.set_desired(true, paths, LoadedFiles::new()));
        assert_eq!(controller.desired_revision, revision);
    }

    #[tokio::test]
    async fn controlled_watcher_setup_waits_for_explicit_release() {
        let (control, setup) = test_support::controlled_watcher_setup(7_u64);
        let task = tokio::spawn(setup.complete());
        let release = control.wait_started().await;

        assert!(!task.is_finished());
        release.send(()).unwrap();
        assert_eq!(task.await.unwrap(), 7);
    }
}
