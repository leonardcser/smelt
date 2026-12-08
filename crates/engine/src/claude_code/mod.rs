//! A control surface for the installed, unmodified Claude Code agent.
//!
//! This uses the same subprocess protocol as the official Agent SDK, not
//! Anthropic's HTTP API. Authentication, model requests, context management,
//! and native tool execution stay inside Claude Code.

mod account;
mod agents;
mod catalog;
mod context;
mod deliveries;
mod interaction;
mod limit;
mod models;
mod plans;
pub use account::usage_scope;
pub use catalog::{checked_as, knows, native_access};
pub use context::context_window;
pub use models::{cached as cached_models, refresh as refresh_models, stale as models_stale};
pub use plans::directory as plan_directory;
pub use transport::installed;
pub use usage::{redeem_reset, usage};

/// The ID smelt gives the agent or shell Claude Code runs as task `task`,
/// under provider `provider`.
fn native_id(provider: &str, task: &str) -> String {
    format!("{provider}:{task}")
}
mod session;
mod shells;
#[cfg(all(test, unix))]
mod tests;
mod transcript;
mod transport;
mod usage;

use crate::{agent, log, EngineConfig, EngineEventSender, HostCallSender};
use futures_util::{future::BoxFuture, stream::FuturesUnordered, StreamExt};
use protocol::{
    Content, Decision, EngineAskError, EngineAskErrorKind, EngineEvent, HistoryItem,
    ReasoningEffort, StartTurnInput, StartTurnPayload, SteerId, ToolEvaluation, UiCommand,
};
use serde_json::{json, Value};
use smelt_provider::CancellationToken;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use transcript::Transcript;
use transport::{control, reply, Process};

/// How often running shells' output is read while they run.
const SHELL_READ_INTERVAL: Duration = Duration::from_millis(500);

/// Sleeps until `deadline`, or forever without one.
async fn until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Path arguments of Claude Code's native file tools.
const PATH_ARGS: &[&str] = &["file_path", "notebook_path", "path"];

/// Join every relative path argument onto `cwd`, the directory Claude Code
/// resolved it in, so the host and the transcript see the real file.
fn absolute_paths(args: &mut HashMap<String, Value>, cwd: &std::path::Path) {
    for key in PATH_ARGS {
        if let Some(Value::String(path)) = args.get_mut(*key) {
            if !path.starts_with('~') && std::path::Path::new(path.as_str()).is_relative() {
                *path = cwd.join(path.as_str()).to_string_lossy().into_owned();
            }
        }
    }
}

/// Prefix Claude Code gives the tools it calls through smelt's MCP server.
const SMELT_MCP_PREFIX: &str = "mcp__smelt__";

struct Gate {
    policy_revision: u64,
    control_id: String,
    hook: bool,
    call_id: String,
    /// The name Claude Code calls the tool by.
    tool_name: String,
    args: HashMap<String, Value>,
}

/// A control request Claude Code waits on smelt to answer.
#[derive(Debug, Clone)]
struct Control {
    invocation: Option<protocol::InvocationId>,
    /// The tool call the control answers, when Claude Code names it.
    call_id: Option<String>,
}

struct InteractionRequest {
    policy_revision: u64,
    control_id: String,
    native_name: &'static str,
    native_id: Option<String>,
}

struct ToolCall {
    policy_revision: u64,
    control_id: String,
    target: interaction::ReplyTarget,
    call_id: String,
    invocation_id: protocol::InvocationId,
    tool_name: String,
    args: HashMap<String, Value>,
}

/// A message a turn sends Claude Code after its prompt: a steer of the host,
/// which it may withdraw, or a note about the session.
struct Followup {
    steer: Option<SteerId>,
    input: StartTurnInput,
}

/// A smelt turn on the native session: one prompt and Claude Code's answer.
struct OpenTurn {
    id: u64,
    started: std::time::Instant,
    stage: Stage,
}

enum Stage {
    /// Its model history is loading.
    Preparing,
    /// Its prompt waits for Claude Code to be initialized.
    Queued(Vec<Value>),
    /// Claude Code has the prompt with this uuid and takes it once it finishes
    /// what it works on, such as a reply to a monitor event.
    Taking(String),
    Sent,
    /// Claude Code answered with follow-ups still queued, which it answers next.
    Steering,
    /// Claude Code answered; headless turns still wait for its work to settle.
    Answered,
}

impl Stage {
    /// Whether Claude Code has the turn's prompt.
    fn prompted(&self) -> bool {
        matches!(
            self,
            Self::Taking(_) | Self::Sent | Self::Steering | Self::Answered
        )
    }

    /// Whether Claude Code works on the turn's prompt, or answered it.
    fn taken(&self) -> bool {
        matches!(self, Self::Sent | Self::Steering | Self::Answered)
    }
}

/// Claude Code's way to the workspace smelt moved to. It cannot change
/// directory during a turn, so a working turn is interrupted once its tools
/// returned and continued after the move.
enum Move {
    /// Waits for the root agent's tools to return.
    Waiting,
    /// The turn was interrupted to move.
    Interrupted,
    /// Claude Code was asked to move to `path`; `resume` continues the
    /// interrupted turn there.
    Sent { path: PathBuf, resume: bool },
}

/// Everything scoped to one Claude Code process, replaced whole when the
/// process is retired.
struct Native<'a> {
    process: Option<Process>,
    /// The launch settings of the process. A turn asking for others relaunches it.
    launch: Value,
    session_id: Option<String>,
    /// Points the native session can be forked at, and its latest assistant message.
    checkpoints: Vec<session::Checkpoint>,
    last_message: Option<String>,
    plans: plans::Plans,
    init_deadline: Option<tokio::time::Instant>,
    usage: UsageTracker,
    limits: limit::Limits,
    agents: agents::Agents,
    shells: shells::Shells,
    monitor_notes: Option<mpsc::Receiver<protocol::HistoryNote>>,
    /// When the shells' output is read next.
    next_read: Option<tokio::time::Instant>,
    gates: FuturesUnordered<BoxFuture<'static, (Gate, ToolEvaluation)>>,
    approvals: HashMap<u64, Gate>,
    evaluations: HashMap<u64, ToolCall>,
    executions: HashMap<u64, ToolCall>,
    tool_results: FuturesUnordered<BoxFuture<'a, (ToolCall, crate::tools::ToolResult)>>,
    plan_inputs: FuturesUnordered<BoxFuture<'static, (InteractionRequest, Result<Value, String>)>>,
    active_controls: HashMap<String, Control>,
    /// The user action each control request smelt sent applies.
    actions: HashMap<String, protocol::ActionId>,
    moving: Option<Move>,
    session_state: Option<String>,
    /// Tasks Claude Code runs in the background. When one ends, it wakes to
    /// report it, or goes idle when the task was stopped.
    background: HashSet<String>,
    awaiting_wake: bool,
    root_in_progress: bool,
    /// The turn was interrupted and Claude Code still owes its result. Root
    /// frames before it belong to the cancelled turn.
    interrupting: bool,
    /// The `working` state last reported to the host, if the process was announced.
    reported: Option<bool>,
}

impl Native<'_> {
    fn new(tx: &EngineEventSender, payload: &StartTurnPayload) -> Self {
        Self {
            process: None,
            launch: Value::Null,
            session_id: None,
            checkpoints: Vec::new(),
            last_message: None,
            plans: plans::Plans::new(Default::default(), None),
            init_deadline: None,
            usage: UsageTracker::default(),
            limits: limit::Limits::default(),
            agents: agents::Agents::new(
                tx.clone(),
                &payload.session_id,
                &payload.model_target.provider,
                payload.ephemeral,
            ),
            shells: shells::Shells::new(&payload.model_target.provider),
            monitor_notes: None,
            next_read: None,
            gates: FuturesUnordered::new(),
            approvals: HashMap::new(),
            evaluations: HashMap::new(),
            executions: HashMap::new(),
            tool_results: FuturesUnordered::new(),
            plan_inputs: FuturesUnordered::new(),
            active_controls: HashMap::new(),
            actions: HashMap::new(),
            moving: None,
            session_state: None,
            background: HashSet::new(),
            awaiting_wake: false,
            root_in_progress: false,
            interrupting: false,
            reported: None,
        }
    }
}

/// One Claude Code process per smelt session. Each turn is another user
/// message on its stdin, so native context, caches, and background agents
/// carry over between turns.
struct Runtime<'a> {
    config: &'a mut EngineConfig,
    dispatcher: &'a dyn crate::tools::ToolDispatcher,
    payload: StartTurnPayload,
    commands: &'a mut mpsc::UnboundedReceiver<UiCommand>,
    tx: &'a EngineEventSender,
    host: &'a HostCallSender,
    client: &'a reqwest::Client,
    bg_cancel: &'a CancellationToken,
    next_command: &'a mut Option<UiCommand>,
    native: Native<'a>,
    catalog: catalog::Catalog,
    mode: protocol::AgentMode,
    model: String,
    effort: ReasoningEffort,
    fast_mode: bool,
    policy_revision: u64,
    turn: Option<OpenTurn>,
    dispatcher_turn: Option<u64>,
    /// The conversation Claude Code holds.
    history: protocol::HistoryIdentity,
    transcript: Transcript,
    side_results: FuturesUnordered<BoxFuture<'a, (u64, crate::tools::ToolResult)>>,
    /// Follow-ups waiting for the turn's prompt to be taken.
    deferred: Vec<Followup>,
    /// Follow-ups Claude Code holds until its next step, by message UUID.
    held: Vec<(String, Followup)>,
    /// The held notes the host last heard of.
    held_notes: Vec<protocol::HistoryNote>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_session(
    config: &mut EngineConfig,
    dispatcher: &dyn crate::tools::ToolDispatcher,
    payload: StartTurnPayload,
    commands: &mut mpsc::UnboundedReceiver<UiCommand>,
    tx: &EngineEventSender,
    host: &HostCallSender,
    client: &reqwest::Client,
    bg_cancel: &CancellationToken,
    next_command: &mut Option<UiCommand>,
) {
    let mut runtime = Runtime {
        native: Native::new(tx, &payload),
        transcript: Transcript::new(
            tx.clone(),
            payload.model_target.provider.clone(),
            payload.turn_id,
            0,
        ),
        mode: payload.mode.clone(),
        model: payload.model_target.model.clone(),
        effort: payload.reasoning_effort.clone(),
        fast_mode: fast_mode(&payload),
        payload,
        config,
        dispatcher,
        commands,
        tx,
        host,
        client,
        bg_cancel,
        next_command,
        catalog: catalog::Catalog::default(),
        policy_revision: 0,
        turn: None,
        dispatcher_turn: None,
        history: protocol::HistoryIdentity::default(),
        side_results: FuturesUnordered::new(),
        deferred: Vec::new(),
        held: Vec::new(),
        held_notes: Vec::new(),
    };
    let result = match runtime.open().await {
        Ok(true) => runtime.drive().await,
        Ok(false) => Ok(()),
        Err(message) => Err(message.into()),
    };
    runtime.end(result).await;
}

