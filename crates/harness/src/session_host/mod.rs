//! Running a conversation, the same way under every frontend.
//!
//! The frame-driven TUI and the channel-driven [`crate::session::Session`]
//! lend their state to the same synchronous turn driver. The host supplies
//! the Lua scope, tool visibility and how history reaches its document.

pub mod act;
pub mod ask;
pub mod dispatch;
pub mod events;
pub mod feed;
pub mod input;
pub mod inspect;
pub mod lua;
pub mod model;
pub mod observe;
pub mod operations;
pub mod pending;
pub mod permissions;
pub mod prompt;
pub mod requests;
pub mod schedule;
pub mod tools;
pub mod turn;
pub mod viewers;
mod waiting;

use protocol::ToolOutcome;
use requests::{RequestHooks, TurnRun};
use schedule::SessionInput;
use smelt_control::public_status::{
    LiveActivity, PublicReason, PublicState, PublicWorkspace, StatusReport,
};
use smelt_core::host::{ContextWork, QuestionReply};
use smelt_core::lua::runtime::LuaExecution;
use smelt_core::lua::{Audience, ToolInvocationContext};
use smelt_core::runtime::Core;
use smelt_kernel::queue::InputQueue;
use smelt_session::{OpenSession, RecordLog};

/// Where the user sees the session.
#[derive(Clone, Copy, Debug, Default)]
pub struct View {
    /// The process on this machine whose terminal shows it.
    pub window: Option<u32>,
    /// Whether the user looks at it. `None` while nothing shows it.
    pub focused: Option<bool>,
}

/// A live conversation. Its document, turn state and Lua replies move together,
/// regardless of whether a frame loop or a command loop drives it.
pub struct SessionRuntime<R: RecordLog, I> {
    pub open: OpenSession<R>,
    pub queue: InputQueue<I>,
    /// The revision of the queue that the session's document holds. `None`
    /// while it holds one that an earlier process left there.
    kept_queue: Option<u64>,
    observations: observe::Observations,
    pub feed: feed::Feed,
    pub viewers: viewers::Viewers,
    questions: std::collections::HashMap<u64, QuestionReply>,
    pub(crate) submissions: operations::Submissions,
    pub(crate) keys: act::Keys,
    pub control: Option<crate::control::Endpoint>,
    pub turns: turn::SessionTurns,
    pub request_hooks: RequestHooks,
    pub pending: pending::PendingHistory,
}

impl<R: RecordLog, I: SessionInput> SessionRuntime<R, I> {
    pub fn new(open: OpenSession<R>) -> Self {
        let mut turns = turn::SessionTurns::default();
        turns.restore(open.session().last_turn_id);
        Self {
            open,
            queue: InputQueue::default(),
            kept_queue: Some(0),
            observations: Default::default(),
            feed: Default::default(),
            viewers: Default::default(),
            questions: Default::default(),
            submissions: Default::default(),
            keys: Default::default(),
            control: None,
            turns,
            request_hooks: RequestHooks::default(),
            pending: pending::PendingHistory::default(),
        }
    }

    /// Shared status after any frontend-specific modal or scheduling state.
    pub fn public_state(
        &self,
        core: &Core,
        outcome: Option<turn::TurnOutcome>,
        view: View,
    ) -> (PublicState, Option<PublicReason>) {
        use turn::TurnOutcome;
        if !core.confirms.is_clear() {
            return (PublicState::NeedsAttention, Some(PublicReason::Permission));
        }
        if !core.questions.is_empty() {
            return (PublicState::NeedsAttention, Some(PublicReason::Question));
        }
        if self.turns.active_id().is_some() {
            return (PublicState::Busy, None);
        }
        match outcome {
            Some(TurnOutcome::Failed) => (PublicState::NeedsAttention, Some(PublicReason::Error)),
            Some(TurnOutcome::Cancelled) => (PublicState::Idle, Some(PublicReason::Interrupted)),
            _ if self.open.document().turns().is_completed() => (PublicState::Completed, None),
            _ if core.has_pending_continuation() => (PublicState::Waiting, None),
            Some(TurnOutcome::Complete) if view.focused == Some(false) => (
                PublicState::NeedsAttention,
                Some(PublicReason::TurnComplete),
            ),
            Some(TurnOutcome::Complete) => (PublicState::Idle, Some(PublicReason::TurnComplete)),
            None => (PublicState::Idle, None),
        }
    }

    /// Who shows the session, besides its own process.
    pub fn view(&self) -> View {
        View {
            window: self.viewers.window(),
            focused: self.viewers.focused(),
        }
    }

