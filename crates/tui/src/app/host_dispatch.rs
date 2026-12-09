//! Dispatch `engine::HostCall` requests through the matching Lua hooks
//! on the TUI main thread. Each `HostCall` carries its own
//! `oneshot::Sender` for the reply; we send back at most once.

use crate::app::cwd::PreparedProjectContext;
use crate::app::lua_lifecycle::{CwdChange, CwdOwner, LuaTransition};
use crate::app::TuiApp;
use engine::{HostCall, HostRequestDecision, PreparedRequestMessages};
use protocol::Message;
#[cfg(test)]
use smelt_core::context_estimate::PrepareContextEstimateSource;
use smelt_core::context_estimate::{
    PrepareContextEstimate, HISTORY_DELTA_MAX_ITEMS as PREPARE_CONTEXT_HISTORY_DELTA_MAX_ITEMS,
};
use smelt_core::lua::{HookRegistry, LuaShared};
use smelt_core::working::TurnPhase;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use tokio::sync::oneshot;

type MessageReply = oneshot::Sender<HostRequestDecision>;

thread_local! {
    static DEFERRED_HOST_REPLIES: RefCell<Vec<DeferredHostReply>> = const { RefCell::new(Vec::new()) };
}

enum DeferredRequestDecision {
    Continue,
    Stop,
    ReplaceCanonical(Vec<Message>),
    ReplaceModelHistory,
    Abort(String),
}

#[derive(Default)]
pub(super) struct HostWorkState {
    project_request: Option<ProjectRequest>,
    pending: Option<Rc<RequestHook>>,
    context_recalculation: Option<super::BusyToken>,
    handoff_turn: Option<u64>,
}

/// A provider request waiting for the engine's go-ahead.
struct PendingRequest {
    turn_id: u64,
    messages: PreparedRequestMessages,
    estimated_tokens: u32,
    reply: MessageReply,
}

struct ProjectRequest {
    cancel_generation: u64,
    request: PendingRequest,
    refresh: ProjectRefresh,
}

/// How a provider request brings its project context up to date.
enum ProjectRefresh {
    /// Re-read the session cwd's project off the main thread.
    Context {
        target_cwd: std::path::PathBuf,
        lua_generation: u64,
        runtime_revision: u64,
        preparation: super::cwd::ProjectPreparation,
    },
    /// The process cwd was renamed: a cwd transition moves the session there.
    Cwd { previous_context: String },
}

struct RequestHook {
    turn_id: u64,
    cancel_generation: u64,
    reply: RefCell<Option<MessageReply>>,
    compaction: RefCell<Option<super::BusyToken>>,
    /// The request a prepare hook may read. Dropped when the hook resolves,
    /// so Lua GC timing never holds a full history copy.
    messages: RefCell<Option<PreparedRequestMessages>>,
}

impl RequestHook {
    fn is_current(&self, app: &TuiApp) -> bool {
        Some(self.turn_id) == app.active_agent_turn_id()
            && self.cancel_generation == app.conversation.cancel_generation()
    }

    fn complete(self: &Rc<Self>, decision: DeferredRequestDecision) {
        let Some(reply) = self.reply.borrow_mut().take() else {
            return;
        };
        DEFERRED_HOST_REPLIES.with(|replies| {
            replies.borrow_mut().push(DeferredHostReply {
                reply,
                decision,
                owner: Rc::clone(self),
            });
        });
    }

    fn finish_compaction(&self) {
        if let Some(token) = self.compaction.borrow_mut().take() {
            token.release();
        }
    }
}

/// The Lua callback, unlike the pending request, owns the default reply.
/// GC and reload complete through the same main-thread path as an explicit reply.
struct RequestHookReply(Rc<RequestHook>);

impl Drop for RequestHookReply {
    fn drop(&mut self) {
        self.0.complete(DeferredRequestDecision::Continue);
    }
}

/// An actual context recalculation, independent of request-hook waiting.
/// The hook may revoke the token even while Lua retains this handle.
pub(crate) struct ContextRecalculation(super::BusyToken);

impl Drop for ContextRecalculation {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl mlua::UserData for ContextRecalculation {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("remove", |_, this, ()| Ok(this.0.release()));
        methods.add_method("alive", |_, this, ()| Ok(this.0.is_active()));
    }
}

struct DeferredHostReply {
    reply: MessageReply,
    decision: DeferredRequestDecision,
    owner: Rc<RequestHook>,
}

fn current_model_history_decision(app: &mut TuiApp) -> HostRequestDecision {
    match app.model_history_source() {
        Ok(source) => HostRequestDecision::replace_model_history(source.items, source.coordinates),
        Err(error) => HostRequestDecision::Abort(error),
    }
}

fn request_decision_from_lua(
    inner_lua: &mlua::Lua,
    value: mlua::Value,
) -> mlua::Result<DeferredRequestDecision> {
    let mlua::Value::Table(t) = value else {
        return Ok(DeferredRequestDecision::Continue);
    };

    match t.get::<Option<String>>("action")?.as_deref() {
        Some("continue") | None => Ok(DeferredRequestDecision::Continue),
        Some("abort") => Ok(DeferredRequestDecision::Abort(t.get::<String>("message")?)),
        Some("replace") => {
            if t.get::<Option<String>>("source")?.as_deref() == Some("model_history") {
                return Ok(DeferredRequestDecision::ReplaceModelHistory);
            }
            Ok(t.get::<mlua::Value>("messages")
                .ok()
                .and_then(|v| smelt_core::lua::lua_to_serde::<Vec<Message>>(inner_lua, &v))
                .map(DeferredRequestDecision::ReplaceCanonical)
                .unwrap_or(DeferredRequestDecision::Continue))
        }
        Some(_) => Ok(DeferredRequestDecision::Continue),
    }
}

fn create_message_reply_fn(
    lua: &mlua::Lua,
    owner: Rc<RequestHook>,
) -> mlua::Result<mlua::Function> {
    let reply = RequestHookReply(owner);
    lua.create_function(move |inner_lua, value: mlua::Value| {
        if reply.0.reply.borrow().is_none() {
            // Defensive double replies are silent no-ops.
            return Ok(());
        }
        let (decision, result) = match request_decision_from_lua(inner_lua, value) {
            Ok(decision) => (decision, Ok(())),
            Err(error) => (DeferredRequestDecision::Continue, Err(error)),
        };
        reply.0.complete(decision);
        result
    })
}

