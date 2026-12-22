//! One agent session: its `Core`, Lua runtime and stored session, and the
//! turns it runs with them.
//!
//! [`Session::run`] serves the session until it closes. A client - the
//! headless printer, an ACP editor - reaches it through a [`SessionHandle`]
//! and hears from it through [`SessionEvents`]. The session decides policy
//! and persists; a client renders and answers the questions it is asked.

mod handle;
mod output;
pub use output::SessionOutput;
#[cfg(test)]
pub(crate) mod tests;

use std::collections::VecDeque;
use std::future::Future;

use protocol::{Content, EngineEvent, TurnEvent, UiCommand};
use tokio::sync::mpsc;

use handle::Command;
pub use handle::{
    Approval, ApprovalChoice, ApprovalRequest, Open, Prompt, SessionEvent, SessionEvents,
    SessionHandle, SessionInfo, TurnEnd,
};

use crate::session_host::events::Route;
use crate::session_host::requests;
use crate::session_host::turn;
pub use crate::session_host::turn::TurnControl;
use crate::session_host::{SessionFrontend, SessionRuntime};
use smelt_core::host::{ContextWork, EngineState, LuaSession, SessionStatus};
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
    runtime: SessionRuntime<NoRecords>,
    lua: smelt_core::lua::LuaRuntime,
    lua_wakeup_rx: mpsc::UnboundedReceiver<smelt_core::lua::Wakeup>,
    pending_mode: Option<protocol::AgentMode>,
    commands: mpsc::UnboundedReceiver<Command>,
    /// To the attached client.
    events: mpsc::UnboundedSender<SessionEvent>,
    /// Commands that wait for the running turn to end.
    deferred: VecDeque<Command>,
    /// MCP servers had their startup limit to list tools.
    mcp_ready: bool,
    engine_closed: bool,
}

enum Activity {
    Command(Command),
    Detached,
    End(TurnEnd),
}

impl SessionFrontend for Session {
    type Records = NoRecords;

    fn core(&mut self) -> &mut Core {
        &mut self.core
    }

    fn runtime(&self) -> &SessionRuntime<NoRecords> {
        &self.runtime
    }

    fn runtime_mut(&mut self) -> &mut SessionRuntime<NoRecords> {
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
    fn session_id(&self) -> String {
        self.runtime.open.session().id.clone()
    }

    fn status(&self) -> SessionStatus {
        SessionStatus::read(&self.core, self.runtime.open.session())
    }

    fn model_messages(&self) -> Result<Vec<protocol::Message>, String> {
        self.runtime.open.document().model_messages()
    }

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

    fn engine_state(&self) -> EngineState {
        self.runtime
            .turns
            .engine_state(self.runtime.turns.active_id().is_some(), None)
    }

    fn turn_epoch(&self) -> String {
        self.runtime.turns.epoch()
    }

    fn ask(&mut self, system: Option<String>, request: AskRequest) -> Result<(), String> {
        crate::session_host::ask::send(self, system, request)
    }

    fn begin_context_recalculation(&mut self, _label: String) -> Box<dyn ContextWork> {
        Box::new(UnshownWork(std::cell::Cell::new(true)))
    }

    fn set_compaction_preview(&mut self, _summary: Option<String>) {}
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
        let (commands_tx, commands) = mpsc::unbounded_channel();
        let (events, events_rx) = mpsc::unbounded_channel();
        let stored = core.open_session(NoRecords::default(), persistence);
        let session = Self {
            core,
            runtime: SessionRuntime::new(stored),
            lua,
            lua_wakeup_rx,
            pending_mode: None,
            commands,
            events,
            deferred: VecDeque::new(),
            mcp_ready: false,
            engine_closed: false,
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
    pub async fn run(mut self) {
        let mut close = None;
        while let Some(command) = self.next_command().await {
            // A closed receiver can still yield buffered commands, as can the
            // deferred queue. Neither is work to start without a client.
            if self.commands.is_closed() {
                break;
            }
            match command {
                Command::Close(reply) => {
                    close = Some(reply);
                    break;
                }
                command => self.serve(command).await,
            }
        }
        self.stop_work();
        self.lua.retire();
        let closed = self.close().await;
        self.core.engine.shutdown().await;
        if let Some(reply) = close {
            let _ = reply.send(closed);
        }
    }

    /// The next command to serve, running Lua work while none arrives.
    async fn next_command(&mut self) -> Option<Command> {
        if let Some(command) = self.deferred.pop_front() {
            return Some(command);
        }
        self.wait_for_command().await
    }

    async fn wait_for_command(&mut self) -> Option<Command> {
        loop {
            match self.next_activity(false).await {
                Activity::Command(command) => return Some(command),
                Activity::Detached => return None,
                Activity::End(_) => continue,
            }
        }
    }

    async fn serve(&mut self, command: Command) {
        match command {
            Command::Send(prompt) => {
                let end = self.send(prompt).await;
                self.emit(SessionEvent::TurnEnded(end));
            }
            Command::Open(open, reply) => {
                let _ = reply.send(self.open(open).await);
            }
            Command::Rewind(index, reply) => {
                let _ = reply.send(self.rewind(index));
            }
            Command::Shell {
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
                        command = self.wait_for_command() => match command {
                            Some(command) => self.serve_now(command),
                            None => break,
                        }
                    }
                }
            }
            Command::Close(_) => unreachable!("run ends the session on close"),
            command => self.serve_now(command),
        }
    }

