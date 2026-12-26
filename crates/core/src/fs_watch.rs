//! Changes in the filesystem. Every [`Subscription`] of the process shares one
//! OS watcher: Linux allows each user only 128 by default, which other
//! programs use too, and many sessions run at once. When none is left, single
//! folders and files are polled instead.

use notify::{Config, ErrorKind, PollWatcher, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// A hash of the content of each file.
pub type FileHashes = BTreeMap<PathBuf, u64>;

pub fn content_hash(content: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    hasher.finish()
}

/// The hash of the file at `path` now, if it can be read.
pub fn file_hash(path: &Path) -> Option<u64> {
    std::fs::read(path)
        .ok()
        .map(|content| content_hash(&content))
}

/// What a subscription covers: `path` and, if it is a folder, its entries.
#[derive(Clone, Debug)]
pub struct Target {
    pub path: PathBuf,
    /// Also cover everything below the entries.
    pub recursive: bool,
    /// Report only events for entries with this name.
    pub name: Option<OsString>,
}

/// Calls `handler` for every change at `target` until the returned
/// subscription is dropped. Opens and reads are not changes.
///
/// `handler` runs on the watcher's thread and must neither block nor
/// subscribe. Only a recursive target fails with
/// [`ErrorKind::MaxFilesWatch`], as polling it could be slow.
pub fn subscribe(
    target: Target,
    handler: impl Fn(&notify::Event) + Send + Sync + 'static,
) -> notify::Result<Subscription> {
    static SHARED: LazyLock<Arc<Hub>> =
        LazyLock::new(|| Arc::new(Hub::new(native_watcher, POLL_INTERVAL)));
    SHARED.subscribe(target, Arc::new(handler))
}

/// Ends when dropped.
pub struct Subscription {
    hub: Arc<Hub>,
    id: u64,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.hub.unsubscribe(self.id);
    }
}

type Handler = Arc<dyn Fn(&notify::Event) + Send + Sync>;
type Subscribers = Arc<Mutex<BTreeMap<u64, Subscriber>>>;
type NativeWatcher = fn(Subscribers) -> notify::Result<RecommendedWatcher>;

struct Subscriber {
    target: Target,
    /// The target's path as backends that resolve links report it.
    resolved: Option<PathBuf>,
    handler: Handler,
}

impl Subscriber {
    fn covers(&self, path: &Path) -> bool {
        std::iter::once(&self.target.path)
            .chain(&self.resolved)
            .any(|root| {
                path == root
                    || path.parent() == Some(root)
                    || (self.target.recursive && path.starts_with(root))
            })
    }

    fn wants(&self, event: &notify::Event) -> bool {
        // A backend that lost track of changes reports no path.
        if event.paths.is_empty() {
            return self.target.name.is_none();
        }
        event.paths.iter().any(|path| {
            self.covers(path)
                && self
                    .target
                    .name
                    .as_deref()
                    .is_none_or(|name| path.file_name() == Some(name))
        })
    }
}

/// The subscribers and the backends that watch for them. A backend finishes
/// delivering an event before it takes a request, so nobody may hold the lock
/// on the subscribers while making one.
struct Hub {
    subscribers: Subscribers,
    backends: Mutex<Backends>,
}

impl Hub {
    fn new(native_watcher: NativeWatcher, poll_interval: Duration) -> Self {
        let subscribers = Subscribers::default();
        Self {
            backends: Mutex::new(Backends {
                subscribers: Arc::clone(&subscribers),
                last_id: 0,
                native_watcher,
                native: None,
                poll_interval,
                poll: None,
            }),
            subscribers,
        }
    }

    fn subscribe(
        self: &Arc<Self>,
        target: Target,
        handler: Handler,
    ) -> notify::Result<Subscription> {
        let mut backends = lock(&self.backends);
        backends.last_id += 1;
        let id = backends.last_id;
        let path = target.path.clone();
        let subscriber = Subscriber {
            resolved: path.canonicalize().ok().filter(|real| *real != path),
            target,
            handler,
        };
        lock(&self.subscribers).insert(id, subscriber);
        let watched = backends.watch(&path);
        drop(backends);
        // Dropping it on failure removes the subscriber again.
        let subscription = Subscription {
            hub: Arc::clone(self),
            id,
        };
        watched.map(|()| subscription)
    }