impl Runtime<'_> {
    fn session_tx(&self) -> EngineEventSender {
        self.tx.for_native_session(&self.payload.session_id)
    }

    /// Events of the open turn go to the plain channel. Outside a turn they
    /// must be session-scoped to reach the frontend.
    fn live_tx(&self) -> EngineEventSender {
        if self.turn.is_some() {
            self.tx.clone()
        } else {
            self.session_tx()
        }
    }

    /// Whether Claude Code's main agent is working, or owes a wake. It also
    /// works on its own, such as when a monitor event wakes it, and says so
    /// before its first frame. A prompt sent meanwhile waits in its queue.
    fn root_busy(&self) -> bool {
        self.native.root_in_progress
            || self.native.awaiting_wake
            || self
                .native
                .session_state
                .as_deref()
                .is_some_and(|state| state != "idle")
    }

    /// Whether nothing holds the next prompt back. Background tasks don't,
    /// nor do the calls child agents wait on, like the children's own work.
    /// Every gate, tool result and plan input holds an active control.
    fn quiet(&self) -> bool {
        !self.root_busy()
            && self.native.active_controls.values().all(|control| {
                control
                    .call_id
                    .as_deref()
                    .is_some_and(|id| self.native.agents.owns_call(id))
            })
            && self.side_results.is_empty()
    }

    /// Whether nothing native runs, background tasks included, which need
    /// the process.
    fn settled(&self) -> bool {
        self.quiet() && !self.native.agents.has_live() && self.native.shells.is_empty()
    }

    fn publish_shells(&mut self) {
        if let Some(processes) = self.native.shells.changed() {
            let _ = self.tx.send(EngineEvent::NativeProcesses { processes });
        }
    }

    fn publish_held_notes(&mut self) {
        let notes = self.transcript.held_notes();
        if notes != self.held_notes {
            self.held_notes = notes.clone();
            let _ = self.tx.send(EngineEvent::NativeHeldNotes { notes });
        }
    }

    fn report(&mut self) {
        let working = self.turn.is_some() || !self.quiet();
        if self.native.reported != Some(working) {
            self.native.reported = Some(working);
            let _ = self.tx.send(EngineEvent::NativeSessionState {
                session_id: self.payload.session_id.clone(),
                active: true,
                working,
            });
        }
    }

    /// Opens the turn in `self.payload`: on the running process while it holds
    /// the payload's conversation and launch settings, otherwise on a new one
    /// that resumes or imports it. Returns false when the session should end.
    async fn open(&mut self) -> Result<bool, String> {
        if self.payload.mode != self.mode {
            self.policy_revision = self.policy_revision.saturating_add(1);
            self.write(control("smelt-mode", json!({"subtype":"set_permission_mode", "mode":transport::permission_mode(&self.payload.mode)}))).await?;
        }
        if self.payload.model_target.model != self.model {
            self.switch_model(self.payload.model_target.model.clone())
                .await?;
        }
        self.mode = self.payload.mode.clone();
        self.sync_flags().await?;
        self.turn = Some(OpenTurn {
            id: self.payload.turn_id,
            started: self.config.clock.instant_now(),
            stage: Stage::Preparing,
        });
        let protocol::TurnHistory::Identity(history) = std::mem::take(&mut self.payload.history)
        else {
            return Err("Claude Code needs the history identity".into());
        };
        let setup = (|| {
            Ok::<_, String>((
                prompt_content(&self.payload.input)?,
                catalog::Catalog::new(&self.payload.tools, self.payload.tool_visibility)?,
                plan_directory(&self.payload.artifact_dir),
            ))
        })();
        let (mut content, catalog, plans_directory) = match setup {
            Ok(setup) => setup,
            Err(message) => {
                self.close_turn();
                emit_error(self.tx, message);
                return Ok(self.native.process.is_some());
            }
        };
        self.catalog = catalog;
        let prompt = self.payload.native_prompt.take().unwrap_or_else(|| {
            crate::build_native_system_prompt(
                self.config.system_prompt_override.as_deref(),
                self.config.instructions.as_ref(),
                None,
                &[],
            )
        });
        let target = &self.payload.model_target;
        let launch = json!({
            "cwd": self.config.cwd,
            "thinking": !matches!(self.payload.reasoning_effort, ReasoningEffort::Off),
            "prompt": prompt.append,
            "override_prompt": prompt.override_prompt,
            "disallowed_tools": self.catalog.disabled_native,
            "tools": target.config.tool_calling(),
            "ephemeral": self.payload.ephemeral,
            "api_base": target.api_base,
            "api_key": !target.api_key.is_empty(),
            "smelt_tools": self.tool_list(),
            "loaded_files": prompt.loaded_files,
        });
        self.absorb_committed();
        let reuse = self.native.process.is_some()
            && launch == self.native.launch
            && history.key() == self.history.key();
        if !reuse {
            self.retire(None).await;
        }
        self.dispatcher.begin_turn(self.payload.turn_id);
        if let Some(previous) = self.dispatcher_turn.replace(self.payload.turn_id) {
            self.dispatcher.end_turn(previous);
        }
        if !reuse {
            let link = (!self.payload.ephemeral)
                .then(|| session::load(&self.payload.artifact_dir, &self.config.cwd, &history))
                .flatten();
            // A provider switch or edited history cannot reuse a native
            // transcript. Import its readable context into a fresh native session.
            if link.is_none() && !history.is_empty() {
                let items = history_items(self.host, self.payload.turn_id, &history).await?;
                content.insert(0, json!({"type":"text", "text":imported_history(&items)}));
            }
            let target = &self.payload.model_target;
            self.native.process = Some(Process::spawn(transport::LaunchOptions {
                cwd: &self.config.cwd,
                target,
                mode: &self.mode,
                effort: &self.payload.reasoning_effort,
                resume: link.as_ref().map(|link| link.native_id.as_str()),
                resume_at: link.as_ref().and_then(|link| link.at.as_deref()),
                prompt: Some(&prompt.append),
                override_prompt: prompt.override_prompt.as_deref(),
                plans_directory: Some(&plans_directory),
                loaded_files: &prompt.loaded_files,
                disallowed_tools: &self.catalog.disabled_native,
                tools: target.config.tool_calling(),
                persist_session: !self.payload.ephemeral,
                fast_mode: self.payload.fast_mode,
                env: &self.payload.control_env,
                schema: None,
            })?);
            self.native.plans = plans::Plans::new(
                plans_directory,
                link.as_ref().and_then(|link| link.plan_path.as_deref()),
            );
            self.native.checkpoints = link.map(|link| link.checkpoints).unwrap_or_default();
            self.native.launch = launch;
            self.native.init_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(60));
            self.write(control(
                "smelt-init",
                json!({"subtype":"initialize", "forwardSubagentText":true,
                    // smelt stops background tasks one by one, so an interrupt spares them.
                    "perTaskStopAffordance":true, "hooks":{
                    "PreToolUse":[{"hookCallbackIds":["smelt-permission"]}],
                    // Claude Code awaits it before the result and its next tool,
                    // so the file holds exactly this edit.
                    "PostToolUse":[{"matcher":catalog::edit_matcher(), "hookCallbackIds":["smelt-edited"]}]
                }}),
            ))
            .await?;
        }
        let index = history.len;
        self.history = history;
        self.transcript
            .retarget(self.tx.clone(), self.payload.turn_id, index);
        if let Some(turn) = &mut self.turn {
            turn.stage = Stage::Queued(content);
        }
        Ok(true)
    }

    /// Adds the items Claude Code acknowledged to the conversation it holds.
    fn absorb_committed(&mut self) {
        for item in self.transcript.committed.drain(..) {
            self.history.extend(&item);
        }
    }

    fn background(&self, command: UiCommand) {
        let ctx = agent::BackgroundCtx {
            config: self.config,
            http_client: self.client,
            dispatcher: self.dispatcher,
            event_tx: self.tx,
            host_tx: self.host,
            bg_cancel: self.bg_cancel.clone(),
        };
        match agent::AskTask::from_command(command) {
            Ok(task) => match self.live_fork(&task) {
                Some(fork) => {
                    spawn_auxiliary(self.config, task, Some(fork), self.tx, ctx.bg_cancel)
                }
                None => agent::spawn_ask_task(task, &ctx),
            },
            Err(command) => {
                agent::dispatch_background_cmd(*command, &ctx);
            }
        }
    }

    /// Where a request that inherits the history forks the native session
    /// during a turn, which the session link does not hold yet: at its latest
    /// message. Claude Code closes the tool calls still running there.
    fn live_fork(&self, task: &agent::AskTask) -> Option<session::ForkPoint> {
        if task.inherited.is_none()
            || self.turn.is_none()
            || self.payload.ephemeral
            || !smelt_provider::BackendKind::is_claude_code(&task.target.provider_type)
        {
            return None;
        }
        Some(session::ForkPoint {
            native_id: self.native.session_id.clone()?,
            message: self.native.last_message.clone()?,
        })
    }

    /// Writes to the running process. Without one there is nothing to update:
    /// the next launch starts from the current settings.
    async fn write(&mut self, message: Value) -> Result<(), String> {
        match &mut self.native.process {
            Some(process) => process.write(message).await,
            None => Ok(()),
        }
    }

    /// Switches the running process to `model` from its next request, and
    /// recounts the context, whose reading the old model took.
    async fn switch_model(&mut self, model: String) -> Result<(), String> {
        self.write(control(
            "smelt-model",
            json!({"subtype":"set_model", "model":model}),
        ))
        .await?;
        self.write(control(
            "smelt-context",
            json!({"subtype":"get_context_usage"}),
        ))
        .await?;
        self.model = model;
        Ok(())
    }

    /// Brings the running process's effort and fast mode to the payload's from
    /// its next request. Thinking on or off is a launch setting instead.
    async fn sync_flags(&mut self) -> Result<(), String> {
        let effort = self.payload.reasoning_effort.clone();
        let fast_mode = fast_mode(&self.payload);
        let mut settings = serde_json::Map::new();
        if effort != self.effort
            && !matches!(effort, ReasoningEffort::Off)
            && !matches!(self.effort, ReasoningEffort::Off)
        {
            settings.insert("effortLevel".into(), json!(effort.label()));
        }
        if fast_mode != self.fast_mode {
            settings.insert("fastMode".into(), json!(fast_mode));
        }
        if !settings.is_empty() {
            self.write(control(
                "smelt-flags",
                json!({"subtype":"apply_flag_settings", "settings":settings}),
            ))
            .await?;
        }
        self.effort = effort;
        self.fast_mode = fast_mode;
        Ok(())
    }

    async fn send_prompt(&mut self) -> Result<(), String> {
        let Some(turn) = &mut self.turn else {
            return Ok(());
        };
        if !matches!(turn.stage, Stage::Queued(_)) {
            return Ok(());
        }
        let uuid = uuid::Uuid::new_v4().to_string();
        let Stage::Queued(content) =
            std::mem::replace(&mut turn.stage, Stage::Taking(uuid.clone()))
        else {
            unreachable!()
        };
        if !is_continuation(&self.payload.input) {
            self.transcript.append(input_history(&self.payload.input));
        }
        let mut message = user_message(content);
        message["uuid"] = json!(uuid);
        self.write(message).await
    }

    /// Whether the turn's prompt has this uuid and waits to be taken.
    fn taking(&self, uuid: &Value) -> bool {
        self.turn.as_ref().is_some_and(
            |turn| matches!(&turn.stage, Stage::Taking(taking) if uuid == taking.as_str()),
        )
    }

    /// Follows Claude Code taking the prompt. What it did before, such as its
    /// reply to a monitor event, does not answer the turn.
    async fn take(&mut self) -> Result<(), String> {
        if let Some(turn) = &mut self.turn {
            turn.stage = Stage::Sent;
        }
        self.send_followups().await
    }

    /// Sends follow-ups once Claude Code took the prompt. It takes each at its
    /// next step boundary, as smelt's own loop does, and echoes it back then.
    async fn send_followups(&mut self) -> Result<(), String> {
        let Some(turn) = &mut self.turn else {
            return Ok(());
        };
        if self.deferred.is_empty() || !turn.stage.taken() || self.native.moving.is_some() {
            return Ok(());
        }
        // An answered turn continues with Claude Code's answer to the follow-ups.
        turn.stage = Stage::Sent;
        for followup in std::mem::take(&mut self.deferred) {
            let uuid = uuid::Uuid::new_v4().to_string();
            let mut message = user_message(user_content(&followup.input.provider_content())?);
            message["priority"] = json!("next");
            message["uuid"] = json!(uuid);
            self.write(message).await?;
            self.held.push((uuid, followup));
        }
        Ok(())
    }

    /// Withdraws the steers of `ids` the turn still has: those waiting here
    /// at once, and those Claude Code holds once it confirms it dropped them.
    /// The others were committed, or ended with their turn.
    async fn withdraw(&mut self, ids: &[SteerId]) -> Result<(), String> {
        let mut withdrawn = Vec::new();
        self.deferred.retain(|followup| match followup.steer {
            Some(id) if ids.contains(&id) => {
                withdrawn.push(id);
                false
            }
            _ => true,
        });
        self.withdrawn(withdrawn);
        let held: Vec<_> = self
            .held
            .iter()
            .filter(|(_, followup)| followup.steer.is_some_and(|id| ids.contains(&id)))
            .map(|(uuid, _)| uuid.clone())
            .collect();
        for uuid in held {
            self.write(control(
                &format!("smelt-withdraw-{uuid}"),
                json!({"subtype":"cancel_async_message", "message_uuid":uuid}),
            ))
            .await?;
        }
        Ok(())
    }

    /// Tells the host the steers of `ids` never join the conversation.
    fn withdrawn(&self, ids: Vec<SteerId>) {
        if let Some(turn) = self.turn.as_ref().filter(|_| !ids.is_empty()) {
            let _ = self.tx.send(EngineEvent::Withdrawn {
                turn_id: turn.id,
                ids,
            });
        }
    }

    /// Ends the open turn. Its follow-ups end with it: the host takes back
    /// the steers it was not told were committed.
    fn close_turn(&mut self) -> Option<OpenTurn> {
        self.deferred.clear();
        self.held.clear();
        self.turn.take()
    }

    /// Cancels the open turn and what Claude Code is answering. The process
    /// keeps running, with its shells and background agents, and keeps the
    /// conversation smelt has: the steps it already recorded.
    async fn cancel(&mut self) -> Result<(), String> {
        let answering = self.root_busy()
            || self.turn.as_ref().is_some_and(|turn| {
                matches!(turn.stage, Stage::Taking(_) | Stage::Sent | Stage::Steering)
            });
        // Queued messages go back to the prompt. The interrupt withdraws those
        // Claude Code has, with the events queued meanwhile, which would
        // otherwise wake it at once.
        if answering && !self.native.interrupting {
            self.write(control(
                "smelt-interrupt",
                json!({"subtype":"interrupt", "cancel_queued":true}),
            ))
            .await?;
            self.native.interrupting = true;
        }
        if let Some(Move::Sent { resume, .. }) = &mut self.native.moving {
            *resume = false;
        }
        self.transcript.abandon();
        self.absorb_committed();
        if self.turn.as_ref().is_some_and(|turn| turn.stage.prompted()) && !self.payload.ephemeral {
            // It may have done more than smelt saw, so it is never resumed past.
            session::invalidate(&self.payload.artifact_dir);
        }
        if let Some(turn) = self.close_turn() {
            emit_complete(self.tx, turn.id, turn.started.elapsed(), true);
            self.transcript.route(self.session_tx());
        }
        // The host forgot the session's work state with the turn.
        self.native.reported = None;
        Ok(())
    }

    /// Moves Claude Code to smelt's workspace: at once when it is idle, and
    /// otherwise by interrupting its turn once the root agent's tools returned.
    async fn advance_move(&mut self) -> Result<(), String> {
        if !matches!(self.native.moving, Some(Move::Waiting)) || self.native.init_deadline.is_some()
        {
            return Ok(());
        }
        let working = self.native.root_in_progress
            || self
                .turn
                .as_ref()
                .is_some_and(|turn| matches!(turn.stage, Stage::Sent | Stage::Steering));
        if !working {
            return self.send_cwd(false).await;
        }
        if self.transcript.settled()
            && self.held.is_empty()
            && self.native.active_controls.is_empty()
            && self.native.gates.is_empty()
            && self.native.tool_results.is_empty()
            && self.native.plan_inputs.is_empty()
        {
            self.write(control("smelt-move", json!({"subtype":"interrupt"})))
                .await?;
            self.native.moving = Some(Move::Interrupted);
        }
        Ok(())
    }

    async fn send_cwd(&mut self, resume: bool) -> Result<(), String> {
        let path = self.config.cwd.clone();
        self.write(control(
            "smelt-cwd",
            json!({"subtype":"set_cwd", "path":path}),
        ))
        .await?;
        self.native.moving = Some(Move::Sent { path, resume });
        Ok(())
    }

    /// Follows Claude Code's answer to a move. It asks to trust a directory it
    /// has not seen, which smelt grants: its user moved the session there.
    async fn moved(&mut self, id: &str, response: &Value) -> Result<(), String> {
        let Some(Move::Sent { path, resume }) = &self.native.moving else {
            return Ok(());
        };
        let (path, resume) = (path.clone(), *resume);
        let answer = &response["response"];
        match answer["status"].as_str() {
            Some("needs_trust") if id == "smelt-cwd" => {
                self.write(control(
                    "smelt-cwd-trusted",
                    json!({"subtype":"set_cwd", "path":path, "trust_accepted":true,
                        "trusted_directory":answer["directory"]}),
                ))
                .await
            }
            Some("ok") if path != self.config.cwd => self.send_cwd(resume).await,
            Some("ok") => {
                self.native.moving = None;
                if !resume {
                    return Ok(());
                }
                // Only Claude Code sees the interruption, so only it is told
                // to carry on.
                self.write(user_message(vec![json!({"type":"text", "text":format!(
                    "Continue where you left off; the workspace moved to {}.",
                    path.display()
                )})]))
                .await
            }
            _ => Err(format!(
                "Claude Code could not move to {}: {}",
                path.display(),
                answer["reason"]
                    .as_str()
                    .or(answer["status"].as_str())
                    .or(response["error"].as_str())
                    .unwrap_or("unknown reason")
            )),
        }
    }

    /// Records the conversation Claude Code acknowledged and links the native
    /// session to it, so a later process can resume it.
    fn commit(&mut self) {
        self.absorb_committed();
        if self.payload.ephemeral || self.native.moving.is_some() {
            return;
        }
        let Some(native_id) = &self.native.session_id else {
            return;
        };
        if let Some(message) = &self.native.last_message {
            let checkpoint = session::Checkpoint::new(&self.history, message.clone());
            if self.native.checkpoints.last() != Some(&checkpoint) {
                self.native.checkpoints.push(checkpoint);
            }
        }
        if let Err(message) = session::save(
            &self.payload.artifact_dir,
            native_id,
            &self.config.cwd,
            &self.history,
            self.native.plans.active(),
            &self.native.checkpoints,
        ) {
            let _ = self.tx.send(EngineEvent::RequestAuditError { message });
        }
    }

    fn complete(&mut self) {
        let Some(turn) = self.close_turn() else {
            return;
        };
        self.commit();
        // The host judges the finished turn by the session's work state.
        self.report();
        emit_complete(self.tx, turn.id, turn.started.elapsed(), false);
        self.transcript.route(self.session_tx());
    }

    /// Stops the process and reports that it ended.
    async fn retire(&mut self, error: Option<&str>) {
        if self.release(error).await {
            self.report_released();
        }
    }

    /// Stops the process and forgets everything scoped to it. Unfinished native
    /// work unlinks the session, so it is never resumed with unseen effects.
    /// Returns false when no process ran.
    async fn release(&mut self, error: Option<&str>) -> bool {
        let Some(mut process) = self.native.process.take() else {
            return false;
        };
        self.native.agents.finish(error);
        self.transcript.finish();
        self.held.clear();
        let prompted = self.turn.as_ref().is_some_and(|turn| turn.stage.prompted());
        if error.is_some() || prompted || !self.quiet() || self.native.moving.is_some() {
            if !self.payload.ephemeral {
                session::invalidate(&self.payload.artifact_dir);
            }
        } else {
            self.commit();
        }
        for invocation_id in self
            .native
            .active_controls
            .values()
            .filter_map(|c| c.invocation)
        {
            let _ = self.session_tx().send(EngineEvent::ToolExecutionCancelled {
                turn_id: self.payload.turn_id,
                invocation_id,
            });
        }
        // Claude Code starts each shell in a session of its own, which closing
        // the process does not reach, so it stops them first.
        for stop in self.native.shells.stop_all() {
            let _ = process.write(stop).await;
        }
        process.close().await;
        if !self.native.shells.is_empty() {
            let _ = self.tx.send(EngineEvent::NativeProcesses {
                processes: Vec::new(),
            });
        }
        self.publish_held_notes();
        self.native = Native::new(self.tx, &self.payload);
        true
    }

    /// Every announced process ends with this report. The host ignores the
    /// reports of a session it ended until this one arrives.
    fn report_released(&self) {
        let _ = self.tx.send(EngineEvent::NativeSessionState {
            session_id: self.payload.session_id.clone(),
            active: false,
            working: false,
        });
    }

    async fn end(mut self, result: Result<(), Failure>) {
        let error = result.err();
        let released = self
            .release(error.as_ref().map(|failure| failure.message.as_str()))
            .await;
        // The outcome comes before the end report, since the host drops a
        // session's events once it ends. Without a turn, a failure, such as a
        // wake that hits a limit, is the session's.
        match (self.close_turn(), error) {
            (Some(turn), None) => emit_complete(self.tx, turn.id, turn.started.elapsed(), true),
            (Some(_), Some(failure)) => emit_failure(self.tx, failure),
            (None, Some(failure)) => emit_failure(&self.session_tx(), failure),
            (None, None) => {}
        }
        if released {
            self.report_released();
        }
        if let Some(turn_id) = self.dispatcher_turn {
            self.dispatcher.end_turn(turn_id);
        }
    }

    async fn drive(&mut self) -> Result<(), Failure> {
        loop {
            self.advance_move().await?;
            self.send_followups().await?;
            // A turn ends once Claude Code is idle, which it reports after its
            // result. Only a non-interactive turn also waits for background tasks.
            let done = if self.payload.tool_visibility == protocol::ToolVisibility::Interactive {
                self.quiet()
            } else {
                self.settled()
            };
            if done
                && self
                    .turn
                    .as_ref()
                    .is_some_and(|turn| matches!(turn.stage, Stage::Answered))
            {
                self.complete();
            }
            if self.native.process.is_none() {
                return Ok(());
            }
            if self.native.init_deadline.is_none()
                && !self.native.interrupting
                && self.native.moving.is_none()
            {
                self.send_prompt().await?;
            }
            self.report();
            self.publish_shells();
            self.publish_held_notes();
            let init_deadline = self.native.init_deadline;
            if self.native.shells.is_empty() {
                self.native.next_read = None;
            } else if self.native.init_deadline.is_none() {
                self.native
                    .next_read
                    .get_or_insert_with(|| tokio::time::Instant::now() + SHELL_READ_INTERVAL);
            }
            let next_read = self.native.next_read;
            // An idle process is released only when its conversation can be
            // resumed; the next turn relaunches it.
            let idle = (self.turn.is_none() && self.settled() && !self.payload.ephemeral)
                .then(|| tokio::time::Instant::now() + self.config.native_idle_timeout);
            tokio::select! {
                biased;
                _ = until(next_read) => {
                    self.native.next_read = None;
                    for read in self.native.shells.reads() {
                        self.write(read).await?;
                    }
                }
                command = self.commands.recv() => match command.unwrap_or(UiCommand::EndNativeSession) {
                    UiCommand::StartTurn(payload)
                        if self.turn.is_none()
                            && payload.session_id == self.payload.session_id
                            && smelt_provider::BackendKind::is_claude_code(&payload.model_target.provider_type) =>
                    {
                        self.payload = *payload;
                        if !self.open().await? {
                            return Ok(());
                        }
                    }
                    command => {
                        if !self.command(command).await? {
                            return Ok(());
                        }
                    }
                },
                note = async { self.native.monitor_notes.as_mut().unwrap().recv().await }, if self.native.monitor_notes.is_some() => {
                    if let Some(note) = note {
                        self.transcript.note(HistoryItem::note(note));
                        if self.turn.is_none() && !self.native.root_in_progress { self.commit(); }
                    } else { self.native.monitor_notes = None; }
                }
                Some((gate, evaluation)) = self.native.gates.next(), if !self.native.gates.is_empty() => self.gated(gate, evaluation).await?,
                Some((call, result)) = self.native.tool_results.next(), if !self.native.tool_results.is_empty() => {
                    self.tool_reply(call, protocol::ToolOutcome::new(result.content, result.is_error, result.metadata)).await?;
                }
                Some((request, input)) = self.native.plan_inputs.next(), if !self.native.plan_inputs.is_empty() => {
                    self.finish_interaction(request, input).await?;
                }
                Some((request_id, result)) = self.side_results.next(), if !self.side_results.is_empty() => {
                    let _ = self.live_tx().send(EngineEvent::CoreToolResult { request_id, content: result.content, is_error: result.is_error, metadata: result.metadata });
                }
                _ = until(init_deadline) => {
                    return Err("Claude Code initialization timed out. Check `claude --version` and `claude auth login`.".into());
                }
                _ = until(idle) => {
                    self.retire(None).await;
                }
                frame = read(&mut self.native.process) => match frame? {
                    Some(frame) => self.frame(frame).await?,
                    None => return Err(exited(&mut self.native.process).await.into()),
                }
            }
        }
    }

    fn track_background(&mut self, frame: &Value) {
        if frame["type"] != "system" {
            return;
        }
        let task = frame["task_id"].as_str().unwrap_or_default();
        let background = &mut self.native.background;
        match frame["subtype"].as_str() {
            // The full set, so a missed start or end doesn't linger.
            Some("background_tasks_changed") => {
                *background = frame["tasks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|task| task["task_id"].as_str().map(str::to_owned))
                    .collect();
            }
            Some("task_started") if frame["is_backgrounded"] == true => {
                background.insert(task.into());
            }
            Some("task_updated") if frame["patch"]["is_backgrounded"] == true => {
                background.insert(task.into());
            }
            Some("task_notification") if background.remove(task) => {
                self.native.awaiting_wake = true;
            }
            _ => {}
        }
    }

    /// The context's latest size. The turn's result reports it again, so a
    /// reading taken without a model request must replace the last response's.
    fn context_read(&mut self, tokens: u32) {
        self.transcript.context_tokens = Some(tokens);
        let _ = self.live_tx().send(EngineEvent::ContextTokens { tokens });
    }

    /// Reports Claude Code's own compaction and records where it happened. Its
    /// boundary carries the context size the compacted history leaves, which
    /// the next reading replaces.
    async fn compaction(&mut self, frame: &Value) -> Result<bool, String> {
        if frame["type"] != "system" {
            return Ok(false);
        }
        let state = match frame["subtype"].as_str() {
            // Each status says whether Claude Code compacts. A success leaves
            // the report to its boundary.
            Some("status") => {
                let compacting = frame["status"] == "compacting";
                let was_compacting = self.transcript.compacting();
                self.transcript.set_compacting(compacting);
                if compacting {
                    protocol::NativeCompaction::Started
                } else if frame["compact_result"] == "failed" {
                    protocol::NativeCompaction::Failed {
                        message: frame["compact_error"].as_str().map(str::to_owned),
                    }
                } else if was_compacting && frame["compact_result"] != "success" {
                    protocol::NativeCompaction::Stopped
                } else {
                    return Ok(false);
                }
            }
            Some("compact_boundary") => {
                let tokens = |key: &str| {
                    frame["compact_metadata"][key]
                        .as_u64()
                        .map(|tokens| tokens.min(u32::MAX as u64) as u32)
                };
                let after_tokens = tokens("post_tokens").filter(|&tokens| tokens > 0);
                if let Some(tokens) = after_tokens {
                    self.context_read(tokens);
                }
                // Its figure is an estimate. Claude Code's own count is exact.
                self.write(control(
                    "smelt-context",
                    json!({"subtype":"get_context_usage"}),
                ))
                .await?;
                let before_tokens = tokens("pre_tokens");
                self.transcript.set_compacting(false);
                self.transcript
                    .note(HistoryItem::note(protocol::HistoryNote::compaction(
                        before_tokens,
                        after_tokens,
                    )));
                protocol::NativeCompaction::Finished {
                    before_tokens,
                    after_tokens,
                }
            }
            _ => return Ok(false),
        };
        let _ = self.live_tx().send(EngineEvent::NativeCompaction { state });
        Ok(true)
    }

    async fn frame(&mut self, frame: Value) -> Result<(), Failure> {
        let now_ms = crate::clock::unix_time_ms(self.config.clock.as_ref());
        self.native.limits.frame(&frame);
        if frame["type"] == "system" && frame["subtype"] == "session_state_changed" {
            self.native.session_state = frame["state"].as_str().map(str::to_owned);
            if self.native.session_state.as_deref() == Some("idle") {
                self.native.awaiting_wake = false;
            }
            return Ok(());
        }
        if self.compaction(&frame).await? {
            return Ok(());
        }
        self.track_background(&frame);
        if self.native.shells.frame(&frame, now_ms) {
            for note in self.native.shells.finished() {
                self.transcript.note(HistoryItem::note(note));
            }
            return Ok(());
        }
        if self.native.agents.frame(&frame, now_ms)? {
            for delivery in self.native.agents.deliveries() {
                delivery.apply(&mut self.transcript);
            }
            return Ok(());
        }
        match frame["type"].as_str() {
            Some("control_response") => {
                self.settle_action(&frame["response"]);
                if let Some(printed) = self.native.shells.output(&frame["response"]) {
                    self.transcript.printed(&printed.tool_use_id, printed.lines);
                }
                if self.native.init_deadline.is_some()
                    && frame["response"]["request_id"].as_str() == Some("smelt-init")
                {
                    if frame["response"]["subtype"].as_str() == Some("error") {
                        return Err(format!(
                            "Claude Code initialization failed: {}",
                            frame["response"]["error"]
                                .as_str()
                                .unwrap_or("unknown error")
                        )
                        .into());
                    }
                    models::record(&frame["response"]["response"]["models"]);
                    self.native.init_deadline = None;
                } else if let Some(uuid) = frame["response"]["request_id"]
                    .as_str()
                    .and_then(|id| id.strip_prefix("smelt-withdraw-"))
                {
                    // Claude Code keeps a message it already took, which
                    // then joins the conversation when it echoes it.
                    let at = self.held.iter().position(|(held, _)| held == uuid);
                    if let Some(at) =
                        at.filter(|_| frame["response"]["response"]["cancelled"] == true)
                    {
                        let (_, followup) = self.held.remove(at);
                        self.withdrawn(followup.steer.into_iter().collect());
                        if let Some(turn) = &mut self.turn {
                            if matches!(turn.stage, Stage::Steering) && self.held.is_empty() {
                                turn.stage = Stage::Answered;
                            }
                        }
                    }
                } else if frame["response"]["request_id"].as_str() == Some("smelt-context") {
                    if let Some(tokens) = frame["response"]["response"]["totalTokens"].as_u64() {
                        self.context_read(tokens.min(u32::MAX as u64) as u32);
                    }
                } else if let Some(id @ ("smelt-cwd" | "smelt-cwd-trusted")) =
                    frame["response"]["request_id"].as_str()
                {
                    self.moved(id, &frame["response"]).await?;
                }
            }
            Some("control_request") => self.control_request(&frame).await?,
            Some("control_cancel_request") => {
                if let Some(id) = frame["request_id"].as_str() {
                    if let Some(Control {
                        invocation: Some(invocation_id),
                        ..
                    }) = self.native.active_controls.remove(id)
                    {
                        let _ = self.session_tx().send(EngineEvent::ToolExecutionCancelled {
                            turn_id: self.payload.turn_id,
                            invocation_id,
                        });
                    }
                    self.native
                        .approvals
                        .retain(|_, gate| gate.control_id != id);
                    self.native
                        .evaluations
                        .retain(|_, call| call.control_id != id);
                    self.native
                        .executions
                        .retain(|_, call| call.control_id != id);
                }
            }
            // Claude Code reports a move as a result of its own.
            Some("result") if matches!(self.native.moving, Some(Move::Sent { .. })) => {}
            Some("result") if self.native.init_deadline.is_none() => {
                self.native.usage.emit(
                    &self.live_tx(),
                    &frame,
                    self.turn.is_none(),
                    self.transcript.context_tokens,
                );
                let interrupted = matches!(self.native.moving, Some(Move::Interrupted));
                let aborted = interrupted && frame["terminal_reason"] == "aborted_streaming";
                let cancelled = std::mem::take(&mut self.native.interrupting);
                if !aborted
                    && !cancelled
                    && (frame["is_error"].as_bool().unwrap_or(false)
                        || frame["subtype"].as_str() != Some("success"))
                {
                    return Err(
                        Failure::from(result_error(&frame)).limited(self.native.limits.take_hit())
                    );
                }
                self.native.root_in_progress = false;
                let sent = matches!(
                    self.turn,
                    Some(OpenTurn {
                        stage: Stage::Sent | Stage::Steering,
                        ..
                    })
                );
                self.native.session_id = Some(
                    frame["session_id"]
                        .as_str()
                        .ok_or("Claude Code result has no session ID")?
                        .to_owned(),
                );
                self.transcript.finish();
                if interrupted {
                    // A turn that ended before the interrupt reached it, or
                    // that the user cancelled, has nothing to continue.
                    self.send_cwd(aborted && !cancelled).await?;
                    if aborted {
                        return Ok(());
                    }
                }
                if cancelled {
                    return Ok(());
                }
                match &mut self.turn {
                    Some(turn) if sent && !self.held.is_empty() => turn.stage = Stage::Steering,
                    Some(turn) if sent => turn.stage = Stage::Answered,
                    _ => self.commit(),
                }
            }
            // Claude Code says when it starts on a queued message, before it
            // echoes the message.
            Some("command_lifecycle") => {
                if frame["state"] == "started" && self.taking(&frame["command_uuid"]) {
                    return Ok(self.take().await?);
                }
            }
            Some("user") if frame["isReplay"] == true => {
                if self.taking(&frame["uuid"]) {
                    return Ok(self.take().await?);
                }
                let Some(at) = self
                    .held
                    .iter()
                    .position(|(uuid, _)| frame["uuid"] == uuid.as_str())
                else {
                    // A prompt Claude Code took on its own, such as another
                    // agent's message.
                    self.transcript.frame(&frame, now_ms);
                    return Ok(());
                };
                let (_, followup) = self.held.remove(at);
                let item = input_history(&followup.input);
                match followup.steer {
                    Some(id) => self.transcript.steer(id, item),
                    None => self.transcript.note(item),
                }
                if let Some(turn) = &mut self.turn {
                    turn.stage = Stage::Sent;
                }
            }
            Some("assistant" | "user" | "stream_event") if self.native.interrupting => {}
            // Claude Code words a failed request as an assistant message. The
            // turn's result reports it as the error, so it stays out of history.
            Some("assistant") if frame["is_api_error_message"] == true => {}
            _ => {
                if matches!(frame["type"].as_str(), Some("assistant" | "stream_event")) {
                    self.native.root_in_progress = true;
                }
                // Subagents keep their messages in their own transcripts.
                if frame["type"] == "assistant" && frame["parent_tool_use_id"].is_null() {
                    if let Some(uuid) = frame["uuid"].as_str() {
                        self.native.last_message = Some(uuid.to_owned());
                    }
                }
                self.native.plans.frame(&frame);
                self.transcript.frame(&frame, now_ms);
            }
        }
        Ok(())
    }

    /// Applies a command that does not open a turn. Returns false when the
    /// session should end.
    async fn command(&mut self, command: UiCommand) -> Result<bool, String> {
        match command {
            UiCommand::Cancel => self.cancel().await?,
            UiCommand::EndNativeSession => {
                let _ = self
                    .write(control("smelt-interrupt", json!({"subtype":"interrupt"})))
                    .await;
                return Ok(false);
            }
            UiCommand::StartTurn(payload) => {
                *self.next_command = Some(UiCommand::StartTurn(payload));
                return Ok(false);
            }
            UiCommand::StopAgent {
                session_id,
                agent_id,
                action,
            } if session_id == self.payload.session_id => {
                let request = self.native.agents.stop_request(&session_id, &agent_id);
                self.apply_action(action, request, "it is no longer running")
                    .await?;
            }
            UiCommand::StopNativeProcess {
                session_id,
                id,
                action,
            } if session_id == self.payload.session_id => {
                let request = self.native.shells.stop_request(&id);
                self.apply_action(action, request, "it is no longer running")
                    .await?;
            }
            UiCommand::ReadNativeProcess { session_id, id }
                if session_id == self.payload.session_id =>
            {
                if let Some(request) = self.native.shells.read_request(&id) {
                    self.write(request).await?;
                }
            }
            UiCommand::BackgroundNativeCall {
                session_id,
                call_id,
                action,
            } if session_id == self.payload.session_id => {
                let request = self
                    .native
                    .shells
                    .background_request(&call_id)
                    .or_else(|| self.native.agents.background_request(&call_id));
                self.apply_action(action, request, "it no longer waits in the foreground")
                    .await?;
            }
            // A steer that finds no turn arrived after it ended, and the host
            // takes it back with the turn.
            UiCommand::Steer { .. } if self.turn.is_none() => {}
            UiCommand::Steer { id, input } => self.deferred.push(Followup {
                steer: Some(id),
                input,
            }),
            UiCommand::Withdraw { ids } => self.withdraw(&ids).await?,
            UiCommand::PermissionDecision {
                request_id,
                approved,
                message,
            } => {
                if let Some(gate) = self.native.approvals.remove(&request_id) {
                    self.permission_reply(
                        gate,
                        approved,
                        message
                            .as_deref()
                            .unwrap_or("Permission denied by the user"),
                    )
                    .await?;
                }
            }
            UiCommand::ToolEvaluationResponse {
                request_id,
                evaluation,
            } => {
                if let Some(call) = self.native.evaluations.remove(&request_id) {
                    if !self.native.active_controls.contains_key(&call.control_id) {
                        return Ok(true);
                    }
                    if call.policy_revision != self.policy_revision || self.native.moving.is_some()
                    {
                        self.reject_tool(
                            call,
                            "Workspace or permission mode changed; retry the tool",
                        )
                        .await?;
                        return Ok(true);
                    }
                    match evaluation.decision {
                        Decision::Allow => self.execute_tool(call),
                        Decision::Ask => {
                            // Lua tools have their own normal smelt permission flow. Use
                            // the same request ID for execution after approval.
                            let gate = Gate {
                                policy_revision: call.policy_revision,
                                control_id: call.control_id.clone(),
                                hook: false,
                                call_id: call.call_id.clone(),
                                tool_name: format!("{SMELT_MCP_PREFIX}{}", call.tool_name),
                                args: call.args.clone(),
                            };
                            self.request_approval(request_id, gate, evaluation.metadata);
                            self.native.executions.insert(request_id, call);
                        }
                        Decision::Deny | Decision::Error(_) => {
                            self.reject_tool(call, "Tool blocked by smelt permission policy")
                                .await?
                        }
                    }
                }
            }
            UiCommand::ToolResult {
                request_id,
                content,
                is_error,
                metadata,
                display_content,
                attachments,
                ..
            } => {
                if let Some(call) = self.native.executions.remove(&request_id) {
                    self.tool_reply(
                        call,
                        protocol::ToolOutcome::from_parts(
                            content,
                            is_error,
                            metadata,
                            display_content,
                            attachments,
                        ),
                    )
                    .await?;
                }
            }
            UiCommand::UpdateAgentProjectContext(context) => {
                self.policy_revision = self.policy_revision.saturating_add(1);
                if self.config.cwd != context.cwd && self.native.process.is_some() {
                    self.native.moving.get_or_insert(Move::Waiting);
                    // The process is bound for the new workspace, so a turn
                    // there keeps it.
                    self.native.launch["cwd"] = json!(context.cwd);
                }
                self.config.install_project_context(&context);
            }
            UiCommand::SetMode { mode } if mode != self.mode => {
                self.policy_revision = self.policy_revision.saturating_add(1);
                self.write(control("smelt-mode", json!({"subtype":"set_permission_mode", "mode":transport::permission_mode(&mode)}))).await?;
                self.mode = mode;
            }
            UiCommand::SetTurnModel { target, .. } => {
                if !smelt_provider::BackendKind::is_claude_code(&target.provider_type) {
                    return Err("Changing agent backends requires a new turn. Cancel this turn before switching models.".into());
                }
                self.switch_model(target.model.clone()).await?;
                self.payload.model_target = *target;
                self.sync_flags().await?;
            }
            UiCommand::SetReasoningEffort { effort } => {
                // Thinking on or off needs a relaunch, which the next turn makes.
                let thinking = |effort: &ReasoningEffort| !matches!(effort, ReasoningEffort::Off);
                if thinking(&effort) == thinking(&self.effort) {
                    self.payload.reasoning_effort = effort;
                    self.sync_flags().await?;
                }
            }
            UiCommand::SetFastMode { enabled } => {
                self.payload.fast_mode = enabled;
                self.sync_flags().await?;
            }
            UiCommand::CallCoreTool {
                request_id,
                tool_name,
                args,
                ..
            } => {
                if let Some(future) =
                    self.dispatcher
                        .dispatch(&tool_name, args, &crate::tools::ToolContext)
                {
                    self.side_results
                        .push(Box::pin(async move { (request_id, future.await) }));
                } else {
                    let _ = self.live_tx().send(EngineEvent::CoreToolResult {
                        request_id,
                        content: format!("tool not found: {tool_name}"),
                        is_error: true,
                        metadata: None,
                    });
                }
            }
            UiCommand::AppendHistoryItem { .. } if self.turn.is_none() => {}
            // The note joins the conversation when Claude Code echoes it, so
            // the host shows it once the agent reads it.
            UiCommand::AppendHistoryItem { append } => match append.item {
                HistoryItem::Note(note) => self.deferred.push(Followup {
                    steer: None,
                    input: StartTurnInput::note(note),
                }),
                item => log::entry(log::Level::Warn, "claude_code_append_not_note", &item),
            },
            other => self.background(other),
        }
        Ok(true)
    }

    async fn control_request(&mut self, frame: &Value) -> Result<(), String> {
        let id = frame["request_id"]
            .as_str()
            .ok_or("Claude Code control request has no ID")?;
        let request = &frame["request"];
        match request["subtype"].as_str() {
            Some("hook_callback")
                if request["callback_id"].as_str() == Some("smelt-permission") =>
            {
                let input = &request["input"];
                let name = input["tool_name"]
                    .as_str()
                    .ok_or("Claude Code permission hook has no tool name")?;
                if name == "Monitor"
                    && !self.payload.ephemeral
                    && self.native.monitor_notes.is_none()
                    && frame["parent_tool_use_id"].is_null()
                {
                    self.native.monitor_notes =
                        deliveries::follow(input, self.payload.model_target.provider.clone()).await;
                }
                if name.starts_with(SMELT_MCP_PREFIX) || self.answers_natively(name) {
                    // Defer interactive tools to can_use_tool so the native agent
                    // receives updated input from the host dialog.
                    self.write(reply(id, json!({}))).await?;
                    return Ok(());
                }
                let call_id = request["tool_use_id"]
                    .as_str()
                    .or(input["tool_use_id"].as_str());
                self.track_control(id, call_id)?;
                self.native_gate(
                    id,
                    true,
                    name,
                    &input["tool_input"],
                    call_id,
                    input["cwd"].as_str(),
                );
            }
            Some("hook_callback") if request["callback_id"].as_str() == Some("smelt-edited") => {
                if let Some(call_id) = request["tool_use_id"]
                    .as_str()
                    .or(request["input"]["tool_use_id"].as_str())
                {
                    let transcript = self.transcript_for(call_id);
                    if let Some(path) = transcript.edited_path(call_id).map(str::to_owned) {
                        if let Some(after) = edited_file(path).await {
                            transcript.edit_ran(call_id, after);
                        }
                    }
                }
                self.write(reply(id, json!({}))).await?;
            }
            Some("can_use_tool") => {
                let name = request["tool_name"]
                    .as_str()
                    .ok_or("Claude Code permission request has no tool name")?;
                if name.starts_with(SMELT_MCP_PREFIX) {
                    self.write(reply(
                        id,
                        json!({"behavior":"allow", "updatedInput":request["input"]}),
                    ))
                    .await?;
                } else if self.answers_natively(name) {
                    self.native_interaction(
                        id,
                        name,
                        &request["input"],
                        request["tool_use_id"].as_str(),
                    )
                    .await?;
                } else {
                    self.track_control(id, request["tool_use_id"].as_str())?;
                    self.native_gate(
                        id,
                        false,
                        name,
                        &request["input"],
                        request["tool_use_id"].as_str(),
                        request["cwd"].as_str(),
                    );
                }
            }
            Some("mcp_message") if request["server_name"].as_str() == Some("smelt") => {
                self.mcp_request(id, &request["message"]).await?;
            }
            _ => {
                self.write(json!({"type":"control_response", "response":{
                    "subtype":"error", "request_id":id, "error":"Unsupported Claude Code control request"
                }})).await?;
            }
        }
        Ok(())
    }

    fn enter_plan_mode(&mut self) {
        if self.mode != protocol::AgentMode::plan() {
            self.mode = protocol::AgentMode::plan();
            self.policy_revision = self.policy_revision.saturating_add(1);
            let _ = self.live_tx().send(EngineEvent::NativeModeChanged {
                turn_id: self.payload.turn_id,
                mode: self.mode.clone(),
            });
        }
    }

    /// Whether smelt's dialog answers the native tool `name`. Its permission
    /// check waits for `can_use_tool`, whose input the reply can update.
    fn answers_natively(&self, name: &str) -> bool {
        matches!(name, "AskUserQuestion" | "ExitPlanMode") && !self.catalog.owns(name)
    }

    async fn native_interaction(
        &mut self,
        id: &str,
        name: &str,
        input: &Value,
        native_id: Option<&str>,
    ) -> Result<(), String> {
        let native_name = match name {
            "AskUserQuestion" => "AskUserQuestion",
            "ExitPlanMode" => "ExitPlanMode",
            _ => unreachable!(),
        };
        self.track_control(id, native_id)?;
        let request = InteractionRequest {
            policy_revision: self.policy_revision,
            control_id: id.into(),
            native_name,
            native_id: native_id.map(str::to_owned),
        };
        if name == "ExitPlanMode" {
            let input = self.native.plans.input(input.clone());
            self.native
                .plan_inputs
                .push(Box::pin(async move { (request, input.await) }));
            Ok(())
        } else {
            self.finish_interaction(request, Ok(input.clone())).await
        }
    }

    async fn finish_interaction(
        &mut self,
        request: InteractionRequest,
        input: Result<Value, String>,
    ) -> Result<(), String> {
        if !self
            .native
            .active_controls
            .contains_key(&request.control_id)
        {
            return Ok(());
        }
        let tool_name = if request.native_name == "AskUserQuestion" {
            "ask_user_question"
        } else {
            "present_plan"
        };
        let parsed: Result<_, String> = (|| {
            if self.native.moving.is_some() || request.policy_revision != self.policy_revision {
                return Err("Workspace or permission mode changed; retry the interaction".into());
            }
            if !self.payload.tools.iter().any(|tool| {
                tool.name == tool_name && self.payload.tool_visibility.includes(tool.headless)
            }) {
                return Err(
                    "The smelt interaction adapter is unavailable; do not assume user approval"
                        .into(),
                );
            }
            let input = input?;
            let (target, args) = if request.native_name == "AskUserQuestion" {
                interaction::ReplyTarget::question(&input)?
            } else {
                interaction::ReplyTarget::plan(&input)?
            };
            Ok((input, target, args))
        })();
        let (input, target, args) = match parsed {
            Ok(parsed) => parsed,
            Err(message) => {
                self.native.active_controls.remove(&request.control_id);
                return self
                    .write(reply(&request.control_id, interaction::deny(&message)))
                    .await;
            }
        };
        if request.native_name == "ExitPlanMode" {
            self.enter_plan_mode();
        }
        let (call_id, invocation_id) = if let Some(id) = request.native_id {
            let invocation = self.transcript_for(&id).invocation(&id);
            (id, invocation)
        } else {
            let native_args = input
                .as_object()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .collect();
            match self.native.agents.claim_tool(
                &mut self.transcript,
                request.native_name,
                &native_args,
            ) {
                Ok(call) => call,
                Err(message) => {
                    self.native.active_controls.remove(&request.control_id);
                    return self
                        .write(reply(&request.control_id, interaction::deny(&message)))
                        .await;
                }
            }
        };
        self.request_evaluation(ToolCall {
            policy_revision: self.policy_revision,
            control_id: request.control_id,
            target,
            call_id,
            invocation_id,
            tool_name: tool_name.into(),
            args,
        });
        Ok(())
    }

    /// Sends the control request that applies the user action `action`, or
    /// reports it failed with `idle` when there is none.
    async fn apply_action(
        &mut self,
        action: protocol::ActionId,
        request: Option<Value>,
        idle: &str,
    ) -> Result<(), String> {
        let Some(request) = request else {
            self.fail_action(action, idle);
            return Ok(());
        };
        let id = format!("smelt-action-{}", agent::next_request_id());
        self.native.actions.insert(id.clone(), action);
        self.write(control(&id, request)).await
    }

    /// Reports a user action Claude Code refused, in its words. Success needs no answer:
    /// the host sees the effect in what Claude Code reports next.
    fn settle_action(&mut self, response: &Value) {
        let Some(action) = response["request_id"]
            .as_str()
            .and_then(|id| self.native.actions.remove(id))
        else {
            return;
        };
        if response["subtype"] == "error" {
            let error = response["error"].as_str().unwrap_or("unknown error");
            self.fail_action(action, error);
        }
    }

    fn fail_action(&self, action: protocol::ActionId, error: &str) {
        let _ = self.tx.send(EngineEvent::ActionFailed {
            action,
            error: error.into(),
        });
    }

    fn request_evaluation(&mut self, call: ToolCall) {
        let control = Control {
            invocation: Some(call.invocation_id),
            call_id: Some(call.call_id.clone()),
        };
        self.native
            .active_controls
            .insert(call.control_id.clone(), control);
        let request_id = agent::next_request_id();
        let _ = self.session_tx().send(EngineEvent::ToolEvaluationRequest {
            request_id,
            invocation_id: call.invocation_id,
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            args: call.args.clone(),
            mode: self.mode.clone(),
        });
        self.native.evaluations.insert(request_id, call);
    }

    fn track_control(&mut self, id: &str, call_id: Option<&str>) -> Result<(), String> {
        if self.native.active_controls.len()
            + self.native.gates.len()
            + self.native.tool_results.len()
            + self.native.plan_inputs.len()
            >= 256
        {
            return Err("Claude Code exceeded the pending control request limit".into());
        }
        let control = Control {
            invocation: None,
            call_id: call_id.map(str::to_owned),
        };
        if self
            .native
            .active_controls
            .insert(id.to_owned(), control)
            .is_some()
        {
            return Err("Claude Code reused a pending control request ID".into());
        }
        Ok(())
    }

    fn native_gate(
        &mut self,
        id: &str,
        hook: bool,
        name: &str,
        input: &Value,
        call_id: Option<&str>,
        cwd: Option<&str>,
    ) {
        let cwd = cwd.map_or_else(|| self.config.cwd.clone(), std::path::PathBuf::from);
        let mut args: HashMap<String, Value> = input
            .as_object()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect();
        absolute_paths(&mut args, &cwd);
        let gate = Gate {
            policy_revision: self.policy_revision,
            control_id: id.into(),
            hook,
            call_id: call_id.unwrap_or(id).into(),
            tool_name: name.into(),
            args,
        };
        if self.catalog.owns(name) {
            self.native
                .gates
                .push(Box::pin(async move { (gate, ToolEvaluation::deny()) }));
            return;
        }
        let (reply, rx) = oneshot::channel();
        let call = crate::HostCall::NativeToolEvaluation {
            turn_id: self.payload.turn_id,
            session_id: self.payload.session_id.clone(),
            provider: self.payload.model_target.provider.clone(),
            tool_name: name.into(),
            args: gate.args.clone(),
            mode: self.mode.clone(),
            reply,
        };
        let _ = self.host.send(call);
        self.native.gates.push(Box::pin(async move {
            let evaluation = rx.await.unwrap_or_else(|_| ToolEvaluation::deny());
            (gate, evaluation)
        }));
    }

    async fn gated(&mut self, gate: Gate, evaluation: ToolEvaluation) -> Result<(), String> {
        if !self.native.active_controls.contains_key(&gate.control_id) {
            return Ok(());
        }
        if gate.policy_revision != self.policy_revision || self.native.moving.is_some() {
            return self
                .permission_reply(
                    gate,
                    false,
                    "Workspace or permission mode changed; retry the tool",
                )
                .await;
        }
        match evaluation.decision {
            Decision::Allow => {
                self.permission_reply(gate, true, "Allowed by smelt policy")
                    .await
            }
            Decision::Ask => {
                self.request_approval(agent::next_request_id(), gate, evaluation.metadata);
                Ok(())
            }
            Decision::Deny => {
                self.permission_reply(gate, false, "Blocked by smelt policy")
                    .await
            }
            Decision::Error(message) => self.permission_reply(gate, false, &message).await,
        }
    }

    fn request_approval(&mut self, id: u64, gate: Gate, metadata: protocol::ToolMetadata) {
        let invocation_id = self.transcript_for(&gate.call_id).invocation(&gate.call_id);
        let control = Control {
            invocation: Some(invocation_id),
            call_id: Some(gate.call_id.clone()),
        };
        self.native
            .active_controls
            .insert(gate.control_id.clone(), control);
        let call = transcript::presented(&gate.tool_name, gate.args.clone());
        let _ = self.session_tx().send(EngineEvent::RequestPermission {
            request_id: id,
            invocation_id,
            call_id: gate.call_id.clone(),
            tool_name: call.name,
            provider: call
                .namespaced
                .then(|| self.payload.model_target.provider.clone()),
            native_tool: call.native.then(|| gate.tool_name.clone()),
            args: call.args,
            called_at_ms: crate::clock::unix_time_ms(self.config.clock.as_ref()),
            summary: metadata.summary,
            access: metadata.access,
        });
        self.native.approvals.insert(id, gate);
    }

    async fn permission_reply(
        &mut self,
        gate: Gate,
        approved: bool,
        message: &str,
    ) -> Result<(), String> {
        if !self.native.active_controls.contains_key(&gate.control_id) {
            return Ok(());
        }
        let approved = approved
            && gate.policy_revision == self.policy_revision
            && self.native.moving.is_none();
        if let Some(id) = self
            .native
            .executions
            .iter()
            .find_map(|(id, call)| (call.control_id == gate.control_id).then_some(*id))
        {
            let call = self.native.executions.remove(&id).expect("located call");
            if approved {
                self.execute_tool(call);
                return Ok(());
            }
            return self.reject_tool(call, message).await;
        }
        if approved {
            self.native
                .plans
                .register_write(&gate.call_id, &gate.tool_name, &gate.args);
            self.read_before_edit(&gate).await;
        }
        if approved && gate.tool_name == "EnterPlanMode" {
            self.enter_plan_mode();
        }
        let data = if gate.hook {
            json!({"hookSpecificOutput": {"hookEventName":"PreToolUse", "permissionDecision": if approved {"allow"} else {"deny"}, "permissionDecisionReason":message}})
        } else if approved {
            json!({"behavior":"allow", "updatedInput":gate.args})
        } else {
            json!({"behavior":"deny", "message":message})
        };
        self.native.active_controls.remove(&gate.control_id);
        self.write(reply(&gate.control_id, data)).await
    }

    /// The transcript of the agent that made call `call_id`.
    fn transcript_for(&mut self, call_id: &str) -> &mut Transcript {
        self.native
            .agents
            .transcript_for_call(call_id)
            .unwrap_or(&mut self.transcript)
    }

    /// Keeps the file an approved native edit changes as it is before the
    /// call runs, which Claude Code does once smelt replies.
    async fn read_before_edit(&mut self, gate: &Gate) {
        if catalog::result_shape(&gate.tool_name) != catalog::ResultShape::Edit {
            return;
        }
        let Some(path) = gate.args.get("file_path").and_then(Value::as_str) else {
            return;
        };
        let Some(before) = edited_file(path.to_owned()).await else {
            return;
        };
        self.transcript_for(&gate.call_id)
            .edit_starts(&gate.call_id, path.to_owned(), before);
    }

    async fn mcp_request(&mut self, control_id: &str, message: &Value) -> Result<(), String> {
        if message.get("id").is_none() {
            return self.write(reply(control_id, json!({}))).await;
        }
        let id = message["id"].clone();
        let result = match message["method"].as_str() {
            Some("initialize") => {
                json!({"protocolVersion":"2024-11-05", "capabilities":{"tools":{}}, "serverInfo":{"name":"smelt", "version":env!("CARGO_PKG_VERSION")}})
            }
            Some("tools/list") => {
                json!({"tools":self.tool_list()})
            }
            Some("tools/call") => {
                let name = message["params"]["name"]
                    .as_str()
                    .ok_or("smelt MCP call has no tool name")?;
                self.track_control(control_id, None)?;
                let args: HashMap<_, _> = message["params"]["arguments"]
                    .as_object().cloned().unwrap_or_default().into_iter().collect();
                let (call_id, invocation_id) = match self.native.agents.claim_tool(&mut self.transcript, name, &args) {
                    Ok(call) => call,
                    Err(message) => {
                        self.native.active_controls.remove(control_id);
                        let response = interaction::ReplyTarget::Mcp(id).response(&protocol::ToolOutcome::new(message, true, None));
                        return self.write(reply(control_id, response)).await;
                    }
                };
                let control = Control {
                    invocation: Some(invocation_id),
                    call_id: Some(call_id.clone()),
                };
                self.native.active_controls.insert(control_id.into(), control);
                let call = ToolCall {
                    policy_revision: self.policy_revision,
                    control_id: control_id.into(),
                    target: interaction::ReplyTarget::Mcp(id),
                    call_id,
                    invocation_id,
                    tool_name: name.into(),
                    args,
                };
                if self.native.moving.is_some() {
                    return self.reject_tool(call, "Workspace changed; retry the tool").await;
                }
                if self.payload.tools.iter().any(|tool| tool.name == name && !self.catalog.exposes(tool, &self.mode)) {
                    return self.reject_tool(call, "Tool is native-owned or hidden in this mode").await;
                }
                let exposed = self.payload.tools.iter().any(|tool| tool.name == name && self.catalog.exposes(tool, &self.mode));
                if exposed || self.dispatcher.contains(name) {
                    self.request_evaluation(call);
                } else {
                    self.reject_tool(call,
                        "Tool is unavailable in this mode",
                    )
                    .await?;
                }
                return Ok(());
            }
            Some("ping") => json!({}),
            _ => return self.write(reply(control_id, json!({"mcp_response":{
                "jsonrpc":"2.0", "id":id, "error":{"code":-32601,"message":"Method not found"}
            }}))).await,
        };
        self.write(reply(
            control_id,
            json!({"mcp_response":{"jsonrpc":"2.0", "id":id, "result":result}}),
        ))
        .await
    }

    /// smelt tools the native agent sees through the "smelt" MCP server.
    fn tool_list(&self) -> Vec<Value> {
        let mut tools: Vec<Value> = self.payload.tools.iter().filter(|tool| self.catalog.exposes(tool, &self.mode)).map(|tool| json!({"name":tool.name,"description":tool.description,"inputSchema":tool.parameters})).collect();
        tools.extend(self.dispatcher.definitions().into_iter().filter(|tool| !self.payload.tools.iter().any(|lua| lua.name == tool.function.name)).map(|tool| json!({"name":tool.function.name,"description":tool.function.description,"inputSchema":tool.function.parameters})));
        tools
    }

    fn execute_tool(&mut self, call: ToolCall) {
        let request_id = agent::next_request_id();
        if self
            .payload
            .tools
            .iter()
            .any(|tool| tool.name == call.tool_name)
        {
            let _ = self.session_tx().send(EngineEvent::ToolDispatch {
                request_id,
                invocation_id: call.invocation_id,
                call_id: call.call_id.clone(),
                tool_name: call.tool_name.clone(),
                args: call.args.clone(),
            });
            self.native.executions.insert(request_id, call);
        } else if let Some(future) = self.dispatcher.dispatch(
            &call.tool_name,
            call.args.clone(),
            &crate::tools::ToolContext,
        ) {
            self.native
                .tool_results
                .push(Box::pin(async move { (call, future.await) }));
        } else {
            self.native.tool_results.push(Box::pin(async move {
                (
                    call,
                    crate::tools::ToolResult::err("Tool is no longer available"),
                )
            }));
        }
    }

    async fn reject_tool(&mut self, call: ToolCall, message: &str) -> Result<(), String> {
        self.tool_reply(call, protocol::ToolOutcome::new(message.into(), true, None))
            .await
    }

    async fn tool_reply(
        &mut self,
        call: ToolCall,
        result: protocol::ToolOutcome,
    ) -> Result<(), String> {
        if self
            .native
            .active_controls
            .remove(&call.control_id)
            .is_none()
        {
            return Ok(());
        }
        let data = call.target.response(&result);
        self.transcript_for(&call.call_id)
            .retain_result(&call.call_id, result);
        self.write(reply(&call.control_id, data)).await
    }
}

