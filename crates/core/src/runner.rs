//! A session run without a terminal UI: `smelt --headless` and `smelt acp`.
//!
//! [`Runner`] owns what a conversation needs - `Core`, the Lua generation,
//! the open session - and runs turns on it. A [`Client`] is who the run
//! reports to and takes input from: stdout for a headless run, an ACP client
//! over JSON-RPC.

use std::future::Future;
use std::sync::Arc;

use protocol::{Content, EngineEvent, UiCommand};

use crate::host::{ContextWork, EngineState, LuaSession, SessionStatus};
use crate::lua::ask::{AskContext, AskRequest};
use crate::messages::MessageKind;
use crate::runtime::Core;
use crate::session::document::{TurnStateMutation, UsageMutation};
use crate::session::writer::ClosePolicy;
use crate::session::{NoRecords, OpenSession, SaveStatus, SessionPersistence};
use crate::session_host::requests::{self, RequestHooks, TurnRun};
use crate::session_host::SessionFrontend;

/// How long closing waits for the session to be saved.
const SAVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Who a run reports to and takes input from.
pub trait Client {
    /// Every engine event, as the engine sent it.
    fn engine_event(&mut self, _event: &EngineEvent) {}

    /// An event of the running turn the session did not consume, such as
    /// text, reasoning, tool progress, usage and the turn's end. The session
    /// applies history and usage after.
    fn event(&mut self, event: &EngineEvent);

    /// A call the policy leaves to the user. Answer now, or later with
    /// [`ClientInput::Approval`].
    fn ask_approval(&mut self, prompt: &ApprovalPrompt<'_>) -> Option<Approval>;

    /// A notice Lua raised; the message log already holds it.
    fn notice(&mut self, kind: MessageKind, body: &str);

    /// Something went wrong that does not end the turn.
    fn warn(&mut self, message: &str);

    /// Why the turn failed.
    fn turn_error(&mut self, message: &str);

    /// The next input while a turn runs. Cancel safe.
    fn input(&mut self) -> impl Future<Output = ClientInput>;
}

/// A call waiting for the user's approval.
pub struct ApprovalPrompt<'a> {
    pub request_id: u64,
    pub call_id: &'a str,
    pub tool_name: &'a str,
    pub args: &'a std::collections::HashMap<String, serde_json::Value>,
    pub summary: &'a protocol::StyledLines,
    pub access: protocol::Access,
}

pub struct Approval {
    pub approved: bool,
    /// Let the tool run at this access without asking for the rest of the
    /// session.
    pub for_session: bool,
    /// Why, for the model.
    pub message: Option<String>,
}

pub enum ClientInput {
    Cancel,
    Approval { request_id: u64, approval: Approval },
}

/// How a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEnd {
    Completed,
    Interrupted,
    /// The turn could not start.
    NotStarted,
    Failed,
}

/// What a running turn reports for the session's turn state.
#[derive(Default)]
struct TurnRecord {
    meta: Option<protocol::TurnMeta>,
    context_tokens_updated: bool,
}

pub struct Runner<C> {
    pub core: Core,
    pub(crate) session: OpenSession<NoRecords>,
    pub(crate) client: C,
    prompt_inputs: crate::prompt_inputs::PromptInputs,
    pub(crate) lua: crate::lua::LuaRuntime,
    lua_wakeup_rx: tokio::sync::mpsc::UnboundedReceiver<()>,
    active_turn: Option<u64>,
    request_hooks: RequestHooks,
    /// Calls the client was asked about: request id to tool and access.
    asked: std::collections::HashMap<u64, (String, protocol::Access)>,
}

impl<C: Client> SessionFrontend for Runner<C> {
    type Records = NoRecords;

    fn core(&mut self) -> &mut Core {
        &mut self.core
    }

    fn open_session(&self) -> &OpenSession<NoRecords> {
        &self.session
    }

    fn open_session_mut(&mut self) -> &mut OpenSession<NoRecords> {
        &mut self.session
    }

