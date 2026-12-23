//! The filesystem watches of one Lua generation, shared between `LuaShared`
//! and the `smelt.fs.watch` Lua API. Kept neutral of the api layer so
//! `shared.rs` doesn't need to depend on `crate::lua::api::*`.

use crate::fs_watch::{subscribe, Subscription, Target};
use crate::lua::event_stream::EventStream;
use std::collections::BTreeMap;

type Events = EventStream<serde_json::Value>;

/// A generation that is not live yet only records what it wants to watch.
#[derive(Default)]
pub struct Watchers {
    last_id: u64,
    watches: BTreeMap<u64, Watch>,
}

struct Watch {
    target: Target,
    events: Events,
    subscription: Option<Subscription>,
}

impl Watch {
    fn start(&mut self) -> notify::Result<()> {
        let events = self.events.clone();
        self.subscription = Some(subscribe(self.target.clone(), move |event| {
            events.push(event_to_json(event));
        })?);
        Ok(())
    }
}

impl Watchers {
    /// Watches `target`, at once if the generation is `live` and otherwise
    /// from [`Self::start`] on.
    pub fn add(
        &mut self,
        target: Target,
        sink: crate::lua::LuaResumeSink,
        live: bool,
    ) -> Result<u64, String> {
        let mut watch = Watch {
            target,
            events: EventStream::new(sink),
            subscription: None,
        };
        if live {
            watch.start().map_err(|error| error.to_string())?;
        }
        self.last_id += 1;
        self.watches.insert(self.last_id, watch);
        Ok(self.last_id)
    }

    /// Starts the watches recorded so far. The generation runs without those
    /// the OS has no room for, which depends on what else runs.
    pub fn start(&mut self) -> Result<(), String> {
        for watch in self.watches.values_mut() {
            match watch.start() {
                Err(error) if matches!(error.kind, notify::ErrorKind::MaxFilesWatch) => {
                    protocol::log::entry(
                        protocol::log::Level::Warn,
                        "lua.fs_watch_unavailable",
                        &serde_json::json!({
                            "path": watch.target.path,
                            "error": error.to_string(),
                        }),
                    );
                }
                started => started.map_err(|error| error.to_string())?,
            }
        }
        Ok(())
    }

    pub fn events(&self, id: u64) -> Option<Events> {
        self.watches.get(&id).map(|watch| watch.events.clone())
    }

    pub fn remove(&mut self, id: u64) {
        if let Some(watch) = self.watches.remove(&id) {
            watch.events.close();
        }
    }

    pub fn clear(&mut self) {
        self.watches.clear();
    }

    pub fn len(&self) -> usize {
        self.watches.len()
    }

    pub fn is_empty(&self) -> bool {
        self.watches.is_empty()
    }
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
