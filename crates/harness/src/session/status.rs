//! What the session does now, as its UIs, its Lua and `smelt status` read it.

use super::working::{TurnOutcome, WorkState};
use super::Session;
use crate::control::Endpoint;
use protocol::Audience;
use smelt_control::public_status::{
    LiveActivity, PublicReason, PublicSession, PublicState, PublicWorkspace, StatusReport,
};
use smelt_core::host::{EngineState, Queues};

/// What becomes of input that arrives now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intake {
    /// It starts at once.
    Idle,
    /// The last turn stopped on an error that it can go on from.
    Paused,
    /// Work outside a turn holds input, such as a background plugin or Claude
    /// Code answering a monitor event. Input queues until it ends.
    BackgroundBusy,
    TurnActive,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControllerRevisionStatus {
    pub desired_revision: u64,
    pub observed_revision: u64,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ManagedProviderStatus {
    pub name: String,
    pub authenticated: bool,
    pub status: &'static str,
    pub error: Option<String>,
    pub request_id: Option<u64>,
    pub auth_revision: u64,
    pub desired_revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ModelStatus {
    pub current: Option<String>,
    pub requested: Option<String>,
    pub availability: &'static str,
    pub reason: Option<String>,
    pub providers: Vec<ManagedProviderStatus>,
    pub context_window: ControllerRevisionStatus,
}

impl Session {
    pub fn active_agent_turn_id(&self) -> Option<u64> {
        self.conversation.turns.active_id()
    }

    pub fn agent_is_running(&self) -> bool {
        self.active_agent_turn_id().is_some()
    }

    pub(crate) fn turn_lifecycle_is_active(&self) -> bool {
        self.agent_is_running() || self.turn_submission_is_pending()
    }

    pub fn intake(&self) -> Intake {
        let turns = &self.conversation.turns;
        if self.turn_lifecycle_is_active() || self.working.is_compacting() {
            Intake::TurnActive
        } else if self.core.busy.is_busy() {
            Intake::BackgroundBusy
        } else if turns
            .pause
            .is_some_and(|pause| pause.kind != Some(protocol::ModelErrorKind::Cancelled))
        {
            Intake::Paused
        } else {
            Intake::Idle
        }
    }

    pub(crate) fn turn_input_is_active(&self) -> bool {
        self.intake() == Intake::TurnActive
    }

    /// Whether input waits for work under way.
    pub(crate) fn input_is_busy(&self) -> bool {
        matches!(self.intake(), Intake::BackgroundBusy | Intake::TurnActive)
    }

    /// Whether a turn or the host's own background work runs.
    pub(crate) fn host_work_is_active(&self) -> bool {
        self.turn_input_is_active() || self.core.busy.host_busy()
    }

    /// Whether something waits for the user's answer.
    pub(crate) fn awaits_answer(&self) -> bool {
        !self.core.confirms.is_empty() || !self.core.questions.is_empty()
    }

    /// The running calls that wait for work they can leave in the background.
    fn foreground_wait(&self) -> Option<smelt_control::Foreground> {
        let calls = self.core.foreground_calls();
        if calls.is_empty() {
            return None;
        }
        let started_at = self
            .conversation
            .pending_tools()
            .iter()
            .filter(|tool| calls.contains(&tool.call_id))
            .map(|tool| tool.started_at)
            .min();
        let now = self.core.clock.instant_now();
        let waited = started_at.map_or(std::time::Duration::ZERO, |started_at| {
            now.saturating_duration_since(started_at)
        });
        Some(smelt_control::Foreground {
            count: calls.len() as u32,
            waited_ms: waited.as_millis() as u64,
        })
    }

    pub(super) fn visible_session_history(&self) -> Result<bool, String> {
        let history = self.conversation.document().history();
        history.any_transcript_visible_before(history.len())
    }

    pub(crate) fn has_visible_session_history(&mut self) -> bool {
        match self.visible_session_history() {
            Ok(visible) => visible,
            Err(err) => {
                smelt_perf::perf::record_value("session:history:visible_scan_error", 1);
                self.notify_session_error_sticky(format!("failed to read session history: {err}"));
                false
            }
        }
    }

    pub fn active_context_token_identity(&self) -> smelt_session::ContextTokenIdentity {
        self.core.config.context_token_identity()
    }

    pub(crate) fn active_provider_supports_mid_turn_reasoning_changes(&self) -> bool {
        self.core.config.active_model().is_some_and(|model| {
            smelt_llm::BackendKind::from_config_and_url(&model.provider_type, &model.api_base)
                .supports_mid_turn_reasoning_changes()
        })
    }

    pub fn reasoning_effort_pending(&self) -> bool {
        self.conversation.applied_reasoning_effort != self.core.config.reasoning_effort
    }

    pub fn mode_pending(&self) -> bool {
        self.active_agent_turn_id().is_some()
            && self.conversation.applied_mode != self.core.config.mode
    }

    pub(super) fn continuation_is_scheduled(&self) -> bool {
        self.conversation.turns.continuation.is_some_and(|token| {
            self.lua
                .shared()
                .scheduled_continuation
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|(session_id, scheduled_token)| {
                    session_id == self.conversation.id() && *scheduled_token == token
                })
        })
    }

    /// Logical activity for the UI, plugins, and public status. Scheduled
    /// continuations keep working between engine turns without owning a busy
    /// token, which would prevent the scheduler from dispatching them.
    pub(crate) fn resolve_work_state(&self) -> (WorkState, String) {
        let engine = self.working.engine_state();
        let busy_label = self.core.busy.top_label();
        let outcome = self.working.last_outcome();

        let state = if let Some(s) = engine {
            s
        } else if self.core.busy.is_busy() {
            WorkState::Busy
        } else {
            match outcome {
                Some(TurnOutcome::Complete) if self.continuation_is_scheduled() => {
                    WorkState::Working
                }
                Some(TurnOutcome::Complete) => WorkState::Done,
                Some(TurnOutcome::Cancelled | TurnOutcome::Failed) => WorkState::Interrupted,
                None => WorkState::Idle,
            }
        };

        let label = if let Some(l) = busy_label {
            l
        } else if matches!(
            state,
            WorkState::Working | WorkState::Retrying | WorkState::Paused
        ) {
            self.working.phase_label().unwrap_or("working").to_string()
        } else {
            String::new()
        };

        (state, label)
    }

    /// What the shown session does now.
    pub fn work(&self) -> smelt_control::Work {
        let (state, label) = self.resolve_work_state();
        let outcome = match (state, self.working.last_outcome()) {
            (WorkState::Working, _) | (_, None) => None,
            (_, Some(TurnOutcome::Complete)) => Some("done".into()),
            (_, Some(TurnOutcome::Cancelled | TurnOutcome::Failed)) => Some("interrupted".into()),
        };
        let turn = self.working.is_live();
        let elapsed = if !turn && self.core.busy.is_busy() {
            self.core.busy.elapsed()
        } else {
            self.working.elapsed()
        };
        let retry = self.working.retry_info();
        smelt_control::Work {
            state: state.as_str().into(),
            label,
            outcome,
            elapsed_ms: elapsed.unwrap_or_default().as_millis() as u64,
            running: state != WorkState::Paused && (turn || self.core.busy.is_busy()),
            retry: retry.map(|(attempt, remaining_ms)| smelt_control::Retry {
                attempt,
                remaining_ms,
            }),
            foreground: self.foreground_wait(),
            tokens_per_second: self.working.display_tps(),
        }
    }

    /// Tells Lua which model, mode and reasoning effort the session has.
    pub fn publish_selection_signals(&mut self) {
        let smelt_core::Core {
            config, signals, ..
        } = &mut *self.core;
        let model = config.active_model().map(|model| model.key.clone());
        signals.publish_if_changed("model", model);
        signals.publish_if_changed("mode", config.mode.as_str().to_string());
        signals.publish_if_changed("reasoning", config.reasoning_effort.label().to_string());
    }

    /// Publishes what Lua reads of the session, wherever it changed.
    pub fn publish_diff_signals(&mut self) {
        let fast_mode = self.fast_mode_active();
        let mode_pending = self.mode_pending();
        let reasoning_pending = self.reasoning_effort_pending();
        let running_procs = self.core.running_process_count() as u32;
        let running_agents = self.core.running_agent_count(self.conversation.id()) as u32;
        let session = self.conversation.session();
        let title = session.title.clone().unwrap_or_default();
        let slug = session.slug.clone().unwrap_or_default();
        // The label is the slug to show: empty when there is nothing to see.
        let task_label = if slug.trim().is_empty() {
            String::new()
        } else {
            slug.clone()
        };
        self.publish_selection_signals();
        let signals = &mut self.core.signals;
        signals.publish_if_changed("fast_mode", fast_mode);
        signals.publish_if_changed("mode_pending", mode_pending);
        signals.publish_if_changed("reasoning_pending", reasoning_pending);
        signals.publish_if_changed("session_title", title);
        signals.publish_if_changed("task_label", task_label);
        signals.publish_if_changed("session_slug", slug);
        signals.publish_if_changed("running_procs", running_procs);
        signals.publish_if_changed("running_agents", running_agents);
        self.publish_workspace_signals();
        self.publish_work_signals();
    }

    /// Publish the `work_*` signals, and the `agent_status` that goes with
    /// them.
    fn publish_work_signals(&mut self) {
        let smelt_control::Work {
            state,
            label,
            outcome,
            elapsed_ms,
            retry,
            foreground,
            tokens_per_second,
            ..
        } = self.work();
        self.core
            .signals
            .publish_if_changed("tps", tokens_per_second.unwrap_or(0.0));
        self.core.signals.publish_if_changed("work_state", state);
        let status = self.agent_status().to_string();
        self.core.signals.publish_if_changed("agent_status", status);
        self.core.signals.publish_if_changed("work_label", label);
        self.core.signals.publish_if_changed(
            "work_continuation_token",
            self.conversation.turns.continuation.unwrap_or(0),
        );
        self.core.signals.publish_if_changed(
            "work_pause_kind",
            self.conversation
                .turns
                .pause
                .map(|pause| pause.kind.map_or("other", |kind| kind.as_str()))
                .unwrap_or("")
                .to_string(),
        );
        self.core
            .signals
            .publish_if_changed("work_elapsed_ms", elapsed_ms);
        self.core
            .signals
            .publish_if_changed("work_foreground_count", foreground.map_or(0, |f| f.count));
        self.core.signals.publish_if_changed(
            "work_foreground_elapsed_ms",
            foreground.map_or(0, |f| f.waited_ms),
        );
        self.core
            .signals
            .publish_if_changed("work_outcome", outcome.unwrap_or_default());
        self.core
            .signals
            .publish_if_changed("work_retry_attempt", retry.map_or(0, |r| r.attempt));
        self.core.signals.publish_if_changed(
            "work_retry_remaining_ms",
            retry.map_or(0, |r| r.remaining_ms),
        );
        let busy = self.core.busy.entries_snapshot();
        self.core.signals.publish_if_changed("work_busy", busy);
    }

    /// The public status from the user's side: `blocked` while the agent
    /// waits on them (a permission request or question, shown or queued),
    /// `working` while it works or will continue on its own, else `idle`.
    pub(super) fn agent_status(&self) -> &'static str {
        if self.awaits_answer() {
            "blocked"
        } else if self.works_alone() {
            "working"
        } else {
            "idle"
        }
    }

    /// Whether the agent works, or will go on, without the user.
    pub(super) fn works_alone(&self) -> bool {
        let (state, _) = self.public_status_state_reason();
        matches!(state, PublicState::Busy | PublicState::Waiting)
    }

    pub(super) fn public_status_state_reason(&self) -> (PublicState, Option<PublicReason>) {
        if let Some(reason) = self.public_attention_reason() {
            return (PublicState::NeedsAttention, Some(reason));
        }
        let (work_state, _) = self.resolve_work_state();
        let works = matches!(
            work_state,
            WorkState::Working | WorkState::Retrying | WorkState::Paused | WorkState::Busy
        );
        if works || self.agent_is_running() {
            return (PublicState::Busy, None);
        }
        if self.conversation.turns.pause.is_some() && self.continuation_is_scheduled() {
            return (PublicState::Waiting, None);
        }
        if self.waits_for_model() {
            return (PublicState::NeedsAttention, Some(PublicReason::Error));
        }
        let outcome = self.working.last_outcome();
        match outcome {
            Some(TurnOutcome::Failed) => {
                return (PublicState::NeedsAttention, Some(PublicReason::Error))
            }
            Some(TurnOutcome::Cancelled) => {
                return (PublicState::Idle, Some(PublicReason::Interrupted))
            }
            Some(TurnOutcome::Complete) | None => {}
        }
        if self.conversation.document().turns().is_completed() {
            return (PublicState::Completed, None);
        }
        if self.core.has_pending_continuation() {
            return (PublicState::Waiting, None);
        }
        let completed = outcome.map(|_| PublicReason::TurnComplete);
        // The user has not seen the answer yet.
        if completed.is_some() && self.clients.viewers.focused() == Some(false) {
            return (PublicState::NeedsAttention, completed);
        }
        (PublicState::Idle, completed)
    }

    fn public_attention_reason(&self) -> Option<PublicReason> {
        if !self.core.confirms.is_empty() {
            Some(PublicReason::Permission)
        } else if !self.core.questions.is_empty() {
            Some(PublicReason::Question)
        } else {
            None
        }
    }

    pub fn publish_public_status(&mut self) {
        self.platform.publish_status(self.status_report());
    }

    pub fn session_status(&self) -> smelt_core::host::SessionStatus {
        smelt_core::host::SessionStatus {
            mode_pending: self.mode_pending(),
            reasoning_pending: self.reasoning_effort_pending(),
            context_recalculating: self.working.is_compacting()
                || self.core.busy.context_recalculating(),
            ..smelt_core::host::SessionStatus::read(&self.core.config, self.conversation.session())
        }
    }

    pub fn status_report(&self) -> StatusReport {
        let session = self.conversation.session();
        let turns = &self.conversation.turns;
        let project = self.core.projects.active();
        let last = self.conversation.document().turns().last_finished();
        // Who only reads a session that someone else writes has no say in it.
        let endpoint = self.clients.control.as_ref();
        let endpoint = endpoint.filter(|_| !self.session_is_read_only());
        let (state, reason) = self.public_status_state_reason();
        let config = &self.core.config;
        let model = config.active_model();
        StatusReport {
            control: endpoint.and_then(|endpoint| endpoint.status(&self.core)),
            messages: endpoint.is_some_and(Endpoint::takes_messages),
            attachable: Some(endpoint.is_some()),
            ending: self.quit_is_pending() && !self.restarts(),
            window: self.clients.viewers.window(),
            activity: LiveActivity {
                turn: turns.running_id(),
                last_finished_turn: last.map(|turn| turn.turn),
                last_finished_at_ms: last.map(|turn| turn.finished_at_ms),
                queued: self.queue().len(),
                history_count: self.session_history_len(),
            },
            state,
            reason,
            focused: self.clients.viewers.focused() == Some(true),
            running_procs: self.core.running_process_count() as u32,
            running_agents: self.core.running_agent_count(&session.id) as u32,
            workspace: PublicWorkspace {
                cwd: self.lifecycle.workspace.cwd().to_owned(),
                root: project.active_root.display().to_string(),
                project: project.project_name.clone(),
                branch: project.branch.clone(),
                worktree: project.linked_worktree().unwrap_or_default(),
            },
            session: PublicSession {
                model: model.map(|model| model.key.clone()),
                resolved_model: model.and_then(|model| model.catalog.resolved.clone()),
                reasoning: Some(config.reasoning_effort.label().to_owned()),
                mode: Some(config.mode.as_str().to_owned()),
                id: session.id.clone(),
                title: session.title.clone(),
                slug: session.slug.clone(),
                parent_id: session.parent_id.clone(),
                started_by: session.started_by.clone(),
                created_at_ms: session.created_at_ms,
            },
        }
    }

    pub(super) fn engine_state(&self) -> EngineState {
        self.conversation.turns.engine_state(
            self.turn_lifecycle_is_active(),
            self.conversation.command.name.clone(),
            self.queues(),
        )
    }

    /// What [`Self::submit`] queues now.
    fn queues(&self) -> Queues {
        let works = self.input_is_busy();
        let connects = self.intake() == Intake::Idle && self.mcp_tools_are_due();
        Queues {
            messages: works || connects || self.conversation.turns.waits_for_limit(),
            commands: works,
            steers: self.takes_steers(),
        }
    }

    /// Whether input for the next model request joins the active turn, or waits
    /// for a limited one to resume.
    pub(super) fn takes_steers(&self) -> bool {
        self.turn_input_is_active() || self.conversation.turns.waits_for_limit()
    }

    /// Which tools the session can run.
    pub(super) fn audience(&self) -> Audience {
        Audience {
            ui: self.core.frontend.is_interactive(),
            user: !self.core.config.settings.unattended,
        }
    }

    /// How long ago the user last did something in one of their UIs.
    pub(crate) fn user_idle(&self) -> std::time::Duration {
        let now = self.core.clock.instant_now();
        now.saturating_duration_since(self.last_input)
    }

    /// The user has the focus where one of their UIs has it.
    pub(super) fn follow_viewer_focus(&mut self) {
        let viewers = &self.clients.viewers;
        let focused = viewers.focused().unwrap_or_default();
        if self.core.signals.get("terminal_focused") != Some(focused) {
            self.last_input = self.core.clock.instant_now();
            self.core
                .signals
                .publish_if_changed("terminal_focused", focused);
        }
    }

    pub(crate) fn model_status_snapshot(&self) -> ModelStatus {
        let selection = &self.core.config.model_selection;
        let (availability, reason) = selection.status();
        let reason = reason.map(str::to_owned);
        let providers = smelt_core::managed_models::ManagedModels::provider_kinds()
            .into_iter()
            .map(|provider| {
                let state = self.managed_models.provider(provider);
                ManagedProviderStatus {
                    name: provider.provider_type().replace('-', "_"),
                    authenticated: state.authenticated,
                    status: state.status.as_str(),
                    error: state.last_error.clone(),
                    request_id: state.in_flight_request_id(),
                    auth_revision: state.auth_revision,
                    desired_revision: state.desired_revision,
                }
            })
            .collect();
        ModelStatus {
            current: selection.active.as_ref().map(|model| model.key.clone()),
            requested: selection.requested_key.clone(),
            availability,
            reason,
            providers,
            context_window: self.context_window.status(),
        }
    }
}
