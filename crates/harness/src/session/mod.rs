//! One agent session: its `Core`, Lua runtime and stored session, and the
//! turns it runs with them.
//!
//! [`Session::run`] serves the session until it closes. A client - the
//! headless printer, an ACP editor - reaches it through a [`SessionHandle`]
//! and hears from it through [`SessionEvents`]. The session decides policy
//! and persists; a client renders and answers the questions it is asked.

mod handle;
#[cfg(test)]
pub(crate) mod tests;
mod work;
mod worker;

use std::collections::VecDeque;
use std::future::Future;

use protocol::{Content, EngineEvent, TurnEvent, UiCommand};
use tokio::sync::mpsc;

use handle::Command;
pub use handle::{
    Approval, ApprovalChoice, ApprovalRequest, Open, Prompt, Receipt, SessionEvent, SessionEvents,
    SessionHandle, SessionInfo, TurnEnd,
};
use work::Work;

use crate::session_host::events::Route;
use crate::session_host::operations::ExitIntent;
use crate::session_host::turn::{self, TurnControl};
use crate::session_host::{requests, schedule};
use crate::session_host::{SessionFrontend, SessionRuntime};
use smelt_core::host::{
    apply_local, ContextWork, EngineState, LuaSession, SessionOps, SessionStatus,
};
use smelt_core::lua::ask::AskRequest;
use smelt_core::messages::MessageKind;
use smelt_core::runtime::Core;
use smelt_session::ForkAddition;
use smelt_session::{NoRecords, OpenSession, SaveStatus, SessionPersistence};
use smelt_tools::workspace::{ProcessKind, ProcessOutput, ProcessSpec};

/// How long closing waits for the session to be saved.
const SAVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The channel-driven host for one session runtime.
pub struct Session {
    core: Core,
    runtime: SessionRuntime<NoRecords, Work>,
    lua: smelt_core::lua::LuaRuntime,
    lua_wakeup_rx: mpsc::UnboundedReceiver<smelt_core::lua::Wakeup>,
    pending_mode: Option<protocol::AgentMode>,
    lua_commands: VecDeque<smelt_core::lua::Invocation>,
    commands: mpsc::UnboundedReceiver<Command>,
    /// To the attached client.
    events: mpsc::UnboundedSender<SessionEvent>,
    /// Something queued runs now, such as a turn or a shell command.
    serving: bool,
    /// MCP servers had their startup limit to list tools.
    mcp_ready: bool,
    engine_closed: bool,
    /// A controller ended the session.
    exit: Option<ExitIntent>,
    /// Lists a supervised session for other processes.
    publisher: Option<smelt_control::public_status::StatusPublisher>,
}

enum Activity {
    /// Something changed that the caller may act on.
    Ready,
    /// Every client is gone.
    Detached,
    End(TurnEnd),
}

impl SessionFrontend for Session {
    type Records = NoRecords;
    type Input = Work;

    fn cancel_turn(&mut self) {
        if self.runtime.turns.running_id().is_some() {
            TurnControl::Cancel.apply(self);
        } else {
            self.runtime.turns.cancel_preparation();
        }
    }

    fn deliver(&mut self, note: protocol::HistoryNote) -> Result<(), String> {
        let work = Work::Prompt {
            prompt: Prompt::Note(note),
            reply: None,
            from_client: false,
        };
        schedule::enqueue_request(self, work)
            .then_some(())
            .ok_or_else(|| "input queue full".into())
    }

    fn answer_permission(
        &mut self,
        handle: u64,
        choice: smelt_core::ConfirmChoice,
    ) -> Result<(), String> {
        let request_id = self
            .core
            .confirms
            .get(handle)
            .ok_or("permission request is no longer pending")?
            .req
            .request_id;
        self.answer_approval(
            request_id,
            Approval {
                choice,
                message: None,
            },
        );
        Ok(())
    }

    fn exit(&mut self, intent: ExitIntent) -> Result<(), String> {
        if self.serving || !self.lua_commands.is_empty() || !self.commands.is_empty() {
            return Err("session has pending commands".into());
        }
        self.exit = Some(intent);
        Ok(())
    }

    fn status_report(&self) -> smelt_control::public_status::StatusReport {
        self.runtime.status_report(
            &self.core,
            self.core.env.cwd().display().to_string(),
            None,
            self.runtime
                .public_state(&self.core, self.runtime.turns.last_outcome(), None),
        )
    }

    fn session_status(&self) -> SessionStatus {
        let mut status = SessionStatus::read(&self.core, self.runtime.open.session());
        status.mode_pending = self.pending_mode.is_some();
        status
    }

    fn runtime(&self) -> &SessionRuntime<NoRecords, Work> {
        &self.runtime
    }

    fn runtime_mut(&mut self) -> &mut SessionRuntime<NoRecords, Work> {
        &mut self.runtime
    }

    fn lua(&self) -> smelt_core::lua::runtime::LuaExecution {
        self.lua.execution()
    }

    fn scope<R>(&mut self, body: impl FnOnce() -> R) -> R {
        smelt_core::host::scope_host(self, body)
    }

    fn tool_visibility(&self) -> smelt_core::lua::ToolVisibility {
        smelt_core::lua::ToolVisibility::Headless
    }

    fn completion_can_apply(&self) -> bool {
        self.core.confirms.is_clear()
            && !self
                .runtime
                .queue
                .pending()
                .any(|(_, work)| matches!(work, Work::Prompt { .. }))
    }

    fn error(&mut self, message: String) {
        self.notice(MessageKind::Error, message);
    }

