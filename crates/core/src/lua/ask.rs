//! Host-safe construction and callback dispatch for auxiliary model requests.

use mlua::{Function, Lua, ObjectLike, Table, Value};
use protocol::{EngineEvent, ModelCatalogMetadata, ModelTarget, ReasoningEffort, UiCommand};

use super::{LuaHandle, LuaShared};
use crate::SessionCore;
use crate::{ActiveModel, RuntimeState};
use smelt_session::history::ModelHistoryRead;

/// Frontend-owned inputs inherited by an auxiliary request.
pub struct AskContext {
    pub system: String,
    pub tools: Vec<protocol::ToolDef>,
    pub mode: protocol::AgentMode,
    pub reasoning_effort: ReasoningEffort,
    pub fast_mode: bool,
    pub session_id: String,
}

impl AskContext {
    /// A request with its own system prompt, no tools and no reasoning.
    pub fn standalone(system: String, session_id: String) -> Self {
        Self {
            system,
            tools: Vec::new(),
            mode: protocol::AgentMode::default(),
            reasoning_effort: ReasoningEffort::Off,
            fast_mode: false,
            session_id,
        }
    }
}

#[derive(Default)]
pub struct AskRequest {
    pub id: u64,
    pub messages: Vec<protocol::Message>,
    /// Send `messages` after the session history instead of on their own.
    pub with_history: bool,
    pub model: Option<String>,
    pub question: Option<String>,
    pub response_format: Option<protocol::AskResponseFormat>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub stream: bool,
    pub visible_retries: bool,
    /// The live session history `messages` continue.
    pub inherited: Option<protocol::InheritedHistory>,
    pub reply: protocol::AskReply,
}

impl AskRequest {
    /// A request without its own messages continues the session history, and
    /// so does one that asks for it.
    pub fn inherit_history(
        &mut self,
        read: ModelHistoryRead,
        artifact_dir: std::path::PathBuf,
    ) -> Result<(), String> {
        if self.with_history || self.messages.is_empty() {
            self.inherited = Some(protocol::InheritedHistory {
                identity: read.identity()?,
                items: read.read()?.items,
                artifact_dir,
            });
        }
        Ok(())
    }
}

/// Sends `request` on its model: the one it names, or the auxiliary model of
/// the active one.
pub fn send(
    core: &mut SessionCore,
    context: AskContext,
    request: AskRequest,
) -> Result<(), String> {
    let model = select_model(&core.config, request.model.as_deref())?;
    let api_key = match request.model {
        Some(_) => crate::credentials::lookup_api_key(&model.api_key_env, |v| std::env::var(v))
            .map_err(|error| error.message())?,
        None => crate::credentials::model_target(&mut core.config)?.api_key,
    };
    let catalog = model.reasoning_catalog();
    let command = prepare_request(
        &core.config,
        context,
        request,
        model.target(api_key),
        &catalog,
    )?;
    core.engine
        .try_send(command)
        .map_err(|_| "engine disconnected before accepting the question".into())
}

pub fn select_model(config: &RuntimeState, reference: Option<&str>) -> Result<ActiveModel, String> {
    match reference {
        // The active model survives reloads that drop its provider entry.
        Some(reference) => match config.active_model().filter(|m| m.key == reference) {
            Some(active) => Ok(active.clone()),
            None => crate::config::resolve_model_ref(&config.available_models, reference)
                .map(ActiveModel::from_resolved)
                .map_err(|error| error.to_string()),
        },
        None => config
            .active_model()
            .map(|model| model.auxiliary(&config.available_models))
            .ok_or_else(|| "no usable model is available".into()),
    }
}