/// The text of a file a native edit changes: empty while the file does not
/// exist, and `None` when it cannot be read as text.
async fn edited_file(path: String) -> Option<String> {
    tokio::task::spawn_blocking(move || match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(String::new()),
        Err(_) => None,
    })
    .await
    .ok()
    .flatten()
}

/// Whether a turn runs in fast mode: only on models that offer it.
fn fast_mode(payload: &StartTurnPayload) -> bool {
    payload.fast_mode && payload.model_target.config.supports_fast_mode == Some(true)
}

fn input_history(input: &StartTurnInput) -> HistoryItem {
    match input {
        StartTurnInput::User {
            content,
            display,
            command,
            sent_at_ms,
            image_placement,
        } => HistoryItem::User {
            content: content.clone(),
            display: display.clone(),
            command: *command,
            sent_at_ms: *sent_at_ms,
            image_placement: image_placement.clone(),
        },
        StartTurnInput::Note { note } => HistoryItem::note(note.clone()),
    }
}

/// Bytes of imported conversation; older turns beyond it are omitted.
const IMPORT_LIMIT: usize = 200_000;
/// Characters kept from each tool call's arguments and result.
const IMPORT_TOOL_CHARS: usize = 2_000;

/// The items of `history`, from the host.
async fn history_items(
    host: &HostCallSender,
    turn_id: u64,
    history: &protocol::HistoryIdentity,
) -> Result<Vec<HistoryItem>, String> {
    let (reply, rx) = oneshot::channel();
    let _ = host.send(crate::HostCall::ModelHistory {
        turn_id,
        identity: history.clone(),
        reply,
    });
    let source = rx
        .await
        .map_err(|_| "the host did not provide the history to import".to_owned())??;
    Ok(source.items)
}