    fn warn(&mut self, message: String) {
        self.notice(MessageKind::Warning, message);
    }
}

impl smelt_core::host::LuaHost for Session {
    fn with_core(&mut self, callback: &mut dyn FnMut(&mut Core)) {
        callback(&mut self.core);
    }

    fn with_session(&mut self, callback: &mut dyn FnMut(&mut dyn LuaSession)) -> bool {
        callback(self);
        true
    }

    fn show_notice(&mut self, notice: smelt_core::messages::Notice) {
        self.notice(notice.kind, notice.body);
    }
}

/// Context work nothing shows: a session has no work indicator of its own.
struct UnshownWork(std::cell::Cell<bool>);

impl ContextWork for UnshownWork {
    fn alive(&self) -> bool {
        self.0.get()
    }

    fn remove(&self) -> bool {
        self.0.replace(false)
    }
}

impl LuaSession for Session {
    fn submit(&mut self, text: String, reply: smelt_core::host::TurnReply) -> Result<(), String> {
        let sent_at_ms = protocol::clock::unix_time_ms(self.core.clock.as_ref());
        schedule::submit(
            self,
            schedule::Literal {
                text,
                sent_at_ms,
                reply: Some(reply),
            },
        )
    }

    fn queue_command(&mut self, command: smelt_core::lua::Invocation) -> Result<(), String> {
        if self.lua_commands.len() >= smelt_core::lua::MAX_PENDING_LUA_COMMANDS {
            return Err("deferred Lua command queue is full".into());
        }
        self.lua_commands.push_back(command);
        Ok(())
    }

    fn operations(&mut self) -> &mut dyn SessionOps {
        self
    }

    fn session_id(&self) -> String {
        self.runtime.open.session().id.clone()
    }

    fn status(&self) -> SessionStatus {
        self.session_status()
    }

    fn model_messages(&self) -> Result<Vec<protocol::Message>, String> {
        self.runtime.open.document().model_messages()
    }

    fn turn_epoch(&self) -> String {
        self.runtime.turns.epoch()
    }

    fn ask_private(&mut self, text: String, done: smelt_core::host::QuestionReply) {
        crate::session_host::operations::ask(self, text, done);
    }

    fn ask(&mut self, system: Option<String>, request: AskRequest) -> Result<(), String> {
        crate::session_host::ask::send(self, system, request)
    }

    fn begin_context_recalculation(&mut self, _label: String) -> Box<dyn ContextWork> {
        Box::new(UnshownWork(std::cell::Cell::new(true)))
    }

    fn set_compaction_preview(&mut self, _summary: Option<String>) {}

    fn install_checkpoint(
        &mut self,
        kind: String,
        summary: String,
        first_live_message_index: usize,
        tokens_before: Option<u32>,
    ) -> bool {
        match self.runtime.open.document_mut().install_context_checkpoint(
            kind,
            summary,
            first_live_message_index,
            tokens_before,
        ) {
            Ok(installed) => {
                if installed {
                    self.save();
                }
                installed
            }
            Err(error) => {
                SessionFrontend::warn(self, format!("failed to install checkpoint: {error}"));
                false
            }
        }
    }
}

impl SessionOps for Session {
    fn core(&mut self) -> &mut Core {
        &mut self.core
    }

    fn modes(&self) -> smelt_core::modes::Modes {
        self.lua.modes()
    }

    fn set_model(&mut self, active: smelt_core::ActiveModel) -> Result<(), String> {
        self.core
            .select_model(active, smelt_core::ModelSelectionSource::User);
        if self.runtime.turns.active_id().is_some() {
            if let Ok(target) = smelt_core::credentials::model_target(&mut self.core.config) {
                self.core.engine.send(UiCommand::SetTurnModel {
                    target: Box::new(target),
                    system_prompt: self.project_context().system_prompt,
                });
                self.core.engine.send(UiCommand::SetReasoningEffort {
                    effort: self.core.config.reasoning_effort.clone(),
                });
                self.core.engine.send(UiCommand::SetFastMode {
                    enabled: self.core.config.fast_mode_supported() && self.fast_mode(),
                });
            }
        }
        self.runtime
            .open
            .document_mut()
            .clear_token_baseline_for_loaded_model(self.core.config.context_token_identity());
        self.selection_changed();
        self.save();
        Ok(())
    }

    fn set_reasoning(&mut self, effort: protocol::ReasoningEffort) -> Result<(), String> {
        self.core.config.check_reasoning(&effort)?;
        if self.runtime.turns.active_id().is_some() {
            self.core.engine.send(UiCommand::SetReasoningEffort {
                effort: effort.clone(),
            });
        }
        self.core.config.reasoning_effort = effort;
        self.selection_changed();
        self.save();
        Ok(())
    }

    fn set_mode(&mut self, mode: protocol::AgentMode) {
        if self.runtime.turns.active_id().is_some() {
            self.pending_mode = Some(mode);
        } else {
            self.apply_mode(mode);
            self.save();
        }
    }

    fn fast_mode(&self) -> bool {
        self.runtime
            .open
            .session()
            .fast_mode
            .unwrap_or(self.core.config.settings.fast_mode)
    }

    fn set_fast_mode(&mut self, enabled: bool) {
        self.runtime
            .open
            .document_mut()
            .apply_metadata(smelt_session::document::MetadataMutation::SetFastMode { enabled });
        if self.runtime.turns.active_id().is_some() {
            self.core.engine.send(UiCommand::SetFastMode { enabled });
        }
        self.save();
    }

