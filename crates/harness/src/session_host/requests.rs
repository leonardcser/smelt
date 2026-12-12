//! The engine's calls into the session: Lua's say before each provider
//! request, on a context-window error and on each assembled response, plus
//! the reads and audits the engine asks of the frontend.
//!
//! A hook replies through a Lua function, possibly long after it returned,
//! as when it compacts first. Replies queue up and are delivered by
//! [`drain`] once the frontend has the session back, after each Lua entry.

use std::cell::RefCell;
use std::rc::Rc;

use engine::{HostCall, RequestReply};
use protocol::Message;
use smelt_kernel::PreparedRequestMessages;
use tokio::sync::oneshot;

use super::SessionFrontend;
use smelt_session::context_estimate::PrepareContextEstimate;

type Reply = oneshot::Sender<RequestReply>;

/// A turn as one run of it: cancelling work starts another run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TurnRun {
    pub turn_id: u64,
    pub cancel_generation: u64,
}

/// A provider request waiting for the go-ahead.
pub struct PendingRequest {
    pub turn_id: u64,
    pub messages: PreparedRequestMessages,
    pub estimated_tokens: u32,
    pub reply: Reply,
}

/// What a hook decided about its request.
pub enum RequestDecision {
    Continue,
    Stop,
    ReplaceCanonical(Vec<Message>),
    ReplaceModelHistory,
    Abort(String),
}

struct PendingHook {
    run: TurnRun,
    reply: RefCell<Option<Reply>>,
    decision: RefCell<Option<RequestDecision>>,
    /// The request a prepare hook may read. Dropped when the hook resolves,
    /// so Lua GC timing never holds a full history copy.
    messages: RefCell<Option<PreparedRequestMessages>>,
}

/// The hook waiting on Lua, if one is. A frontend root owns one.
#[derive(Default)]
pub struct RequestHooks {
    pending: Option<Rc<PendingHook>>,
    /// After compaction, stop before asking the model so queued input can
    /// start a fresh turn. A cancellation invalidates the entire run.
    handoff: Option<TurnRun>,
}

impl RequestHooks {
    pub fn handoff_pending(&self) -> bool {
        self.handoff.is_some()
    }

    /// The turn run of the hook waiting on Lua.
    pub fn pending_run(&self) -> Option<TurnRun> {
        self.pending.as_ref().map(|hook| hook.run)
    }
}

/// Defer steering during a compaction hook. Once held, later inputs for
/// this run must wait too, even after the hook releases its busy indicator.
pub fn defer_for_compaction(host: &mut impl SessionFrontend, compacting: bool) -> bool {
    let Some(run) = host.active_run() else {
        return false;
    };
    let hooks = host.request_hooks();
    if compacting && hooks.pending_run() == Some(run) {
        hooks.handoff = Some(run);
    }
    hooks.handoff == Some(run)
}

fn complete(hook: &PendingHook, decision: RequestDecision) {
    if hook.reply.borrow().is_some() {
        hook.decision.borrow_mut().get_or_insert(decision);
    }
}

/// The Lua reply function, unlike the hook, owns the default decision: one
/// collected without replying continues the request.
struct ReplyGuard(Rc<PendingHook>);

impl Drop for ReplyGuard {
    fn drop(&mut self) {
        complete(&self.0, RequestDecision::Continue);
    }
}

fn decision_from_lua(lua: &mlua::Lua, value: mlua::Value) -> mlua::Result<RequestDecision> {
    let mlua::Value::Table(table) = value else {
        return Ok(RequestDecision::Continue);
    };
    Ok(match table.get::<Option<String>>("action")?.as_deref() {
        Some("abort") => RequestDecision::Abort(table.get("message")?),
        Some("replace")
            if table.get::<Option<String>>("source")?.as_deref() == Some("model_history") =>
        {
            RequestDecision::ReplaceModelHistory
        }
        Some("replace") => table
            .get::<mlua::Value>("messages")
            .ok()
            .and_then(|messages| smelt_core::lua::lua_to_serde::<Vec<Message>>(lua, &messages))
            .map_or(RequestDecision::Continue, RequestDecision::ReplaceCanonical),
        _ => RequestDecision::Continue,
    })
}

fn reply_function(lua: &mlua::Lua, hook: Rc<PendingHook>) -> mlua::Result<mlua::Function> {
    let guard = ReplyGuard(hook);
    lua.create_function(move |lua, value: mlua::Value| {
        if guard.0.reply.borrow().is_none() || guard.0.decision.borrow().is_some() {
            return Ok(());
        }
        let (decision, result) = match decision_from_lua(lua, value) {
            Ok(decision) => (decision, Ok(())),
            Err(error) => (RequestDecision::Continue, Err(error)),
        };
        complete(&guard.0, decision);
        result
    })
}

