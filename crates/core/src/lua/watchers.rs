//! Filesystem watcher registry shared between `LuaShared` and the
//! `smelt.fs.watch` Lua API. Kept neutral of the api layer so
//! `shared.rs` doesn't need to depend on `crate::lua::api::*`.

use crate::lua::event_stream::EventStream;
use notify::{Config, RecommendedWatcher, RecursiveMode, Watcher};
use std::ffi::OsString;
use std::path::PathBuf;

/// Lives in `LuaShared::watchers`. Candidate entries retain only desired
/// subscription values until generation commit. Dropping an active entry tears
/// down its OS subscription.
pub struct WatcherEntry {
    pub events: EventStream<serde_json::Value>,
    path: PathBuf,
    mode: RecursiveMode,
    /// Report only events for entries with this name.
    name: Option<OsString>,
    watcher: Option<RecommendedWatcher>,
}

impl WatcherEntry {
    pub fn new(
        path: PathBuf,
        mode: RecursiveMode,
        name: Option<OsString>,
        sink: crate::lua::LuaResumeSink,
        active: bool,
    ) -> Result<Self, String> {
        let mut entry = Self {
            events: EventStream::new(sink),
            path,
            mode,
            name,
            watcher: None,
        };
        if active {
            entry.activate()?;
        }
        Ok(entry)
    }

    pub fn activate(&mut self) -> Result<(), String> {
        if self.watcher.is_some() {
            return Ok(());
        }
        let events = self.events.clone();
        let name = self.name.clone();
        let mut watcher = RecommendedWatcher::new(
            move |result: notify::Result<notify::Event>| {
                let Ok(event) = result else { return };
                let named = name.as_deref().is_none_or(|name| {
                    event
                        .paths
                        .iter()
                        .any(|path| path.file_name() == Some(name))
                });
                if named && !is_read_only_access(&event.kind) {
                    events.push(event_to_json(&event));
                }
            },
            Config::default(),
        )
        .map_err(|error| error.to_string())?;
        watcher
            .watch(&self.path, self.mode)
            .map_err(|error| error.to_string())?;
        self.watcher = Some(watcher);
        Ok(())
    }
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