    fn lua(&self) -> crate::lua::runtime::LuaExecution {
        self.lua.execution()
    }

    fn scope<R>(&mut self, body: impl FnOnce() -> R) -> R {
        crate::host::scope_host(self, body)
    }

    fn tool_visibility(&self) -> crate::lua::ToolVisibility {
        crate::lua::ToolVisibility::Headless
    }

    fn active_run(&self) -> Option<TurnRun> {
        self.active_turn.map(|turn_id| TurnRun {
            turn_id,
            cancel_generation: 0,
        })
    }

    fn request_hooks(&mut self) -> &mut RequestHooks {
        &mut self.request_hooks
    }

    fn task_failed(&mut self, message: String) {
        self.client.warn(&message);
    }

    fn warn(&mut self, message: String) {
        self.client.warn(&message);
    }
}

impl<C: Client> crate::host::LuaHost for Runner<C> {
    fn with_core(&mut self, callback: &mut dyn FnMut(&mut Core)) {
        callback(&mut self.core);
    }

    fn with_session(&mut self, callback: &mut dyn FnMut(&mut dyn LuaSession)) -> bool {
        callback(self);
        true
    }

    fn show_notice(&mut self, kind: MessageKind, body: &str) {
        self.client.notice(kind, body);
    }
}

/// Context work nothing shows: a run without a UI has no work indicator.
struct UnshownWork(std::cell::Cell<bool>);

impl ContextWork for UnshownWork {
    fn alive(&self) -> bool {
        self.0.get()
    }

    fn remove(&self) -> bool {
        self.0.replace(false)
    }
}

impl<C: Client> LuaSession for Runner<C> {
    fn session_id(&self) -> String {
        self.session.session().id.clone()
    }

    fn status(&self) -> SessionStatus {
        SessionStatus::read(&self.core, self.session.session())
    }

    fn model_messages(&self) -> Result<Vec<protocol::Message>, String> {
        self.session.document().model_messages()
    }

    fn install_checkpoint(
        &mut self,
        kind: String,
        summary: String,
        first_live_message_index: usize,
        tokens_before: Option<u32>,
    ) -> bool {
        match self.session.document_mut().install_context_checkpoint(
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
                self.client
                    .warn(&format!("failed to install checkpoint: {error}"));
                false
            }
        }
    }

    fn engine_state(&self) -> EngineState {
        EngineState {
            turn_active: self.active_turn.is_some(),
            ..EngineState::default()
        }
    }

    fn turn_epoch(&self) -> String {
        let turn = self
            .active_turn
            .map_or_else(String::new, |id| id.to_string());
        format!("{turn}/0")
    }

    fn ask(&mut self, system: Option<String>, mut request: AskRequest) -> Result<(), String> {
        let session_id = self.session.session().id.clone();
        let context = match system {
            Some(system) => AskContext::standalone(system, session_id),
            None => {
                request.inherit_history(
                    self.session.document().model_history_read(),
                    self.session.artifact_dir(),
                )?;
                let project = self.project_context();
                AskContext {
                    system: project.system_prompt,
                    tools: project
                        .tools
                        .into_iter()
                        .filter(|tool| self.tool_visibility().includes(tool.headless))
                        .collect(),
                    mode: self.core.config.mode.clone(),
                    reasoning_effort: self.core.config.reasoning_effort.clone(),
                    fast_mode: self.fast_mode(),
                    session_id,
                }
            }
        };
        crate::lua::ask::send(&mut self.core, context, request)
    }

    fn begin_context_recalculation(&mut self, _label: String) -> Box<dyn ContextWork> {
        Box::new(UnshownWork(std::cell::Cell::new(true)))
    }

    fn set_compaction_preview(&mut self, _summary: Option<String>) {}
}

