//! The Lua generation lifecycle.
//!
//! Launch, reload and cwd changes all load a fresh candidate generation under
//! the same gate and commit it through [`TuiApp::bring_up_lua`]. Reload and
//! cwd changes are [`LuaTransition`] requests: every source (`/reload`, the
//! config watcher, `smelt.session.switch_cwd`, a model tool, a renamed process
//! cwd) merges its request into the one pending transition, which has one
//! preparation, one staleness key and one safe point.

use crate::app::cwd::{LuaPreparation, PreparedLuaInputs, StagedCwdTransition};
use crate::app::{ContextWindowRequest, LuaBringUpError, NotificationOperation, TuiApp};
use smelt_core::lua::LoadSource;
use smelt_core::signals::GenerationEvent;

/// Budgeted Lua pumps a retiring generation gets to finish its queued work.
const SETTLE_PUMPS: usize = 16;

/// How much of the agent's inputs a reload refreshes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ReloadScope {
    /// The Lua config only: auto-reload after a config edit.
    Config,
    /// The Lua config, AGENTS.md, skills, system prompt inputs and the
    /// active model's context window: `/reload`.
    Full,
}

/// Who waits for a cwd change, which also decides its safe point.
pub(crate) enum CwdOwner {
    /// Commits once no turn runs.
    Idle,
    /// A model tool call: commits at the tool's completion, and its result
    /// reports the change.
    Tool {
        invocation: smelt_core::lua::ToolInvocationContext,
        completion: Option<(String, protocol::ToolOutcome)>,
    },
    /// A provider request that found the process cwd renamed: commits before
    /// the request continues.
    Request,
}

pub(crate) struct CwdChange {
    pub(crate) target: std::path::PathBuf,
    /// Whether the session records the cwd. Restoring a loaded session's cwd
    /// does not.
    pub(crate) mark_dirty: bool,
    pub(crate) owner: CwdOwner,
}

/// A requested Lua transition.
///
/// Requests merge: the fuller reload wins, a cwd change absorbs a pending
/// reload and keeps its scope, and the latest cwd target wins.
#[derive(Default)]
pub(crate) struct LuaTransition {
    reload: Option<ReloadScope>,
    cwd: Option<CwdChange>,
}

impl LuaTransition {
    pub(crate) fn reload(scope: ReloadScope) -> Self {
        Self {
            reload: Some(scope),
            cwd: None,
        }
    }

    pub(crate) fn cwd(change: CwdChange) -> Self {
        Self {
            reload: None,
            cwd: Some(change),
        }
    }

    /// Merge `next` into this transition. Returns the cwd change it replaced.
    fn merge(&mut self, next: Self) -> Option<CwdChange> {
        self.reload = self.reload.max(next.reload);
        next.cwd.and_then(|cwd| self.cwd.replace(cwd))
    }

    fn is_empty(&self) -> bool {
        self.reload.is_none() && self.cwd.is_none()
    }
}

/// What a prepared input set was prepared for. A preparation whose key no
/// longer matches the pending transition is restarted.
#[derive(Clone, PartialEq, Eq)]
struct PreparationKey {
    target: std::path::PathBuf,
    refresh_agent_inputs: bool,
}

struct PendingTransition {
    transition: LuaTransition,
    preparation: Option<(PreparationKey, LuaPreparation)>,
}

pub(crate) struct LuaRuntimeController {
    generation: crate::lua::LuaGeneration,
    wakeup_tx: tokio::sync::mpsc::UnboundedSender<()>,
    wakeup_rx: tokio::sync::mpsc::UnboundedReceiver<()>,
    pending_runtime_reconcile: bool,
    pending: Option<PendingTransition>,
    failure: Option<LuaBringUpError>,
}

impl LuaRuntimeController {
    pub(super) fn new(generation: crate::lua::LuaGeneration) -> Self {
        let (wakeup_tx, wakeup_rx) = tokio::sync::mpsc::unbounded_channel();
        generation.shared().waker().install(wakeup_tx.clone());
        Self {
            generation,
            wakeup_tx,
            wakeup_rx,
            pending_runtime_reconcile: false,
            pending: None,
            failure: None,
        }
    }

    pub(super) fn wakeup_sender(&self) -> tokio::sync::mpsc::UnboundedSender<()> {
        self.wakeup_tx.clone()
    }

    pub(super) async fn receive_wakeup(&mut self) -> Option<()> {
        self.wakeup_rx.recv().await
    }

    /// Consume every pending wakeup; returns whether there was one.
    pub(super) fn take_wakeups(&mut self) -> bool {
        let mut woken = false;
        while self.wakeup_rx.try_recv().is_ok() {
            woken = true;
        }
        woken
    }

    fn transition(&self) -> Option<&LuaTransition> {
        self.pending.as_ref().map(|pending| &pending.transition)
    }

    fn take_transition(&mut self) -> Option<LuaTransition> {
        self.pending.take().map(|pending| pending.transition)
    }

    pub(super) fn pending_cwd_change(&self) -> Option<&CwdChange> {
        self.transition()?.cwd.as_ref()
    }

    pub(super) fn pending_cwd_change_mut(&mut self) -> Option<&mut CwdChange> {
        self.pending.as_mut()?.transition.cwd.as_mut()
    }

    /// Take the pending cwd change, keeping a reload merged into it.
    pub(super) fn take_cwd_change(&mut self) -> Option<CwdChange> {
        let pending = self.pending.as_mut()?;
        let change = pending.transition.cwd.take();
        if pending.transition.is_empty() {
            self.pending = None;
        }
        change
    }

    fn schedule_runtime_reconcile(&mut self) {
        self.pending_runtime_reconcile = true;
    }

    fn take_runtime_reconcile(&mut self) -> bool {
        std::mem::take(&mut self.pending_runtime_reconcile)
    }

    pub(super) fn failure(&self) -> Option<&LuaBringUpError> {
        self.failure.as_ref()
    }