pub(crate) fn drain_deferred_host_replies(app: &mut TuiApp) {
    let replies = DEFERRED_HOST_REPLIES.with(|replies| std::mem::take(&mut *replies.borrow_mut()));
    for reply in replies {
        let decision = app.resolve_request_hook(&reply.owner, reply.decision);
        let _ = reply.reply.send(decision);
    }
    app.sync_compaction_phase();
}

fn prepare_request_to_lua(
    lua: &mlua::Lua,
    owner: &Rc<RequestHook>,
    estimated_tokens: u32,
    context_estimate: PrepareContextEstimate,
) -> mlua::Result<mlua::Table> {
    let request = lua.create_table()?;
    request.set("estimated_tokens", estimated_tokens)?;
    request.set(
        "estimated_context_tokens",
        context_estimate.total_context_tokens,
    )?;
    request.set("context_estimate", context_estimate.into_lua_table(lua)?)?;

    let owner = Rc::clone(owner);
    let mt = lua.create_table()?;
    mt.set(
        "__index",
        lua.create_function(move |lua, (table, key): (mlua::Table, mlua::Value)| {
            if let mlua::Value::String(s) = key {
                if s.to_str()?.as_ref() == "messages" {
                    let messages = owner.messages.borrow();
                    let Some(messages) = messages.as_ref() else {
                        return Err(mlua::Error::runtime(
                            "request.messages is only readable until the hook replies",
                        ));
                    };
                    let value =
                        smelt_core::lua::serde_to_lua_preserving_nulls(lua, &messages.model())?;
                    table.raw_set("messages", value.clone())?;
                    return Ok(value);
                }
            }
            Ok(mlua::Value::Nil)
        })?,
    )?;
    request.set_metatable(Some(mt))?;
    Ok(request)
}

impl TuiApp {
    fn begin_request_hook(&mut self, turn_id: u64, reply: MessageReply) -> Rc<RequestHook> {
        self.cancel_request_hook();
        let owner = Rc::new(RequestHook {
            turn_id,
            cancel_generation: self.conversation.cancel_generation(),
            reply: RefCell::new(Some(reply)),
            compaction: RefCell::new(None),
            messages: RefCell::new(None),
        });
        self.host_work.pending = Some(Rc::clone(&owner));
        owner
    }

    pub(crate) fn begin_context_recalculation(&mut self, label: String) -> ContextRecalculation {
        ContextRecalculation(self.start_context_recalculation(label))
    }

    fn start_context_recalculation(&mut self, label: String) -> super::BusyToken {
        if let Some(previous) = self.host_work.context_recalculation.take() {
            previous.release();
            self.clear_compaction_preview();
        }
        let token = self.busy_stack.push_context_recalculation_token(label);
        if let Some(owner) = self
            .host_work
            .pending
            .as_ref()
            .filter(|owner| owner.is_current(self))
        {
            owner.finish_compaction();
            *owner.compaction.borrow_mut() = Some(token.clone());
        }
        self.host_work.context_recalculation = Some(token.clone());
        self.sync_compaction_phase();
        token
    }

    /// A native agent starts compacting its own context. The turn shows the
    /// same phase and transcript preview as a smelt compaction, until
    /// `end_native_compaction`.
    pub(crate) fn begin_native_compaction(&mut self) {
        if !self.agent_is_running() {
            return;
        }
        self.start_context_recalculation("compacting".into());
        self.conversation
            .update_compaction_preview(String::new(), std::time::Instant::now());
    }

    pub(crate) fn end_native_compaction(&mut self) {
        if let Some(token) = &self.host_work.context_recalculation {
            token.release();
        }
        self.sync_compaction_phase();
    }

    pub(super) fn cancel_request_hook(&mut self) {
        if let Some(project) = self.host_work.project_request.take() {
            self.discard_request_cwd_change(&project);
            let _ = project.request.reply.send(HostRequestDecision::Stop);
        }
        if let Some(owner) = self.host_work.pending.clone() {
            let decision = self.resolve_request_hook(&owner, DeferredRequestDecision::Stop);
            if let Some(reply) = owner.reply.borrow_mut().take() {
                let _ = reply.send(decision);
            }
        }
        self.host_work.handoff_turn = None;
    }

    pub(super) fn defer_queued_compaction_handoff(&mut self) -> bool {
        let Some(turn_id) = self.active_agent_turn_id() else {
            return false;
        };
        if self.host_work.handoff_turn == Some(turn_id) {
            return true;
        }
        if self.host_work.pending.as_ref().is_some_and(|owner| {
            owner.is_current(self)
                && owner
                    .compaction
                    .borrow()
                    .as_ref()
                    .is_some_and(super::BusyToken::is_active)
        }) {
            self.host_work.handoff_turn = Some(turn_id);
            return true;
        }
        false
    }

    pub(super) fn take_queued_compaction_handoff(&mut self) -> bool {
        self.host_work.handoff_turn.take().is_some_and(|turn_id| {
            Some(turn_id) == self.active_agent_turn_id() && self.prompt.has_queued_request()
        })
    }

    fn resolve_request_hook(
        &mut self,
        owner: &Rc<RequestHook>,
        decision: DeferredRequestDecision,
    ) -> HostRequestDecision {
        owner.messages.borrow_mut().take();
        owner.finish_compaction();
        self.sync_compaction_phase();
        let owns_pending = self
            .host_work
            .pending
            .as_ref()
            .is_some_and(|pending| Rc::ptr_eq(pending, owner));
        if !owns_pending {
            return HostRequestDecision::Stop;
        }
        self.host_work.pending = None;
        if !owner.is_current(self) {
            self.host_work.handoff_turn = None;
            return HostRequestDecision::Stop;
        }
        if matches!(
            decision,
            DeferredRequestDecision::Abort(_) | DeferredRequestDecision::Stop
        ) {
            self.host_work.handoff_turn = None;
        } else if self.host_work.handoff_turn.is_some() {
            if self.prompt.has_queued_request() {
                return HostRequestDecision::Stop;
            }
            self.host_work.handoff_turn = None;
        }
        match decision {
            DeferredRequestDecision::Continue => HostRequestDecision::Continue,
            DeferredRequestDecision::Stop => HostRequestDecision::Stop,
            DeferredRequestDecision::ReplaceCanonical(messages) => {
                HostRequestDecision::replace_canonical_history(messages)
            }
            DeferredRequestDecision::ReplaceModelHistory => current_model_history_decision(self),
            DeferredRequestDecision::Abort(message) => HostRequestDecision::Abort(message),
        }
    }