    pub fn status_report(
        &self,
        core: &Core,
        cwd: String,
        view: View,
        (state, reason): (PublicState, Option<PublicReason>),
    ) -> StatusReport {
        let session = self.open.session();
        let active = core.projects.active();
        let last = self.open.document().turns().last_finished();
        // A viewer of a session someone else writes has no say in it.
        let endpoint = self.control.as_ref().filter(|_| !self.open.is_read_only());
        StatusReport {
            control: endpoint.and_then(|endpoint| endpoint.status(core)),
            messages: endpoint.is_some_and(crate::control::Endpoint::takes_messages),
            attachable: Some(endpoint.is_some()),
            ending: false,
            window: view.window,
            activity: LiveActivity {
                turn: self.turns.running_id(),
                last_finished_turn: last.map(|turn| turn.turn),
                last_finished_at_ms: last.map(|turn| turn.finished_at_ms),
                queued: self.queue.len(),
                history_count: self.open.document().history_len(),
            },
            state,
            reason,
            focused: view.focused == Some(true),
            running_procs: core.running_process_count() as u32,
            running_agents: core.running_agent_count(&session.id) as u32,
            workspace: PublicWorkspace {
                cwd,
                root: active.active_root.display().to_string(),
                project: active.project_name.clone(),
                branch: active.branch.clone(),
                worktree: active.worktree_name.clone().unwrap_or_default(),
            },
            session: smelt_control::public_status::PublicSession {
                model: core.config.active_model().map(|model| model.key.clone()),
                mode: Some(core.config.mode.as_str().to_owned()),
                id: session.id.clone(),
                title: session.title.clone(),
                slug: session.slug.clone(),
                parent_id: session.parent_id.clone(),
                started_by: session.started_by.clone(),
                created_at_ms: session.created_at_ms,
            },
        }
    }

    /// Install a prepared conversation only after its writer is available.
    pub(crate) fn replace(&mut self, open: OpenSession<R>) {
        self.open = open;
        self.document_changed();
    }

    pub fn reset(&mut self, session: smelt_session::Session) {
        self.open.reset(session);
        self.kept_queue = Some(self.queue.revision());
        self.document_changed();
    }

    pub fn install_loaded(&mut self, session: smelt_session::Session) {
        self.open.install_loaded(session);
        self.kept_queue = None;
        self.document_changed();
    }

    /// Rewinding to the first live prompt leaves its summary in context.
    pub fn keep_checkpoint_at(&self, index: usize) -> bool {
        self.open
            .session()
            .checkpoint
            .as_ref()
            .is_some_and(|checkpoint| checkpoint.first_live_index == index)
    }

    /// Restore the snapshots at a known history boundary. A host with a
    /// transcript can compute the ordinal off-thread alongside its layout.
    pub fn rewind(
        &mut self,
        index: usize,
        user_turn_count: usize,
        keep_checkpoint_at_boundary: bool,
        identity: smelt_session::ContextTokenIdentity,
    ) -> Option<protocol::TurnMeta> {
        let document = self.open.document_mut();
        document.set_completed(false);
        document
            .apply_history(smelt_session::document::HistoryMutation::RewindTo {
                index,
                user_turn_count: Some(user_turn_count),
                keep_checkpoint_at_boundary,
                identity,
            })
            .turn_meta
    }

    /// Auxiliary request ids share one namespace with plugin asks. Only
    /// consume a response when this conversation owns its continuation.
    pub fn answer_question(&mut self, event: &protocol::EngineEvent) -> bool {
        let protocol::EngineEvent::EngineAskResponse { id, message, error } = event else {
            return false;
        };
        let Some(done) = self.questions.remove(id) else {
            return false;
        };
        done(match error {
            Some(error) => Err(error.message.clone()),
            None => Ok(message
                .as_ref()
                .and_then(|m| m.content.as_ref())
                .map(|c| c.text_content().into_owned())
                .unwrap_or_default()),
        });
        true
    }

    /// Release waiters and admission permits when no more responses can arrive.
    pub fn questions_disconnected(&mut self) {
        self.fail_questions("engine disconnected before answering the question");
    }

    fn fail_questions(&mut self, reason: &str) {
        for (_, done) in self.questions.drain() {
            done(Err(reason.into()));
        }
    }

    pub fn observe(&self) -> observe::Observer {
        self.observations.subscribe()
    }

    fn document_changed(&mut self) {
        // Whoever still waits belongs to the previous conversation, even when
        // the same one is reopened.
        self.observations = Default::default();
        self.feed = std::mem::take(&mut self.feed).replaced();
        self.fail_questions("session changed before answering the question");
        self.submissions = Default::default();
        if let Some(control) = &mut self.control {
            control.conversation_changed();
        }
        self.turns.invalidate_callbacks();
        self.turns.restore(self.open.session().last_turn_id);
        self.request_hooks = RequestHooks::default();
        self.pending.reset();
    }
}