/// Only the session that lent the hook to Lua can consume its decision.
pub fn drain<F: SessionFrontend>(frontend: &mut F) {
    let Some(hook) = frontend.request_hooks().pending.clone() else {
        return;
    };
    let Some(decision) = hook.decision.take() else {
        return;
    };
    if let Some(reply) = hook.reply.take() {
        let _ = reply.send(resolve(frontend, &hook, decision));
    }
}

fn resolve<F: SessionFrontend>(
    frontend: &mut F,
    hook: &Rc<PendingHook>,
    decision: RequestDecision,
) -> RequestReply {
    hook.messages.borrow_mut().take();
    frontend.request_hooks().pending = None;
    let current = frontend.active_run() == Some(hook.run);
    frontend.request_hook_resolved();
    let held = current
        && frontend.request_hooks().handoff == Some(hook.run)
        && !matches!(decision, RequestDecision::Abort(_) | RequestDecision::Stop)
        && frontend.has_queued_request();
    if !held {
        frontend.request_hooks().handoff = None;
    }
    if !current {
        return smelt_kernel::RequestDecision::Stop.into();
    }
    if held {
        return smelt_kernel::RequestDecision::Finish.into();
    }
    let decision = match decision {
        RequestDecision::Continue => smelt_kernel::RequestDecision::Continue,
        RequestDecision::Stop => smelt_kernel::RequestDecision::Stop,
        RequestDecision::ReplaceCanonical(messages) => {
            smelt_kernel::RequestDecision::Replace(messages)
        }
        RequestDecision::ReplaceModelHistory => {
            return match frontend
                .open_session()
                .document()
                .model_history_read()
                .read()
            {
                Ok(source) => RequestReply {
                    decision: smelt_kernel::RequestDecision::ReplaceHistory(source.items),
                    coordinates: source.coordinates,
                },
                Err(error) => smelt_kernel::RequestDecision::Abort(error).into(),
            };
        }
        RequestDecision::Abort(message) => smelt_kernel::RequestDecision::Abort(message),
    };
    decision.into()
}

/// Stops the request of the hook waiting on Lua.
pub fn cancel<F: SessionFrontend>(frontend: &mut F) {
    frontend.request_hooks().handoff = None;
    if let Some(hook) = frontend.request_hooks().pending.clone() {
        let decision = resolve(frontend, &hook, RequestDecision::Stop);
        if let Some(reply) = hook.reply.borrow_mut().take() {
            let _ = reply.send(decision);
        }
    }
}

/// Serves one engine call.
pub fn dispatch<F: SessionFrontend>(frontend: &mut F, call: HostCall) {
    let active = |frontend: &F, turn_id| {
        frontend
            .active_run()
            .is_some_and(|run| run.turn_id == turn_id)
    };
    match call {
        HostCall::NativeToolEvaluation {
            session_id,
            call,
            mode,
            reply,
            ..
        } => {
            let evaluation = if frontend.core().native_session.as_deref() == Some(&session_id)
                && session_id == frontend.session_id()
                && !frontend.open_session().is_read_only()
            {
                let lua = frontend.lua();
                frontend.lend(|| smelt_core::native_policy::evaluate(&lua, mode, &call))
            } else {
                protocol::ToolEvaluation::deny()
            };
            let _ = reply.send(evaluation);
        }
        HostCall::ModelHistory {
            turn_id,
            identity,
            reply,
        } => {
            if !active(frontend, turn_id) {
                let _ = reply.send(Err("the turn is no longer active".into()));
                return;
            }
            let read = frontend.open_session().document().model_history_read();
            // Stored history reads block; a failed spawn drops `reply`,
            // which fails the import.
            let _ = std::thread::Builder::new()
                .name("smelt-model-history".into())
                .spawn(move || {
                    let _ = reply.send(read.read_matching(&identity));
                });
        }
        HostCall::ProviderResponse {
            turn_id,
            message,
            reply,
        } => {
            let response = if active(frontend, turn_id) {
                run_response_hooks(frontend, message)
            } else {
                None
            };
            let _ = reply.send(response);
        }
        HostCall::RecoverFromContextLimit {
            turn_id,
            messages,
            reply,
        } => {
            if !active(frontend, turn_id) {
                let _ = reply.send(smelt_kernel::RequestDecision::Stop.into());
                return;
            }
            recover_from_context_limit(frontend, messages, reply);
        }
        HostCall::RequestAudit {
            session_id,
            entry,
            payload_mode,
        } => {
            if session_id != frontend.session_id() {
                return;
            }
            if let Err(cause) = frontend
                .open_session_mut()
                .append_request_audit(*entry, payload_mode)
            {
                frontend.warn(format!("request audit was not queued: {}", cause.message));
            }
        }
        HostCall::PrepareRequest {
            turn_id,
            messages,
            estimated_tokens,
            reply,
        } => {
            if !active(frontend, turn_id) {
                let _ = reply.send(smelt_kernel::RequestDecision::Stop.into());
                return;
            }
            prepare(
                frontend,
                PendingRequest {
                    turn_id,
                    messages,
                    estimated_tokens,
                    reply,
                },
                false,
            );
        }
    }
}