    fn update_workspace(
        &mut self,
        update: smelt_core::projects::WorkspaceUpdate,
    ) -> Result<(), String> {
        self.lua.shared().authorize_workspace_change(&update)?;
        self.core.update_workspace(update)?;
        self.runtime.open.document_mut().apply_metadata(
            smelt_session::document::MetadataMutation::SetProjects {
                projects: self.core.projects.attached_roots(),
            },
        );
        self.save();
        Ok(())
    }

    fn engine_state(&self) -> EngineState {
        self.runtime
            .turns
            .engine_state(self.runtime.turns.active_id().is_some(), None)
    }
}

impl Session {
    /// A session on a new stored session saved through `persistence`, the
    /// handle that sends it commands, and the events of its first client.
    pub fn new(
        mut core: Core,
        lua: smelt_core::lua::LuaRuntime,
        persistence: SessionPersistence,
    ) -> (Self, SessionHandle, SessionEvents) {
        let (wakeup, lua_wakeup_rx) = mpsc::unbounded_channel();
        lua.set_wakeup_sender(wakeup);
        lua.shared().set_clock(core.clock.clone());
        lua.install_host_signals(&mut core.signals);
        let (commands_tx, commands) = mpsc::unbounded_channel();
        let (events, events_rx) = mpsc::unbounded_channel();
        let stored = core.open_session(NoRecords::default(), persistence);
        let session = Self {
            core,
            runtime: SessionRuntime::new(stored),
            lua,
            lua_wakeup_rx,
            pending_mode: None,
            lua_commands: VecDeque::new(),
            commands,
            events,
            serving: false,
            mcp_ready: false,
            engine_closed: false,
            exit: None,
            publisher: None,
        };
        let shared = std::sync::Arc::clone(session.lua.shared());
        for notice in shared.take_staged_notices() {
            shared.log_notice(&notice);
            session.notice(notice.kind, notice.body);
        }
        let handle = SessionHandle {
            commands: commands_tx,
        };
        (session, handle, SessionEvents(events_rx))
    }

    /// Serves commands until a client closes the session or every handle is
    /// gone, then saves what is left and stops the engine.
    pub async fn run(self) {
        let _ = self.serve_until_closed().await;
    }

    async fn serve_until_closed(
        mut self,
    ) -> Result<Option<(String, smelt_core::RuntimeState)>, String> {
        let mut close = None;
        while let Some(work) = self.next_work().await {
            if let Work::Close(reply) = work {
                close = Some(reply);
                break;
            }
            self.serving = true;
            self.serve(work).await;
            self.serving = false;
        }
        self.stop_work();
        self.lua.retire();
        let closed = self.close().await;
        self.core.engine.shutdown().await;
        if let Some(reply) = close {
            let _ = reply.send(closed.clone());
        }
        closed?;
        Ok((self.exit == Some(ExitIntent::Restart))
            .then(|| (self.runtime.open.session().id.clone(), self.core.config)))
    }

    /// The next queued work, running Lua work while none waits.
    async fn next_work(&mut self) -> Option<Work> {
        loop {
            // What is still queued is no work to start without a client.
            if self.commands.is_closed() || self.exit.is_some() {
                return None;
            }
            if let Some((_, work)) = schedule::next(self) {
                return Some(work);
            }
            if matches!(self.next_activity(true).await, Activity::Detached) {
                return None;
            }
        }
    }

    async fn serve(&mut self, work: Work) {
        match work {
            Work::Prompt {
                prompt,
                reply,
                from_client,
            } => {
                let end = self.send(prompt, reply).await;
                if from_client {
                    self.emit(SessionEvent::TurnEnded(end));
                }
            }
            Work::Open(open, reply) => {
                let _ = reply.send(self.open(open).await);
            }
            Work::Rewind(index, reply) => {
                let _ = reply.send(self.rewind(index));
            }
            Work::Shell {
                command,
                stdout,
                stderr,
                mut reply,
            } => {
                let workspace = self.core.workspace.clone();
                let mut spec = ProcessSpec::new("sh", self.core.env.cwd(), ProcessKind::Task);
                spec.args = vec!["-c".into(), command];
                let run = smelt_tools::process::run_task(
                    workspace.as_ref(),
                    spec,
                    |pipe| forward(pipe, stdout),
                    |pipe| forward(pipe, stderr),
                );
                tokio::pin!(run);
                loop {
                    tokio::select! {
                        biased;
                        _ = reply.closed() => break,
                        result = &mut run => {
                            let _ = reply.send(result.map(|(code, (), ())| code).map_err(|e| e.to_string()));
                            break;
                        }
                        activity = self.next_activity(true) => {
                            if matches!(activity, Activity::Detached) {
                                break;
                            }
                        }
                    }
                }
            }
            Work::Close(_) => unreachable!("run ends the session on close"),
        }
    }