/// The root a frontend runs a conversation from.
pub trait SessionFrontend: smelt_core::host::SessionOps + Sized {
    /// How the frontend keeps the session's display records.
    type Records: RecordLog;
    /// How the frontend keeps queued input.
    type Input: SessionInput;

    fn status_report(&self) -> StatusReport;
    fn session_status(&self) -> smelt_core::host::SessionStatus;

    /// What the session does now, for the clients that follow it.
    fn work(&self) -> smelt_control::Work {
        let running = self.engine_state().turn_active;
        smelt_control::Work {
            state: if running { "working" } else { "idle" }.into(),
            running,
            ..Default::default()
        }
    }

    /// Cancel the turn that runs or is being prepared.
    fn cancel_turn(&mut self);

    /// Answer the permission request `handle` as its dialog would.
    fn answer_permission(
        &mut self,
        handle: u64,
        approval: protocol::ask::Approval,
    ) -> Result<(), String>;

    /// Take what the user of a UI elsewhere sends.
    fn take_input(&mut self, input: act::Input) -> Result<(), String> {
        match input {
            act::Input::Submit { prompt, steer } => {
                let reply = (!steer).then(|| smelt_core::host::TurnReply::channel().0);
                let literal = schedule::Literal {
                    content: prompt.into(),
                    sent_at_ms: protocol::clock::unix_time_ms(self.core().clock.as_ref()),
                    reply,
                };
                schedule::submit(self, literal)
            }
            act::Input::Cancel => {
                self.cancel_turn();
                Ok(())
            }
            act::Input::Continue | act::Input::Unqueue | act::Input::Rewind { .. } => {
                Err("this session has no prompt".into())
            }
        }
    }