    /// Make `generation` the committed one and retire the one it replaces.
    fn commit_generation(&mut self, generation: crate::lua::LuaGeneration) {
        std::mem::replace(&mut self.generation, generation).retire();
    }
}

impl std::ops::Deref for LuaRuntimeController {
    type Target = crate::lua::LuaGeneration;

    fn deref(&self) -> &Self::Target {
        &self.generation
    }
}

impl std::ops::DerefMut for LuaRuntimeController {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.generation
    }
}

fn bring_up_error(
    phase: &'static str,
    path: Option<std::path::PathBuf>,
    message: String,
) -> LuaBringUpError {
    LuaBringUpError {
        message,
        location: smelt_core::lua::LuaLoadFailureLocation { phase, path },
    }
}

/// The TUI state a candidate Lua generation declares into, staged while it
/// loads and swapped in at commit.
struct LuaTuiGeneration {
    ui: crate::smelt_edit::Ui,
    paint_registry: crate::lua::paint::PaintRegistry,
    picker_state: std::collections::HashMap<crate::smelt_edit::WinId, crate::picker::PickerState>,
    placeholders: crate::app::PlaceholderState,
}

/// The runtime config and managed model catalog a generation's declarations
/// resolve to.
type ResolvedRuntime = (smelt_core::RuntimeState, smelt_core::ManagedModels);

/// Why a generation comes up: the `kind` of its `ready` event and of the
/// `unload` event of the generation it replaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BringUpKind {
    Launch,
    Reload,
    Cwd,
}

impl BringUpKind {
    fn name(self) -> &'static str {
        match self {
            Self::Launch => "launch",
            Self::Reload => "reload",
            Self::Cwd => "cwd",
        }
    }
}

/// The session moves to the generation's target cwd.
#[derive(Clone, Copy)]
struct CwdCommit {
    /// Whether the session records the cwd.
    mark_dirty: bool,
}

/// What bringing up one generation loads and commits.
struct BringUp {
    kind: BringUpKind,
    reload: Option<ReloadScope>,
    /// The project cwd the generation loads for.
    target: std::path::PathBuf,
    /// Set when the session moves to `target` with the generation.
    cwd: Option<CwdCommit>,
    source: LoadSource,
    /// Resolve the runtime from the session's startup selections and tell
    /// the engine every selection. Otherwise the current runtime's choices
    /// carry over and the engine hears what changed.
    startup_runtime: bool,
    /// A running generation is replaced: it settles first, hands over its
    /// `smelt.state` and fires its `unload` event. Without one, a runtime that
    /// fails to resolve keeps the startup runtime instead of failing the
    /// generation, as nothing else could run.
    replaces_running: bool,
    fire_ready: bool,
}

impl BringUp {
    fn launch(target: std::path::PathBuf, fire_ready: bool) -> Self {
        Self {
            kind: BringUpKind::Launch,
            reload: None,
            target,
            cwd: None,
            source: LoadSource::Config,
            startup_runtime: true,
            replaces_running: false,
            fire_ready,
        }
    }

    /// Whether AGENTS.md, skills and system prompt inputs reload. A changed
    /// cwd always reloads them; otherwise only a full reload does.
    fn refresh_agent_inputs(&self) -> bool {
        self.cwd.is_some() || self.reload == Some(ReloadScope::Full)
    }

    fn preparation_key(&self) -> PreparationKey {
        PreparationKey {
            target: self.target.clone(),
            refresh_agent_inputs: self.refresh_agent_inputs(),
        }
    }

    fn context_window(&self) -> ContextWindowRequest {
        if self.reload == Some(ReloadScope::Full) {
            ContextWindowRequest::Refresh
        } else {
            ContextWindowRequest::Reconcile
        }
    }
}

/// The selections the engine runs with.
struct EngineSelection {
    mode: protocol::AgentMode,
    reasoning_effort: protocol::ReasoningEffort,
    fast_mode: bool,
}

impl TuiApp {
    /// Request a full reload: Lua config plus every agent input. It commits at
    /// the next safe point. Returns `true` for a new reload request, `false`
    /// when one was already pending or the process runs a Lua subcommand,
    /// whose one-off tool never reloads.
    pub(crate) fn schedule_lua_reload(&mut self) -> bool {
        self.agent_session() && self.request_lua_reload(ReloadScope::Full)
    }

    /// Request a Lua-config-only reload for auto-reload. A pending full
    /// reload stays full.
    pub(crate) fn schedule_lua_config_reload(&mut self) -> bool {
        self.request_lua_reload(ReloadScope::Config)
    }

    fn request_lua_reload(&mut self, scope: ReloadScope) -> bool {
        let new = self
            .lua
            .transition()
            .is_none_or(|transition| transition.reload.is_none());
        self.request_lua_transition(LuaTransition::reload(scope));
        new
    }

    /// Merge `transition` into the pending one. A cwd change it replaces is
    /// released: nothing keeps waiting for it.
    pub(crate) fn request_lua_transition(&mut self, transition: LuaTransition) {
        let displaced = match self.lua.pending.as_mut() {
            Some(pending) => pending.transition.merge(transition),
            None => {
                self.lua.pending = Some(PendingTransition {
                    transition,
                    preparation: None,
                });
                None
            }
        };
        if let Some(displaced) = displaced {
            self.release_cwd_change(displaced, "a later cwd change replaced it");
        }
    }

    /// Withdraw the pending cwd change, keeping a reload merged into it, and
    /// release whoever waits for it.
    pub(crate) fn withdraw_cwd_change(&mut self, reason: &str) {
        if let Some(change) = self.lua.take_cwd_change() {
            self.release_cwd_change(change, reason);
        }
    }