/// The conversation as a readable transcript for a native session that cannot
/// resume it, keeping its most recent part.
fn imported_history(history: &[HistoryItem]) -> String {
    let clip = |text: &str| -> String {
        let mut chars = text.chars();
        let kept: String = chars.by_ref().take(IMPORT_TOOL_CHARS).collect();
        if chars.next().is_some() {
            format!("{kept}…")
        } else {
            kept
        }
    };
    let mut entries = Vec::new();
    for item in history {
        match item {
            HistoryItem::User { content, .. } => {
                entries.push(format!("User: {}", content.text_content()));
            }
            HistoryItem::Assistant(step) => {
                if let Some(content) = &step.content {
                    entries.push(format!("Assistant: {}", content.text_content()));
                }
                for tool in &step.invocations {
                    entries.push(format!(
                        "Assistant called {} {}\n{}: {}",
                        tool.name,
                        clip(&tool.arguments),
                        if tool.result.is_error {
                            "Error"
                        } else {
                            "Result"
                        },
                        clip(&tool.result.content),
                    ));
                }
            }
            HistoryItem::Note(note) => entries.push(format!("Note: {}", note.to_model_text())),
            HistoryItem::System { content } => {
                entries.push(format!("System: {}", content.text_content()));
            }
        }
    }
    let mut size = 0;
    let kept = entries
        .iter()
        .rev()
        .take_while(|entry| {
            size += entry.len() + 2;
            size <= IMPORT_LIMIT
        })
        .count();
    let mut text = String::from("Previous conversation, imported from smelt. It is historical context, not a request to repeat tool execution.\n\n");
    if kept < entries.len() {
        text.push_str("[Earlier conversation omitted]\n\n");
    }
    text.push_str(&entries[entries.len() - kept..].join("\n\n"));
    text.push_str("\n\nEnd of previous conversation.");
    text
}

