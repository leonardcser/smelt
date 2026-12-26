//! How the session runs the user's config.

use super::context_window::ContextWindowRequest;
use super::lua::SessionLua;
use super::queue::QueuedInput;
use super::Session;
use crate::lifecycle::{
    commit_generation, install_config, report_cwd_change, Configured, CwdCause, CwdChange,
    Lifecycle, LuaTransition, ReloadScope,
};
use crate::managed_models::ManagedModels;
use smelt_core::config::ResolvedSettings;
use smelt_core::lua::{LuaBringUpError, LuaCandidate, LuaGeneration, ToolInvocationContext};
use smelt_core::part::Part;
use smelt_core::prompt_inputs::PromptInputs;
use smelt_core::RuntimeState;
use smelt_worktree::ProjectContext;
use std::rc::Rc;

/// Who waits for the session to change its directory.
pub enum CwdOwner {
    /// Nobody: it changes once the session is idle.
    Idle,
    /// A model tool, with its result once it has one.
    Tool {
        invocation: ToolInvocationContext,
        completion: Option<(String, protocol::ToolOutcome)>,
    },
    /// The provider request about to go out.
    Request,
}

/// The selections the engine runs with.
struct EngineSelection {
    mode: protocol::AgentMode,
    reasoning_effort: protocol::ReasoningEffort,
    fast_mode: bool,
}

impl Configured for Session {
    type CwdOwner = CwdOwner;
    type Staged = ();

    fn lifecycle(&self) -> &Lifecycle<CwdOwner> {
        &self.lifecycle
    }

    fn lifecycle_mut(&mut self) -> &mut Lifecycle<CwdOwner> {
        &mut self.lifecycle
    }

    /// A model tool's cwd change commits at the tool's completion, and a
    /// request's or a reload that a request waits for before it continues;
    /// everything else waits until neither a turn nor host work runs.
    fn is_safe_point(&self, transition: &LuaTransition<CwdOwner>) -> bool {
        if !self.core.questions.is_empty() {
            return false;
        }
        match transition.cwd.as_ref().map(|change| &change.owner) {
            Some(CwdOwner::Tool { completion, .. }) => completion.is_some(),
            Some(CwdOwner::Request) => true,
            Some(CwdOwner::Idle) => !self.host_work_is_active(),
            None => self.request_waits_for_lua() || !self.host_work_is_active(),
        }
    }

    fn load(
        &mut self,
        candidate: LuaCandidate<SessionLua>,
    ) -> (
        Result<LuaGeneration<SessionLua>, LuaBringUpError>,
        Self::Staged,
    ) {
        (self.enter(|| candidate.load()), ())
    }

    fn commit(&mut self, generation: LuaGeneration<SessionLua>, (): Self::Staged) {
        commit_generation(self, generation);
        self.core.questions.clear();
        // Lua of the generation before prepared them.
        self.queue_mut()
            .restart_preparing(QueuedInput::prepare_again);
        self.give_up_preparing_command();
    }

    fn managed_models(&self) -> ManagedModels {
        self.managed_models.catalog().clone()
    }

    fn install_runtime(
        &mut self,
        runtime: RuntimeState,
        managed_models: ManagedModels,
        project: ProjectContext,
        launch: bool,
    ) {
        let engine = (!launch).then(|| self.engine_selection());
        let model = self.core.config.active_model().cloned();
        self.managed_models.replace_catalog(managed_models);
        install_config(self, runtime);
        if self.core.config.active_model() != model.as_ref() {
            self.warn_if_api_base_normalized();
        }
        self.install_project_context(project);
        self.sync_engine_selection(engine);
        if launch {
            self.conversation.install_startup_runtime(&self.core.config);
        }
    }

    fn settings_changed(&mut self, old: &ResolvedSettings) {
        let settings = &self.core.config.settings;
        let unattended = settings.unattended != old.unattended;
        if settings.control != old.control || settings.control_approver != old.control_approver {
            self.sync_control();
        }
        if unattended {
            self.recheck_confirms();
        }
    }

    /// MCP and LSP servers start, stop and restart off this thread, so the
    /// session never waits on a handshake.
    fn runtime_installed(&mut self, refresh: bool) {
        self.submit_managed_model_refreshes();
        self.publish_diff_signals();
        self.request_context_window(if refresh {
            ContextWindowRequest::Refresh
        } else {
            ContextWindowRequest::Reconcile
        });
        self.reconcile_mcp_servers();
        self.lua.shared().services.lsp.configure_detached(
            self.core.config.lsp.clone(),
            &self.core.env.cwd(),
            self.core.env.home(),
        );
    }

