//! Lua's say in a turn: before each provider request, on a context-window
//! error and on each assembled response.
//!
//! A hook replies through a Lua function, possibly long after it returned,
//! as when it compacts first. Replies queue up, and
//! [`Session::deliver_hook_replies`] delivers them after each Lua entry.

use std::cell::RefCell;
use std::rc::Rc;

use engine::RequestReply;
use protocol::Message;
use smelt_kernel::{PreparedRequestMessages, RequestDecision};
use tokio::sync::oneshot;

use super::Session;
use smelt_core::part::Part;
use smelt_session::context_estimate::PrepareContextEstimate;

type Reply = oneshot::Sender<RequestReply>;

/// A turn as one run of it: cancelling work starts another run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TurnRun {
    pub turn_id: u64,
    pub cancel_generation: u64,
}

/// A provider request waiting for the go-ahead.
pub(crate) struct PendingRequest {
    pub turn_id: u64,
    pub messages: PreparedRequestMessages,
    pub estimated_tokens: u32,
    pub reply: Reply,
}

/// What a hook decided about its request.
enum HookDecision {
    Request(RequestDecision),
    /// Send the session's model history, read once the hook resolves.
    ReplaceModelHistory,
}

impl From<RequestDecision> for HookDecision {
    fn from(decision: RequestDecision) -> Self {
        Self::Request(decision)
    }
}

struct PendingHook {
    run: TurnRun,
    reply: RefCell<Option<Reply>>,
    decision: RefCell<Option<HookDecision>>,
    /// The request a prepare hook may read. Dropped when the hook resolves,
    /// so Lua GC timing never holds a full history copy.
    messages: RefCell<Option<PreparedRequestMessages>>,
}

/// The hook waiting on Lua, if one is.
#[derive(Default)]
pub struct RequestHooks {
    pending: Option<Rc<PendingHook>>,
    /// After compaction, stop before asking the model so queued input can
    /// start a fresh turn. A cancellation invalidates the entire run.
    handoff: Option<TurnRun>,
}

impl RequestHooks {
    /// The turn run of the hook waiting on Lua.
    pub fn pending_run(&self) -> Option<TurnRun> {
        self.pending.as_ref().map(|hook| hook.run)
    }
}