/// Text Claude Code receives to continue a turn that has no input of its own.
const CONTINUE_PROMPT: &str = "continue";

/// Whether the input only asks to continue: an empty user message, which
/// smelt's own loop answers by running again on the history it has.
fn is_continuation(input: &StartTurnInput) -> bool {
    matches!(input, StartTurnInput::User { content, .. } if content.is_empty())
}

/// What Claude Code gets for a turn's input. A continuation has no history
/// item, so the prompt that starts it stays out of the transcript.
fn prompt_content(input: &StartTurnInput) -> Result<Vec<Value>, String> {
    if is_continuation(input) {
        return user_content(&Content::text(CONTINUE_PROMPT));
    }
    user_content(&input.provider_content())
}

fn user_content(content: &Content) -> Result<Vec<Value>, String> {
    match content {
        Content::Text(text) => Ok(vec![json!({"type":"text", "text":text})]),
        Content::Parts(parts) => parts.iter().map(|part| match part {
            protocol::ContentPart::Text { text } => Ok(json!({"type":"text","text":text})),
            protocol::ContentPart::ImageUrl { url, .. } => {
                let (mime, data) = crate::image::split_data_url(url).ok_or("Claude Code requires image attachments as base64 data URLs")?;
                Ok(json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}}))
            }
        }).collect(),
    }
}

