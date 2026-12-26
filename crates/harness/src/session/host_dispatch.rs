//! The engine's calls. Each provider request waits for a refresh of its
//! project before the [request hooks](super::request_hooks) see it, and a hook
//! that compacts shows as a phase of the turn.

use super::config::CwdOwner;
use super::request_hooks::PendingRequest;
use super::working::TurnPhase;
use super::Session;
use crate::lifecycle::{
    Configured, CwdCause, CwdChange, LuaTransition, PreparedProject, ProjectPreparation,
};
use engine::HostCall;
use smelt_core::busy::BusyToken;
use smelt_core::part::Part;
use smelt_kernel::RequestDecision;

#[derive(Default)]
pub(super) struct HostWorkState {
    project_request: Option<ProjectRequest>,
    /// The compaction the pending request hook runs; it ends with the hook.
    hook_compaction: Option<BusyToken>,
    context_recalculation: Option<BusyToken>,
    /// A native agent compacts its own context, during a turn or between turns.
    native_compaction: bool,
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
        preparation: ProjectPreparation,
    },
    /// A Lua transition loads every input again: the process cwd was renamed,
    /// or the user wants a reload before the turn goes on.
    Lua { previous_context: String },
}

impl Session {
    /// Brings the engine and the turn up to date with what Lua did.
    pub(super) fn after_lua(&mut self) {
        self.deliver_hook_replies();
        self.sync_compaction_phase();
    }

    /// Shows that the context is recalculated until the token is released. A
    /// request hook that ends releases what it began.
    pub fn begin_context_recalculation(&mut self, label: String) -> BusyToken {
        if let Some(previous) = self.host_work.context_recalculation.take() {
            previous.release();
            self.conversation.clear_compaction_preview();
        }
        let token = self.core.busy.push_context_recalculation_token(label);
        if self.request_hook_is_current() {
            self.finish_hook_compaction();
            self.host_work.hook_compaction = Some(token.clone());
        }
        self.host_work.context_recalculation = Some(token.clone());
        self.sync_compaction_phase();
        token
    }

    fn request_hook_is_current(&self) -> bool {
        self.conversation
            .request_hooks
            .pending_run()
            .is_some_and(|run| Some(run) == self.active_run())
    }

    fn finish_hook_compaction(&mut self) {
        if let Some(token) = self.host_work.hook_compaction.take() {
            token.release();
        }
    }

    /// A native agent starts compacting its own context. A running turn shows
    /// the same phase and transcript preview as a smelt compaction, until
    /// `end_native_compaction`.
    pub(crate) fn begin_native_compaction(&mut self) {
        self.host_work.native_compaction = true;
        if !self.agent_is_running() {
            return;
        }
        self.begin_context_recalculation("compacting".into());
        self.conversation.update_compaction_preview(String::new());
    }

    pub(crate) fn end_native_compaction(&mut self) {
        if !std::mem::take(&mut self.host_work.native_compaction) {
            return;
        }
        if let Some(token) = &self.host_work.context_recalculation {
            token.release();
        }
        self.sync_compaction_phase();
    }

    pub(super) fn native_agent_compacts(&self) -> bool {
        self.host_work.native_compaction
    }

    pub(super) fn cancel_request_hook(&mut self) {
        if let Some(project) = self.host_work.project_request.take() {
            self.discard_request_cwd_change(&project);
            let _ = project.request.reply.send(RequestDecision::Stop.into());
        }
        self.cancel_hook();
    }

    /// Whether the request hook waiting on Lua compacts.
    pub(super) fn hook_compacts(&self) -> bool {
        let compaction = self.host_work.hook_compaction.as_ref();
        compaction.is_some_and(BusyToken::is_active)
    }

    pub(super) fn settle_request_hook(&mut self) {
        self.finish_hook_compaction();
        self.sync_compaction_phase();
    }