/// Hands the first `smelt.engine.on_prepare_request` hook the request.
/// After the project context changed, the request is rebuilt from the
/// session history.
pub fn prepare<F: SessionFrontend>(
    frontend: &mut F,
    request: PendingRequest,
    context_changed: bool,
) {
    let PendingRequest {
        turn_id: _,
        messages,
        estimated_tokens,
        reply,
    } = request;
    let lua = frontend.lua();
    let Some(hook) = lua
        .shared()
        .hooks
        .prepare_request
        .snapshot_for(&lua.lua, "")
        .into_iter()
        .next()
    else {
        let _ = reply.send(smelt_kernel::RequestDecision::Continue.into());
        return;
    };
    let messages = if context_changed {
        match frontend.open_session().document().model_messages() {
            Ok(messages) => PreparedRequestMessages::model_only(messages),
            Err(error) => {
                let _ = reply.send(smelt_kernel::RequestDecision::Abort(error).into());
                return;
            }
        }
    } else {
        messages
    };
    let identity = frontend.core().config.context_token_identity();
    let estimate = frontend
        .open_session()
        .document()
        .context_estimate(&identity, estimated_tokens);
    let history_len = frontend.open_session().document().history_len();
    let estimate = estimate.unwrap_or_else(|error| {
        frontend.warn(format!("failed to read canonical session history: {error}"));
        PrepareContextEstimate::full_request(estimated_tokens, history_len)
    });
    call_hook(
        frontend,
        "on_prepare_request",
        hook,
        |lua, hook| {
            *hook.messages.borrow_mut() = Some(messages);
            prepare_payload(lua, hook, estimated_tokens, estimate).map(mlua::Value::Table)
        },
        reply,
    );
}

/// Hands the first `smelt.engine.on_context_limit` hook the request that
/// overflowed the context window.
fn recover_from_context_limit<F: SessionFrontend>(
    frontend: &mut F,
    messages: Vec<Message>,
    reply: Reply,
) {
    let lua = frontend.lua();
    let Some(hook) = lua
        .shared()
        .hooks
        .context_limit
        .snapshot_for(&lua.lua, "")
        .into_iter()
        .next()
    else {
        let _ = reply.send(smelt_kernel::RequestDecision::Continue.into());
        return;
    };
    call_hook(
        frontend,
        "on_context_limit",
        hook,
        |lua, _| smelt_core::lua::serde_to_lua_preserving_nulls(lua, &messages),
        reply,
    );
}

fn call_hook<F: SessionFrontend>(
    frontend: &mut F,
    label: &str,
    function: mlua::Function,
    payload: impl FnOnce(&mlua::Lua, &Rc<PendingHook>) -> mlua::Result<mlua::Value>,
    reply: Reply,
) {
    cancel(frontend);
    let Some(run) = frontend.active_run() else {
        let _ = reply.send(smelt_kernel::RequestDecision::Stop.into());
        return;
    };
    let hook = Rc::new(PendingHook {
        run,
        reply: RefCell::new(Some(reply)),
        decision: RefCell::new(None),
        messages: RefCell::new(None),
    });
    frontend.request_hooks().pending = Some(Rc::clone(&hook));
    let lua = frontend.lua();
    let result = frontend.lend(|| {
        let payload = payload(&lua.lua, &hook)?;
        let reply = reply_function(&lua.lua, Rc::clone(&hook))?;
        function.call::<()>((payload, reply))
    });
    if let Err(error) = result {
        frontend.lend(|| lua.record_error(format!("{label}: {error}")));
        complete(&hook, RequestDecision::Continue);
        drain(frontend);
    }
}

/// The request table a prepare hook receives. `messages` is built when the
/// hook first reads it, so hooks that only read the estimates do not pay to
/// copy a long history into Lua.
fn prepare_payload(
    lua: &mlua::Lua,
    hook: &Rc<PendingHook>,
    estimated_tokens: u32,
    estimate: PrepareContextEstimate,
) -> mlua::Result<mlua::Table> {
    let request = lua.create_table()?;
    request.set("estimated_tokens", estimated_tokens)?;
    request.set("estimated_context_tokens", estimate.total_context_tokens)?;
    request.set("context_estimate", context_estimate_table(estimate, lua)?)?;
    let hook = Rc::clone(hook);
    let metatable = lua.create_table()?;
    metatable.set(
        "__index",
        lua.create_function(move |lua, (table, key): (mlua::Table, mlua::Value)| {
            let is_messages =
                matches!(&key, mlua::Value::String(key) if key.as_bytes() == b"messages");
            if !is_messages {
                return Ok(mlua::Value::Nil);
            }
            let messages = hook.messages.borrow();
            let Some(messages) = messages.as_ref() else {
                return Err(mlua::Error::runtime(
                    "request.messages is only readable until the hook replies",
                ));
            };
            let value = smelt_core::lua::serde_to_lua_preserving_nulls(lua, &messages.model())?;
            table.raw_set("messages", value.clone())?;
            Ok(value)
        })?,
    )?;
    request.set_metatable(Some(metatable))?;
    Ok(request)
}