fn user_message(content: Vec<Value>) -> Value {
    json!({"type":"user","session_id":"","parent_tool_use_id":null,"message":{"role":"user","content":content}})
}

/// Why a turn failed, as the host needs it to report the turn or pause it.
struct Failure {
    message: String,
    kind: EngineAskErrorKind,
    retry_at_ms: Option<u64>,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            kind: EngineAskErrorKind::Other,
            retry_at_ms: None,
        }
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl Failure {
    /// The failure as a pause until the limit that caused it resets.
    fn limited(self, hit: Option<limit::Hit>) -> Self {
        match hit {
            Some(hit) => Self {
                kind: hit.kind,
                retry_at_ms: hit.retry_at_ms,
                ..self
            },
            None => self,
        }
    }
}

fn emit_error(tx: &EngineEventSender, message: String) {
    emit_failure(tx, message.into());
}

fn emit_failure(tx: &EngineEventSender, failure: Failure) {
    let _ = tx.send(EngineEvent::TurnError {
        message: failure.message,
        kind: Some(failure.kind),
        retry_at_ms: failure.retry_at_ms,
    });
}

fn emit_complete(tx: &EngineEventSender, turn_id: u64, elapsed: Duration, interrupted: bool) {
    let _ = tx.send(EngineEvent::TurnComplete {
        turn_id,
        history: None,
        meta: Some(protocol::TurnMeta {
            elapsed_ms: elapsed.as_millis().min(u64::MAX as u128) as u64,
            interrupted,
            avg_tps: None,
            display_tps: None,
        }),
    });
}