    /// Serves a client command, or queues the work it asks for.
    fn accept(&mut self, command: Command) {
        match command {
            Command::Queue(work) => {
                let steers = matches!(work, Work::Prompt { reply: None, .. });
                if !steers {
                    self.runtime.queue.push_turn(work);
                } else if !schedule::enqueue_request(self, work) {
                    SessionFrontend::warn(self, "input queue full".into());
                }
            }
            Command::Cancel(None) => self.cancel_turn(),
            Command::Cancel(Some(receipt)) => {
                // A receipt that already settled has nothing left to cancel.
                let _ = schedule::withdraw(self, &receipt);
            }
            Command::Answer {
                request_id,
                approval,
            } => self.answer_approval(request_id, approval),
            Command::Change(change, reply) => {
                let _ = reply.send(apply_local(self, change));
            }
            Command::Info(reply) => {
                let _ = reply.send(self.info());
            }
            Command::Snapshot(reply) => {
                let _ = reply.send(crate::session_host::inspect::snapshot(self));
            }
            Command::Turn(turn, reply) => {
                let _ = reply.send(self.runtime.turn(turn));
            }
            Command::Turns(after, limit, reply) => {
                let _ = reply.send(self.runtime.turn_page(after, limit));
            }
            Command::Observe(reply) => {
                let _ = reply.send(self.runtime.observe());
            }
            Command::Ask(question, reply) => {
                crate::session_host::operations::ask(
                    self,
                    question,
                    Box::new(move |result| {
                        let _ = reply.send(result);
                    }),
                );
            }
            Command::List(query, reply) => {
                let _ = reply.send(
                    self.core
                        .sessions
                        .list_page(query)
                        .map_err(|e| e.to_string()),
                );
            }
            Command::History(reply) => {
                let _ = reply.send(self.history());
            }
            Command::Attach(events) => {
                self.events = events;
                for handle in self.core.confirms.handles() {
                    if let Some(entry) = self.core.confirms.get(handle) {
                        self.emit(SessionEvent::Approval(entry.req.clone()));
                    }
                }
            }
        }
    }

    fn emit(&self, event: SessionEvent) {
        let _ = self.events.send(event);
    }

    fn report(&self, event: EngineEvent) {
        self.emit(SessionEvent::Output(event));
    }

    fn notice(&self, kind: MessageKind, body: String) {
        self.emit(SessionEvent::Notice { kind, body });
    }

    /// Reports why the turn failed, as the engine reports its own failures.
    fn fail(&self, message: String) {
        self.emit(SessionEvent::Output(
            TurnEvent::TurnError {
                message,
                kind: None,
                retry_at_ms: None,
            }
            .into(),
        ));
    }

    fn info(&self) -> SessionInfo {
        SessionInfo {
            id: self.runtime.open.session().id.clone(),
            ephemeral: self.runtime.open.is_ephemeral(),
            cwd: self.core.env.cwd(),
            mode: self.core.config.mode.as_str().to_owned(),
            modes: self
                .lua
                .mode_names()
                .iter()
                .map(|mode| mode.as_str().to_owned())
                .collect(),
        }
    }

    fn apply_mode(&mut self, mode: protocol::AgentMode) {
        self.pending_mode = None;
        self.core.config.mode = mode;
        self.selection_changed();
    }

    /// The model-visible history.
    fn history(&self) -> Result<Vec<protocol::HistoryItem>, String> {
        let document = self.runtime.open.document();
        document.history_range(0..document.history_len())
    }

    fn rewind(&mut self, index: usize) -> Result<(), String> {
        if self.runtime.open.is_read_only() {
            return Err(self.runtime.open.read_only_reason());
        }
        let document = self.runtime.open.document();
        if index >= document.history_len()
            || document
                .history_range(index..index + 1)?
                .first()
                .and_then(smelt_session::history::rewind_label)
                .is_none()
        {
            return Err(format!("no user prompt at history index {index}"));
        }
        let count = document.history().user_turn_count_before(index)?;
        let mode = document.mode_at_history_boundary(index)?;
        let keep = self.runtime.keep_checkpoint_at(index);
        // All fallible reads precede destructive work.
        self.cancel_native_work();
        self.core.jobs.dismiss_awaited_after(index);
        self.core.jobs.set_position(index);
        self.core.session_control.reset();
        self.runtime.rewind(
            index,
            count,
            keep,
            self.core.config.context_token_identity(),
        );
        self.runtime.turns.invalidate_callbacks();
        self.apply_mode(mode);
        self.save();
        Ok(())
    }

    fn cancel_native_work(&mut self) {
        requests::cancel(self);
        self.lua_commands.clear();
        self.lua.cancel_session_tasks();
        if self.core.native_session.take().is_some() {
            self.core.engine.send(UiCommand::EndNativeSession);
        }
    }

    fn stop_work(&mut self) {
        self.cancel_native_work();
        self.core.jobs.clear();
    }

    /// Closes the stored session and continues `open` instead.
    async fn open(&mut self, open: Open) -> Result<SessionInfo, String> {
        let persistence = if self.runtime.open.is_ephemeral() {
            SessionPersistence::ephemeral().map_err(|error| error.to_string())?
        } else {
            SessionPersistence::Persistent
        };
        let mut candidate = self.core.prepare_session(NoRecords::default(), persistence);
        let resume = matches!(open, Open::Resume(_));
        match open {
            Open::New => {}
            Open::Resume(id) => {
                if id == self.runtime.open.session().id {
                    return Ok(self.info());
                }
                self.load(&mut candidate, &id)?;
            }
            Open::Fork => {
                // Keep ownership of the source until the copy is ready.
                let deadline = tokio::time::Instant::now() + SAVE_TIMEOUT;
                self.submit_save(deadline).await?;
                let (done, forked) = tokio::sync::oneshot::channel();
                self.runtime.open.fork(
                    self.core.env.pid(),
                    self.metadata(),
                    ForkAddition::default(),
                    move |result| {
                        let _ = done.send(result);
                    },
                )?;
                let id = tokio::time::timeout_at(deadline, forked)
                    .await
                    .map_err(|_| "session fork timed out")?
                    .map_err(|_| "session writer stopped before the fork was saved")??;
                self.load(&mut candidate, &id)?;
            }
        }
        self.close().await?;
        self.stop_work();
        self.core.session_control.reset();
        let projects =
            smelt_core::projects::SavedProjects::find(&candidate.document().session().projects);
        if let Some(warning) = projects.warning() {
            self.warn(warning);
        }
        self.core.reset_session_access(projects);
        self.core
            .permissions
            .set_artifacts(candidate.artifacts_root());
        self.core
            .jobs
            .set_position(candidate.document().history_len());
        self.runtime.replace(candidate);
        if resume {
            let selections = self.core.session_selections(self.runtime.open.session());
            if let Some(key) = selections.model {
                match self.core.resolve_model(&key) {
                    Ok(model) => self.core.select_model(model, selections.model_source),
                    Err(error) => self.warn(format!("cannot restore session model: {error}")),
                }
            }
            if let Some(effort) = selections.reasoning_effort {
                self.core.config.reasoning_effort = self.core.config.restored_reasoning(effort);
            }
            self.core.publish_selection_signals();
        }
        Ok(self.info())
    }