    /// Run `act` for the user of a UI elsewhere, away from the frontend's own
    /// draft. Returns what it puts into the prompt, which belongs to that user.
    fn with_empty_prompt(
        &mut self,
        act: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<act::Returned, String> {
        act(self).map(|()| act::Returned::Now(None))
    }

    /// Tell the model about an event: in the running turn, or in a new one.
    /// Where a stopped turn waits for its user, the note joins the history
    /// without starting another.
    fn deliver(&mut self, note: protocol::HistoryNote) -> Result<(), String>;

    /// End the owner, which already has no work of its own left.
    fn exit(&mut self, intent: operations::ExitIntent) -> Result<(), String>;

    /// Whether the frontend runs an agent, not just a view.
    fn runs_turns(&self) -> bool {
        true
    }

    /// A UI that showed the session closed, and its user expects `then`.
    /// Returns whether the session ends now.
    fn viewer_left(&mut self, _then: smelt_control::Afterwards) -> bool {
        false
    }

    /// Go on in a new process. A running turn goes on there too, unless `now`
    /// ends it.
    fn restart(&mut self, _now: bool) -> Result<(), String> {
        Err("this session cannot restart".into())
    }

    /// Read the config again after the running turn, or before its next
    /// provider request with `now`.
    fn reload(&mut self, _now: bool) -> Result<(), String> {
        Err("this session cannot reload".into())
    }

    /// Input was queued from outside the frontend's loop. A loop that looks at
    /// the queue whenever it is idle needs nothing here.
    fn input_queued(&mut self) {}

    /// Whether a failed or limited turn waits here until someone resumes it.
    fn resumes_turns(&self) -> bool {
        false
    }

    /// Whether input for the next request belongs to the current turn.
    fn turn_takes_input(&self) -> bool {
        self.runtime().turns.active_id().is_some()
    }

    /// What runs or waits in the session, as the reason it cannot end now.
    /// Observers and receipt waiters don't count as its work.
    fn check_no_work(&mut self) -> Result<(), protocol::session::SessionError> {
        let id = self.open_session().session().id.clone();
        let turn_active = self.engine_state().turn_active;
        let lua_works = self.lua().shared().has_pending_operations();
        let core = self.core();
        let generation = core.lua_generation;
        let approvals = !core.confirms.is_clear();
        let questions = !core.questions.is_empty();
        let agents = core.running_agent_count(&id);
        let processes = core.running_process_count();
        let continues = core.has_pending_continuation();
        let runtime = self.runtime();
        let review = runtime.control.as_ref();
        let reason = if approvals || review.is_some_and(|control| control.has_review(generation)) {
            "a permission request waits for an answer".into()
        } else if questions {
            "a question waits for an answer".into()
        } else if turn_active || runtime.turns.active_id().is_some() {
            "a turn is running".into()
        } else if !runtime.queue.is_empty() {
            format!("{} queued", counted(runtime.queue.len(), "input"))
        } else if agents != 0 {
            format!("{} running", counted(agents, "agent"))
        } else if processes != 0 {
            format!("{} running", counted(processes, "command"))
        } else if continues {
            "background work will continue the conversation".into()
        } else if !runtime.questions.is_empty() {
            format!(
                "{} running",
                counted(runtime.questions.len(), "side question")
            )
        } else if lua_works {
            "a command or plugin is still working".into()
        } else {
            return Ok(());
        };
        Err(reason.into())
    }

    /// Only the owner decides whether it can safely stop.
    fn check_exit(
        &mut self,
        intent: operations::ExitIntent,
    ) -> Result<(), protocol::session::SessionError> {
        if intent == operations::ExitIntent::StopNow {
            // It saves what it can on the way out, as when its user quits.
            return Ok(());
        }
        let restarts = intent == operations::ExitIntent::Restart;
        // A restart waits for what a turn runs, then goes on with the turn.
        if !(restarts && self.engine_state().turn_active) {
            self.check_no_work()?;
        }
        let open = self.open_session_mut();
        // A save on its way finishes before the owner ends.
        let settled = open.poll_settled(smelt_session::writer::ClosePolicy::RequireDurable);
        let saving = settled.transpose()?.is_none();
        let reason = if open.is_ephemeral() {
            "the session is ephemeral"
        } else if open.is_read_only() {
            "the session is read-only"
        } else if !saving && open.has_unflushed_work() {
            "the session has changes that are not saved"
        } else if restarts && open.document().history().is_empty() {
            "the session has no conversation to resume"
        } else {
            return Ok(());
        };
        Err(reason.into())
    }

    fn runtime(&self) -> &SessionRuntime<Self::Records, Self::Input>;
    fn runtime_mut(&mut self) -> &mut SessionRuntime<Self::Records, Self::Input>;

    fn turns(&mut self) -> &mut turn::SessionTurns {
        &mut self.runtime_mut().turns
    }

    fn open_session(&self) -> &OpenSession<Self::Records> {
        &self.runtime().open
    }

    fn open_session_mut(&mut self) -> &mut OpenSession<Self::Records> {
        &mut self.runtime_mut().open
    }

    /// A handle to the current Lua generation, taken before lending the root.
    fn lua(&self) -> LuaExecution;

    /// Runs `body` with this root lent to Lua, so the Lua it calls can reach
    /// the frontend's APIs.
    fn scope<R>(&mut self, body: impl FnOnce() -> R) -> R;

    /// Runs `body` as [`Self::scope`] does, then delivers the request-hook
    /// replies Lua made.
    fn lend<R>(&mut self, body: impl FnOnce() -> R) -> R
    where
        Self: Sized,
    {
        let output = self.scope(body);
        requests::drain(self);
        output
    }

    /// Run a command once the Lua that asked for it returned.
    fn queue_command(&mut self, command: smelt_core::lua::Invocation) -> Result<(), String>;

    fn install_checkpoint(
        &mut self,
        kind: String,
        summary: String,
        first_live_message_index: usize,
        tokens_before: Option<u32>,
    ) -> bool;

    /// Shows that the context is being recalculated. A frontend without a work
    /// indicator only tracks it.
    fn begin_context_recalculation(&mut self, _label: String) -> Box<dyn ContextWork> {
        Box::new(lua::UnshownWork::default())
    }

    /// Shows the summary a compaction is writing, or clears it.
    fn set_compaction_preview(&mut self, _summary: Option<String>) {}

    /// Which tools this frontend can run.
    fn audience(&self) -> Audience;

    /// Whether the completed turn has no pending follow-up or user decision.
    fn completion_can_apply(&self) -> bool {
        true
    }

    fn session_id(&self) -> String {
        self.open_session().session().id.clone()
    }

    fn artifact_dir(&self) -> std::path::PathBuf {
        self.open_session().artifact_dir()
    }

    /// The turn running now, if one is.
    fn active_run(&self) -> Option<TurnRun> {
        let turns = &self.runtime().turns;
        Some(TurnRun {
            turn_id: turns.active_id()?,
            cancel_generation: turns.cancel_generation(),
        })
    }

    fn request_hooks(&mut self) -> &mut RequestHooks {
        &mut self.runtime_mut().request_hooks
    }

    /// Release any progress indicator owned by the request hook.
    fn request_hook_resolved(&mut self) {}

    /// A Lua tool finished. Frontends that hold some results back, such as
    /// one that changes the working directory, intercept them here.
    fn tool_completed(
        &mut self,
        invocation: ToolInvocationContext,
        call_id: String,
        outcome: ToolOutcome,
    ) {
        tools::send_result(self.core(), invocation, call_id, outcome);
    }

    /// Something failed that the user should know about, such as a Lua task
    /// outside any tool result or an action the engine could not apply.
    fn error(&mut self, message: String);

    /// Something the user should know went wrong, without stopping the turn.
    fn warn(&mut self, message: String);
}

/// `count` of a thing whose plural only adds an s.
fn counted(count: usize, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}