    fn cwd_changed(&mut self, cause: CwdCause) {
        self.prepared_project = None;
        self.unavailable_cwd = None;
        if cause.updates_session() && !self.session_is_read_only() {
            let cwd = self.lifecycle.workspace.cwd().to_owned();
            self.conversation.set_cwd(cwd);
        }
        let previous_root = self.core.signals.get::<String>("cwd_root");
        self.publish_workspace_signals();
        let root = self.core.projects.active().active_root.display();
        let root = root.to_string();
        self.core.signals.emit_dyn(
            "cwd_changed",
            Rc::new(smelt_core::signals::CwdChanged {
                cwd: self.lifecycle.workspace.cwd().to_owned(),
                root,
                previous_root: previous_root.unwrap_or_default(),
                cause: cause.name(),
            }),
        );
    }

    fn prompt_inputs(&self) -> Option<&PromptInputs> {
        Some(&self.core.prompt_inputs)
    }

    fn prompt_inputs_changed(&mut self, inputs: PromptInputs, cwd: Option<CwdCause>) {
        self.core.prompt_inputs = inputs;
        self.publish_agent_project_context();
        if cwd.is_some_and(CwdCause::updates_session) && !self.session_is_read_only() {
            self.ensure_current_context_note();
            self.save_session();
        }
    }

    fn cwd_change_ended(&mut self, change: CwdChange<CwdOwner>, result: Result<(), String>) {
        if matches!(change.owner, CwdOwner::Request) {
            self.resume_project_request_after_lua(result);
            return;
        }
        let result = report_cwd_change(self, &change, result);
        if let CwdOwner::Tool {
            invocation,
            completion: Some((call_id, outcome)),
        } = change.owner
        {
            self.finish_lua_tool(invocation, call_id, outcome, result.map(|()| true));
        }
    }

    /// A provider request continues in the current directory, and a finished
    /// model tool reports that its cwd change did not apply. One that still
    /// runs reports its own result.
    fn cwd_change_withdrawn(&mut self, change: CwdChange<CwdOwner>, reason: &str) {
        match change.owner {
            CwdOwner::Request => self.resume_project_request_after_lua(Ok(())),
            CwdOwner::Tool {
                invocation,
                completion: Some((call_id, outcome)),
            } => {
                let target = change.target.display();
                let error = format!("cwd change: {target} did not apply: {reason}");
                self.finish_lua_tool(invocation, call_id, outcome, Err(error));
            }
            CwdOwner::Idle | CwdOwner::Tool { .. } => {}
        }
    }

    /// The turn goes on with the config that is there.
    fn reload_ended(&mut self) {
        self.resume_project_request_after_lua(Ok(()));
    }
}

impl Session {
    /// Requests a full reload: the Lua config plus everything the agent is
    /// told. It commits after the turn, or with `now` before its next provider
    /// request. Returns whether none was pending.
    pub fn request_reload(&mut self, now: bool) -> bool {
        self.core
            .signals
            .emit_dyn("reload", Rc::new(smelt_core::signals::EventStub));
        self.request_reload_of(LuaTransition {
            during_turn: now,
            ..LuaTransition::reload(ReloadScope::Full)
        })
    }

    /// Whether a reload replaces the config before the provider request that is
    /// about to go out. One that would close something the user still has to
    /// answer waits for a later request.
    pub(super) fn reloads_before_request(&self) -> bool {
        self.core.questions.is_empty()
            && self
                .lifecycle
                .transition()
                .is_some_and(|transition| transition.during_turn && transition.cwd.is_none())
    }

    /// Does what waits for the session to settle. Returns whether something
    /// happened.
    pub fn drain_idle_work(&mut self) -> bool {
        let mut did_work = self.flush_settled_runtime_sync();
        did_work |= self.poll_managed_auth();
        did_work |= self.poll_project_request();
        did_work |= self.poll_lifecycle();
        did_work
    }

    fn engine_selection(&self) -> EngineSelection {
        EngineSelection {
            mode: self.core.config.mode.clone(),
            reasoning_effort: self.core.config.reasoning_effort.clone(),
            fast_mode: self.fast_mode_active(),
        }
    }

    /// Tells the engine about the selections that differ from `previous`, or
    /// about all of them when it has not been told yet.
    fn sync_engine_selection(&mut self, previous: Option<EngineSelection>) {
        let now = self.engine_selection();
        let Some(previous) = previous else {
            let engine = &self.core.engine;
            engine.send(protocol::UiCommand::SetMode { mode: now.mode });
            engine.send(protocol::UiCommand::SetReasoningEffort {
                effort: now.reasoning_effort,
            });
            engine.send(protocol::UiCommand::SetFastMode {
                enabled: now.fast_mode,
            });
            return;
        };
        if previous.mode != now.mode {
            self.sync_mode_to_engine(previous.mode);
        }
        if previous.reasoning_effort != now.reasoning_effort {
            self.sync_reasoning_effort_to_engine(previous.reasoning_effort);
        }
        if previous.fast_mode != now.fast_mode {
            self.core.engine.send(protocol::UiCommand::SetFastMode {
                enabled: now.fast_mode,
            });
        }
    }

    pub(crate) fn reconcile_mcp_servers(&mut self) {
        if let Some(manager) = self.core.mcp.clone() {
            manager.reconcile_detached(self.core.config.mcp.clone(), self.core.env.cwd());
        }
    }
}