    fn sync_compaction_phase(&mut self) {
        let compacting = self
            .host_work
            .context_recalculation
            .as_ref()
            .is_some_and(BusyToken::is_active);
        if !compacting && self.host_work.context_recalculation.take().is_some() {
            self.conversation.clear_compaction_preview();
        }
        if self.agent_is_running() {
            if compacting && !self.working.is_compacting() {
                self.working.begin(TurnPhase::Compacting);
            } else if !compacting && self.working.is_compacting() {
                self.working.begin(TurnPhase::Working);
            }
        }
    }

    /// Serves one engine call. A turn that is not active any more gets no
    /// more of the session.
    pub fn dispatch_host_call(&mut self, call: HostCall) {
        let active = self.active_agent_turn_id();
        match call {
            HostCall::PrepareRequest {
                turn_id,
                messages,
                estimated_tokens,
                reply,
            } => {
                if active != Some(turn_id) {
                    let _ = reply.send(RequestDecision::Stop.into());
                    return;
                }
                let request = PendingRequest {
                    turn_id,
                    messages,
                    estimated_tokens,
                    reply,
                };
                if self.holds_for_restart() {
                    self.hold_turn(request);
                } else {
                    self.run_requested_commands();
                    self.prepare_project_request(request);
                }
            }
            HostCall::RecoverFromContextLimit {
                turn_id,
                messages,
                reply,
            } => {
                if active == Some(turn_id) {
                    self.recover_from_context_limit(messages, reply);
                } else {
                    let _ = reply.send(RequestDecision::Stop.into());
                }
            }
            HostCall::ProviderResponse {
                turn_id,
                message,
                reply,
            } => {
                let current = active == Some(turn_id);
                let response = current.then(|| self.run_response_hooks(message)).flatten();
                let _ = reply.send(response);
            }
            HostCall::ModelHistory {
                turn_id,
                identity,
                reply,
            } => {
                if active != Some(turn_id) {
                    let _ = reply.send(Err("the turn is no longer active".into()));
                    return;
                }
                let read = self.conversation.document().model_history_read();
                // Stored history reads block; a failed spawn drops `reply`,
                // which fails the import.
                let _ = std::thread::Builder::new()
                    .name("smelt-model-history".into())
                    .spawn(move || {
                        let _ = reply.send(read.read_matching(&identity));
                    });
            }
            HostCall::NativeToolEvaluation {
                session_id,
                call,
                mode,
                reply,
                ..
            } => {
                let evaluation = if self.core.native_session.as_deref() == Some(&session_id)
                    && session_id == self.conversation.id()
                    && !self.session_is_read_only()
                {
                    self.with_lua(|lua| super::native_policy::evaluate(lua, mode, &call))
                } else {
                    protocol::ToolEvaluation::error(
                        "smelt cannot run tools for this session: it is read-only or no longer open",
                    )
                };
                let _ = reply.send(evaluation);
            }
            HostCall::RequestAudit {
                session_id,
                entry,
                payload_mode,
            } => {
                if session_id != self.conversation.id() {
                    return;
                }
                let open = self.conversation.open_mut();
                if let Err(cause) = open.append_request_audit(*entry, payload_mode) {
                    self.notify_warn(format!("request audit was not queued: {}", cause.message));
                }
            }
        }
    }