    /// Serves a command that does not wait for a running turn.
    fn serve_now(&mut self, command: Command) {
        match command {
            Command::Control(_) => {}
            Command::Answer {
                request_id,
                approval,
            } => self.answer_approval(request_id, approval),
            Command::SetMode(name, reply) => {
                let _ = reply.send(self.set_mode(&name));
            }
            Command::Info(reply) => {
                let _ = reply.send(self.info());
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
            command @ (Command::Send(_)
            | Command::Open(..)
            | Command::Rewind(..)
            | Command::Shell { .. }
            | Command::Close(_)) => self.deferred.push_back(command),
        }
    }

    fn emit(&self, event: SessionEvent) {
        let _ = self.events.send(event);
    }

    fn report(&self, event: EngineEvent) {
        if let Some(output) = SessionOutput::from_event(event) {
            self.emit(SessionEvent::Output(output));
        }
    }

    fn notice(&self, kind: MessageKind, body: String) {
        self.emit(SessionEvent::Notice { kind, body });
    }

    /// Reports why the turn failed, as the engine reports its own failures.
    fn fail(&self, message: String) {
        self.emit(SessionEvent::Output(SessionOutput::Turn(
            TurnEvent::TurnError {
                message,
                kind: None,
                retry_at_ms: None,
            },
        )));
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

    /// Switches to registered mode `name` from the next turn.
    fn set_mode(&mut self, name: &str) -> Result<(), String> {
        let mode = self
            .lua
            .mode_names()
            .into_iter()
            .find(|mode| mode.as_str() == name)
            .ok_or_else(|| format!("unknown mode `{name}`"))?;
        if self.runtime.turns.active_id().is_some() {
            self.pending_mode = Some(mode);
        } else {
            self.apply_mode(mode);
        }
        Ok(())
    }

    fn apply_mode(&mut self, mode: protocol::AgentMode) {
        self.core.config.revision = self.core.config.revision.wrapping_add(1);
        self.core
            .signals
            .set_dyn("mode", std::rc::Rc::new(mode.as_str().to_string()));
        self.core.config.mode = mode;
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
                .and_then(smelt_session::live::rewind_label)
                .is_none()
        {
            return Err(format!("no user prompt at history index {index}"));
        }
        let count = document.user_turn_count_before(index)?;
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
        self.core.reset_session_access();
        self.core
            .permissions
            .set_artifacts(candidate.artifacts_root());
        self.core
            .jobs
            .set_position(candidate.document().history_len());
        self.runtime.replace(candidate);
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
        let live = resume.live_history();
        candidate.install_loaded(resume.session);
        let document = candidate.document_mut();
        *document.records_mut() = NoRecords::stored(resume.head.transcript_record_count.as_usize());
        document.install_stored_history(Some(live), resume.head);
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

    fn fast_mode(&self) -> bool {
        self.runtime
            .open
            .session()
            .fast_mode
            .unwrap_or(self.core.config.settings.fast_mode)
    }

    /// Runs the Lua work that is due: task resumes and signal handlers.
    /// Returns whether signal handlers are left for another pass.
    fn drive_lua(&mut self) -> bool {
        let lua = self.lua.execution();
        let now = self.core.clock.instant_now();
        let outputs = self.lend(|| {
            lua.pump_task_events();
            lua.drive_tasks(now)
        });
        crate::session_host::tools::apply_task_outputs(self, outputs);
        crate::session_host::signals::drain(self)
    }

    /// Runs the callbacks of an auxiliary request event; returns whether it
    /// was one.
    fn dispatch_ask_event(&mut self, event: &EngineEvent) -> bool {
        if !matches!(
            event,
            EngineEvent::EngineAskResponse { .. }
                | EngineEvent::EngineAskDelta { .. }
                | EngineEvent::EngineAskDraftRejected { .. }
        ) {
            return false;
        }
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
        self.lua.next_task_wakeup(self.core.clock.instant_now())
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

    /// Controls received before submission belong to this turn. Only a
    /// cancellation can act before the engine accepts it.
    async fn preparing<T>(
        &mut self,
        work: impl Future<Output = T>,
        controls: &mut Vec<TurnControl>,
    ) -> Result<T, TurnEnd> {
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                activity = self.next_activity(false) => match activity {
                    Activity::Command(Command::Control(TurnControl::Cancel)) | Activity::Detached => return Err(TurnEnd::Cancelled),
                    Activity::Command(Command::Control(control)) => controls.push(control),
                    Activity::Command(command) => self.serve_now(command),
                    Activity::End(end) => return Err(end),
                },
                result = &mut work => return Ok(result),
            }
        }
    }

    /// Runs the turn `prompt` starts.
    async fn send(&mut self, prompt: Prompt) -> TurnEnd {
        let mut controls = Vec::new();
        if !self.mcp_ready {
            if let Some(manager) = self.core.mcp.clone() {
                let ready = manager.wait_until_ready(smelt_mcp::STARTUP_DISCOVERY_WAIT);
                let readiness = match self.preparing(ready, &mut controls).await {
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
        self.runtime.turns.prepare();
        let turn_id = self.runtime.turns.next_id();
        self.runtime.turns.set_active(Some(turn_id));
        if let Err(error) = self.core.session_control.initialize() {
            SessionFrontend::warn(self, format!("session completion unavailable: {error}"));
        }
        let session_id = self.runtime.open.session().id.clone();
        crate::session_host::turn::announce_start(&mut self.core);
        self.drive_lua();

        let started = std::time::Instant::now();
        let end = match self.start_turn(turn_id, prompt, &mut controls).await {
            Ok(claude_code) => {
                for control in controls {
                    control.apply(self);
                }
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
        turn::announce_end(self, end, false);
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

    fn not_started(&self, error: String) -> TurnEnd {
        self.fail(error);
        TurnEnd::NotStarted
    }

    /// Sends the turn to the engine; returns whether Claude Code runs it.
    async fn start_turn(
        &mut self,
        turn_id: u64,
        prompt: Prompt,
        controls: &mut Vec<TurnControl>,
    ) -> Result<bool, TurnEnd> {
        let cwd = self.core.env.cwd();
        if !cwd.is_dir() {
            let directory = self.core.projects.unavailable_directory(cwd);
            let hint = directory
                .replacement
                .as_ref()
                .map(|path| format!("; run smelt in {}", path.display()))
                .unwrap_or_default();
            return Err(self.not_started(format!("{directory}{hint}")));
        }
        let cwd_note = protocol::HistoryAppend::set_context(
            protocol::HistoryItem::note(protocol::HistoryNote::context(
                crate::context_notes::cwd_note(
                    &cwd,
                    std::path::Path::new(&self.core.config.settings.worktree_root),
                ),
            )),
            protocol::DEFAULT_CONTEXT_NOTE_NAME,
        );
        let protocol::AgentProjectContext {
            system_prompt,
            tools,
            ..
        } = self.project_context();
        let model_target = smelt_core::credentials::model_target(&mut self.core.config)
            .map_err(|error| self.not_started(error))?;
        let claude_code = smelt_llm::BackendKind::is_claude_code(&model_target.provider_type);
        let identity = self.core.config.context_token_identity();
        self.runtime
            .open
            .document_mut()
            .apply_history_append(&cwd_note, identity)
            .map_err(|error| self.not_started(error))?;
        let (content, expand) = match prompt {
            Prompt::Typed(text) => {
                let expand = !smelt_core::file_ref::parse_at_file_refs(&text).is_empty();
                (Content::text(text), expand)
            }
            Prompt::Content(content) => (content, false),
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
            let result = self.preparing(rx, controls).await?;
            if revision != self.runtime.open.document().revision() {
                return Err(self.not_started("session changed during request preparation".into()));
            }
            result.map_err(|error| self.not_started(error.to_string()))?
        } else {
            input.prepare(|| false)
        }
        .map_err(|error| self.not_started(error))?;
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
            input: protocol::StartTurnInput::user(content),
            mode: self.core.config.mode.clone(),
            model_target,
            request_config: self.core.config.request_runtime_config(),
            reasoning_effort: self.core.config.reasoning_effort.clone(),
            fast_mode: self.fast_mode(),
            system_prompt,
            tools,
            history,
        };
        crate::session_host::turn::start(self, request)
            .map_err(|_| self.not_started("engine stopped before accepting the request".into()))?;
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
        let mut clients_gone = false;
        loop {
            tokio::select! {
                window = &mut context_discovery, if discovering_context => {
                    discovering_context = false;
                    if let Some(window) = window {
                        self.core.config.context_window = Some(window);
                    }
                }
                activity = self.next_activity(clients_gone) => match activity {
                    Activity::Command(Command::Control(control)) => control.apply(self),
                    Activity::Command(command) => self.serve_now(command),
                    Activity::Detached => {
                        clients_gone = true;
                        TurnControl::Cancel.apply(self);
                    }
                    Activity::End(end) => return end,
                }
            }
        }
    }

    /// Native agents and Lua can keep working between prompts. Pump their
    /// output in the same order whether or not a turn is running.
    async fn next_activity(&mut self, clients_gone: bool) -> Activity {
        let persistence = self.runtime.open.persistence_wake();
        loop {
            let wakeup = if self.drive_lua() {
                Some(self.core.clock.instant_now())
            } else {
                self.next_lua_wakeup()
            };
            let output = tokio::select! {
                command = self.commands.recv(), if !clients_gone => {
                    return command.map_or(Activity::Detached, Activity::Command);
                }
                output = self.core.engine.recv_output(), if !self.engine_closed => match output {
                    Some(output) => output,
                    None => {
                        self.engine_closed = true;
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
            if self.dispatch_ask_event(&ev) {
                self.report(ev);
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

            let end = match advance(self, origin, &mut ev, |host, _, delta| {
                host.apply_history(delta)
            }) {
                Ok(Progress::Consumed) => continue,
                Ok(Progress::End(end)) => Some(end),
                Ok(Progress::Present) => {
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