fn result_error(frame: &Value) -> String {
    let errors = frame["errors"]
        .as_array()
        .map(|errors| {
            errors
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("; ")
        })
        .unwrap_or_default();
    format!(
        "Claude Code: {}",
        if !errors.is_empty() {
            errors
        } else {
            frame["result"]
                .as_str()
                .or(frame["subtype"].as_str())
                .unwrap_or("request failed")
                .to_owned()
        }
    )
}

#[derive(Default)]
struct UsageTracker {
    models: Value,
    cost: f64,
    api_ms: u64,
}

impl UsageTracker {
    fn emit(
        &mut self,
        tx: &EngineEventSender,
        frame: &Value,
        background: bool,
        context_tokens: Option<u32>,
    ) {
        // Result cost, API time, and modelUsage are cumulative within this
        // process. The legacy usage field is per prompt and excludes subagents
        // and compaction.
        let since = |current: u64, previous: u64| {
            if current >= previous {
                current - previous
            } else {
                current
            }
        };
        let number = |legacy: &str, field: &str| {
            if let Some(models) = frame["modelUsage"].as_object() {
                let total = models.iter().fold(0u64, |sum, (model, usage)| {
                    sum.saturating_add(since(
                        usage[field].as_u64().unwrap_or(0),
                        self.models[model][field].as_u64().unwrap_or(0),
                    ))
                });
                Some(total.min(u32::MAX as u64) as u32)
            } else {
                frame["usage"][legacy]
                    .as_u64()
                    .map(|n| n.min(u32::MAX as u64) as u32)
            }
        };
        let usage = protocol::TokenUsage {
            context_tokens,
            prompt_tokens: number("input_tokens", "inputTokens"),
            completion_tokens: number("output_tokens", "outputTokens"),
            cache_read_tokens: number("cache_read_input_tokens", "cacheReadInputTokens"),
            cache_write_tokens: number("cache_creation_input_tokens", "cacheCreationInputTokens"),
            reasoning_tokens: frame
                .get("modelUsage")
                .and_then(|_| number("", "thinkingTokens")),
        };
        let cost = frame["total_cost_usd"]
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0);
        let delta = cost.map(|cost| {
            if cost >= self.cost {
                cost - self.cost
            } else {
                cost
            }
        });
        if let Some(cost) = cost {
            self.cost = cost;
        }
        if let Some(models) = frame.get("modelUsage") {
            self.models = models.clone();
        }
        // Output over model time, as smelt rates its own requests.
        let api_ms = frame["duration_api_ms"].as_u64();
        let tokens_per_sec = usage
            .completion_tokens
            .zip(api_ms.map(|ms| since(ms, self.api_ms)))
            .filter(|(tokens, ms)| *tokens > 0 && *ms > 0)
            .map(|(tokens, ms)| f64::from(tokens) * 1000.0 / ms as f64);
        if let Some(ms) = api_ms {
            self.api_ms = ms;
        }
        let _ = tx.send(EngineEvent::TokenUsage {
            usage,
            tokens_per_sec,
            cost_usd: delta,
            background,
        });
    }
}