    fn sync_compaction_phase(&mut self) {
        let compacting = self
            .host_work
            .context_recalculation
            .as_ref()
            .is_some_and(super::BusyToken::is_active);
        if !compacting && self.host_work.context_recalculation.take().is_some() {
            self.clear_compaction_preview();
        }
        if self.agent_is_running() {
            if compacting && !self.working.is_compacting() {
                self.working.begin(TurnPhase::Compacting);
            } else if !compacting && self.working.is_compacting() {
                self.working.begin(TurnPhase::Working);
            }
        }
    }

    pub(crate) fn dispatch_host_call(&mut self, call: HostCall) {
        match call {
            HostCall::NativeToolEvaluation {
                session_id,
                provider,
                tool_name,
                args,
                mode,
                reply,
                ..
            } => {
                let evaluation = if self.core.native_session.as_deref() == Some(&session_id)
                    && session_id == self.conversation.session().id
                    && !self.session_is_read_only()
                {
                    let lua = self.lua.execution();
                    crate::lua::scope_app(self, || {
                        smelt_core::claude_code_policy::evaluate(
                            &lua, mode, &provider, &tool_name, &args,
                        )
                    })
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
                if self.active_agent_turn_id() != Some(turn_id) {
                    let _ = reply.send(Err("the turn is no longer active".into()));
                    return;
                }
                let read = self.conversation.model_history_read();
                // A failed spawn drops `reply`, which fails the import.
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
                if self.active_agent_turn_id() != Some(turn_id) {
                    let _ = reply.send(None);
                    return;
                }
                let mutated = self.run_middleware_chain::<Message>(message, "on_response", |s| {
                    &s.hooks.provider_response
                });
                let _ = reply.send(mutated);
            }
            HostCall::RecoverFromContextLimit {
                turn_id,
                messages,
                reply,
            } => {
                if self.active_agent_turn_id() != Some(turn_id) {
                    let _ = reply.send(HostRequestDecision::Stop);
                    return;
                }
                self.dispatch_recover_from_context_limit(turn_id, messages, reply);
            }
            HostCall::RequestAudit {
                session_id,
                entry,
                payload_mode,
            } => {
                if session_id != self.conversation.session().id {
                    return;
                }
                if let Err(cause) = self.conversation.append_request_audit(*entry, payload_mode) {
                    self.notify_warn(format!("request audit was not queued: {}", cause.message));
                }
            }
            HostCall::PrepareRequest {
                turn_id,
                messages,
                estimated_tokens,
                reply,
            } => {
                if self.active_agent_turn_id() != Some(turn_id) {
                    let _ = reply.send(HostRequestDecision::Stop);
                    return;
                }
                self.prepare_project_request(PendingRequest {
                    turn_id,
                    messages,
                    estimated_tokens,
                    reply,
                });
            }
        }
    }

    fn prepare_project_request(&mut self, request: PendingRequest) {
        if let Some(previous) = self.host_work.project_request.take() {
            self.discard_request_cwd_change(&previous);
            let _ = previous.request.reply.send(HostRequestDecision::Stop);
        }
        let target_cwd = self.current_project_cwd();
        let cancel_generation = self.conversation.cancel_generation();
        // A renamed process cwd moves the session there before the request
        // continues; it loads every input again.
        if target_cwd != self.core.env.cwd() {
            self.host_work.project_request = Some(ProjectRequest {
                cancel_generation,
                request,
                refresh: ProjectRefresh::Cwd {
                    previous_context: self.current_context_note_text(),
                },
            });
            self.request_lua_transition(LuaTransition::cwd(CwdChange {
                target: target_cwd,
                mark_dirty: true,
                owner: CwdOwner::Request,
            }));
            return;
        }
        let root = std::path::Path::new(&self.core.config.settings.worktree_root);
        if let Some(prepared) = self.workspace.reusable_preparation(&target_cwd, root) {
            self.finish_project_request(request, cancel_generation, Ok(prepared));
            return;
        }
        match self.prepare_project_context(target_cwd.clone()) {
            Ok(preparation) => {
                self.host_work.project_request = Some(ProjectRequest {
                    cancel_generation,
                    request,
                    refresh: ProjectRefresh::Context {
                        target_cwd,
                        lua_generation: self.lua.id,
                        runtime_revision: self.core.config.revision,
                        preparation,
                    },
                })
            }
            Err(error) => {
                let _ = request.reply.send(HostRequestDecision::Abort(error));
            }
        }
    }

    /// A request that stops waiting for its cwd transition withdraws it.
    fn discard_request_cwd_change(&mut self, project: &ProjectRequest) {
        if matches!(project.refresh, ProjectRefresh::Cwd { .. })
            && matches!(
                self.lua.pending_cwd_change().map(|change| &change.owner),
                Some(CwdOwner::Request)
            )
        {
            self.withdraw_cwd_change("its request stopped waiting");
        }
    }

    #[cfg(any(test, feature = "harness"))]
    pub(super) fn project_context_pending(&self) -> bool {
        self.host_work.project_request.is_some()
    }

    /// Refresh before every provider request, including those following tools.
    /// The engine waits for the snapshot, while the terminal keeps processing input.
    pub(super) fn poll_project_request(&mut self) -> bool {
        let Some(project) = self.host_work.project_request.as_ref() else {
            return false;
        };
        if self.active_agent_turn_id() != Some(project.request.turn_id)
            || self.conversation.cancel_generation() != project.cancel_generation
        {
            let project = self.host_work.project_request.take().unwrap();
            self.discard_request_cwd_change(&project);
            let _ = project.request.reply.send(HostRequestDecision::Stop);
            return true;
        }
        let ProjectRefresh::Context {
            target_cwd,
            lua_generation,
            runtime_revision,
            preparation,
        } = &project.refresh
        else {
            return false;
        };
        let prepared = match preparation.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return false,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("project preparation worker stopped".into())
            }
        };
        let stale = *lua_generation != self.lua.id
            || *runtime_revision != self.core.config.revision
            || *target_cwd != self.current_project_cwd();
        let project = self.host_work.project_request.take().unwrap();
        if stale {
            self.prepare_project_request(project.request);
            return true;
        }
        self.finish_project_request(project.request, project.cancel_generation, prepared);
        true
    }

    /// Continue the request that waited for its cwd transition.
    pub(super) fn resume_project_request_after_cwd(&mut self, result: Result<(), String>) {
        let Some(project) = self.host_work.project_request.take() else {
            return;
        };
        let ProjectRefresh::Cwd { previous_context } = &project.refresh else {
            self.host_work.project_request = Some(project);
            return;
        };
        let result = result.map(|()| self.publish_context_note_change(previous_context));
        self.reply_project_request(project.request, project.cancel_generation, result);
    }

    fn finish_project_request(
        &mut self,
        request: PendingRequest,
        cancel_generation: u64,
        prepared: Result<PreparedProjectContext, String>,
    ) {
        let result = prepared.map(|prepared| self.install_prepared_project_context(prepared));
        self.reply_project_request(request, cancel_generation, result);
    }

    fn reply_project_request(
        &mut self,
        request: PendingRequest,
        cancel_generation: u64,
        context_changed: Result<bool, String>,
    ) {
        match context_changed {
            Ok(context_changed) => {
                if self.active_agent_turn_id() != Some(request.turn_id)
                    || self.conversation.cancel_generation() != cancel_generation
                {
                    let _ = request.reply.send(HostRequestDecision::Stop);
                    return;
                }
                self.dispatch_prepare_request(request, context_changed);
            }
            Err(error) => {
                let _ = request.reply.send(HostRequestDecision::Abort(error));
            }
        }
    }

    /// Hand the first registered `smelt.engine.on_context_limit` hook the
    /// truncated history along with a Lua `reply` function whose body
    /// holds the engine's `oneshot::Sender`. The hook MUST call `reply`
    /// exactly once with `{ action = "replace", messages = ... }` (engine
    /// swaps and retries), `{ action = "abort", message = ... }` (engine
    /// aborts the turn), or `nil`/`{ action = "continue" }` (engine
    /// continues with the original request). If the hook vanishes without
    /// calling `reply`, GC completes the hook with its default decision.
    fn dispatch_recover_from_context_limit(
        &mut self,
        turn_id: u64,
        messages: Vec<Message>,
        reply: MessageReply,
    ) {
        let lua = self.lua.lua().clone();
        let funcs = self
            .lua
            .core_shared()
            .hooks
            .context_limit
            .snapshot_for(&lua, "");
        let Some(func) = funcs.into_iter().next() else {
            let _ = reply.send(HostRequestDecision::Continue);
            return;
        };
        let payload = smelt_core::lua::serde_to_lua_preserving_nulls(&lua, &messages);
        self.call_message_reply_hook(turn_id, "on_context_limit", func, |_| payload, reply);
    }

    /// Hand the first registered `smelt.engine.on_prepare_request`
    /// hook the request metadata immediately. The `messages` field is built
    /// lazily if the hook reads it, so metadata-only hooks do not pay to
    /// serialize large histories into Lua.
    fn dispatch_prepare_request(&mut self, request: PendingRequest, context_changed: bool) {
        let PendingRequest {
            turn_id,
            messages,
            estimated_tokens,
            reply,
        } = request;
        let lua = self.lua.lua().clone();
        let funcs = self
            .lua
            .core_shared()
            .hooks
            .prepare_request
            .snapshot_for(&lua, "");
        let Some(func) = funcs.into_iter().next() else {
            let _ = reply.send(HostRequestDecision::Continue);
            return;
        };
        let messages = if context_changed {
            match self.model_history_messages() {
                Ok(messages) => PreparedRequestMessages::model_only(messages),
                Err(error) => {
                    let _ = reply.send(HostRequestDecision::Abort(error));
                    return;
                }
            }
        } else {
            messages
        };
        let identity = self.active_context_token_identity();
        let current_history_len = self.session_history_len();
        let checkpoint_context_tokens =
            self.conversation
                .session()
                .checkpoint
                .as_ref()
                .and_then(|checkpoint| {
                    checkpoint
                        .tokens_after_estimate
                        .map(|tokens| (tokens, checkpoint.tokens_after_estimate_history_len))
                });
        let base_history_len = self
            .conversation
            .session()
            .context_tokens_history_len
            .or_else(|| checkpoint_context_tokens.and_then(|(_, len)| len))
            .unwrap_or(current_history_len);
        let history_delta_len = current_history_len.saturating_sub(base_history_len);
        let context_estimate = if history_delta_len > PREPARE_CONTEXT_HISTORY_DELTA_MAX_ITEMS {
            PrepareContextEstimate::full_request(estimated_tokens, current_history_len)
        } else {
            let history_delta = if base_history_len < current_history_len {
                match self.session_history_range(base_history_len..current_history_len) {
                    Ok(history) => Some(history),
                    Err(err) => {
                        self.notify_session_error_sticky(format!(
                            "failed to read canonical session history: {err}"
                        ));
                        None
                    }
                }
            } else {
                Some(Vec::new())
            };
            history_delta.map_or_else(
                || PrepareContextEstimate::full_request(estimated_tokens, current_history_len),
                |history_delta| {
                    PrepareContextEstimate::from_history_delta(
                        self.conversation.session().context_tokens_for(&identity),
                        self.conversation.session().context_tokens_history_len,
                        checkpoint_context_tokens,
                        current_history_len,
                        &history_delta,
                        messages.model(),
                        estimated_tokens,
                    )
                },
            )
        };
        let payload = |owner: &Rc<RequestHook>| {
            *owner.messages.borrow_mut() = Some(messages);
            prepare_request_to_lua(&lua, owner, estimated_tokens, context_estimate)
                .map(mlua::Value::Table)
        };
        self.call_message_reply_hook(turn_id, "on_prepare_request", func, payload, reply);
    }

    fn call_message_reply_hook(
        &mut self,
        turn_id: u64,
        label: &'static str,
        func: mlua::Function,
        payload: impl FnOnce(&Rc<RequestHook>) -> mlua::Result<mlua::Value>,
        reply: MessageReply,
    ) {
        let lua = self.lua.lua().clone();
        let owner = self.begin_request_hook(turn_id, reply);
        let payload = payload(&owner);
        let result = crate::lua::scope_app(self, || {
            let payload = payload?;
            let reply_fn = create_message_reply_fn(&lua, Rc::clone(&owner))?;
            func.call::<()>((payload, reply_fn))
        });
        if let Err(error) = result {
            self.record_lua_error(format!("{label}: {error}"));
            owner.complete(DeferredRequestDecision::Continue);
            drain_deferred_host_replies(self);
        }
    }

    /// Snapshot a `HookRegistry`, serialize `payload` into Lua via serde,
    /// call each hook in registration order (passing the previous hook's
    /// returned table as input), and deserialize the final value back
    /// into `T`. Returns `None` when no hook is registered or no hook
    /// returned a replacement table - caller treats `None` as "no
    /// mutation, proceed with the original payload".
    fn run_middleware_chain<T>(
        &mut self,
        payload: T,
        label: &'static str,
        registry: impl Fn(&LuaShared) -> &Arc<HookRegistry>,
    ) -> Option<T>
    where
        T: serde::Serialize + serde::de::DeserializeOwned,
    {
        let lua = self.lua.lua().clone();
        let funcs = registry(self.lua.core_shared()).snapshot_for(&lua, "");
        if funcs.is_empty() {
            return None;
        }
        let shared = Arc::clone(self.lua.core_shared());
        let current = smelt_core::lua::serde_to_lua_preserving_nulls(&lua, &payload).ok()?;
        crate::lua::scope_app(self, move || {
            let mut current = current;
            let mut mutated = false;
            for function in funcs {
                match function.call::<mlua::Value>(current.clone()) {
                    Ok(mlua::Value::Table(table)) => {
                        current = mlua::Value::Table(table);
                        mutated = true;
                    }
                    Ok(_) => {}
                    Err(error) => smelt_core::lua::LuaRuntime::record_error_with(
                        &lua,
                        &shared,
                        format!("provider.middleware {label}: {error}"),
                    ),
                }
            }
            mutated
                .then(|| smelt_core::lua::lua_to_serde::<T>(&lua, &current))
                .flatten()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{AssistantStep, Content, HistoryItem, ToolInvocation, ToolOutcome};

    #[test]
    fn project_request_retries_results_when_cwd_is_renamed_during_preparation() {
        use crate::app::test_harness::{test_environment_guard, TestApp};

        for stale_error in [false, true] {
            let environment = test_environment_guard();
            let root = tempfile::tempdir().unwrap();
            let root_path = std::fs::canonicalize(root.path()).unwrap();
            let original = root_path.join("original");
            let renamed = root_path.join("renamed");
            std::fs::create_dir(&original).unwrap();
            std::env::set_current_dir(&original).unwrap();
            let mut app = TestApp::builder()
                .with_cwd(&original)
                .build_with_test_environment_guard(&environment);
            app.start_turn(42);
            app.tui.lua.core_shared().hooks.prepare_request.clear();
            let prepared = app
                .tui
                .prepare_project_context(original.clone())
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            let (reply, mut response) = oneshot::channel();
            app.tui.dispatch_host_call(HostCall::PrepareRequest {
                turn_id: 42,
                messages: PreparedRequestMessages::model_only(Vec::new()),
                estimated_tokens: 0,
                reply,
            });
            let (tx, rx) = std::sync::mpsc::channel();
            let Some(ProjectRequest {
                refresh: ProjectRefresh::Context { preparation, .. },
                ..
            }) = app.tui.host_work.project_request.as_mut()
            else {
                panic!("request waits for its project context");
            };
            *preparation = rx;
            std::fs::rename(&original, &renamed).unwrap();
            tx.send(if stale_error {
                Err("stale missing cwd".into())
            } else {
                prepared
            })
            .unwrap();
            app.wait_for_project_context();
            assert!(matches!(
                response.try_recv().unwrap(),
                HostRequestDecision::Continue
            ));
            assert_eq!(app.core_probe().env.cwd(), renamed);
        }
    }

    #[test]
    fn project_request_reuses_workspace_inputs_until_they_change() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(42);
        app.tui.lua.core_shared().hooks.prepare_request.clear();
        let request = |app: &mut crate::app::test_harness::TestApp| {
            let (reply, response) = oneshot::channel();
            app.tui.dispatch_host_call(HostCall::PrepareRequest {
                turn_id: 42,
                messages: PreparedRequestMessages::model_only(Vec::new()),
                estimated_tokens: 0,
                reply,
            });
            let preparing = app.tui.project_context_pending();
            app.wait_for_project_context();
            let mut response = response;
            assert!(matches!(
                response.try_recv().unwrap(),
                HostRequestDecision::Continue
            ));
            preparing
        };

        assert!(
            request(&mut app),
            "the first request prepares the workspace"
        );
        assert!(!request(&mut app), "an unchanged workspace is reused");

        let cwd = app.core_probe().env.cwd();
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&cwd)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(request(&mut app), "a new repository is discovered again");
        assert!(
            app.tui.workspace.project_context().repository_key.is_some(),
            "the request installed the new repository"
        );
    }

    #[test]
    fn project_request_does_not_recover_missing_workspace_from_unrelated_process_cwd() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let cwd = app.core_probe().env.cwd();
        std::fs::remove_dir(&cwd).unwrap();
        app.start_turn(42);
        let (reply, mut response) = oneshot::channel();
        app.dispatch_host_call(HostCall::PrepareRequest {
            turn_id: 42,
            messages: PreparedRequestMessages::model_only(Vec::new()),
            estimated_tokens: 0,
            reply,
        });
        assert!(
            matches!(response.try_recv().unwrap(), HostRequestDecision::Abort(error)
            if error.contains("resolve cwd"))
        );
        assert_eq!(app.core_probe().env.cwd(), cwd);
    }

    #[test]
    fn retained_reply_callback_defers_without_scoped_host_access() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(42);
        let lua = app.tui.lua.lua().clone();
        let (reply, mut response) = tokio::sync::oneshot::channel();
        let owner = app.tui.begin_request_hook(42, reply);
        let callback = create_message_reply_fn(&lua, owner).unwrap();
        let value = lua.create_table().unwrap();
        value.set("action", "continue").unwrap();

        callback.call::<()>(value).unwrap();

        assert!(matches!(
            response.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        crate::lua::scope_app(&mut app.tui, || ());
        assert!(matches!(
            response.try_recv().expect("deferred reply"),
            HostRequestDecision::Continue
        ));
    }

    #[test]
    fn malformed_request_reply_restores_owning_phase() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(42);
        let lua = app.tui.lua.lua().clone();
        let (reply, mut response) = oneshot::channel();
        let owner = app.tui.begin_request_hook(42, reply);
        let _compaction = app.tui.begin_context_recalculation("compacting".into());
        let callback = create_message_reply_fn(&lua, owner).unwrap();
        let value = lua.create_table().unwrap();
        value.set("action", "abort").unwrap();

        assert!(callback.call::<()>(value).is_err());
        crate::lua::scope_app(&mut app.tui, || ());

        assert_eq!(app.working_probe().phase_label(), Some("working"));
        assert!(matches!(
            response.try_recv().unwrap(),
            HostRequestDecision::Continue
        ));
    }

    #[test]
    fn queued_compaction_handoff_preserves_overrides_and_honors_cancellation() {
        use crossterm::event::KeyCode;
        use protocol::{EngineEvent, UiCommand};

        for cancel in [false, true] {
            let mut app = crate::app::test_harness::TestApp::builder().build();
            app.start_turn(42);
            let lua = app.tui.lua.lua().clone();
            let (reply, mut response) = oneshot::channel();
            let owner = app.tui.begin_request_hook(42, reply);
            let _compaction = app.tui.begin_context_recalculation("compacting".into());
            let callback = create_message_reply_fn(&lua, owner).unwrap();
            assert!(app.run_lua(
                r#"
                smelt.engine.submit_command("queued", "override body",
                    { reasoning_effort = "high" }, "queued")
            "#
            ));
            app.press(KeyCode::Enter);
            app.press(KeyCode::Enter);
            assert_eq!(app.current_turn_id(), Some(42));
            assert_eq!(app.working_probe().phase_label(), Some("compacting"));
            assert!(!app
                .drain_engine_sends()
                .iter()
                .any(|cmd| matches!(cmd, UiCommand::Cancel | UiCommand::StartTurn(_))));
            if cancel {
                app.discard_turn(crate::app::TurnEnd::Cancelled);
            }
            crate::lua::scope_app(&mut app.tui, || callback.call::<()>(mlua::Value::Nil)).unwrap();
            assert!(matches!(
                response.try_recv().unwrap(),
                HostRequestDecision::Stop
            ));
            if !cancel {
                app.press(KeyCode::Enter);
                assert_eq!(app.current_turn_id(), Some(42));
            }
            app.dispatch_engine_event(EngineEvent::TurnComplete {
                turn_id: 42,
                history: None,
                meta: None,
            });
            app.wait_for_turn_dispatch();
            let commands = app.drain_engine_sends();
            if cancel {
                assert!(!app.agent_running());
                assert!(!commands
                    .iter()
                    .any(|cmd| matches!(cmd, UiCommand::StartTurn(_))));
                assert!(app.prompt_source().contains("/queued"));
            } else {
                assert!(commands
                    .iter()
                    .any(|cmd| matches!(cmd, UiCommand::StartTurn(payload)
                    if payload.input.provider_content().text_content() == "override body"
                        && payload.reasoning_effort == protocol::ReasoningEffort::High)));
                assert_eq!(app.queued_request_count(), 0);
            }
        }
    }

    #[test]
    fn compaction_request_hook_completes_all_exit_paths() {
        use crossterm::event::KeyCode;
        use protocol::{EngineEvent, UiCommand};

        for handoff in [false, true] {
            for finish in ["reply", "drop", "reload", "malformed", "abort", "cancel"] {
                let mut app = crate::app::test_harness::TestApp::builder().build();
                app.start_turn(42);
                app.tui.lua.core_shared().hooks.prepare_request.clear();
                assert!(app.run_bundled_lua(
                    r#"
                    smelt.engine.on_prepare_request(function(_, reply)
                        _G.pending_reply = reply
                        _G.compaction = __smelt_internal.work._context_recalculation("compacting")
                    __smelt_internal.transcript._set_compaction_preview("PENDING_SUMMARY")
                    end)
                "#
                ));
                let (reply, mut response) = oneshot::channel();
                app.dispatch_host_call(HostCall::PrepareRequest {
                    turn_id: 42,
                    messages: PreparedRequestMessages::model_only(Vec::new()),
                    estimated_tokens: 0,
                    reply,
                });
                assert_eq!(app.working_probe().phase_label(), Some("compacting"));
                if handoff {
                    app.type_text("NEXT_TASK");
                    app.press(KeyCode::Enter);
                    app.press(KeyCode::Enter);
                    app.press(KeyCode::Enter);
                    assert_eq!(app.current_turn_id(), Some(42));
                }
                app.drain_engine_sends();
                match finish {
                    "reply" => assert!(app.run_lua("pending_reply(nil); pending_reply(nil)")),
                    "drop" => {
                        assert!(app.run_lua("pending_reply = nil; collectgarbage('collect')"))
                    }
                    "reload" => app.reload_lua(),
                    "malformed" => {
                        assert!(app.run_lua("assert(not pcall(pending_reply, {action = 'abort'}))"))
                    }
                    "abort" => assert!(app.run_lua(
                        "pending_reply({action = 'abort', message = 'terminal failure'})"
                    )),
                    "cancel" => {
                        app.tui.finish_turn(crate::app::TurnEnd::Cancelled);
                    }
                    _ => unreachable!(),
                }
                app.drive_lua_tasks();
                let decision = response
                    .try_recv()
                    .unwrap_or_else(|error| panic!("{finish}, handoff={handoff}: {error}"));
                match finish {
                    "abort" => assert!(
                        matches!(decision, HostRequestDecision::Abort(message) if message == "terminal failure")
                    ),
                    "cancel" => assert!(matches!(decision, HostRequestDecision::Stop)),
                    _ if handoff => assert!(matches!(decision, HostRequestDecision::Stop)),
                    _ => assert!(matches!(decision, HostRequestDecision::Continue)),
                }
                assert!(
                    app.tui.host_work.pending.is_none(),
                    "{finish}, handoff={handoff}"
                );
                assert!(!app.tui.busy_stack.context_recalculating());
                assert!(!app.working_probe().is_compacting());
                assert!(
                    app.conversation_probe()
                        .transcript_compaction_preview_id()
                        .is_none(),
                    "{finish}, handoff={handoff}"
                );
                if finish != "reload" {
                    assert!(app.run_lua(
                        "assert(not compaction:alive()); assert(not compaction:remove())"
                    ));
                }
                if matches!(finish, "abort" | "cancel") {
                    assert!(app.tui.host_work.handoff_turn.is_none());
                    if finish == "abort" {
                        app.dispatch_engine_event(EngineEvent::TurnError {
                            message: "terminal failure".into(),
                            kind: None,
                            retry_at_ms: None,
                        });
                        assert_eq!(app.queued_request_count(), usize::from(handoff));
                        assert!(!app
                            .drain_engine_sends()
                            .iter()
                            .any(|command| matches!(command, UiCommand::StartTurn(_))));
                    }
                } else if handoff {
                    app.press(KeyCode::Enter);
                    assert_eq!(app.current_turn_id(), Some(42));
                    app.dispatch_engine_event(EngineEvent::TurnComplete {
                        turn_id: 42,
                        history: None,
                        meta: None,
                    });
                    app.wait_for_turn_dispatch();
                    assert!(app
                        .drain_engine_sends()
                        .iter()
                        .any(|command| matches!(command, UiCommand::StartTurn(payload)
                        if payload.input.provider_content().text_content() == "NEXT_TASK")));
                    assert_eq!(app.queued_request_count(), 0);
                }
            }
        }
    }

    #[test]
    fn compaction_handle_drop_and_hook_error_release_owned_work() {
        for error in [false, true] {
            let mut app = crate::app::test_harness::TestApp::builder().build();
            app.start_turn(42);
            app.tui.lua.core_shared().hooks.prepare_request.clear();
            assert!(app.run_bundled_lua(&format!(
                r#"
                smelt.engine.on_prepare_request(function(_, reply)
                    _G.pending_reply = reply
                    _G.compaction = __smelt_internal.work._context_recalculation("compacting")
                    __smelt_internal.transcript._set_compaction_preview("PENDING_SUMMARY")
                    if {error} then error("hook failed") end
                end)
            "#
            )));
            let (reply, mut response) = oneshot::channel();
            app.dispatch_host_call(HostCall::PrepareRequest {
                turn_id: 42,
                messages: PreparedRequestMessages::model_only(Vec::new()),
                estimated_tokens: 0,
                reply,
            });
            if !error {
                assert!(app.run_lua("compaction = nil; collectgarbage('collect')"));
                assert!(app.tui.host_work.pending.is_some());
            } else {
                assert!(app.run_lua("assert(not compaction:alive())"));
            }
            assert_eq!(app.working_probe().phase_label(), Some("working"));
            assert!(!app.tui.busy_stack.context_recalculating());
            assert!(app
                .conversation_probe()
                .transcript_compaction_preview_id()
                .is_none());
            assert!(app.run_lua("pending_reply(nil)"));
            assert!(matches!(
                response.try_recv().unwrap(),
                HostRequestDecision::Continue
            ));
            assert!(app.tui.host_work.pending.is_none());
        }
    }

    #[test]
    fn prepare_request_messages_are_released_when_the_hook_replies() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(42);
        app.tui.lua.core_shared().hooks.prepare_request.clear();
        assert!(app.run_lua(
            r#"
            smelt.engine.on_prepare_request(function(request, reply)
                _G.kept_request = request
                _G.pending_reply = reply
            end)
        "#
        ));
        let (reply, mut response) = oneshot::channel();
        app.dispatch_host_call(HostCall::PrepareRequest {
            turn_id: 42,
            messages: PreparedRequestMessages::model_only(vec![Message::user(Content::text(
                "hello",
            ))]),
            estimated_tokens: 0,
            reply,
        });
        assert!(app.run_lua("pending_reply(nil)"));
        assert!(matches!(
            response.try_recv().unwrap(),
            HostRequestDecision::Continue
        ));

        let error = app
            .run_lua_result("local _ = kept_request.messages")
            .unwrap_err();
        assert!(
            error.contains("only readable until the hook replies"),
            "{error}"
        );
    }

    #[test]
    fn prepare_context_estimate_uses_full_estimate_without_provider_baseline() {
        let estimate = PrepareContextEstimate::from_request(None, None, &[], &[], 123);

        assert_eq!(estimate.total_context_tokens, 123);
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::FullRequestEstimate
        );
    }

    #[test]
    fn prepare_context_estimate_adds_only_history_after_latest_token_snapshot() {
        let history = vec![
            HistoryItem::user(Content::text("old")),
            HistoryItem::assistant(AssistantStep::terminal(
                Some(Content::text("reply")),
                None,
                Vec::new(),
            )),
            HistoryItem::user(Content::text("new prompt")),
        ];
        let request_messages = protocol::history_to_messages(&history);
        let estimate = PrepareContextEstimate::from_request(
            Some(100),
            Some(2),
            &history,
            &request_messages,
            10_000,
        );

        assert!(estimate.total_context_tokens > 100);
        assert!(estimate.total_context_tokens < 10_000);
        assert_eq!(estimate.provider_context_tokens, Some(100));
        assert!(estimate.estimated_delta_tokens > 0);
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::ProviderSnapshotPlusHistoryDelta
        );
    }

    #[test]
    fn prepare_context_estimate_uses_checkpoint_estimate_until_provider_baseline() {
        let history = vec![
            HistoryItem::user(Content::text("checkpoint summary")),
            HistoryItem::user(Content::text("live suffix")),
            HistoryItem::assistant(AssistantStep::terminal(
                Some(Content::text("new reply")),
                None,
                Vec::new(),
            )),
        ];
        let history_delta = &history[2..];
        let messages = protocol::history_to_messages(&history);
        let estimate = PrepareContextEstimate::from_history_delta(
            None,
            None,
            Some((80, Some(2))),
            history.len(),
            history_delta,
            &messages,
            10_000,
        );

        assert!(estimate.total_context_tokens > 80);
        assert!(estimate.total_context_tokens < 10_000);
        assert_eq!(estimate.provider_context_tokens, None);
        assert_eq!(estimate.latest_snapshot_history_len, Some(2));
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::CheckpointEstimatePlusHistoryDelta
        );
    }

    #[test]
    fn prepare_context_estimate_marks_an_unchanged_checkpoint() {
        let history = vec![
            HistoryItem::user(Content::text("checkpoint summary")),
            HistoryItem::user(Content::text("live suffix")),
        ];
        let messages = protocol::history_to_messages(&history);
        let estimate = PrepareContextEstimate::from_history_delta(
            None,
            None,
            Some((120, Some(history.len()))),
            history.len(),
            &[],
            &messages,
            10_000,
        );

        assert_eq!(estimate.total_context_tokens, 120);
        assert_eq!(estimate.estimated_delta_tokens, 0);
        assert_eq!(estimate.latest_snapshot_history_len, Some(2));
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::CheckpointEstimate
        );
    }

    #[test]
    fn prepare_context_estimate_stays_at_baseline_when_snapshot_covers_history() {
        let history = vec![
            HistoryItem::user(Content::text("old")),
            HistoryItem::assistant(AssistantStep::terminal(
                Some(Content::text("reply")),
                None,
                Vec::new(),
            )),
        ];
        let request_messages = protocol::history_to_messages(&history);
        let estimate = PrepareContextEstimate::from_request(
            Some(100),
            Some(2),
            &history,
            &request_messages,
            10_000,
        );

        assert_eq!(estimate.total_context_tokens, 100);
        assert_eq!(estimate.estimated_delta_tokens, 0);
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::ProviderSnapshot
        );
    }

    #[test]
    fn prepare_context_estimate_does_not_double_count_snapshotted_tool_output() {
        let history = vec![
            HistoryItem::user(Content::text("run tests")),
            HistoryItem::assistant(AssistantStep::with_invocations(
                None,
                None,
                Vec::new(),
                vec![ToolInvocation {
                    call_id: "call-1".into(),
                    name: "bash".into(),
                    arguments: r#"{"cmd":"cargo nextest run"}"#.into(),
                    result: ToolOutcome::new("test output\n".repeat(30_000), false, None),
                    elapsed_ms: None,
                    called_at_ms: None,
                    provider: None,
                }],
            )),
            HistoryItem::assistant(AssistantStep::terminal(
                Some(Content::text("done")),
                None,
                Vec::new(),
            )),
        ];
        let messages = protocol::history_to_messages(&history);

        assert!(matches!(
            messages
                .get(messages.len().saturating_sub(2))
                .map(|m| m.role),
            Some(protocol::Role::Tool)
        ));
        let estimate = PrepareContextEstimate::from_request(
            Some(171_359),
            Some(history.len()),
            &history,
            &messages,
            250_000,
        );

        assert_eq!(estimate.total_context_tokens, 171_359);
        assert_eq!(estimate.estimated_delta_tokens, 0);
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::ProviderSnapshot
        );
    }

    #[test]
    fn prepare_context_estimate_adds_delta_when_baseline_predates_tool_output() {
        let history = vec![
            HistoryItem::user(Content::text("run tests")),
            HistoryItem::assistant(AssistantStep::with_invocations(
                None,
                None,
                Vec::new(),
                vec![ToolInvocation {
                    call_id: "call-1".into(),
                    name: "bash".into(),
                    arguments: r#"{"cmd":"cargo nextest run"}"#.into(),
                    result: ToolOutcome::new("test output\n".repeat(30_000), false, None),
                    elapsed_ms: None,
                    called_at_ms: None,
                    provider: None,
                }],
            )),
        ];
        let messages = protocol::history_to_messages(&history);
        let estimate = PrepareContextEstimate::from_request(
            Some(171_359),
            Some(1), // baseline recorded after user message, before assistant + tool
            &history,
            &messages,
            250_000,
        );

        assert!(estimate.total_context_tokens > 171_359);
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::ProviderSnapshotPlusHistoryDelta
        );
    }

    #[test]
    fn prepare_context_estimate_falls_back_to_full_history_len_when_baseline_len_missing() {
        let history = vec![
            HistoryItem::user(Content::text("run command")),
            HistoryItem::assistant(AssistantStep::with_invocations(
                None,
                None,
                Vec::new(),
                vec![ToolInvocation {
                    call_id: "call-1".into(),
                    name: "bash".into(),
                    arguments: r#"{"cmd":"printf hello"}"#.into(),
                    result: ToolOutcome::new("hello\n".repeat(100), false, None),
                    elapsed_ms: None,
                    called_at_ms: None,
                    provider: None,
                }],
            )),
        ];
        let messages = protocol::history_to_messages(&history);
        // No context_tokens_history_len - defaults to current_history.len(),
        // so the baseline is assumed to cover the full history and no delta
        // is added.
        let estimate =
            PrepareContextEstimate::from_request(Some(1_000), None, &history, &messages, 10_000);

        assert_eq!(estimate.total_context_tokens, 1_000);
        assert_eq!(estimate.estimated_delta_tokens, 0);
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::ProviderSnapshot
        );
    }

    #[test]
    fn prepare_context_estimate_uses_full_request_when_baseline_cleared() {
        let history = vec![
            HistoryItem::user(Content::text("hello")),
            HistoryItem::assistant(AssistantStep::terminal(
                Some(Content::text("hi")),
                None,
                Vec::new(),
            )),
        ];
        let messages = protocol::history_to_messages(&history);
        let estimate =
            PrepareContextEstimate::from_request(None, None, &history, &messages, 10_000);

        assert_eq!(estimate.total_context_tokens, 10_000);
        assert_eq!(estimate.provider_context_tokens, None);
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::FullRequestEstimate
        );
    }

    #[test]
    fn prepare_context_estimate_uses_full_request_when_baseline_is_ahead() {
        let history = vec![HistoryItem::user(Content::text("rewound"))];
        let messages = protocol::history_to_messages(&history);
        let estimate =
            PrepareContextEstimate::from_request(Some(5_000), Some(4), &history, &messages, 900);

        assert_eq!(estimate.total_context_tokens, 900);
        assert_eq!(estimate.provider_context_tokens, None);
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::FullRequestEstimate
        );
    }

    #[test]
    fn prepare_request_builds_messages_lazily_on_access() {
        let lua = mlua::Lua::new();
        let messages = vec![Message::user(Content::text("hello"))];
        let (reply, _response) = oneshot::channel();
        let owner = Rc::new(RequestHook {
            turn_id: 0,
            cancel_generation: 0,
            reply: RefCell::new(Some(reply)),
            compaction: RefCell::new(None),
            messages: RefCell::new(Some(PreparedRequestMessages::model_only(messages))),
        });
        let request = prepare_request_to_lua(
            &lua,
            &owner,
            42,
            PrepareContextEstimate::full_request(42, 1),
        )
        .expect("request table");

        assert!(request.raw_get::<mlua::Value>("messages").unwrap().is_nil());
        assert_eq!(request.get::<u32>("estimated_tokens").unwrap(), 42);

        let messages = request.get::<mlua::Table>("messages").unwrap();
        assert_eq!(
            messages
                .get::<mlua::Table>(1)
                .unwrap()
                .get::<String>("role")
                .unwrap(),
            "user"
        );
        assert!(matches!(
            request.raw_get::<mlua::Value>("messages").unwrap(),
            mlua::Value::Table(_)
        ));
    }
}