    /// Resolve the owner of a cwd change that will not commit. Nothing is
    /// reported as an error to the user: an idle request just ends, a
    /// provider request continues in the current cwd, and a finished model
    /// tool reports that its cwd change did not apply.
    fn release_cwd_change(&mut self, change: CwdChange, reason: &str) {
        match change.owner {
            CwdOwner::Idle => {}
            CwdOwner::Request => self.resume_project_request_after_cwd(Ok(())),
            CwdOwner::Tool {
                invocation,
                completion: Some((call_id, completion)),
            } => {
                let error = format!(
                    "cwd change: {} did not apply: {reason}",
                    change.target.display()
                );
                self.finish_lua_tool(invocation, call_id, completion, Err(error));
            }
            // The tool still runs and reports its own result.
            CwdOwner::Tool {
                completion: None, ..
            } => {}
        }
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn lua_transition_pending(&self) -> bool {
        self.lua.pending.is_some()
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn lua_transition_can_run(&self) -> bool {
        self.lua
            .transition()
            .is_some_and(|transition| self.lua_transition_at_safe_point(transition))
    }

    #[cfg(test)]
    pub(crate) fn lua_reload_failure(&self) -> Option<&LuaBringUpError> {
        self.lua.failure()
    }

    pub(crate) fn schedule_runtime_reconcile(&mut self) {
        self.lua.schedule_runtime_reconcile();
    }

    #[cfg(test)]
    pub(crate) fn lua_runtime_reconcile_pending(&self) -> bool {
        self.lua.pending_runtime_reconcile
    }

    /// Replace the pending transition's preparation with `preparation`.
    #[cfg(test)]
    pub(super) fn set_lua_preparation(&mut self, preparation: LuaPreparation) {
        let transition = self.lua.transition().expect("pending transition");
        let key = self.plan_transition(transition).preparation_key();
        let pending = self.lua.pending.as_mut().expect("pending transition");
        pending.preparation = Some((key, preparation));
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn try_receive_lua_wakeup(&mut self) -> bool {
        self.lua.take_wakeups()
    }

    pub(crate) fn drain_idle_work(&mut self) -> bool {
        let mut did_work = self.dismiss_expired_notification();
        did_work |= self.expire_pending_keymap_chord();
        did_work |= self.flush_settled_runtime_sync();
        did_work |= self.poll_managed_auth();
        did_work |= self.poll_project_request();
        did_work |= self.try_perform_scheduled_runtime_reconcile();
        did_work |= self.poll_lua_transition();
        did_work |= self.drain_deferred_layout();
        did_work
    }

    pub(crate) fn drain_deferred_layout(&mut self) -> bool {
        if smelt_core::host::host_access_active() || !self.lua.shared().layout_refresh_pending() {
            return false;
        }
        self.refresh_main_layout();
        true
    }

    pub(crate) fn try_perform_scheduled_runtime_reconcile(&mut self) -> bool {
        if !self.lua.take_runtime_reconcile() {
            return false;
        }
        if let Err(error) = self.reconcile_committed_lua_runtime() {
            self.notify_workspace_error_sticky(error);
        }
        true
    }

    /// The one safe point for a transition. A generation swap retires every
    /// Lua callback, so no modal may be open. A model tool's cwd change
    /// commits at the tool's completion and a request's before it continues;
    /// everything else waits until neither a turn nor host work runs. Lua
    /// work retires with its generation, so it never holds a transition.
    fn lua_transition_at_safe_point(&self, transition: &LuaTransition) -> bool {
        if self.ui.active_modal().is_some() {
            return false;
        }
        match transition.cwd.as_ref().map(|change| &change.owner) {
            Some(CwdOwner::Tool { completion, .. }) => completion.is_some(),
            Some(CwdOwner::Request) => true,
            Some(CwdOwner::Idle) | None => !self.host_work_is_active(),
        }
    }

    /// Decide what `transition` loads and commits. A reload loads for the
    /// session's cwd, and follows the session's directory to its new path
    /// when it was renamed; a cwd change loads for its target.
    fn plan_transition(&self, transition: &LuaTransition) -> BringUp {
        let (target, cwd) = match &transition.cwd {
            Some(change) => (
                change.target.clone(),
                Some(CwdCommit {
                    mark_dirty: change.mark_dirty,
                }),
            ),
            None => {
                let current = self.current_project_cwd();
                let renamed = current != self.core.env.cwd();
                (current, renamed.then_some(CwdCommit { mark_dirty: true }))
            }
        };
        BringUp {
            kind: if cwd.is_some() {
                BringUpKind::Cwd
            } else {
                BringUpKind::Reload
            },
            reload: transition.reload,
            target,
            cwd,
            source: LoadSource::Config,
            startup_runtime: false,
            replaces_running: true,
            fire_ready: true,
        }
    }

    /// Advance the pending transition: at its safe point, prepare its inputs
    /// off the main thread, then bring the generation up once they arrive.
    fn poll_lua_transition(&mut self) -> bool {
        let Some(pending) = &self.lua.pending else {
            return false;
        };
        if !self.lua_transition_at_safe_point(&pending.transition) {
            return false;
        }
        let plan = self.plan_transition(&pending.transition);
        let key = plan.preparation_key();
        let prepared = match &pending.preparation {
            Some((prepared_for, receiver)) if *prepared_for == key => match receiver.try_recv() {
                Ok(result) => result,
                Err(std::sync::mpsc::TryRecvError::Empty) => return false,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Err("workspace preparation worker stopped".into())
                }
            },
            _ => match self.prepare_lua_inputs(key.target.clone(), key.refresh_agent_inputs) {
                Ok(receiver) => {
                    if let Some(pending) = self.lua.pending.as_mut() {
                        pending.preparation = Some((key, receiver));
                    }
                    return true;
                }
                Err(error) => Err(error),
            },
        };
        let transition = self.lua.take_transition().expect("pending transition");
        self.run_lua_transition(transition, &plan, prepared);
        true
    }

    /// Bring up a full reload now, merged with any pending transition,
    /// without waiting for its safe point. Tests use it to retire in-flight
    /// callbacks.
    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn reload_lua(&mut self) {
        self.request_lua_transition(LuaTransition::reload(ReloadScope::Full));
        let transition = self.lua.take_transition().expect("pending transition");
        let plan = self.plan_transition(&transition);
        let prepared = self
            .prepare_lua_inputs(plan.target.clone(), plan.refresh_agent_inputs())
            .and_then(|preparation| {
                preparation
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .map_err(|error| format!("prepare workspace: {error}"))?
            });
        self.run_lua_transition(transition, &plan, prepared);
    }

    fn run_lua_transition(
        &mut self,
        mut transition: LuaTransition,
        plan: &BringUp,
        prepared: Result<PreparedLuaInputs, String>,
    ) {
        let result = match prepared {
            Ok(prepared) => self
                .bring_up_lua(plan, prepared)
                .and_then(|unresolved| unresolved.map_or(Ok(()), Err)),
            Err(error) => Err(bring_up_error("prepare", None, error)),
        };
        self.record_lua_outcome(plan, result.as_ref().err());
        if let Some(change) = transition.cwd.take() {
            self.finish_cwd_owner(change, result.map_err(|error| error.to_string()));
        }
    }

    /// Record how bringing up a generation ended. A failure is announced once
    /// and stays recorded until a generation commits. A cwd change alone
    /// reports its failure to its owner instead.
    fn record_lua_outcome(&mut self, plan: &BringUp, failure: Option<&LuaBringUpError>) {
        let Some(error) = failure else {
            self.lua.failure = None;
            if plan.reload.is_some() && self.lua.warnings().is_empty() {
                self.notify("lua reloaded".into());
            }
            return;
        };
        let report = match (plan.kind, plan.reload) {
            (BringUpKind::Launch, _) => "launch",
            (_, Some(_)) => "reload",
            (_, None) => return,
        };
        let message = format!("lua {report}: {error}");
        if self
            .lua
            .failure()
            .is_none_or(|failure| failure.message != message)
        {
            self.notify_workspace_error_sticky(message.clone());
        }
        self.lua.failure = Some(LuaBringUpError {
            message,
            location: error.location.clone(),
        });
    }

    /// Report a cwd change's outcome to whoever waits for it.
    fn finish_cwd_owner(&mut self, change: CwdChange, result: Result<(), String>) {
        let result = match change.owner {
            CwdOwner::Request => {
                self.resume_project_request_after_cwd(result);
                return;
            }
            CwdOwner::Idle | CwdOwner::Tool { .. } => result.map_err(|error| {
                let message = if change.mark_dirty {
                    format!("cwd change: {error}")
                } else {
                    format!(
                        "session cwd unavailable: {}: {error}; using {}",
                        change.target.display(),
                        self.workspace.cwd()
                    )
                };
                self.notify_operation_error_sticky(
                    NotificationOperation::CwdChange,
                    message.clone(),
                );
                message
            }),
        };
        if result.is_ok() {
            self.dismiss_operation_notification(&NotificationOperation::CwdChange);
        }
        if let CwdOwner::Tool {
            invocation,
            completion: Some((call_id, completion)),
        } = change.owner
        {
            self.finish_lua_tool(invocation, call_id, completion, result.map(|()| true));
        }
    }

    /// Load and commit the session's first generation, which replaces the
    /// early-phase VM. When the config fails to load or activate, a
    /// generation with only the bundled runtime commits instead. When its
    /// declarations fail to resolve, it commits with the startup runtime.
    /// Either failure is recorded like a failed reload. Returns the failure.
    pub(crate) fn finish_lua_launch(&mut self, fire_ready: bool) -> Option<LuaBringUpError> {
        let mut plan = BringUp::launch(self.core.env.cwd(), fire_ready);
        let failure = match self.bring_up_lua(&plan, self.launch_lua_inputs()) {
            Ok(unresolved) => unresolved,
            Err(error) => {
                plan.source = LoadSource::Bundled;
                if let Err(error) | Ok(Some(error)) =
                    self.bring_up_lua(&plan, self.launch_lua_inputs())
                {
                    protocol::log::entry(
                        protocol::log::Level::Error,
                        "lua_bundled_launch_failed",
                        &serde_json::json!({ "error": error.message }),
                    );
                }
                Some(error)
            }
        };
        self.record_lua_outcome(&plan, failure.as_ref());
        if fire_ready {
            let reason = failure.as_ref().map(ToString::to_string);
            self.require_standalone_view(reason.as_deref());
        }
        failure
    }

    /// The launch's inputs: those the session started with.
    fn launch_lua_inputs(&self) -> PreparedLuaInputs {
        let cwd = self.core.env.cwd();
        let skills = self
            .core
            .skills
            .clone()
            .unwrap_or_else(|| self.core.prompt_inputs.skill_loader_for_cwd(&cwd));
        PreparedLuaInputs {
            project: self.core.projects.active().clone(),
            prompt_inputs: self.core.prompt_inputs.clone(),
            skills,
            system_prompt_read_error: None,
            cwd,
        }
    }

    /// Load a candidate generation and, once it validated, commit it.
    ///
    /// The candidate runs on a fresh VM against an isolated fork of
    /// generation-owned TUI state. A load, resolution, cwd or watcher failure
    /// leaves the committed generation, its resources and every effect
    /// untouched, except that the retiring generation has already run its
    /// queued work and flushed its persistent state: both are safe to have
    /// happened early. Once the candidate validated, the retiring generation
    /// fires its `unload` event against its own state and saves its persistent
    /// state, which the candidate reads again; then it retires, the candidate
    /// goes live with its staged TUI state and declarations, effects run in a
    /// fixed order, and only then does `ready` fire.
    ///
    /// Returns `Ok(Some(error))` when the generation committed but its
    /// declarations failed to resolve, which only happens without a running
    /// generation to keep: the startup runtime stays.
    fn bring_up_lua(
        &mut self,
        plan: &BringUp,
        prepared: PreparedLuaInputs,
    ) -> Result<Option<LuaBringUpError>, LuaBringUpError> {
        if plan.replaces_running {
            self.settle_retiring_lua(plan.kind)?;
        }

        let state = plan
            .replaces_running
            .then(|| self.lua.carried_state().map_err(|error| error.to_string()));
        let inputs = crate::lua::CandidateInputs {
            target_cwd: &prepared.cwd,
            skills: prepared.skills.clone(),
            wakeup: self.lua.wakeup_sender(),
            source: plan.source,
        };
        let candidate = self.lua.next_candidate(inputs, state);
        let candidate_id = candidate.id();
        let committed_tui = self.begin_lua_tui_candidate(candidate.shared());
        let loaded = crate::lua::scope_app(self, move || candidate.load());
        let mut staged_tui = self.finish_lua_tui_candidate(committed_tui);
        let generation = loaded.map_err(|failed| {
            self.discard_lua_candidate_resources(candidate_id);
            LuaBringUpError {
                message: failed.message,
                location: failed.location,
            }
        })?;
        // Reported once the candidate's UI shows.
        let mut errors = Vec::new();
        let mut unresolved = None;
        let (next_runtime, next_managed_models) =
            match self.resolve_candidate_runtime(generation.desired(), plan) {
                Ok((resolved, ignored)) => {
                    errors.extend(ignored);
                    resolved
                }
                Err(error) if !plan.replaces_running => {
                    unresolved = Some(error);
                    (
                        self.core.config.clone(),
                        self.managed_models.catalog().clone(),
                    )
                }
                Err(error) => {
                    self.discard_lua_candidate_resources(candidate_id);
                    return Err(error);
                }
            };
        for callback in staged_tui.ui.finish_lua_generation() {
            generation.remove_callback(callback);
        }
        staged_tui.paint_registry.finish_lua_generation();
        staged_tui
            .picker_state
            .retain(|win, _| staged_tui.ui.win(*win).is_some());
        staged_tui.placeholders.retain_windows(&staged_tui.ui);
        let staged_cwd = match plan.cwd {
            Some(commit) => Some(
                StagedCwdTransition::stage(prepared.cwd.clone(), commit.mark_dirty).map_err(
                    |error| {
                        self.discard_lua_candidate_resources(candidate_id);
                        bring_up_error("cwd", Some(prepared.cwd.clone()), error)
                    },
                )?,
            ),
            None => None,
        };
        generation.start_watchers().map_err(|error| {
            self.discard_lua_candidate_resources(candidate_id);
            bring_up_error(
                "activation",
                None,
                format!("activate Lua candidate: {error}"),
            )
        })?;

        // The candidate validated: the running generation ends.
        let engine = (!plan.startup_runtime).then(|| self.engine_selection());
        if plan.replaces_running {
            errors.extend(self.unload_committed_lua(plan.kind));
            // Unload handlers can still change session picks after the candidate loaded.
            let session = self.lua.shared().appearance().session();
            let changed_theme = generation.shared().appearance().set_session(session);
            if let Some(theme) = changed_theme {
                staged_tui.ui.set_theme(theme);
            }
            if let Some(error) = generation.reload_persistent_state() {
                errors.push(format!("reload persistent state: {error}"));
            }
        }
        self.commit_lua_generation(generation);
        self.commit_lua_tui_candidate(staged_tui);
        self.dismiss_notification_for_workspace_change();
        for error in errors {
            self.notify_workspace_error_sticky(error);
        }
        self.command_catalog
            .activate(self.lua.command_names_handle());
        if let Some(prompt) = self.ui.buf_mut(crate::app::PROMPT_EDIT_BUF) {
            prompt.invalidate_render_cache();
        }
        let lua_shared = std::sync::Arc::clone(self.lua.shared());
        if let Err(error) = crate::lua::api::terminal::commit_staged_title(&lua_shared) {
            self.notify_workspace_error_sticky(format!("terminal title: {error}"));
        }
        for notice in lua_shared.take_staged_notices() {
            self.record_notice(notice.kind, notice.source, notice.body);
        }
        lua_shared.commit_staged_logs();
        for warning in self.lua.warnings().to_vec() {
            self.notify_warn(warning);
        }

        let mut project = prepared.project;
        project.set_worktree_root(Some(std::path::Path::new(
            &next_runtime.settings.worktree_root,
        )));
        self.install_runtime_resolution(next_runtime, next_managed_models, project, engine);
        if plan.startup_runtime {
            self.conversation.install_startup_runtime(&self.core.config);
        }
        if plan.refresh_agent_inputs() {
            self.core.prompt_inputs = prepared.prompt_inputs;
            self.core.skills = Some(prepared.skills);
            if let Some(error) = prepared.system_prompt_read_error {
                self.notify_workspace_error_sticky(error);
            }
        }
        let committed_cwd = staged_cwd.map(|staged| staged.commit(self));
        self.reconcile_runtime_effects(plan.context_window());
        if let Some(mark_session_dirty) = committed_cwd {
            self.sync_inline_options();
            self.publish_cwd_change(mark_session_dirty);
        } else if plan.refresh_agent_inputs() {
            self.publish_agent_project_context();
        }

        // Make layout geometry current before `ready` handlers open overlays
        // or query `Win:rect()`.
        self.refresh_main_layout();
        if plan.fire_ready {
            let _perf = smelt_perf::perf::begin("lua:ready");
            self.fire_lua_ready(plan.kind);
        }
        Ok(unresolved)
    }

    /// Resolve a candidate's declarations into a runtime. Command-line
    /// overrides the loaded config cannot satisfy are dropped for the rest
    /// of the session rather than failing the config; the returned message
    /// says so.
    fn resolve_candidate_runtime(
        &mut self,
        desired: &crate::lua::LuaDesiredState,
        plan: &BringUp,
    ) -> Result<(ResolvedRuntime, Option<String>), LuaBringUpError> {
        let error = match self.resolve_lua_runtime_config(desired, plan.startup_runtime) {
            Ok(resolved) => return Ok((resolved, None)),
            Err(error) => error,
        };
        let config_only = smelt_core::StartupOverrides {
            request_audit_env: self.core.startup_overrides.request_audit_env,
            ..Default::default()
        };
        if self.core.startup_overrides != config_only {
            let overrides = std::mem::replace(&mut self.core.startup_overrides, config_only);
            if let Ok(resolved) = self.resolve_lua_runtime_config(desired, plan.startup_runtime) {
                return Ok((
                    resolved,
                    Some(format!("command-line options ignored: {error}")),
                ));
            }
            self.core.startup_overrides = overrides;
        }
        Err(bring_up_error("runtime_resolution", None, error))
    }

    /// Let the retiring generation finish what it owns before a candidate
    /// loads: its queued callbacks, commands and close handlers run and its
    /// persistent state is flushed.
    fn settle_retiring_lua(&mut self, kind: BringUpKind) -> Result<(), LuaBringUpError> {
        // Every Lua callback retires with the generation, so a modal left
        // open could never close. The safe point waits for modals; close any
        // that a forced reload finds.
        if self.ui.active_modal().is_some() {
            protocol::log::entry(
                protocol::log::Level::Error,
                "lua_bring_up_with_open_modal",
                &serde_json::json!({ "kind": kind.name() }),
            );
            while self.close_active_modal() {}
        }
        // Work the generation already queued runs rather than vanish with
        // it; budgeted pumps leave the rest queued. A callback that keeps
        // queuing more cannot hold the transition.
        for _ in 0..SETTLE_PUMPS {
            if !self.has_queued_lua_work() {
                break;
            }
            self.pump_lua();
        }
        let lua = self.lua.execution();
        match crate::lua::scope_app(self, move || lua.flush_persistent_state()) {
            Some(error) => Err(bring_up_error(
                "state_flush",
                None,
                format!("flush persistent state: {error}"),
            )),
            None => Ok(()),
        }
    }

    /// End the committed generation once its replacement validated: its
    /// `unload` event fires against its own state, then its persistent state
    /// is saved. Returns one message per failure.
    fn unload_committed_lua(&mut self, kind: BringUpKind) -> Vec<String> {
        let mut errors = self.emit_generation_event(
            "unload",
            GenerationEvent {
                kind: kind.name(),
                reason: None,
            },
        );
        let lua = self.lua.execution();
        if let Some(error) = crate::lua::scope_app(self, move || lua.flush_persistent_state()) {
            errors.push(format!("flush persistent state: {error}"));
        }
        errors
    }

    /// Make `generation` the committed one, live, and retire the one it
    /// replaces with everything the app holds for it.
    fn commit_lua_generation(&mut self, generation: crate::lua::LuaGeneration) {
        let retiring = self.lua.id;
        self.core.signals.clear_lua_generation(retiring);
        self.core.timers.clear_generation(retiring);
        self.busy_stack.retire_lua();
        self.prompt.cancel_command_preparations();
        self.lua.commit_generation(generation);
        self.lua.activate();
        self.core.lua_generation = self.lua.id;
    }

    /// Fire the committed generation's `ready` event.
    fn fire_lua_ready(&mut self, kind: BringUpKind) {
        let errors = self.emit_generation_event(
            "ready",
            GenerationEvent {
                kind: kind.name(),
                reason: None,
            },
        );
        for error in errors {
            self.notify_workspace_error_sticky(error);
        }
    }

    /// Run the committed generation's handlers of the built-in event `name`
    /// now, in subscription order, each with a fresh payload table. Returns
    /// one message per failed handler.
    pub(super) fn emit_generation_event(
        &mut self,
        name: &str,
        payload: impl std::any::Any,
    ) -> Vec<String> {
        let Some(fire) = self
            .core
            .signals
            .emit_now(name, std::rc::Rc::new(payload), self.lua.id)
        else {
            return Vec::new();
        };
        fire.callbacks
            .iter()
            .filter_map(|callback| {
                smelt_harness::session_host::signals::call(self, &fire, callback)
                    .err()
                    .map(|error| format!("event `{name}`: {error}"))
            })
            .collect()
    }

    /// Fire the launch generation's `ready` event, which the snapshot harness
    /// holds back.
    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn fire_launch_ready_for_harness(&mut self) {
        self.refresh_main_layout();
        self.fire_lua_ready(BringUpKind::Launch);
    }

    fn discard_lua_candidate_resources(&mut self, generation: u64) {
        self.core.signals.clear_lua_generation(generation);
        self.core.timers.clear_generation(generation);
    }

    pub(crate) fn reconcile_committed_lua_runtime(&mut self) -> Result<(), String> {
        let lua = self.lua.execution();
        let desired = crate::lua::scope_app(self, move || lua.snapshot_desired_state())?;
        self.lua.install_desired_state(desired);
        self.reconcile_runtime_snapshot()
    }

    /// Resolve the committed generation's declarations again, after a live
    /// desired-state write or a managed-model change, and apply the result.
    pub(crate) fn reconcile_runtime_snapshot(&mut self) -> Result<(), String> {
        let desired = self.lua.desired().clone();
        let (next, managed_models) = self.resolve_lua_runtime_config(&desired, false)?;
        let mut project = self.core.projects.active().clone();
        project.set_worktree_root(Some(std::path::Path::new(&next.settings.worktree_root)));
        let engine = Some(self.engine_selection());
        self.install_runtime_resolution(next, managed_models, project, engine);
        self.reconcile_runtime_effects(ContextWindowRequest::Reconcile);
        self.drain_signals_pending();
        Ok(())
    }

    /// End the committed generation at process exit: its `unload` event
    /// fires, then its persistent state is flushed and its child processes
    /// are killed. Returns the handler errors and the flush error.
    pub fn shutdown_lua(&mut self) -> (Vec<String>, Option<String>) {
        let errors = self.emit_generation_event(
            "unload",
            GenerationEvent {
                kind: "exit",
                reason: Some(self.exit_kind.reason()),
            },
        );
        let lua = self.lua.execution();
        let flush_error = crate::lua::scope_app(self, move || lua.flush_persistent_state());
        self.lua.shared().kill_children();
        (errors, flush_error)
    }

    /// Resolve `desired` into a runtime. At launch the startup selections
    /// apply; later resolutions keep the current runtime's choices.
    fn resolve_lua_runtime_config(
        &self,
        desired: &crate::lua::LuaDesiredState,
        launch: bool,
    ) -> Result<ResolvedRuntime, String> {
        let default_selections = smelt_core::RuntimeSelections::default();
        let (selections, previous) = if launch {
            (&self.startup_selections, None)
        } else {
            (&default_selections, Some(&self.core.config))
        };
        let mut config = desired.config.clone();
        let mut managed_models = self.managed_models.catalog().clone();
        managed_models.inject_providers(&mut config);
        managed_models.sync_desired(&config, self.core.config.revision.wrapping_add(1));
        let mut available_models = config.resolve_models();
        managed_models.inject(&config, &mut available_models);
        let mut runtime = smelt_core::resolve_runtime(smelt_core::RuntimeInputs {
            config: &config,
            startup: &self.core.startup_overrides,
            available_models: &available_models,
            registered_modes: &desired.modes.cycle,
            selections,
            previous,
            headless: false,
        })
        .map_err(|error| format!("runtime config reconciliation failed: {error}"))?;
        smelt_core::credentials::mark_missing_credentials(&mut runtime, &managed_models);
        Ok((runtime, managed_models))
    }

    /// Install `project` as the workspace, and as the roots sandboxed calls may write.
    pub(super) fn install_project_context(&mut self, project: smelt_worktree::ProjectContext) {
        self.workspace.prepared = None;
        self.core.activate_project(project);
    }

    /// Install a resolved runtime and its project context. `engine` is what
    /// the engine ran with before, or `None` when it has not been told yet.
    fn install_runtime_resolution(
        &mut self,
        next: smelt_core::RuntimeState,
        managed_models: smelt_core::ManagedModels,
        project: smelt_worktree::ProjectContext,
        engine: Option<EngineSelection>,
    ) {
        self.managed_models.replace_catalog(managed_models);
        self.commit_lua_runtime_config(next);
        self.install_project_context(project);
        self.sync_engine_selection(engine);
    }

    /// Start the controllers that follow the runtime: managed model
    /// refreshes in an agent session, config watching, diff signals, context
    /// window, MCP and LSP.
    fn reconcile_runtime_effects(&mut self, context_window: ContextWindowRequest) {
        if self.agent_session() {
            self.submit_managed_model_refreshes();
        }
        self.reconcile_auto_reload();
        self.publish_diff_signals();
        self.reconcile_runtime_controllers(context_window);
    }

    fn engine_selection(&self) -> EngineSelection {
        EngineSelection {
            mode: self.core.config.mode.clone(),
            reasoning_effort: self.core.config.reasoning_effort.clone(),
            fast_mode: self.fast_mode_active(),
        }
    }

    /// Tell the engine about the selections that differ from `previous`, or
    /// about all of them when it has not been told yet.
    fn sync_engine_selection(&mut self, previous: Option<EngineSelection>) {
        let Some(previous) = previous else {
            self.core.engine.send(protocol::UiCommand::SetMode {
                mode: self.core.config.mode.clone(),
            });
            self.core
                .engine
                .send(protocol::UiCommand::SetReasoningEffort {
                    effort: self.core.config.reasoning_effort.clone(),
                });
            self.core.engine.send(protocol::UiCommand::SetFastMode {
                enabled: self.fast_mode_active(),
            });
            return;
        };
        if previous.mode != self.core.config.mode {
            self.sync_mode_to_engine(previous.mode);
        }
        if previous.reasoning_effort != self.core.config.reasoning_effort {
            self.sync_reasoning_effort_to_engine(previous.reasoning_effort);
        }
        if previous.fast_mode != self.fast_mode_active() {
            self.core.engine.send(protocol::UiCommand::SetFastMode {
                enabled: self.fast_mode_active(),
            });
        }
    }

    fn commit_lua_runtime_config(&mut self, mut next: smelt_core::RuntimeState) {
        if next == self.core.config {
            return;
        }
        let old_settings = self.core.config.settings.clone();
        let old_model = self.core.config.active_model().cloned();
        next.revision = self.core.config.revision.wrapping_add(1);
        self.core.config = next;
        self.apply_settings_effects(&old_settings);
        self.publish_selection_signals();
        if self.core.config.active_model() != old_model.as_ref() {
            self.warn_if_api_base_normalized();
        }
    }

    /// Bring the controllers that run off the committed runtime up to date:
    /// the context window, MCP servers and LSP servers. MCP and LSP servers
    /// start, stop and restart off-thread, so the TUI never waits on a
    /// handshake.
    fn reconcile_runtime_controllers(&mut self, context_window: ContextWindowRequest) {
        self.request_context_window(context_window);
        self.reconcile_mcp_servers();
        self.lua.shared().session.lsp.configure_detached(
            self.core.config.lsp.clone(),
            &self.core.env.cwd(),
            self.core.env.home(),
        );
    }

    pub(crate) fn reconcile_mcp_servers(&mut self) {
        let Some(manager) = self.core.mcp.clone() else {
            return;
        };
        manager.reconcile_detached(self.core.config.mcp.clone(), self.core.env.cwd());
    }

    /// The generation whose Lua code runs against the TUI: a candidate while
    /// it loads, otherwise the committed one. Host operations that drop
    /// displaced callbacks or queue follow-up work act on this generation, so
    /// a candidate never mutates the committed one.
    pub(crate) fn lua_owner(&self) -> &std::sync::Arc<crate::lua::LuaShared> {
        self.loading_lua.as_ref().unwrap_or(self.lua.shared())
    }

    /// Drop Lua callbacks the UI no longer holds from the generation that
    /// registered them: the loading candidate, or else the committed one.
    pub(crate) fn release_lua_callbacks(&self, ids: impl IntoIterator<Item = u64>) {
        let owner = self.lua_owner();
        for id in ids {
            owner.remove_callback(id);
        }
    }

    /// Whether a candidate generation is loading against staged TUI state.
    pub(crate) fn lua_candidate_loading(&self) -> bool {
        self.loading_lua.is_some()
    }

    /// Run `swap`, which replaces the UI in effect, and move the toast into
    /// the UI it installs. A toast is host state that outlives Lua
    /// generations, and only the UI in effect holds its window: a toast
    /// raised or replaced while another UI is staged would otherwise point at
    /// a window the next UI lacks or leave an orphan behind in it.
    fn swap_ui_carrying_notification<R>(&mut self, swap: impl FnOnce(&mut Self) -> R) -> R {
        let notification = self.overlays.take_notification();
        if let Some(notification) = &notification {
            self.close_overlay_leaf(notification.win);
        }
        let swapped = swap(self);
        if let Some(notification) = notification {
            self.open_notification(
                notification.kind,
                &notification.summary,
                notification.lifetime,
                notification.scope,
            );
        }
        swapped
    }

    /// Stage the TUI state a candidate declares into, so its module bodies
    /// can declare buffers, windows, overlays, paint slots, callbacks and
    /// theme without any change showing before the Lua transaction commits.
    /// The staged state keeps every resource and the whole view, but nothing
    /// the committed generation declared stays in effect: the theme starts
    /// from the default under the session's appearance, host windows from
    /// their own configuration, and placeholders, scroll links and source
    /// marks from none.
    fn begin_lua_tui_candidate(
        &mut self,
        candidate: &std::sync::Arc<crate::lua::LuaShared>,
    ) -> LuaTuiGeneration {
        self.swap_ui_carrying_notification(|app| {
            let mut candidate_ui = app.ui.begin_lua_generation();
            let theme = candidate.appearance().current();
            candidate_ui.set_theme(theme);
            let candidate_paint_registry = app.paint_registry.begin_lua_generation();
            let candidate_placeholders = app.prompt.begin_lua_placeholders(&mut candidate_ui);
            let candidate_pickers = app.overlays.pickers().clone();
            app.loading_lua = Some(std::sync::Arc::clone(candidate));

            LuaTuiGeneration {
                ui: std::mem::replace(&mut app.ui, candidate_ui),
                paint_registry: std::mem::replace(
                    &mut app.paint_registry,
                    candidate_paint_registry,
                ),
                picker_state: app.overlays.swap_pickers(candidate_pickers),
                placeholders: app.prompt.swap_lua_placeholders(candidate_placeholders),
            }
        })
    }

    /// Restore the committed TUI state after candidate evaluation and return
    /// the isolated candidate state for either commit or discard.
    fn finish_lua_tui_candidate(&mut self, committed: LuaTuiGeneration) -> LuaTuiGeneration {
        self.loading_lua = None;
        let candidate = self.swap_ui_carrying_notification(|app| LuaTuiGeneration {
            ui: std::mem::replace(&mut app.ui, committed.ui),
            paint_registry: std::mem::replace(&mut app.paint_registry, committed.paint_registry),
            picker_state: app.overlays.swap_pickers(committed.picker_state),
            placeholders: app.prompt.swap_lua_placeholders(committed.placeholders),
        });
        self.sync_prompt_placeholder_display();
        candidate
    }

    fn commit_lua_tui_candidate(&mut self, mut candidate: LuaTuiGeneration) {
        self.swap_ui_carrying_notification(|app| {
            candidate.ui.adopt_host_callbacks(&mut app.ui);
            app.ui = candidate.ui;
            app.paint_registry = candidate.paint_registry;
            app.overlays.swap_pickers(candidate.picker_state);
            app.prompt.swap_lua_placeholders(candidate.placeholders);
        });
        if self
            .hovered_leaf
            .is_some_and(|leaf| self.ui.win(leaf).is_none())
        {
            self.hovered_leaf = None;
        }
        self.apply_theme_change();
        self.sync_prompt_placeholder_display();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle_cwd(target: &str) -> LuaTransition {
        LuaTransition::cwd(CwdChange {
            target: target.into(),
            mark_dirty: true,
            owner: CwdOwner::Idle,
        })
    }

    #[test]
    fn full_reload_wins_in_either_order() {
        for (first, second) in [
            (ReloadScope::Config, ReloadScope::Full),
            (ReloadScope::Full, ReloadScope::Config),
        ] {
            let mut transition = LuaTransition::reload(first);
            assert!(transition.merge(LuaTransition::reload(second)).is_none());
            assert_eq!(transition.reload, Some(ReloadScope::Full));
        }
    }

    #[test]
    fn cwd_change_absorbs_reload_and_latest_target_wins() {
        let mut transition = LuaTransition::reload(ReloadScope::Full);
        assert!(transition.merge(idle_cwd("/first")).is_none());
        let displaced = transition.merge(idle_cwd("/second")).expect("displaced");

        assert_eq!(displaced.target, std::path::Path::new("/first"));
        assert_eq!(transition.reload, Some(ReloadScope::Full));
        assert_eq!(
            transition.cwd.map(|change| change.target),
            Some("/second".into())
        );
    }

    #[test]
    fn runtime_reconcile_and_wakeup_are_owned_and_drained() {
        let generation = crate::lua::LuaGeneration::early(crate::lua::LuaRuntime::new(), None);
        let mut controller = LuaRuntimeController::new(generation);
        controller.schedule_runtime_reconcile();
        controller.schedule_runtime_reconcile();
        assert!(controller.take_runtime_reconcile());
        assert!(!controller.take_runtime_reconcile());

        controller.wakeup_sender().send(()).unwrap();
        assert!(controller.take_wakeups());
        assert!(!controller.take_wakeups());
    }
}
