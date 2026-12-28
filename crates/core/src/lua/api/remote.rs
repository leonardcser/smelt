//! Calls between a UI and the session it shows. `bootstrap/remote.lua` makes
//! them for the functions whose home is the session.

use crate::host::try_with_session_elsewhere;
use crate::lua::doc::{Home, Tier};
use crate::lua::lua_type::LuaType;
use crate::lua::module::{declare_home, LuaMod};
use crate::lua::shared::lock;
use crate::lua::{current_task_cancel, value, LuaResumeSink, LuaShared};
use mlua::prelude::*;
use serde_json::json;
use smelt_control::{Answered, ControlError, Program, SessionError};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// A call that runs in the session.
struct RemoteCall {
    heard: Arc<Mutex<Heard>>,
    shared: Arc<LuaShared>,
}

/// What came back from a call that its task did not take yet, or how the task
/// waits for it.
#[derive(Default)]
struct Heard {
    answers: VecDeque<Answered>,
    wait: Option<u64>,
}

impl Heard {
    /// Resumes the task with the next answer, if there is one and it waits.
    fn resume(&mut self, sink: &LuaResumeSink) {
        if self.answers.is_empty() {
            return;
        }
        let Some(wait) = self.wait.take() else {
            return;
        };
        let answer = match self.answers.pop_front() {
            Some(Answered::Part(part)) => json!({"value": part}),
            Some(Answered::Done(Ok(acted))) => json!({"value": {"results": acted["value"]}}),
            // Nothing more comes from a session that the UI does not follow any more.
            Some(Answered::Done(Err(SessionError::Control(ControlError::Disconnected)))) => {
                json!({"err": "the UI left the session", "details": "session_left"})
            }
            Some(Answered::Done(Err(error))) => json!({"err": error.to_string()}),
            None => return,
        };
        sink.resolve_json(wait, answer);
    }
}

impl LuaType for RemoteCall {
    fn lua_type() -> String {
        "userdata".into()
    }
}

impl LuaUserData for RemoteCall {
    fn add_methods<M: LuaUserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("next", |_, this, ()| {
            let wait = this.shared.next_external_id();
            let mut heard = lock(&this.heard);
            heard.wait = Some(wait);
            heard.resume(&this.shared.resume_sink());
            Ok(wait)
        });
    }
}

pub(super) fn register(lua: &Lua, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::internal(
        lua,
        "remote",
        "Calls between a UI and the session it shows.",
        Tier::Host,
    )?;
    // Declare where `smelt.<path>` runs, for a function that Lua defines. `home`
    // is the name of a `Home`.
    m.private_fn(
        "home",
        &["path", "home"],
        |lua, (path, home): (String, String)| {
            let home = Home::from_name(&home)
                .ok_or_else(|| LuaError::runtime(format!("smelt.{path}: unknown home `{home}`")))?;
            declare_home(lua, &path, home)
        },
    )?;
    let frontend = Arc::clone(shared);
    m.private_fn("_shows_session", &[], move |_, ()| -> LuaResult<bool> {
        Ok(frontend.frontend().shows_session())
    })?;
    // The directory that the session works in, or nil until the UI knows.
    m.private_fn("_session_cwd", &[], |_, ()| -> LuaResult<Option<String>> {
        Ok(try_with_session_elsewhere(|session| session.cwd).flatten())
    })?;
    let shared = Arc::clone(shared);
    // Start `path` with the packed `args` in the session. Each `call:next()` is
    // a wait for a table with either the `callback` that is called and its
    // `args`, or the packed `results`.
    m.private_live_only_fn(
        "__call",
        &["path", "args"],
        move |lua, (path, args): (String, LuaTable)| -> LuaResult<RemoteCall> {
            let count: usize = args.get("n")?;
            let args = (1..=count)
                .map(|index| value::to_json(lua, &args.raw_get::<LuaValue>(index)?))
                .collect::<LuaResult<Vec<_>>>()?;
            let heard = Arc::new(Mutex::new(Heard::default()));
            let over = CancellationToken::new();
            let hear = {
                let (heard, sink) = (heard.clone(), shared.resume_sink());
                let ends = over.clone().drop_guard();
                move |answered| {
                    let _ = &ends;
                    let mut heard = lock(&heard);
                    heard.answers.push_back(answered);
                    heard.resume(&sink);
                }
            };
            let calling =
                try_with_session_elsewhere(|session| session.line.call_function(path, args, hear))
                    .ok_or_else(|| LuaError::runtime("no UI shows a session here"))?;
            // The call stops with the task that waits.
            let cancel = current_task_cancel().unwrap_or_default();
            tokio::spawn(async move {
                tokio::select! {
                    _ = cancel.cancelled() => {}
                    _ = over.cancelled() => {}
                }
                drop(calling);
            });
            Ok(RemoteCall {
                heard,
                shared: shared.clone(),
            })
        },
    )?;
    // The command that runs `argv` on the machine of the session, on a terminal
    // of this one. Returns `nil, err` if there is none.
    m.private_live_only_fn(
        "__program",
        &["argv", "cwd", "env"],
        |_, (argv, cwd, env): (Vec<String>, String, Option<BTreeMap<String, String>>)| {
            let program = Program {
                argv,
                cwd: Some(cwd),
                env: env.unwrap_or_default().into_iter().collect(),
            };
            let host = try_with_session_elsewhere(|session| session.host).flatten();
            let program = match host {
                Some(host) => host.program(program),
                None => Ok(program),
            };
            Ok(match program {
                Ok(program) => (Some(program.argv), None),
                Err(error) => (None, Some(error.to_string())),
            })
        },
    )
}