impl<C: Client> Runner<C> {
    pub fn new(
        core: Core,
        client: C,
        prompt_inputs: crate::prompt_inputs::PromptInputs,
        lua: crate::lua::LuaRuntime,
        persistence: SessionPersistence,
    ) -> Self {
        let (tx, lua_wakeup_rx) = tokio::sync::mpsc::unbounded_channel();
        lua.set_wakeup_sender(tx);
        let session = Self::new_session(&core, persistence);
        let mut runner = Self {
            core,
            session,
            client,
            prompt_inputs,
            lua,
            lua_wakeup_rx,
            active_turn: None,
            request_hooks: RequestHooks::default(),
            asked: std::collections::HashMap::new(),
        };
        let shared = std::sync::Arc::clone(runner.lua.shared());
        for notice in shared.take_staged_notices() {
            shared.log_notice(&notice);
            runner.client.notice(notice.kind, &notice.body);
        }
        runner
    }

    fn new_session(core: &Core, persistence: SessionPersistence) -> OpenSession<NoRecords> {
        let mut session = crate::session::Session::new(core.env.pid(), core.env.cwd());
        session.fast_mode = Some(core.config.settings.fast_mode);
        OpenSession::new(
            session,
            NoRecords::default(),
            core.sessions.clone(),
            persistence,
        )
    }

    pub fn session_id(&self) -> &str {
        &self.session.session().id
    }

    pub fn is_ephemeral(&self) -> bool {
        self.session.is_ephemeral()
    }

    pub fn client_mut(&mut self) -> &mut C {
        &mut self.client
    }