    fn prepare_project_request(&mut self, request: PendingRequest) {
        if let Some(previous) = self.host_work.project_request.take() {
            self.discard_request_cwd_change(&previous);
            let _ = previous.request.reply.send(RequestDecision::Stop.into());
        }
        let target_cwd = self.current_cwd();
        let cancel_generation = self.conversation.turns.cancel_generation();
        // A renamed process cwd moves the session there before the request
        // continues.
        let renamed = target_cwd != self.core.env.cwd();
        if renamed || self.reloads_before_request() {
            self.host_work.project_request = Some(ProjectRequest {
                cancel_generation,
                request,
                refresh: ProjectRefresh::Lua {
                    previous_context: self.current_context_note_text(),
                },
            });
            if renamed {
                self.request_transition(LuaTransition::cwd(CwdChange {
                    target: target_cwd,
                    cause: CwdCause::Rename,
                    owner: CwdOwner::Request,
                }));
            }
            return;
        }
        let root = std::path::Path::new(&self.core.config.settings.worktree_root);
        let reusable = self
            .prepared_project
            .take_if(|prepared| prepared.is_reusable_for(&target_cwd, root));
        if let Some(prepared) = reusable {
            self.finish_project_request(request, cancel_generation, Ok(prepared));
            return;
        }
        if let Some(error) = self.unavailable_cwd_error() {
            let _ = request.reply.send(RequestDecision::Abort(error).into());
            return;
        }
        match self.prepare_project(target_cwd.clone()) {
            Ok(preparation) => {
                self.host_work.project_request = Some(ProjectRequest {
                    cancel_generation,
                    request,
                    refresh: ProjectRefresh::Context {
                        target_cwd,
                        lua_generation: self.lua.id(),
                        runtime_revision: self.core.config.revision,
                        preparation,
                    },
                })
            }
            Err(error) => {
                let _ = request.reply.send(RequestDecision::Abort(error).into());
            }
        }
    }

    /// A request that stops waiting for its cwd transition withdraws it.
    fn discard_request_cwd_change(&mut self, project: &ProjectRequest) {
        if matches!(project.refresh, ProjectRefresh::Lua { .. })
            && matches!(
                self.lifecycle.cwd_change().map(|change| &change.owner),
                Some(CwdOwner::Request)
            )
        {
            self.withdraw_cwd_change("its request stopped waiting");
        }
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn project_context_pending(&self) -> bool {
        self.host_work.project_request.is_some()
    }

    /// Has the pending project refresh wait for what the returned sender gives it.
    #[cfg(any(test, feature = "harness"))]
    pub fn hold_project_context(
        &mut self,
    ) -> std::sync::mpsc::Sender<Result<PreparedProject, String>> {
        let request = self.host_work.project_request.as_mut();
        let Some(ProjectRefresh::Context { preparation, .. }) =
            request.map(|request| &mut request.refresh)
        else {
            panic!("no request waits for its project context");
        };
        let (prepared, held) = std::sync::mpsc::channel();
        *preparation = held;
        prepared
    }

    /// Refresh before every provider request, including those following tools.
    /// The engine waits for the snapshot, while the session keeps serving its UIs.
    pub(super) fn poll_project_request(&mut self) -> bool {
        let Some(project) = self.host_work.project_request.as_ref() else {
            return false;
        };
        if self.active_agent_turn_id() != Some(project.request.turn_id)
            || self.conversation.turns.cancel_generation() != project.cancel_generation
        {
            let project = self.host_work.project_request.take().unwrap();
            self.discard_request_cwd_change(&project);
            let _ = project.request.reply.send(RequestDecision::Stop.into());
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
        let stale = *lua_generation != self.lua.id()
            || *runtime_revision != self.core.config.revision
            || *target_cwd != self.current_cwd();
        let project = self.host_work.project_request.take().unwrap();
        if stale {
            self.prepare_project_request(project.request);
            return true;
        }
        self.finish_project_request(project.request, project.cancel_generation, prepared);
        true
    }

    /// Whether a provider request waits for a Lua transition.
    pub(super) fn request_waits_for_lua(&self) -> bool {
        let request = self.host_work.project_request.as_ref();
        request.is_some_and(|project| matches!(project.refresh, ProjectRefresh::Lua { .. }))
    }

    /// Continue the request that waited for its Lua transition.
    pub(super) fn resume_project_request_after_lua(&mut self, result: Result<(), String>) {
        let Some(project) = self.host_work.project_request.take() else {
            return;
        };
        let ProjectRefresh::Lua { previous_context } = &project.refresh else {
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
        prepared: Result<PreparedProject, String>,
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
                    || self.conversation.turns.cancel_generation() != cancel_generation
                {
                    let _ = request.reply.send(RequestDecision::Stop.into());
                    return;
                }
                self.run_prepare_hook(request, context_changed);
            }
            Err(error) => {
                let _ = request.reply.send(RequestDecision::Abort(error).into());
            }
        }
    }
}
