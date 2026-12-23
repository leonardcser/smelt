//! Filesystem watcher registry shared between `LuaShared` and the
//! `smelt.fs.watch` Lua API. Kept neutral of the api layer so
//! `shared.rs` doesn't need to depend on `crate::lua::api::*`.

use crate::lua::event_stream::EventStream;
use crate::lua::shared::lock;
use notify::{Config, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

type Events = EventStream<serde_json::Value>;

/// The filesystem subscriptions of one Lua generation. They share one OS
/// watcher: Linux allows each user only 128 by default, and many sessions run
/// at once. A generation that is not live yet only records what it wants.
#[derive(Default)]
pub struct Watchers {
    last_id: u64,
    subscriptions: Arc<Mutex<BTreeMap<u64, Subscription>>>,
    os: Option<RecommendedWatcher>,
}

struct Subscription {
    path: PathBuf,
    /// `path` as backends that resolve links report it.
    resolved: Option<PathBuf>,
    recursive: bool,
    /// Report only events for entries with this name.
    name: Option<OsString>,
    events: Events,
}

impl Subscription {
    fn covers(&self, path: &Path) -> bool {
        std::iter::once(&self.path)
            .chain(&self.resolved)
            .any(|root| {
                path == root
                    || path.parent() == Some(root)
                    || (self.recursive && path.starts_with(root))
            })
    }

    fn wants(&self, event: &notify::Event) -> bool {
        // A backend that lost track of changes reports no path.
        if event.paths.is_empty() {
            return self.name.is_none();
        }
        event.paths.iter().any(|path| {
            self.covers(path)
                && self
                    .name
                    .as_deref()
                    .is_none_or(|name| path.file_name() == Some(name))
        })
    }
}

impl Watchers {
    /// Subscribes to changes at `path`, at once if the generation is `live`
    /// and otherwise from [`Self::start`] on.
    pub fn add(
        &mut self,
        path: PathBuf,
        recursive: bool,
        name: Option<OsString>,
        sink: crate::lua::LuaResumeSink,
        live: bool,
    ) -> Result<u64, String> {
        self.last_id += 1;
        let id = self.last_id;
        let subscription = Subscription {
            resolved: path.canonicalize().ok().filter(|real| *real != path),
            path: path.clone(),
            recursive,
            name,
            events: EventStream::new(sink),
        };
        lock(&self.subscriptions).insert(id, subscription);
        if live {
            if let Err(error) = self.watch(&path) {
                self.remove(id);
                return Err(error);
            }
        }
        Ok(id)
    }

    /// Starts the subscriptions recorded so far. The generation runs without
    /// them when the user has no OS watcher left, which other programs also
    /// use up.
    pub fn start(&mut self) -> Result<(), String> {
        let paths: BTreeSet<_> = lock(&self.subscriptions)
            .values()
            .map(|subscription| subscription.path.clone())
            .collect();
        if paths.is_empty() {
            return Ok(());
        }
        if let Err(error) = self.os() {
            protocol::log::entry(
                protocol::log::Level::Warn,
                "lua.fs_watch_unavailable",
                &serde_json::json!({ "error": error }),
            );
            return Ok(());
        }
        paths.iter().try_for_each(|path| self.watch(path))
    }

    pub fn events(&self, id: u64) -> Option<Events> {
        lock(&self.subscriptions)
            .get(&id)
            .map(|subscription| subscription.events.clone())
    }

    pub fn remove(&mut self, id: u64) {
        let Some(removed) = lock(&self.subscriptions).remove(&id) else {
            return;
        };
        removed.events.close();
        let (unused, path_unused) = {
            let subscriptions = lock(&self.subscriptions);
            (
                subscriptions.is_empty(),
                !subscriptions
                    .values()
                    .any(|other| other.path == removed.path),
            )
        };
        if unused {
            self.os = None;
        } else if let Some(os) = self.os.as_mut().filter(|_| path_unused) {
            // Fails if the path is gone, which ended its watch.
            let _ = os.unwatch(&removed.path);
        }
    }

    pub fn clear(&mut self) {
        self.os = None;
        lock(&self.subscriptions).clear();
    }

    pub fn len(&self) -> usize {
        lock(&self.subscriptions).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Watches `path` as deep as any subscription to it needs. The lock on
    /// the subscriptions is not held meanwhile: the OS watcher finishes
    /// delivering an event before it takes the request.
    fn watch(&mut self, path: &Path) -> Result<(), String> {
        let recursive = lock(&self.subscriptions)
            .values()
            .any(|subscription| subscription.recursive && subscription.path == path);
        let mode = if recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        self.os()?
            .watch(path, mode)
            .map_err(|error| error.to_string())
    }

    fn os(&mut self) -> Result<&mut RecommendedWatcher, String> {
        if self.os.is_none() {
            self.os = Some(os_watcher(Arc::clone(&self.subscriptions))?);
        }
        Ok(self.os.as_mut().expect("the watcher was just created"))
    }
}

fn os_watcher(
    subscriptions: Arc<Mutex<BTreeMap<u64, Subscription>>>,
) -> Result<RecommendedWatcher, String> {
    RecommendedWatcher::new(
        move |result: notify::Result<notify::Event>| {
            let Ok(event) = result else { return };
            if is_read_only_access(&event.kind) {
                return;
            }
            for subscription in lock(&subscriptions).values() {
                if subscription.wants(&event) {
                    subscription.events.push(event_to_json(&event));
                }
            }
        },
        Config::default(),
    )
    .map_err(|error| error.to_string())
}

/// Opens and reads change nothing, and a handler that reads the watched files
/// would otherwise be woken by its own reads. A close after writing is kept.
fn is_read_only_access(kind: &notify::EventKind) -> bool {
    use notify::event::{AccessKind, AccessMode};
    matches!(
        kind,
        notify::EventKind::Access(access)
            if !matches!(access, AccessKind::Close(AccessMode::Write))
    )
}

fn event_to_json(event: &notify::Event) -> serde_json::Value {
    use notify::event::{AccessKind, AccessMode, CreateKind, ModifyKind, RemoveKind, RenameMode};
    let (kind, detail) = match event.kind {
        notify::EventKind::Create(kind) => (
            "create",
            Some(match kind {
                CreateKind::File => "file",
                CreateKind::Folder => "folder",
                CreateKind::Any => "any",
                CreateKind::Other => "other",
            }),
        ),
        notify::EventKind::Modify(kind) => match kind {
            ModifyKind::Name(RenameMode::From) => ("rename", Some("from")),
            ModifyKind::Name(RenameMode::To) => ("rename", Some("to")),
            ModifyKind::Name(RenameMode::Both) => ("rename", Some("both")),
            ModifyKind::Name(_) => ("rename", None),
            ModifyKind::Data(_) => ("modify", Some("data")),
            ModifyKind::Metadata(_) => ("modify", Some("metadata")),
            ModifyKind::Any => ("modify", Some("any")),
            ModifyKind::Other => ("modify", Some("other")),
        },
        notify::EventKind::Remove(kind) => (
            "remove",
            Some(match kind {
                RemoveKind::File => "file",
                RemoveKind::Folder => "folder",
                RemoveKind::Any => "any",
                RemoveKind::Other => "other",
            }),
        ),
        notify::EventKind::Access(kind) => (
            "access",
            Some(match kind {
                AccessKind::Open(_) => "open",
                AccessKind::Close(AccessMode::Write) => "close_write",
                AccessKind::Close(_) => "close",
                AccessKind::Read => "read",
                AccessKind::Any => "any",
                AccessKind::Other => "other",
            }),
        ),
        notify::EventKind::Other => ("other", None),
        notify::EventKind::Any => ("any", None),
    };
    let paths = event
        .paths
        .iter()
        .map(|path| serde_json::Value::String(path.to_string_lossy().into_owned()))
        .collect();
    let mut object = serde_json::Map::new();
    object.insert("kind".into(), serde_json::Value::String(kind.into()));
    if let Some(detail) = detail {
        object.insert("detail".into(), serde_json::Value::String(detail.into()));
    }
    object.insert("paths".into(), serde_json::Value::Array(paths));
    serde_json::Value::Object(object)
}

#[cfg(test)]
mod tests {
    use super::is_read_only_access;
    use notify::event::{AccessKind, AccessMode, CreateKind, ModifyKind};
    use notify::EventKind;

    #[test]
    fn only_reads_and_opens_are_dropped() {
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
}