fn complete(hook: &PendingHook, decision: impl Into<HookDecision>) {
    if hook.reply.borrow().is_some() {
        hook.decision
            .borrow_mut()
            .get_or_insert_with(|| decision.into());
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

fn decision_from_lua(lua: &mlua::Lua, value: mlua::Value) -> mlua::Result<HookDecision> {
    let mlua::Value::Table(table) = value else {
        return Ok(RequestDecision::Continue.into());
    };
    let decision = match table.get::<Option<String>>("action")?.as_deref() {
        Some("abort") => RequestDecision::Abort(table.get("message")?),
        Some("replace")
            if table.get::<Option<String>>("source")?.as_deref() == Some("model_history") =>
        {
            return Ok(HookDecision::ReplaceModelHistory);
        }
        Some("replace") => table
            .get::<mlua::Value>("messages")
            .ok()
            .and_then(|messages| smelt_core::lua::lua_to_serde::<Vec<Message>>(lua, &messages))
            .map_or(RequestDecision::Continue, RequestDecision::Replace),
        _ => RequestDecision::Continue,
    };
    Ok(decision.into())
}

fn reply_function(lua: &mlua::Lua, hook: Rc<PendingHook>) -> mlua::Result<mlua::Function> {
    let guard = ReplyGuard(hook);
    lua.create_function(move |lua, value: mlua::Value| {
        if guard.0.reply.borrow().is_none() || guard.0.decision.borrow().is_some() {
            return Ok(());
        }
        let (decision, result) = match decision_from_lua(lua, value) {
            Ok(decision) => (decision, Ok(())),
            Err(error) => (RequestDecision::Continue.into(), Err(error)),
        };
        complete(&guard.0, decision);
        result
    })
}

impl Session {
    /// Defer steering during a compaction hook. Once held, later inputs for
    /// this run must wait too, even after the hook releases its busy indicator.
    pub(super) fn defer_queued_compaction_handoff(&mut self) -> bool {
        let Some(run) = self.active_run() else {
            return false;
        };
        let compacting = self.hook_compacts();
        let hooks = &mut self.conversation.request_hooks;
        if compacting && hooks.pending_run() == Some(run) {
            hooks.handoff = Some(run);
        }
        hooks.handoff == Some(run)
    }

    /// The turn running now, if one is.
    pub(crate) fn active_run(&self) -> Option<TurnRun> {
        let turns = &self.conversation.turns;
        Some(TurnRun {
            turn_id: turns.active_id()?,
            cancel_generation: turns.cancel_generation(),
        })
    }

    /// Answers the request whose hook replied.
    pub(super) fn deliver_hook_replies(&mut self) {
        let Some(hook) = self.conversation.request_hooks.pending.clone() else {
            return;
        };
        let Some(decision) = hook.decision.take() else {
            return;
        };
        if let Some(reply) = hook.reply.take() {
            let _ = reply.send(self.resolve_hook(&hook, decision));
        }
    }

    fn resolve_hook(&mut self, hook: &Rc<PendingHook>, decision: HookDecision) -> RequestReply {
        hook.messages.borrow_mut().take();
        self.conversation.request_hooks.pending = None;
        let current = self.active_run() == Some(hook.run);
        self.settle_request_hook();
        let held = current
            && self.conversation.request_hooks.handoff == Some(hook.run)
            && !matches!(
                decision,
                HookDecision::Request(RequestDecision::Abort(_) | RequestDecision::Stop)
            )
            && self.queue().has_request();
        if !held {
            self.conversation.request_hooks.handoff = None;
        }
        if !current {
            return RequestDecision::Stop.into();
        }
        if held {
            return RequestDecision::Finish.into();
        }
        match decision {
            HookDecision::Request(decision) => decision.into(),
            HookDecision::ReplaceModelHistory => {
                match self.conversation.document().model_history_read().read() {
                    Ok(source) => RequestReply {
                        decision: RequestDecision::ReplaceHistory(source.items),
                        coordinates: source.coordinates,
                    },
                    Err(error) => RequestDecision::Abort(error).into(),
                }
            }
        }
    }

    /// Stops the request of the hook waiting on Lua.
    pub(super) fn cancel_hook(&mut self) {
        self.conversation.request_hooks.handoff = None;
        if let Some(hook) = self.conversation.request_hooks.pending.clone() {
            let decision = self.resolve_hook(&hook, RequestDecision::Stop.into());
            if let Some(reply) = hook.reply.borrow_mut().take() {
                let _ = reply.send(decision);
            }
        }
    }

    /// Hands the first `smelt.engine.on_prepare_request` hook the request.
    /// After the project context changed, the request is rebuilt from the
    /// session history.
    pub(super) fn run_prepare_hook(&mut self, request: PendingRequest, context_changed: bool) {
        let PendingRequest {
            turn_id: _,
            messages,
            estimated_tokens,
            reply,
        } = request;
        let hooks = &self.lua.shared().hooks.prepare_request;
        let hook = hooks.snapshot(&self.lua.lua).into_iter().next();
        let Some(hook) = hook else {
            let _ = reply.send(RequestDecision::Continue.into());
            return;
        };
        let messages = if context_changed {
            match self.conversation.document().model_messages() {
                Ok(messages) => PreparedRequestMessages::model_only(messages),
                Err(error) => {
                    let _ = reply.send(RequestDecision::Abort(error).into());
                    return;
                }
            }
        } else {
            messages
        };
        let identity = self.core.config.context_token_identity();
        let estimate = self
            .conversation
            .document()
            .context_estimate(&identity, estimated_tokens);
        let history_len = self.conversation.document().history_len();
        let estimate = estimate.unwrap_or_else(|error| {
            self.notify_warn(format!("failed to read canonical session history: {error}"));
            PrepareContextEstimate::full_request(estimated_tokens, history_len)
        });
        self.call_hook(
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
    pub(super) fn recover_from_context_limit(&mut self, messages: Vec<Message>, reply: Reply) {
        let hooks = &self.lua.shared().hooks.context_limit;
        let hook = hooks.snapshot(&self.lua.lua).into_iter().next();
        let Some(hook) = hook else {
            let _ = reply.send(RequestDecision::Continue.into());
            return;
        };
        self.call_hook(
            "on_context_limit",
            hook,
            |lua, _| smelt_core::lua::serde_to_lua_preserving_nulls(lua, &messages),
            reply,
        );
    }

    fn call_hook(
        &mut self,
        label: &str,
        function: mlua::Function,
        payload: impl FnOnce(&mlua::Lua, &Rc<PendingHook>) -> mlua::Result<mlua::Value>,
        reply: Reply,
    ) {
        self.cancel_hook();
        let Some(run) = self.active_run() else {
            let _ = reply.send(RequestDecision::Stop.into());
            return;
        };
        let hook = Rc::new(PendingHook {
            run,
            reply: RefCell::new(Some(reply)),
            decision: RefCell::new(None),
            messages: RefCell::new(None),
        });
        self.conversation.request_hooks.pending = Some(Rc::clone(&hook));
        let result = self.with_lua(|lua| {
            let payload = payload(&lua.lua, &hook)?;
            let reply = reply_function(&lua.lua, Rc::clone(&hook))?;
            function.call::<()>((payload, reply))
        });
        if let Err(error) = result {
            self.with_lua(|lua| lua.record_error(format!("{label}: {error}")));
            complete(&hook, RequestDecision::Continue);
            self.deliver_hook_replies();
        }
    }

    /// Runs the `smelt.engine.on_response` hooks in registration order, each
    /// seeing the previous replacement. `None` keeps the original message.
    pub(super) fn run_response_hooks(&mut self, message: Message) -> Option<Message> {
        let vm = self.lua.lua.clone();
        let functions = self.lua.shared().hooks.response.snapshot(&vm);
        if functions.is_empty() {
            return None;
        }
        let mut current = smelt_core::lua::serde_to_lua_preserving_nulls(&vm, &message).ok()?;
        let mut replaced = false;
        self.with_lua(|lua| {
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
        });
        replaced
            .then(|| smelt_core::lua::lua_to_serde::<Message>(&vm, &current))
            .flatten()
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