pub fn prepare_request(
    config: &RuntimeState,
    context: AskContext,
    mut request: AskRequest,
    target: ModelTarget,
    catalog: &ModelCatalogMetadata,
) -> Result<UiCommand, String> {
    let reasoning_effort = match request.reasoning_effort {
        Some(effort) if catalog.supports_reasoning_effort(&effort) => effort,
        Some(effort) => {
            return Err(format!(
                "reasoning effort '{}' is not supported by model '{}'",
                effort.label(),
                target.model
            ))
        }
        None => catalog.reconcile_reasoning_effort(context.reasoning_effort),
    };
    if let Some(question) = request.question {
        request
            .messages
            .push(protocol::Message::user(protocol::Content::text(question)));
    }
    Ok(UiCommand::EngineAsk(Box::new(protocol::AskTask {
        id: request.id,
        system: context.system,
        messages: request.messages,
        target,
        request_config: config.request_runtime_config(),
        tools: context.tools,
        mode: context.mode,
        reasoning_effort,
        fast_mode: context.fast_mode,
        session_id: context.session_id,
        response_format: request.response_format,
        stream: request.stream,
        visible_retries: request.visible_retries,
        inherited: request.inherited.map(std::sync::Arc::new),
        reply: request.reply,
    })))
}

/// Callbacks of one `smelt.engine.ask` request.
#[derive(Default)]
pub struct AskHandlers {
    pub response: Option<Function>,
    pub delta: Option<Function>,
    pub rejected: Option<Function>,
    /// `smelt.Guard`. Once `guard:alive()` is false the draft callbacks stop,
    /// and the response is a cancellation.
    pub guard: Option<Table>,
}

/// Register callbacks in the runtime's single auxiliary-request ID namespace.
pub fn register_callbacks(
    shared: &LuaShared,
    lua: &Lua,
    handlers: AskHandlers,
) -> mlua::Result<(u64, bool)> {
    let AskHandlers {
        response,
        delta,
        rejected,
        guard,
    } = handlers;
    let id = shared
        .services
        .next_callback_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stream = delta.is_some();
    let callbacks = super::AskCallbacks {
        response: response.map(|f| LuaHandle::from_func(lua, f)).transpose()?,
        delta: delta.map(|f| LuaHandle::from_func(lua, f)).transpose()?,
        rejected: rejected.map(|f| LuaHandle::from_func(lua, f)).transpose()?,
        guard: guard.map(|g| LuaHandle::new(lua, g)).transpose()?,
    };
    if callbacks.response.is_some() || callbacks.delta.is_some() || callbacks.rejected.is_some() {
        shared
            .ask_callbacks
            .lock()
            .map_err(|_| mlua::Error::external("ask callback registry is unavailable"))?
            .insert(id, callbacks);
    }
    Ok((id, stream))
}

/// Whether callbacks under `guard` may still fire.
fn guard_alive(guard: Option<Table>) -> mlua::Result<bool> {
    guard.map_or(Ok(true), |guard| guard.call_method("alive", ()))
}

pub fn remove_callbacks(shared: &LuaShared, id: u64) {
    if let Ok(mut callbacks) = shared.ask_callbacks.lock() {
        callbacks.remove(&id);
    }
}

