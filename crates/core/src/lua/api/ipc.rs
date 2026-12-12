use crate::ipc::Endpoint;
use crate::lua::{doc::Tier, module::LuaMod, LuaResumeSink, LuaShared};
use mlua::prelude::*;
use std::sync::Arc;

struct Handle {
    endpoint: Arc<Endpoint>,
    sink: LuaResumeSink,
    reader: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        if let Some(reader) = self.reader.take() {
            reader.abort();
        }
    }
}

impl LuaUserData for Handle {
    fn add_methods<M: LuaUserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("id", |_, this, ()| Ok(this.endpoint.id().to_owned()));
        methods.add_method("publish", |_, this, metadata: LuaString| {
            this.endpoint
                .publish(&metadata.as_bytes())
                .map_err(LuaError::external)
        });
        methods.add_method("list", |_, this, task: u64| {
            let ep = this.endpoint.clone();
            this.sink.clone().spawn_blocking_with(task, move || {
                let peers = ep.list();
                move |lua: &Lua| {
                    let result = lua.create_table()?;
                    for (id, bytes) in peers.map_err(LuaError::external)? {
                        result.set(id, lua.create_string(bytes)?)?;
                    }
                    Ok(LuaValue::Table(result))
                }
            });
            Ok(())
        });
        methods.add_method("send", |_, this, (id, data): (String, LuaString)| {
            Ok(match this.endpoint.send(&id, &data.as_bytes()) {
                Ok(()) => (true, None),
                Err(e) => (false, Some(e.to_string())),
            })
        });
        methods.add_method_mut("arm", |_, this, task: u64| {
            let ep = this.endpoint.clone();
            let sink = this.sink.clone();
            this.reader = Some(tokio::spawn(async move {
                let packet = ep.receive().await;
                sink.resolve_with(task, move |lua| {
                    let (from, bytes) = packet.map_err(LuaError::external)?;
                    let event = lua.create_table()?;
                    event.set("from", from)?;
                    event.set("bytes", lua.create_string(bytes)?)?;
                    Ok(LuaValue::Table(lua.create_sequence_from([event])?))
                });
            }));
            Ok(())
        });
    }
}

pub(super) fn register(lua: &Lua, smelt: &LuaTable, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "ipc",
        "Project-local datagrams between Unix endpoints in the same namespace.",
        Tier::Host,
    )?;
    let shared = shared.clone();
    m.private_live_only_fn(
        "__open",
        &["task", "namespace"],
        move |_, (task, namespace): (u64, String)| {
            let cwd = shared.evaluation_cwd();
            let sink = shared.resume_sink();
            sink.clone().spawn_blocking_with(task, move || {
                let endpoint = Endpoint::open(&cwd, &namespace);
                move |lua: &Lua| {
                    let endpoint = Arc::new(endpoint.map_err(LuaError::external)?);
                    lua.create_userdata(Handle {
                        endpoint,
                        sink,
                        reader: None,
                    })
                    .map(LuaValue::UserData)
                }
            });
            Ok(())
        },
    )?;
    m.private_live_only_fn("__close", &["handle"], |_, handle: LuaValue| {
        let LuaValue::UserData(handle) = handle else {
            return Err(LuaError::external("expected IPC handle"));
        };
        handle.take::<Handle>().map(drop)
    })
}