    fn load(&self, candidate: &mut OpenSession<NoRecords>, id: &str) -> Result<(), String> {
        let failed =
            |error: &dyn std::fmt::Display| format!("failed to load session {id}: {error}");
        // Claim the writer before reading history. Otherwise a competing
        // writer could commit and close between the snapshot and our claim.
        let sessions = candidate.sessions();
        let address = sessions.resolve(id).map_err(|error| failed(&error))?;
        let writer = (!candidate.is_ephemeral())
            .then(|| address.store.writer(&address.session_id))
            .transpose()
            .map_err(|error| failed(&error))?;
        let resume = sessions
            .load_resume(&address.session_id, 0, 0)
            .map_err(|error| failed(&error))?;
        let history = resume.history();
        candidate.install_loaded(resume.session);
        let document = candidate.document_mut();
        *document.records_mut() = NoRecords::stored(resume.head.transcript_record_count.as_usize());
        document.install_stored_history(history, resume.head);
        candidate
            .claim_writer_access(writer)
            .map_err(|cause| failed(&cause.message))
    }

    fn metadata(&self) -> smelt_session::RuntimeSessionMetadata {
        self.core.config.session_metadata(
            self.runtime.open.session(),
            protocol::clock::unix_time_ms(self.core.clock.as_ref()),
        )
    }

    /// Saves what changed. A failure leaves the changes for the final save.
    fn save(&mut self) {
        let metadata = self.metadata();
        self.report_persistence();
        if let Err(error) = self.runtime.open.save(metadata) {
            SessionFrontend::warn(self, format!("session save failed: {error}"));
        }
    }

    /// Tells the client what went wrong in the session writer since the last report.
    fn report_persistence(&mut self) {
        let Some(report) = self.runtime.open.drain_report() else {
            return;
        };
        if let Some(Err(cause)) = report.startup {
            SessionFrontend::warn(self, format!("session not saved: {}", cause.message));
        }
        if let Some(cause) = report.failure {
            SessionFrontend::warn(self, format!("session save failed: {}", cause.message));
        }
        if let Some(warning) = report.audit_warning {
            SessionFrontend::warn(self, warning);
        }
    }

    /// Saves what is left and waits until it is durable, then releases the
    /// stored session. Returns why changes were lost, if they were.
    async fn close(&mut self) -> Result<(), String> {
        if self.runtime.open.is_ephemeral() {
            return Ok(());
        }
        let deadline = tokio::time::Instant::now() + SAVE_TIMEOUT;
        self.submit_save(deadline).await?;
        self.runtime.open.close_until(deadline.into_std())
    }

    async fn submit_save(&mut self, deadline: tokio::time::Instant) -> Result<(), String> {
        loop {
            let metadata = self.metadata();
            if let Some(report) = self.runtime.open.drain_report() {
                if let Some(Err(cause)) = report.startup {
                    return Err(cause.message);
                }
            }
            match self.runtime.open.save(metadata)? {
                SaveStatus::DeferredStartup => {
                    let wake = self.runtime.open.persistence_wake();
                    if tokio::time::timeout_at(deadline, wake.notified())
                        .await
                        .is_err()
                    {
                        return Err("the session writer did not open in time".into());
                    }
                }
                SaveStatus::SkippedReadOnly => return Err(self.runtime.open.read_only_reason()),
                SaveStatus::Unchanged | SaveStatus::DurableEphemeral | SaveStatus::Submitted => {
                    break
                }
            }
        }
        Ok(())
    }

    fn project_context(&self) -> protocol::AgentProjectContext {
        crate::session_host::prompt::project_context(&self.core, &self.lua, self.tool_visibility())
    }

    fn selection_changed(&mut self) {
        self.core.config.revision = self.core.config.revision.wrapping_add(1);
        self.core.publish_selection_signals();
        let update = self.metadata().into_mutation();
        self.runtime.open.document_mut().apply_metadata(update);
    }

    /// Run due timers, commands, tasks and signals. Return whether another pass is due.
    fn drive_lua(&mut self) -> bool {
        let lua = self.lua.execution();
        let now = self.core.clock.instant_now();
        let due = self.core.timers.drain_due(&lua.lua);
        let command = self.lua_commands.pop_front();
        let busy = self.runtime.turns.active_id().is_some();
        let outputs = self.lend(|| {
            for timer in due {
                if let Err(error) = timer.call::<()>(()) {
                    lua.record_error(format!("timer: {error}"));
                }
            }
            if let Some(command) = command {
                lua.run_deferred_command(command, busy);
            }
            lua.pump_task_events();
            lua.drive_tasks(now)
        });
        crate::session_host::tools::apply_task_outputs(self, outputs);
        self.scope(|| lua.drain_signals()) || !self.lua_commands.is_empty()
    }