/// Returns whether the event belongs to a registered auxiliary request.
/// Registry locks are released before invoking Lua, which may register another ask.
pub fn dispatch_callbacks(
    shared: &LuaShared,
    lua: &Lua,
    event: &EngineEvent,
) -> mlua::Result<bool> {
    match event {
        EngineEvent::EngineAskResponse { id, message, error } => {
            let callbacks = shared
                .ask_callbacks
                .lock()
                .map_err(|_| mlua::Error::external("ask callback registry is unavailable"))?
                .remove(id);
            let Some(callbacks) = callbacks else {
                return Ok(false);
            };
            let guard = callbacks
                .guard
                .map(|guard| lua.registry_value(&guard.key))
                .transpose()?;
            let cancelled = protocol::ModelError {
                kind: protocol::ModelErrorKind::Cancelled,
                message: "cancelled".into(),
            };
            let (message, error) = if guard_alive(guard)? {
                (message.as_ref(), error.as_ref())
            } else {
                (None, Some(&cancelled))
            };
            if let Some(handle) = callbacks.response {
                let callback: Function = lua.registry_value(&handle.key)?;
                let message = message
                    .map(|message| super::serde_to_lua_preserving_nulls(lua, message))
                    .transpose()?
                    .unwrap_or(Value::Nil);
                let error = error
                    .map(|error| super::serde_to_lua_preserving_nulls(lua, error))
                    .transpose()?
                    .unwrap_or(Value::Nil);
                let _perf = smelt_perf::perf::begin("lua:ask_cb");
                callback.call::<()>((message, error))?;
            }
            Ok(true)
        }
        EngineEvent::EngineAskDelta { id, .. } | EngineEvent::EngineAskDraftRejected { id } => {
            let (callback, guard): (Option<Function>, Option<Table>) = {
                let callbacks = shared
                    .ask_callbacks
                    .lock()
                    .map_err(|_| mlua::Error::external("ask callback registry is unavailable"))?;
                let Some(callbacks) = callbacks.get(id) else {
                    return Ok(false);
                };
                let handle = match event {
                    EngineEvent::EngineAskDelta { .. } => &callbacks.delta,
                    _ => &callbacks.rejected,
                };
                (
                    handle
                        .as_ref()
                        .map(|handle| lua.registry_value(&handle.key))
                        .transpose()?,
                    callbacks
                        .guard
                        .as_ref()
                        .map(|guard| lua.registry_value(&guard.key))
                        .transpose()?,
                )
            };
            if !guard_alive(guard)? {
                return Ok(true);
            }
            if let Some(callback) = callback {
                match event {
                    EngineEvent::EngineAskDelta { delta, .. } => {
                        let _perf = smelt_perf::perf::begin("lua:ask_delta_cb");
                        callback.call::<()>(delta.clone())?
                    }
                    _ => {
                        let _perf = smelt_perf::perf::begin("lua:ask_rejected_cb");
                        callback.call::<()>(())?
                    }
                }
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::*;

    #[test]
    fn rejection_is_scoped_and_retains_callbacks_until_response() {
        let lua = Lua::new();
        let shared = LuaShared::default();
        lua.load("draft = ''; resets = 0; responses = 0")
            .exec()
            .unwrap();
        let delta = lua
            .load("return function(d) draft = draft .. d end")
            .eval()
            .unwrap();
        let rejected = lua
            .load("return function() draft = ''; resets = resets + 1 end")
            .eval()
            .unwrap();
        let response = lua.load("return function(message, err) assert(message == nil and err == nil); responses = responses + 1 end").eval().unwrap();
        let (id, stream) = register_callbacks(
            &shared,
            &lua,
            AskHandlers {
                response: Some(response),
                delta: Some(delta),
                rejected: Some(rejected),
                guard: None,
            },
        )
        .unwrap();
        assert!(stream);
        assert!(!dispatch_callbacks(
            &shared,
            &lua,
            &EngineEvent::EngineAskDraftRejected { id: id + 1 }
        )
        .unwrap());
        for event in [
            EngineEvent::EngineAskDelta {
                id,
                delta: "rejected".into(),
            },
            EngineEvent::EngineAskDraftRejected { id },
            EngineEvent::EngineAskDelta {
                id,
                delta: "accepted".into(),
            },
        ] {
            assert!(dispatch_callbacks(&shared, &lua, &event).unwrap());
        }
        assert_eq!(lua.globals().get::<String>("draft").unwrap(), "accepted");
        assert_eq!(lua.globals().get::<u64>("resets").unwrap(), 1);
        let response = EngineEvent::EngineAskResponse {
            id,
            message: None,
            error: None,
        };
        assert!(dispatch_callbacks(&shared, &lua, &response).unwrap());
        assert!(!dispatch_callbacks(&shared, &lua, &response).unwrap());
        assert_eq!(lua.globals().get::<u64>("responses").unwrap(), 1);
        assert!(shared.ask_callbacks.lock().unwrap().is_empty());
    }

    #[test]
    fn callbacks_can_register_another_request_without_registry_lock() {
        let lua = Lua::new();
        let shared = Rc::new(LuaShared::default());
        let registry = Rc::clone(&shared);
        let callback = lua
            .create_function(move |lua, ()| {
                register_callbacks(
                    &registry,
                    lua,
                    AskHandlers {
                        rejected: Some(lua.create_function(|_, ()| Ok(()))?),
                        ..AskHandlers::default()
                    },
                )?;
                Ok(())
            })
            .unwrap();
        let (id, _) = register_callbacks(
            &shared,
            &lua,
            AskHandlers {
                response: Some(callback.clone()),
                rejected: Some(callback),
                ..AskHandlers::default()
            },
        )
        .unwrap();
        assert!(
            dispatch_callbacks(&shared, &lua, &EngineEvent::EngineAskDraftRejected { id }).unwrap()
        );
        assert!(dispatch_callbacks(
            &shared,
            &lua,
            &EngineEvent::EngineAskResponse {
                id,
                message: None,
                error: None
            }
        )
        .unwrap());
        assert_eq!(shared.ask_callbacks.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_dead_guard_silences_drafts_and_cancels_the_response() {
        let lua = Lua::new();
        let shared = LuaShared::default();
        lua.load("alive = true; deltas = 0").exec().unwrap();
        let delta: Function = lua
            .load("return function() deltas = deltas + 1 end")
            .eval()
            .unwrap();
        let response: Function = lua
            .load("return function(message, err) reply, kind = message, err.kind end")
            .eval()
            .unwrap();
        let guard: Table = lua
            .load("return { alive = function() return alive end }")
            .eval()
            .unwrap();
        let (id, _) = register_callbacks(
            &shared,
            &lua,
            AskHandlers {
                response: Some(response),
                delta: Some(delta),
                guard: Some(guard),
                ..AskHandlers::default()
            },
        )
        .unwrap();
        let delta = EngineEvent::EngineAskDelta {
            id,
            delta: "text".into(),
        };
        assert!(dispatch_callbacks(&shared, &lua, &delta).unwrap());
        lua.load("alive = false").exec().unwrap();
        assert!(dispatch_callbacks(&shared, &lua, &delta).unwrap());
        let response = EngineEvent::EngineAskResponse {
            id,
            message: Some(protocol::Message::assistant(
                Some(protocol::Content::text("late")),
                None,
                None,
            )),
            error: None,
        };
        assert!(dispatch_callbacks(&shared, &lua, &response).unwrap());
        lua.load("assert(deltas == 1 and reply == nil and kind == 'cancelled', kind)")
            .exec()
            .unwrap();
        assert!(shared.ask_callbacks.lock().unwrap().is_empty());
    }

    #[test]
    fn cleanup_discards_callbacks_and_response_errors_do_not_leak() {
        let lua = Lua::new();
        let shared = LuaShared::default();
        let callback: Function = lua
            .load("return function() error('callback failed') end")
            .eval()
            .unwrap();
        let respond = |callback: &Function| AskHandlers {
            response: Some(callback.clone()),
            ..AskHandlers::default()
        };
        let (id, _) = register_callbacks(&shared, &lua, respond(&callback)).unwrap();
        remove_callbacks(&shared, id);
        assert!(!dispatch_callbacks(
            &shared,
            &lua,
            &EngineEvent::EngineAskResponse {
                id,
                message: None,
                error: None
            }
        )
        .unwrap());
        let (id, _) = register_callbacks(&shared, &lua, respond(&callback)).unwrap();
        assert!(dispatch_callbacks(
            &shared,
            &lua,
            &EngineEvent::EngineAskResponse {
                id,
                message: None,
                error: None
            }
        )
        .is_err());
        assert!(shared.ask_callbacks.lock().unwrap().is_empty());
    }
}