    fn unsubscribe(&self, id: u64) {
        let mut backends = lock(&self.backends);
        let removed = lock(&self.subscribers).remove(&id);
        if let Some(removed) = removed {
            backends.release(&removed.target.path);
        }
    }
}

struct Backends {
    subscribers: Subscribers,
    last_id: u64,
    native_watcher: NativeWatcher,
    native: Option<RecommendedWatcher>,
    poll_interval: Duration,
    poll: Option<PollWatcher>,
}

impl Backends {
    /// Watches `path` as deep as any subscriber to it needs.
    fn watch(&mut self, path: &Path) -> notify::Result<()> {
        let recursive = lock(&self.subscribers)
            .values()
            .any(|subscriber| subscriber.target.recursive && subscriber.target.path == path);
        if recursive {
            return self.native()?.watch(path, RecursiveMode::Recursive);
        }
        let watched = self
            .native()
            .and_then(|native| native.watch(path, RecursiveMode::NonRecursive));
        match watched {
            Err(error) if matches!(error.kind, ErrorKind::MaxFilesWatch) => {
                self.poll()?.watch(path, RecursiveMode::NonRecursive)
            }
            watched => watched,
        }
    }

    /// Stops watching `path` if its last subscriber left.
    fn release(&mut self, path: &Path) {
        let (unused, path_unused) = {
            let subscribers = lock(&self.subscribers);
            (
                subscribers.is_empty(),
                !subscribers.values().any(|other| other.target.path == path),
            )
        };
        if unused {
            self.native = None;
            self.poll = None;
        } else if path_unused {
            // Either fails if it does not watch the path, and if the path is
            // gone, which ended its watch.
            if let Some(native) = &mut self.native {
                let _ = native.unwatch(path);
            }
            if let Some(poll) = &mut self.poll {
                let _ = poll.unwatch(path);
            }
        }
    }

    fn native(&mut self) -> notify::Result<&mut RecommendedWatcher> {
        if self.native.is_none() {
            // The OS reports the lack of a free watcher in various ways, and
            // nothing else keeps one from starting.
            let watcher = (self.native_watcher)(Arc::clone(&self.subscribers))
                .map_err(|_| notify::Error::new(ErrorKind::MaxFilesWatch))?;
            self.native = Some(watcher);
        }
        Ok(self.native.as_mut().expect("the watcher was just created"))
    }

    fn poll(&mut self) -> notify::Result<&mut PollWatcher> {
        if self.poll.is_none() {
            protocol::log::entry(
                protocol::log::Level::Warn,
                "fs_watch.polling",
                &serde_json::json!({ "reason": "no OS file watcher left" }),
            );
            let config = Config::default().with_poll_interval(self.poll_interval);
            let watcher = PollWatcher::new(deliver_to(Arc::clone(&self.subscribers)), config)?;
            self.poll = Some(watcher);
        }
        Ok(self.poll.as_mut().expect("the watcher was just created"))
    }
}

fn native_watcher(subscribers: Subscribers) -> notify::Result<RecommendedWatcher> {
    RecommendedWatcher::new(deliver_to(subscribers), Config::default())
}

fn deliver_to(subscribers: Subscribers) -> impl Fn(notify::Result<notify::Event>) + Send {
    move |result| {
        let Ok(event) = result else { return };
        if is_read_only_access(&event.kind) {
            return;
        }
        let handlers: Vec<_> = lock(&subscribers)
            .values()
            .filter(|subscriber| subscriber.wants(&event))
            .map(|subscriber| Arc::clone(&subscriber.handler))
            .collect();
        for handler in handlers {
            handler(&event);
        }
    }
}