    /// Only plugin requests with live callbacks belong on primary output.
    fn dispatch_plugin_ask(&mut self, event: &EngineEvent) -> bool {
        let lua = self.lua.execution();
        match self.lend(|| smelt_core::lua::ask::dispatch_callbacks(lua.shared(), &lua.lua, event))
        {
            Ok(handled) => handled,
            Err(error) => {
                self.lend(|| lua.record_error(format!("smelt.engine.ask: {error}")));
                true
            }
        }
    }

    fn next_lua_wakeup(&self) -> Option<std::time::Instant> {
        self.lua
            .next_task_wakeup(self.core.clock.instant_now())
            .into_iter()
            .chain(self.core.timers.next_deadline())
            .min()
    }

    /// Settles a call waiting for approval: by the policy when it now
    /// decides, else by the client.
    fn request_approval(&mut self, request: ApprovalRequest) {
        use crate::session_host::permissions;
        let mode = self.core.config.mode.clone();
        let (decision, target) = permissions::recheck(self, mode, &request);
        let (approved, message) = match decision {
            protocol::Decision::Allow => (true, None),
            protocol::Decision::Deny => (false, None),
            protocol::Decision::Error(error) => (false, Some(error)),
            protocol::Decision::Ask => {
                self.core
                    .confirms
                    .register(request.clone(), target.and_then(|target| target.scope));
                self.emit(SessionEvent::Approval(request));
                return;
            }
        };
        permissions::answer(&self.core, request.request_id, approved, message);
    }

    fn answer_approval(&mut self, request_id: u64, approval: Approval) {
        if let Some(entry) = self.core.confirms.take_request(request_id) {
            crate::session_host::permissions::resolve(
                &mut self.core,
                &entry,
                approval.choice,
                approval.message,
            );
        }
    }

    fn handle_control_event(&mut self, ev: &EngineEvent) -> Route {
        match ev {
            EngineEvent::NativeSessionState {
                session_id, active, ..
            } => {
                if *session_id != self.runtime.open.session().id {
                    return Route::Internal;
                }
                self.core.native_session = active.then(|| session_id.clone());
                Route::Report
            }
            EngineEvent::RequestPermission {
                request_id,
                invocation_id,
                call_id,
                tool_name,
                provider,
                args,
                summary,
                access,
                native,
                ..
            } => {
                self.request_approval(ApprovalRequest {
                    invocation_id: *invocation_id,
                    provider: provider.clone(),
                    native: native.clone(),
                    request_id: *request_id,
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    args: args.clone(),
                    summary: summary.clone(),
                    access: *access,
                });
                Route::Internal
            }
            _ => crate::session_host::events::apply(self, ev),
        }
    }

    /// The context window of the active model, asked of its provider.
    fn discover_context_window(&self) -> impl Future<Output = Option<u32>> + use<> {
        let target = self.core.config.active_model().cloned();
        async move {
            let target = target?;
            let client = smelt_llm::http_client_builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .ok()?;
            let provider = smelt_llm::Provider::new(
                target.api_base,
                std::env::var(&target.api_key_env).unwrap_or_default(),
                &target.provider_type,
                client,
            )
            .with_model_config(target.config);
            engine::fetch_context_window(&provider, &target.model_name)
                .await
                .ok()
                .flatten()
        }
    }