    /// Switches to registered mode `name` from the next turn.
    pub fn set_mode(&mut self, name: &str) -> Result<(), String> {
        let mode = self
            .lua
            .mode_names()
            .into_iter()
            .find(|mode| mode.as_str() == name)
            .ok_or_else(|| format!("unknown mode `{name}`"))?;
        self.apply_mode(mode);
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
    pub fn history(&self) -> Result<Vec<protocol::HistoryItem>, String> {
        let document = self.session.document();
        document.history_range(0..document.history_len())
    }

    /// Continues stored session `id`: the next turn adds to its history.
    pub fn resume(&mut self, id: &str) -> Result<(), String> {
        let failed =
            |error: &dyn std::fmt::Display| format!("failed to load session {id}: {error}");
        let resume = self
            .core
            .sessions
            .load_resume(id, 0, 0)
            .map_err(|error| failed(&error))?;
        let live = crate::session_runtime::LiveSession::from_store(
            resume.address,
            resume.head.history_len.as_usize(),
            resume.user_turn_count,
        );
        // Own the session before any turn runs: another process may have it open.
        let writer = (!self.session.is_ephemeral())
            .then(|| self.core.sessions.store().writer(&resume.session.id))
            .transpose()
            .map_err(|error| failed(&error))?;
        self.session.install_loaded(resume.session);
        let document = self.session.document_mut();
        *document.records_mut() = NoRecords::stored(resume.head.transcript_record_count.as_usize());
        document.install_stored_history(Some(live), resume.head);
        self.session
            .claim_writer_access(writer)
            .map_err(|cause| failed(&cause.message))
    }

    /// Saves what changed. A failure leaves the changes for the final save.
    fn save(&mut self) {
        let metadata = self.core.config.session_metadata(
            self.session.session(),
            engine::clock::unix_time_ms(self.core.clock.as_ref()),
        );
        self.report_persistence();
        if let Err(error) = self.session.save(metadata) {
            self.client.warn(&format!("session save failed: {error}"));
        }
    }

    /// Tells the client what went wrong in the session writer since the last report.
    fn report_persistence(&mut self) {
        let Some(report) = self.session.drain_report() else {
            return;
        };
        if let Some(Err(cause)) = report.startup {
            self.client
                .warn(&format!("session not saved: {}", cause.message));
        }
        if let Some(cause) = report.failure {
            self.client
                .warn(&format!("session save failed: {}", cause.message));
        }
        if let Some(warning) = report.audit_warning {
            self.client.warn(&warning);
        }
    }

    /// Saves what is left and waits until it is durable, then releases the
    /// session. Returns why changes were lost, if they were.
    pub async fn close(&mut self) -> Result<(), String> {
        if self.session.is_ephemeral() {
            return Ok(());
        }
        let deadline = tokio::time::Instant::now() + SAVE_TIMEOUT;
        loop {
            let metadata = self.core.config.session_metadata(
                self.session.session(),
                engine::clock::unix_time_ms(self.core.clock.as_ref()),
            );
            if let Some(report) = self.session.drain_report() {
                if let Some(Err(cause)) = report.startup {
                    return Err(cause.message);
                }
            }
            match self.session.save(metadata)? {
                SaveStatus::DeferredStartup => {
                    let wake = self.session.persistence_wake();
                    if tokio::time::timeout_at(deadline, wake.notified())
                        .await
                        .is_err()
                    {
                        return Err("the session writer did not open in time".into());
                    }
                }
                SaveStatus::SkippedReadOnly => return Err(self.session.read_only_reason()),
                SaveStatus::Unchanged | SaveStatus::DurableEphemeral | SaveStatus::Submitted => {
                    break
                }
            }
        }
        self.session
            .close_until(ClosePolicy::RequireDurable, deadline.into_std())
            .map(|_| ())
    }

    /// Closes the open session and starts a new one.
    pub async fn replace_session(&mut self, persistence: SessionPersistence) -> Result<(), String> {
        let closed = self.close().await;
        self.session = Self::new_session(&self.core, persistence);
        self.core.permissions.clear_approvals();
        closed
    }

    pub(crate) fn project_context(&self) -> protocol::AgentProjectContext {
        let mut context = crate::session_host::prompt::project_context(
            &self.core,
            &self.prompt_inputs,
            &self.lua,
            self.tool_visibility(),
        );
        if !crate::session_host::prompt::capabilities(&self.core).tool_calling {
            context.tools.clear();
        }
        context
    }

    fn fast_mode(&self) -> bool {
        self.session
            .session()
            .fast_mode
            .unwrap_or(self.core.config.settings.fast_mode)
    }

    pub(crate) fn drive_lua_tasks(&mut self) {
        let lua = self.lua.execution();
        let now = self.core.clock.instant_now();
        let outputs = self.lend(|| {
            lua.pump_task_events();
            lua.drive_tasks(now)
        });
        crate::session_host::tools::apply_task_outputs(self, outputs);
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
        match self.lend(|| crate::lua::ask::dispatch_callbacks(lua.shared(), &lua.lua, event)) {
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
    fn request_approval(
        &mut self,
        prompt: &ApprovalPrompt<'_>,
        native: Option<&protocol::NativeTool>,
    ) {
        let mode = self.core.config.mode.clone();
        let (decision, _) = crate::session_host::permissions::recheck(
            self,
            mode,
            &crate::session_host::permissions::ApprovalRequest {
                tool_name: prompt.tool_name,
                args: prompt.args,
                access: prompt.access,
                native,
            },
        );
        let approval = match decision {
            protocol::Decision::Allow => Approval {
                approved: true,
                for_session: false,
                message: None,
            },
            protocol::Decision::Deny => Approval {
                approved: false,
                for_session: false,
                message: None,
            },
            protocol::Decision::Error(error) => Approval {
                approved: false,
                for_session: false,
                message: Some(error),
            },
            protocol::Decision::Ask => {
                self.asked.insert(
                    prompt.request_id,
                    (prompt.tool_name.to_owned(), prompt.access),
                );
                match self.client.ask_approval(prompt) {
                    Some(approval) => approval,
                    None => return,
                }
            }
        };
        self.answer_approval(prompt.request_id, approval);
    }

    fn answer_approval(&mut self, request_id: u64, approval: Approval) {
        let asked = self.asked.remove(&request_id);
        if let Some((tool, access)) = asked.filter(|_| approval.approved && approval.for_session) {
            self.core.permissions.allow(&tool, access);
        }
        self.core.engine.send(UiCommand::PermissionDecision {
            request_id,
            approved: approval.approved,
            message: approval.message,
        });
    }

    pub(crate) fn handle_control_event(&mut self, ev: &EngineEvent) -> bool {
        if let EngineEvent::AgentOutput { event, .. } = ev {
            if let EngineEvent::ToolFinished { invocation_id, .. }
            | EngineEvent::ToolRejected { invocation_id, .. } = event.as_ref()
            {
                self.lua.release_tool_preparation(*invocation_id);
            }
        }
        if self.core.observe_agent_event(ev) {
            return true;
        }
        match ev {
            EngineEvent::NativeSessionState {
                session_id, active, ..
            } => {
                if session_id == self.session_id() {
                    self.core.native_session = active.then(|| session_id.clone());
                }
                true
            }
            EngineEvent::NativeModeChanged { mode, .. } => {
                self.apply_mode(mode.clone());
                true
            }
            EngineEvent::ToolFinished { invocation_id, .. }
            | EngineEvent::ToolRejected { invocation_id, .. } => {
                self.lua.release_tool_preparation(*invocation_id);
                false
            }
            EngineEvent::RequestPermission {
                request_id,
                call_id,
                tool_name,
                args,
                summary,
                access,
                native,
                ..
            } => {
                self.request_approval(
                    &ApprovalPrompt {
                        request_id: *request_id,
                        call_id,
                        tool_name,
                        args,
                        summary,
                        access: *access,
                    },
                    native.as_ref(),
                );
                true
            }
            EngineEvent::ToolEvaluationRequest {
                request_id,
                invocation_id,
                tool_name,
                args,
                mode,
                ..
            } => {
                crate::session_host::tools::evaluate(
                    self,
                    *request_id,
                    *invocation_id,
                    tool_name.clone(),
                    args.clone(),
                    mode.clone(),
                );
                true
            }
            EngineEvent::ToolExecutionCancelled {
                turn_id,
                invocation_id,
            } => {
                if self.active_turn == Some(*turn_id) {
                    self.lua.cancel_tool_tasks(*invocation_id);
                }
                true
            }
            EngineEvent::ToolDispatch {
                request_id,
                invocation_id,
                call_id,
                tool_name,
                args,
            } => {
                crate::session_host::tools::dispatch(
                    self,
                    *request_id,
                    *invocation_id,
                    call_id.clone(),
                    tool_name.clone(),
                    args.clone(),
                );
                true
            }
            EngineEvent::CoreToolResult {
                request_id,
                content,
                is_error,
                metadata,
            } => {
                crate::session_host::tools::resolve_core_tool(
                    self,
                    *request_id,
                    content.clone(),
                    *is_error,
                    metadata.clone(),
                );
                true
            }
            _ => false,
        }
    }

    async fn wait_for_lua_wakeup(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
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

    /// The context window of the active model, asked of its provider.
    fn discover_context_window(&self) -> impl Future<Output = Option<u32>> + use<C> {
        let target = self.core.config.active_model().cloned();
        let clock = Arc::clone(&self.core.clock);
        async move {
            let target = target?;
            let client = smelt_provider::http_client_builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .ok()?;
            let provider = engine::EngineProvider::new(
                target.api_base,
                std::env::var(&target.api_key_env).unwrap_or_default(),
                &target.provider_type,
                client,
                clock,
            )
            .with_model_config(target.config);
            provider
                .fetch_context_window(&target.model_name)
                .await
                .ok()
                .flatten()
        }
    }

    /// Runs one turn on `content`, until it ends, fails or the client cancels it.
    pub async fn run_turn(&mut self, content: Content) -> TurnEnd {
        let turn_id = self.session.session().last_turn_id + 1;
        self.session.document_mut().record_started_turn(turn_id);
        self.active_turn = Some(turn_id);
        if let Err(error) = self.core.session_control.initialize() {
            self.client
                .warn(&format!("session completion unavailable: {error}"));
        }
        let session_id = self.session_id().to_owned();
        self.core.session_control.begin_turn(&session_id, turn_id);

        let started = std::time::Instant::now();
        let end = match self.start_turn(turn_id, content) {
            Ok(claude_code) => {
                let mut run = TurnRecord::default();
                let end = self.drive_turn(&session_id, claude_code, &mut run).await;
                self.record_finished_turn(run, started.elapsed(), end);
                end
            }
            Err(error) => {
                self.client.turn_error(&error);
                TurnEnd::NotStarted
            }
        };

        if let Some(warning) =
            self.core
                .session_control
                .finish_turn(&session_id, turn_id, end == TurnEnd::Completed)
        {
            self.client.warn(warning);
        }
        requests::cancel(self);
        self.active_turn = None;
        self.asked.clear();
        self.lua.cancel_turn_tasks();
        self.lua.cancel_native_session_tasks();
        if let Err(error) = self.core.agents.flush(&session_id).await {
            self.client
                .warn(&format!("agent archive flush failed: {error}"));
        }
        self.save();
        end
    }

    /// Records the turn's meta and context at its end, so a rewind restores them.
    fn record_finished_turn(
        &mut self,
        run: TurnRecord,
        elapsed: std::time::Duration,
        end: TurnEnd,
    ) {
        let avg_tps = run.meta.as_ref().and_then(|meta| meta.avg_tps);
        let meta = protocol::TurnMeta {
            elapsed_ms: elapsed.as_millis() as u64,
            avg_tps,
            display_tps: run
                .meta
                .as_ref()
                .and_then(|meta| meta.display_tps)
                .or(avg_tps),
            interrupted: end == TurnEnd::Interrupted
                || run.meta.is_some_and(|meta| meta.interrupted),
        };
        let history_len = self.session.document().history_len();
        self.session
            .document_mut()
            .apply_turn_state(TurnStateMutation::Finish {
                history_len,
                meta,
                update_context_token_history_len: run.context_tokens_updated,
            });
    }

    /// Sends the turn to the engine; returns whether Claude Code runs it.
    fn start_turn(&mut self, turn_id: u64, content: Content) -> Result<bool, String> {
        let cwd = self.core.env.cwd();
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
        let model_target = crate::session_host::model::target(&mut self.core)?;
        let native_prompt = smelt_provider::BackendKind::is_agent(&model_target.provider_type)
            .then(|| {
                crate::session_host::prompt::native(
                    &self.core,
                    &self.prompt_inputs,
                    &self.lua.system_prompt_fragments(),
                )
            });
        let claude_code = smelt_provider::BackendKind::is_claude_code(&model_target.provider_type);
        let identity = self.core.config.context_token_identity();
        self.session
            .document_mut()
            .apply_history_append(&cwd_note, identity)?;
        let form =
            crate::session_runtime::TurnHistoryForm::for_provider(&model_target.provider_type);
        let history = self
            .session
            .document()
            .model_history_read()
            .read_turn(form)?;
        self.core
            .engine
            .send(UiCommand::StartTurn(Box::new(protocol::StartTurnPayload {
                turn_id,
                input: protocol::StartTurnInput::user(content),
                mode: self.core.config.mode.clone(),
                model_target,
                request_config: self.core.config.request_runtime_config(),
                reasoning_effort: self.core.config.reasoning_effort.clone(),
                fast_mode: self.fast_mode(),
                control_env: self.core.session_control.agent_env(),
                history,
                session_id: self.session_id().to_owned(),
                artifact_dir: self.session.artifact_dir(),
                ephemeral: self.session.is_ephemeral(),
                system_prompt: Some(system_prompt),
                native_prompt,
                tool_visibility: self.tool_visibility(),
                tools,
            })));
        Ok(claude_code)
    }

    async fn drive_turn(
        &mut self,
        session_id: &str,
        claude_code: bool,
        run: &mut TurnRecord,
    ) -> TurnEnd {
        let context_discovery = self.discover_context_window();
        tokio::pin!(context_discovery);
        // The context window bounds compaction, which Claude Code does itself.
        let mut discovering_context = !claude_code
            && self.core.config.context_window.is_none()
            && !self.lua.shared().hooks.prepare_request.is_empty();
        let mut cancelled = false;
        let persistence = self.session.persistence_wake();
        loop {
            self.drive_lua_tasks();
            let wakeup = self.next_lua_wakeup();
            let output = tokio::select! {
                biased;
                input = self.client.input(), if !cancelled => {
                    match input {
                        ClientInput::Cancel => {
                            cancelled = true;
                            self.core.engine.send(UiCommand::Cancel);
                        }
                        ClientInput::Approval { request_id, approval } => {
                            self.answer_approval(request_id, approval);
                        }
                    }
                    continue;
                }
                window = &mut context_discovery, if discovering_context => {
                    discovering_context = false;
                    if let Some(window) = window {
                        self.core.config.context_window = Some(window);
                    }
                    continue;
                }
                output = self.core.engine.recv_output() => match output {
                    Some(output) => output,
                    None => {
                        self.client.turn_error("engine disconnected before the turn completed");
                        return TurnEnd::Failed;
                    }
                },
                _ = Self::wait_for_lua_wakeup(&mut self.lua_wakeup_rx, wakeup) => {
                    continue;
                }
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
            self.client.engine_event(&ev);
            if self.dispatch_ask_event(&ev) {
                continue;
            }

            let (ev, native) = match ev {
                EngineEvent::NativeSessionEvent {
                    session_id: event_session,
                    event,
                } if event_session == session_id
                    && self.core.native_session.as_deref() == Some(session_id) =>
                {
                    (*event, true)
                }
                EngineEvent::NativeSessionEvent { .. } => continue,
                event => (event, false),
            };
            let handled = if native {
                crate::lua::with_task_scope(crate::lua::TaskScope::NativeSession, || {
                    self.handle_control_event(&ev)
                })
            } else {
                self.handle_control_event(&ev)
            };
            if handled {
                continue;
            }
            self.client.event(&ev);

            match &ev {
                EngineEvent::TokenUsage {
                    usage,
                    cost_usd,
                    background,
                    ..
                } => {
                    if !background {
                        let history_len = self.session.document().history_len();
                        let identity = self.core.config.context_token_identity();
                        run.context_tokens_updated |= self
                            .session
                            .document_mut()
                            .apply_usage(UsageMutation::RecordTokens {
                                usage: usage.clone(),
                                history_len,
                                identity,
                            })
                            .context_tokens_updated;
                    }
                    self.session
                        .document_mut()
                        .apply_usage(UsageMutation::Accumulate {
                            usage: usage.clone(),
                            cost_usd: cost_usd.unwrap_or(0.0),
                        });
                }
                EngineEvent::HistoryAppended { delta, .. }
                | EngineEvent::HistoryUpdated { update: delta, .. } => {
                    let identity = self.core.config.context_token_identity();
                    if let Err(error) = self.session.document_mut().replace_history_from(
                        delta.first_index.get(),
                        delta.items.clone(),
                        identity,
                    ) {
                        self.client
                            .turn_error(&format!("history update failed: {error}"));
                        self.core.engine.send(UiCommand::Cancel);
                        return TurnEnd::Failed;
                    }
                    self.save();
                }
                EngineEvent::TurnPreparationError { .. } | EngineEvent::TurnError { .. } => {
                    return TurnEnd::Failed;
                }
                EngineEvent::TurnComplete { meta, .. } => {
                    run.meta = meta.clone();
                    return if cancelled || meta.as_ref().is_some_and(|meta| meta.interrupted) {
                        TurnEnd::Interrupted
                    } else {
                        TurnEnd::Completed
                    };
                }
                _ => {}
            }
        }
    }
}