/// A handler that reads the watched files would otherwise be woken by its own
/// reads. A close after writing is kept.
fn is_read_only_access(kind: &notify::EventKind) -> bool {
    use notify::event::{AccessKind, AccessMode};
    matches!(
        kind,
        notify::EventKind::Access(access)
            if !matches!(access, AccessKind::Close(AccessMode::Write))
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// What a worker that only needs to know that something changed waits for.
#[derive(Clone, Copy, Debug)]
pub enum Signal {
    Changed,
    Shutdown,
}

/// Wait for a change followed by `quiet` without another change. Shutdown or
/// disconnection discards the pending batch and stops the worker immediately.
pub fn wait_for_change(rx: &Receiver<Signal>, quiet: Duration) -> bool {
    if !matches!(rx.recv(), Ok(Signal::Changed)) {
        return false;
    }
    loop {
        match rx.recv_timeout(quiet) {
            Ok(Signal::Changed) => {}
            Err(RecvTimeoutError::Timeout) => return true,
            Ok(Signal::Shutdown) | Err(RecvTimeoutError::Disconnected) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn batches_changes_and_discards_pending_work_on_shutdown() {
        let (tx, rx) = mpsc::channel();
        for _ in 0..3 {
            tx.send(Signal::Changed).unwrap();
        }
        assert!(wait_for_change(&rx, Duration::ZERO));
        tx.send(Signal::Changed).unwrap();
        tx.send(Signal::Shutdown).unwrap();
        assert!(!wait_for_change(&rx, Duration::ZERO));
    }

    #[test]
    fn disconnection_stops_idle_and_pending_batches() {
        for pending in [false, true] {
            let (tx, rx) = mpsc::channel();
            if pending {
                tx.send(Signal::Changed).unwrap();
            }
            drop(tx);
            assert!(!wait_for_change(&rx, Duration::ZERO));
        }
    }
    #[test]
    fn only_reads_and_opens_are_dropped() {
        use notify::event::{AccessKind, AccessMode, CreateKind, ModifyKind};
        use notify::EventKind;

        for kind in [
            AccessKind::Open(AccessMode::Any),
            AccessKind::Read,
            AccessKind::Close(AccessMode::Read),
        ] {
            assert!(is_read_only_access(&EventKind::Access(kind)));
        }
        for kind in [
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            EventKind::Create(CreateKind::File),
            EventKind::Modify(ModifyKind::Any),
        ] {
            assert!(!is_read_only_access(&kind));
        }
    }

    /// A subscription to `path` that sends the names of changed entries.
    fn names(
        hub: &Arc<Hub>,
        path: &Path,
        recursive: bool,
    ) -> notify::Result<(Subscription, Receiver<OsString>)> {
        let (tx, rx) = mpsc::channel();
        let target = Target {
            path: path.to_owned(),
            recursive,
            name: None,
        };
        let handler = move |event: &notify::Event| {
            for name in event.paths.iter().filter_map(|path| path.file_name()) {
                let _ = tx.send(name.to_owned());
            }
        };
        Ok((hub.subscribe(target, Arc::new(handler))?, rx))
    }

    fn receives(rx: &Receiver<OsString>, name: &str) -> bool {
        std::iter::from_fn(|| rx.recv_timeout(smelt_test_support::wait::WATCHDOG).ok())
            .any(|seen| seen == name)
    }

    #[test]
    fn a_folder_stays_watched_when_a_subscription_inside_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let inner = dir.path().join("inner");
        std::fs::create_dir(&inner).unwrap();
        let hub = Arc::new(Hub::new(native_watcher, POLL_INTERVAL));
        let (_outer, outer_names) = names(&hub, dir.path(), true).unwrap();
        let (inner_subscription, inner_names) = names(&hub, &inner, false).unwrap();

        std::fs::write(inner.join("first"), "").unwrap();
        assert!(receives(&outer_names, "first"));
        assert!(receives(&inner_names, "first"));

        drop(inner_subscription);
        std::fs::write(inner.join("second"), "").unwrap();
        assert!(receives(&outer_names, "second"));
    }

    #[test]
    fn without_an_os_watcher_single_folders_are_polled() {
        let dir = tempfile::tempdir().unwrap();
        let unavailable: NativeWatcher = |_| Err(notify::Error::generic("too many open files"));
        let hub = Arc::new(Hub::new(unavailable, Duration::from_millis(20)));

        let (_subscription, changed) = names(&hub, dir.path(), false).unwrap();
        std::fs::write(dir.path().join("polled"), "").unwrap();
        assert!(receives(&changed, "polled"));

        let error = names(&hub, dir.path(), true).err().unwrap();
        assert!(matches!(error.kind, ErrorKind::MaxFilesWatch));
        std::fs::write(dir.path().join("still polled"), "").unwrap();
        assert!(receives(&changed, "still polled"));
    }
}