/// Runs the `smelt.engine.on_response` hooks in registration order, each
/// seeing the previous replacement. `None` keeps the original message.
pub fn run_response_hooks<F: SessionFrontend>(
    frontend: &mut F,
    message: Message,
) -> Option<Message> {
    let lua = frontend.lua();
    let functions = lua.shared().hooks.response.snapshot_for(&lua.lua, "");
    if functions.is_empty() {
        return None;
    }
    let mut current = smelt_core::lua::serde_to_lua_preserving_nulls(&lua.lua, &message).ok()?;
    frontend.lend(|| {
        let mut replaced = false;
        for function in functions {
            match function.call::<mlua::Value>(current.clone()) {
                Ok(value @ mlua::Value::Table(_)) => {
                    current = value;
                    replaced = true;
                }
                Ok(_) => {}
                Err(error) => lua.record_error(format!("smelt.engine.on_response: {error}")),
            }
        }
        replaced
            .then(|| smelt_core::lua::lua_to_serde::<Message>(&lua.lua, &current))
            .flatten()
    })
}

fn context_estimate_table(
    estimate: smelt_session::context_estimate::PrepareContextEstimate,
    lua: &mlua::Lua,
) -> mlua::Result<mlua::Table> {
    let table = lua.create_table()?;
    table.set("source", estimate.source.as_str())?;
    table.set("total_context_tokens", estimate.total_context_tokens)?;
    table.set("provider_context_tokens", estimate.provider_context_tokens)?;
    table.set("estimated_delta_tokens", estimate.estimated_delta_tokens)?;
    table.set(
        "latest_snapshot_history_len",
        estimate.latest_snapshot_history_len,
    )?;
    table.set("current_history_len", estimate.current_history_len)?;
    Ok(table)
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Content;

    #[tokio::test(flavor = "current_thread")]
    async fn only_the_session_that_started_a_hook_drains_its_reply() {
        let dir = tempfile::tempdir().unwrap();
        let mut owner = crate::session::tests::saving(dir.path()).session;
        let mut other = crate::session::tests::saving(dir.path()).session;
        let (reply, mut response) = oneshot::channel();
        let hook = Rc::new(PendingHook {
            run: TurnRun {
                turn_id: 1,
                cancel_generation: 0,
            },
            reply: RefCell::new(Some(reply)),
            decision: RefCell::new(None),
            messages: RefCell::new(None),
        });
        owner.request_hooks().pending = Some(Rc::clone(&hook));
        complete(&hook, RequestDecision::Continue);
        drain(&mut other);
        assert!(matches!(
            response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        drain(&mut owner);
        assert!(response.try_recv().is_ok());
        assert!(owner.request_hooks().pending_run().is_none());
    }

    #[test]
    fn prepare_request_builds_messages_lazily_on_access() {
        let lua = mlua::Lua::new();
        let (reply, _response) = oneshot::channel();
        let hook = Rc::new(PendingHook {
            run: TurnRun {
                turn_id: 0,
                cancel_generation: 0,
            },
            reply: RefCell::new(Some(reply)),
            decision: RefCell::new(None),
            messages: RefCell::new(Some(PreparedRequestMessages::model_only(vec![
                Message::user(Content::text("hello")),
            ]))),
        });
        let request = prepare_payload(&lua, &hook, 42, PrepareContextEstimate::full_request(42, 1))
            .expect("request table");

        assert!(request.raw_get::<mlua::Value>("messages").unwrap().is_nil());
        assert_eq!(request.get::<u32>("estimated_tokens").unwrap(), 42);
        let messages = request.get::<mlua::Table>("messages").unwrap();
        let first = messages.get::<mlua::Table>(1).unwrap();
        assert_eq!(first.get::<String>("role").unwrap(), "user");
        assert!(request
            .raw_get::<mlua::Value>("messages")
            .unwrap()
            .is_table());

        hook.messages.borrow_mut().take();
        let fresh = prepare_payload(&lua, &hook, 42, PrepareContextEstimate::full_request(42, 1))
            .expect("request table");
        let error = fresh
            .get::<mlua::Table>("messages")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("only readable until the hook replies"),
            "{error}"
        );
    }
}