    /// Waits for `work` before the engine has the turn. Input steering the turn
    /// stays queued until then; only a cancellation acts earlier.
    async fn preparing<T>(&mut self, work: impl Future<Output = T>) -> Result<T, TurnEnd> {
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                activity = self.next_activity(true) => match activity {
                    Activity::Ready if !self.runtime.turns.is_cancelled() => {}
                    Activity::Ready | Activity::Detached => return Err(TurnEnd::Cancelled),
                    Activity::End(end) => return Err(end),
                },
                result = &mut work => return Ok(result),
            }
        }
    }

    /// Runs the turn `prompt` starts.
    async fn send(
        &mut self,
        prompt: Prompt,
        reply: Option<smelt_core::host::TurnReply>,
    ) -> TurnEnd {
        if let Some(reply) = &reply {
            reply.preparing();
        }
        self.runtime.turns.prepare();
        if !self.mcp_ready {
            if let Some(manager) = self.core.mcp.clone() {
                let ready = manager.wait_until_ready(smelt_mcp::STARTUP_DISCOVERY_WAIT);
                let readiness = match self.preparing(ready).await {
                    Ok(readiness) => readiness,
                    Err(end) => return end,
                };
                if let Some(warning) = manager.unavailable_warning(readiness) {
                    SessionFrontend::warn(self, warning);
                }
            }
            self.mcp_ready = true;
        }
        if self.commands.is_closed() {
            return TurnEnd::Cancelled;
        }
        let turn_id = self.runtime.turns.next_id();
        self.runtime.turns.set_active(Some(turn_id));
        if let Err(error) = self.core.session_control.initialize() {
            SessionFrontend::warn(self, format!("session completion unavailable: {error}"));
        }
        let session_id = self.runtime.open.session().id.clone();
        crate::session_host::turn::announce_start(&mut self.core);
        self.drive_lua();

        let started = std::time::Instant::now();
        let end = match self.start_turn(turn_id, prompt, reply).await {
            Ok(claude_code) => {
                schedule::steer(self);
                let end = self.drive_turn(claude_code).await;
                turn::record_end(
                    self,
                    protocol::TurnMeta {
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        avg_tps: None,
                        display_tps: None,
                        interrupted: end == TurnEnd::Cancelled,
                    },
                );
                end
            }
            Err(end) => end,
        };
        turn::announce_end(self, end);
        self.drive_lua();

        requests::cancel(self);
        turn::finish(self, end);
        if let Some(mode) = self.pending_mode.take() {
            self.apply_mode(mode);
        }
        // Answers that arrive after the turn settle nothing.
        for handle in self.core.confirms.handles() {
            self.core.confirms.take(handle);
        }
        self.lua.cancel_turn_tasks();
        self.lua.cancel_native_session_tasks();
        if let Err(error) = self.core.agents.flush(&session_id).await {
            SessionFrontend::warn(self, format!("agent archive flush failed: {error}"));
        }
        self.save();
        end
    }

    /// Sends the turn to the engine; returns whether Claude Code runs it.
    async fn start_turn(
        &mut self,
        turn_id: u64,
        prompt: Prompt,
        mut reply: Option<smelt_core::host::TurnReply>,
    ) -> Result<bool, TurnEnd> {
        let mut reject = |session: &Self, error: String| {
            if let Some(reply) = reply.take() {
                reply.finish(Err(error.clone().into()));
            }
            session.fail(error);
            TurnEnd::NotStarted
        };
        let cwd = self.core.env.cwd();
        if !cwd.is_dir() {
            let directory = self.core.projects.unavailable_directory(cwd);
            let hint = directory
                .replacement
                .as_ref()
                .map(|path| format!("; run smelt in {}", path.display()))
                .unwrap_or_default();
            return Err(reject(self, format!("{directory}{hint}")));
        }
        let cwd_note = protocol::HistoryAppend::set_context(
            protocol::HistoryItem::note(protocol::HistoryNote::context(
                crate::context_notes::workspace_note(&cwd, &self.core),
            )),
            protocol::DEFAULT_CONTEXT_NOTE_NAME,
        );
        let protocol::AgentProjectContext {
            system_prompt,
            tools,
            ..
        } = self.project_context();
        let model_target = smelt_core::credentials::model_target(&mut self.core.config)
            .map_err(|error| reject(self, error))?;
        let claude_code = smelt_llm::BackendKind::is_claude_code(&model_target.provider_type);
        let identity = self.core.config.context_token_identity();
        self.runtime
            .open
            .document_mut()
            .apply_history_append(&cwd_note, identity)
            .map_err(|error| reject(self, error))?;
        let (content, expand, note) = match prompt {
            Prompt::Typed(text) => {
                let expand = !smelt_core::file_ref::parse_at_file_refs(&text).is_empty();
                (Content::text(text), expand, None)
            }
            Prompt::Content(content) => (content, false, None),
            Prompt::Note(note) => (Content::text(""), false, Some(note)),
        };
        let mut input = crate::session_host::input::RequestInput::new(
            content,
            self.runtime.open.document().model_history_read(),
            &model_target.provider_type,
        );
        if expand {
            input.expand_files(
                self.core.workspace.clone(),
                cwd.to_string_lossy().into_owned(),
            );
        }
        let prepared = if input.needs_io() {
            let revision = self.runtime.open.document().revision();
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio::task::spawn_blocking(move || {
                let result = input.prepare(|| tx.is_closed());
                let _ = tx.send(result);
            });
            let result = self.preparing(rx).await?;
            if revision != self.runtime.open.document().revision() {
                return Err(reject(
                    self,
                    "session changed during request preparation".into(),
                ));
            }
            result.map_err(|error| reject(self, error.to_string()))?
        } else {
            input.prepare(|| false)
        }
        .map_err(|error| reject(self, error))?;
        if self.commands.is_closed() {
            return Err(TurnEnd::Cancelled);
        }
        let crate::session_host::input::PreparedRequestInput {
            history,
            content,
            observations,
        } = prepared;
        let request = crate::session_host::turn::TurnRequest {
            turn_id,
            reply,
            input: match note {
                Some(note) => protocol::StartTurnInput::Note { note },
                None => protocol::StartTurnInput::user(content),
            },
            mode: self.core.config.mode.clone(),
            model_target,
            request_config: self.core.config.request_runtime_config(),
            reasoning_effort: self.core.config.reasoning_effort.clone(),
            fast_mode: self.core.config.fast_mode_supported() && self.fast_mode(),
            system_prompt,
            tools,
            history,
        };
        crate::session_host::turn::start(self, request).map_err(|error| {
            self.fail(error.into());
            TurnEnd::NotStarted
        })?;
        for (path, state) in observations {
            self.core.files.set(&path, state);
        }
        Ok(claude_code)
    }

    /// Applies a history change of the running turn, and saves it. Fails
    /// the turn when the change does not apply.
    fn apply_history(&mut self, delta: &protocol::HistoryDelta) -> Result<(), String> {
        let identity = self.core.config.context_token_identity();
        if let Err(error) = self.runtime.open.document_mut().replace_history_from(
            delta.first_index,
            delta.items.clone(),
            identity,
        ) {
            TurnControl::Cancel.apply(self);
            return Err(format!("history update failed: {error}"));
        }
        self.core
            .jobs
            .set_position(self.runtime.open.document().history_len());
        self.save();
        Ok(())
    }

    async fn drive_turn(&mut self, claude_code: bool) -> TurnEnd {
        let context_discovery = self.discover_context_window();
        tokio::pin!(context_discovery);
        // The context window bounds compaction, which Claude Code does itself.
        let mut discovering_context = !claude_code
            && self.core.config.context_window.is_none()
            && !self.lua.shared().hooks.prepare_request.is_empty();
        let mut attached = true;
        loop {
            tokio::select! {
                window = &mut context_discovery, if discovering_context => {
                    discovering_context = false;
                    if let Some(window) = window {
                        self.core.config.context_window = Some(window);
                    }
                }
                activity = self.next_activity(attached) => match activity {
                    Activity::Ready => {}
                    Activity::Detached => {
                        attached = false;
                        TurnControl::Cancel.apply(self);
                    }
                    Activity::End(end) => return end,
                }
            }
        }
    }

    /// Native agents and Lua can keep working between prompts. Pump their
    /// output in the same order whether or not a turn is running.
    async fn next_activity(&mut self, attached: bool) -> Activity {
        let persistence = self.runtime.open.persistence_wake();
        let mut status_changed = true;
        loop {
            let wakeup = if self.drive_lua() {
                Some(self.core.clock.instant_now())
            } else {
                self.next_lua_wakeup()
            };
            // Lua can submit a prompt while the idle loop is driving tasks.
            if !self.serving && self.runtime.queue.has_waiting() {
                return Activity::Ready;
            }
            if status_changed {
                if let Err(error) = self.publish_status() {
                    eprintln!("{error}");
                }
            }
            status_changed = true;
            let output = tokio::select! {
                call = crate::control::Endpoint::receive(&mut self.runtime.control), if attached => {
                    call.serve(self).await;
                    return Activity::Ready;
                }
                command = self.commands.recv(), if attached => {
                    let Some(command) = command else {
                        return Activity::Detached;
                    };
                    self.accept(command);
                    return Activity::Ready;
                }
                output = self.core.engine.recv_output(), if !self.engine_closed => match output {
                    Some(output) => output,
                    None => {
                        self.engine_closed = true;
                        self.runtime.questions_disconnected();
                        if self.runtime.turns.active_id().is_none() { continue; }
                        self.fail("engine disconnected before the turn completed".into());
                        return Activity::End(TurnEnd::Errored { kind: None, retry_at_ms: None });
                    }
                },
                _ = wait_for_lua_wakeup(&mut self.lua_wakeup_rx, wakeup) => continue,
                _ = persistence.notified() => {
                    self.report_persistence();
                    continue;
                }
            };
            let ev = match output {
                engine::EngineOutput::Event(ev) => ev,
                engine::EngineOutput::HostCall(call) => {
                    requests::dispatch(self, call);
                    continue;
                }
            };
            if matches!(
                ev,
                EngineEvent::EngineAskResponse { .. }
                    | EngineEvent::EngineAskDelta { .. }
                    | EngineEvent::EngineAskDraftRejected { .. }
            ) {
                if !self.runtime.answer_question(&ev) && self.dispatch_plugin_ask(&ev) {
                    self.report(ev);
                }
                continue;
            }

            use crate::session_host::dispatch::{advance, Origin, Progress};
            let (mut ev, origin) = match ev {
                EngineEvent::NativeSessionEvent {
                    session_id: event_session,
                    event,
                } if event_session == self.runtime.open.session().id
                    && self.core.native_session.as_ref() == Some(&event_session) =>
                {
                    (*event, Origin::NativeSession)
                }
                EngineEvent::NativeSessionEvent { .. } => continue,
                event => (event, Origin::Turn),
            };
            let handled = if origin == Origin::NativeSession {
                smelt_core::lua::with_task_scope(smelt_core::lua::TaskScope::NativeSession, || {
                    self.handle_control_event(&ev)
                })
            } else {
                self.handle_control_event(&ev)
            };
            match handled {
                Route::Internal => continue,
                Route::Report => {
                    self.report(ev);
                    continue;
                }
                Route::Turn => {}
            }

            let end = match advance(self, origin, &mut ev, |host, change, delta| {
                host.apply_history(delta)?;
                if let crate::session_host::dispatch::HistoryChange::Steered(ids) = change {
                    host.runtime.queue.steered(ids);
                }
                Ok::<_, String>(())
            }) {
                Ok(Progress::Consumed) => continue,
                Ok(Progress::End(end)) => Some(end),
                Ok(Progress::Present) => {
                    // Presentation-only events include every streamed token.
                    status_changed = false;
                    if let EngineEvent::NativeModeChanged { mode, .. } = &ev {
                        self.apply_mode(mode.clone());
                    }
                    None
                }
                Ok(Progress::ContextUpdated | Progress::History { .. }) => None,
                Err(message) => {
                    self.fail(message);
                    Some(TurnEnd::Errored {
                        kind: None,
                        retry_at_ms: None,
                    })
                }
            };
            self.report(ev);
            if let Some(end) = end {
                return Activity::End(end);
            }
        }
    }
}

async fn forward(mut pipe: ProcessOutput, mut sink: handle::ShellWriter) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    tokio::io::copy(&mut pipe, &mut sink).await?;
    sink.flush().await
}

async fn wait_for_lua_wakeup(
    rx: &mut mpsc::UnboundedReceiver<smelt_core::lua::Wakeup>,
    wakeup: Option<std::time::Instant>,
) {
    match wakeup {
        Some(at) => {
            tokio::select! {
                _ = rx.recv() => {}
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(at)) => {}
            }
        }
        None => {
            let _ = rx.recv().await;
        }
    }
}