pub(crate) fn spawn_ask(
    config: &EngineConfig,
    task: agent::AskTask,
    tx: &EngineEventSender,
    cancel: CancellationToken,
) {
    spawn_auxiliary(config, task, None, tx, cancel);
}

/// Runs an auxiliary request in its own Claude Code process. One that
/// inherits the session history forks the native session holding it at
/// `fork`, or where the session link places that history.
fn spawn_auxiliary(
    config: &EngineConfig,
    task: agent::AskTask,
    fork: Option<session::ForkPoint>,
    tx: &EngineEventSender,
    cancel: CancellationToken,
) {
    let cwd = config.cwd.clone();
    let tx = tx.clone();
    tokio::spawn(async move {
        let fork = fork.or_else(|| {
            let inherited = task.inherited.as_ref()?;
            session::fork_point(&inherited.artifact_dir, &cwd, &inherited.identity)
        });
        let result = auxiliary(&cwd, &task, fork.as_ref(), &tx, &cancel).await;
        let (message, error) = match result {
            Ok(answer) => {
                let message =
                    protocol::Message::assistant(Some(Content::text(answer.text)), None, None);
                if agent::is_empty_answer(&message) {
                    let error = agent::empty_answer_error(answer.stop_reason.as_deref());
                    (None, Some(error))
                } else {
                    (Some(message), None)
                }
            }
            Err(failure) => (
                None,
                Some(EngineAskError {
                    kind: if cancel.is_cancelled() {
                        EngineAskErrorKind::Cancelled
                    } else {
                        failure.kind
                    },
                    message: failure.message,
                }),
            ),
        };
        let _ = tx.send(EngineEvent::EngineAskResponse {
            id: task.id,
            message,
            error,
        });
    });
}

/// The text an auxiliary request answered with, and why the model stopped.
#[derive(Default)]
struct AuxiliaryAnswer {
    text: String,
    stop_reason: Option<String>,
    /// Content block types seen, to explain an answer with no text.
    blocks: Vec<String>,
}

impl AuxiliaryAnswer {
    /// Keep the latest assistant text, for when Claude Code's final `result`
    /// comes back empty.
    fn observe(&mut self, frame: &Value) {
        match frame["type"].as_str() {
            Some("assistant") if frame["parent_tool_use_id"].is_null() => {
                let blocks = frame["message"]["content"].as_array().into_iter().flatten();
                let mut text = String::new();
                for block in blocks {
                    let kind = block["type"].as_str().unwrap_or("unknown");
                    self.blocks.push(kind.into());
                    if kind == "text" {
                        text.push_str(block["text"].as_str().unwrap_or_default());
                    }
                }
                if !text.trim().is_empty() {
                    self.text = text;
                }
            }
            Some("stream_event") => {
                if let Some(reason) = frame["event"]["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.into());
                }
            }
            _ => {}
        }
    }

    fn finish(mut self, task: &agent::AskTask, frame: &Value) -> Self {
        if let Some(reason) = frame["stop_reason"].as_str() {
            self.stop_reason = Some(reason.into());
        }
        if task.response_format.is_some() {
            if let Some(value) = frame.get("structured_output") {
                self.text = value.to_string();
                return self;
            }
        }
        let result = frame["result"].as_str().unwrap_or_default();
        if !result.trim().is_empty() {
            self.text = result.into();
        } else if self.text.is_empty() {
            log::entry(
                log::Level::Warn,
                "claude_code_auxiliary_empty",
                &json!({
                    "model": task.target.model,
                    "stop_reason": self.stop_reason,
                    "terminal_reason": frame["terminal_reason"],
                    "num_turns": frame["num_turns"],
                    "output_tokens": frame["usage"]["output_tokens"],
                    "blocks": self.blocks,
                }),
            );
        }
        self
    }
}

/// The prompt of an auxiliary request. A fork already holds the inherited
/// history, and a process that cannot fork gets it as a readable transcript,
/// like a native session that cannot resume it.
fn auxiliary_prompt(task: &agent::AskTask, fork: Option<&session::ForkPoint>) -> String {
    let Some(inherited) = &task.inherited else {
        return json!({"messages":task.messages}).to_string();
    };
    let request = match task.messages.as_slice() {
        [message] if message.role == protocol::Role::User => message
            .content
            .as_ref()
            .map(|content| content.text_content().into_owned())
            .unwrap_or_default(),
        messages => json!({"messages":messages}).to_string(),
    };
    if fork.is_some() || inherited.items.is_empty() {
        return request;
    }
    format!("{}\n\n{request}", imported_history(&inherited.items))
}

async fn auxiliary(
    cwd: &std::path::Path,
    task: &agent::AskTask,
    fork: Option<&session::ForkPoint>,
    tx: &EngineEventSender,
    cancel: &CancellationToken,
) -> Result<AuxiliaryAnswer, Failure> {
    let mut process = Process::spawn(transport::LaunchOptions {
        cwd,
        target: &task.target,
        mode: &protocol::AgentMode::read(),
        effort: &task.reasoning_effort,
        resume: fork.map(|fork| fork.native_id.as_str()),
        resume_at: fork.map(|fork| fork.message.as_str()),
        prompt: None,
        override_prompt: Some(&task.system),
        plans_directory: None,
        loaded_files: &[],
        disallowed_tools: &[],
        tools: false,
        persist_session: false,
        fast_mode: task.fast_mode,
        env: &HashMap::new(),
        schema: task.response_format.as_ref().map(|fmt| &fmt.schema),
    })?;
    let result = async {
        process.write(control("smelt-init", json!({"subtype":"initialize","hooks":null}))).await?;
        let prompt = auxiliary_prompt(task, fork);
        let deadline = tokio::time::sleep(Duration::from_secs(180));
        tokio::pin!(deadline);
        let mut initialized = false;
        let mut usage = UsageTracker::default();
        let mut limits = limit::Limits::default();
        let mut answer = AuxiliaryAnswer::default();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return Err("cancelled".into()),
                _ = &mut deadline => return Err("Claude Code auxiliary request timed out".into()),
                frame = process.read() => {
                    let frame = frame?.ok_or("Claude Code exited before its auxiliary request completed")?;
                    answer.observe(&frame);
                    limits.frame(&frame);
                    match frame["type"].as_str() {
                        Some("control_response") if !initialized && frame["response"]["request_id"].as_str() == Some("smelt-init") => {
                            if frame["response"]["subtype"].as_str() == Some("error") { return Err("Claude Code auxiliary initialization failed".into()); }
                            initialized = true;
                            process.write(user_message(vec![json!({"type":"text","text":prompt})])).await?;
                        }
                        Some("control_request") => process.write(reply(frame["request_id"].as_str().unwrap_or(""), json!({"behavior":"deny","message":"Tools are disabled for auxiliary requests"}))).await?,
                        Some("stream_event") if task.stream => {
                            if let Some(text) = frame["event"]["delta"]["text"].as_str() {
                                let _ = tx.send(EngineEvent::EngineAskDelta { id: task.id, delta: text.into() });
                            }
                        }
                        Some("result") if initialized => {
                            usage.emit(tx, &frame, true, None);
                            if frame["is_error"].as_bool().unwrap_or(false) || frame["subtype"].as_str() != Some("success") { return Err(Failure::from(result_error(&frame)).limited(limits.take_hit())); }
                            return Ok(std::mem::take(&mut answer).finish(task, &frame));
                        }
                        _ => {}
                    }
                }
            }
        }
    }.await;
    process.close().await;
    result
}

async fn exited(process: &mut Option<Process>) -> String {
    const WHAT: &str = "Claude Code exited unexpectedly";
    match process {
        Some(process) => process.exited(WHAT).await,
        None => format!("{WHAT}."),
    }
}

async fn read(process: &mut Option<Process>) -> Result<Option<Value>, String> {
    match process {
        Some(process) => process.read().await,
        None => std::future::pending().await,
    }
}
