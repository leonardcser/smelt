//! Deterministic simulation of the Claude Code agent backend.
//!
//! The engine drives an in-process Claude Code instead of the installed one:
//! its launcher connects the session to pipes whose other end this harness
//! plays. Inputs interleave what the user does (turns, steers, notes,
//! cancels, mode and model changes, permission answers) with what Claude
//! Code sends (stream-json messages, control requests and answers,
//! background tasks, limits, compaction, malformed lines and exits). Tokio
//! runs on paused virtual time on one thread, so equal inputs replay equal
//! event traces.
//!
//! Oracles check what the TUI relies on: each turn ends exactly once, turn
//! events and history deltas belong to the open turn and extend history
//! without gaps, steers and notes join history at most once and in order,
//! queued prompts of a cancelled turn leave Claude Code's queue, every
//! control request is answered once, and a settled session holds nothing
//! back and does not report work.

mod events;
mod generate;
mod oracle;
mod peer;
mod transport;
mod wire;

use crate::history::Json;
use arbitrary::Arbitrary;
use engine::{EngineConfig, EngineHandle, EngineOutput, HostCall};
use protocol::clock::VirtualClock;
use protocol::{
    AgentMode, Content, ContentPart, Decision, EngineEvent, HistoryAppend, HistoryAppendPolicy,
    HistoryItem, HistoryNote, InvocationId, ModelConfig, ModelHistorySource, ModelTarget,
    ReasoningEffort, StartTurnInput, StartTurnPayload, SteerId, ToolDef, ToolEvaluation,
    ToolExecutionMode, ToolMetadata, ToolVisibility, TurnEvent, TurnHistory, UiCommand,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::DuplexStream;
use tokio::sync::{mpsc, oneshot};
use transport::{Launched, Launcher};

const MAX_OPS: usize = 64;
const MAX_TOOLS_PER_MESSAGE: usize = 3;
const QUIESCENCE_IDLE_YIELDS: u32 = 24;
const QUIESCENCE_ROUND_LIMIT: u32 = 20_000;
const SETTLE_ROUNDS: u32 = 24;
const SETTLE_STEP: Duration = Duration::from_secs(20);
/// Claude Code's session ID; a valid one, so smelt links the session.
const NATIVE_SESSION: &str = "12345678-1234-4234-8234-123456789abc";
const PROVIDER: &str = "claude-code";
const SESSION: &str = "sim-session";
const MODELS: [&str; 2] = ["sonnet", "opus"];
const MODES: [&str; 4] = ["read", "plan", "write", "yolo"];
/// The file native edits change, tab-indented like the regressions it covers.
const EDITED_FILE: &str = "loop.go";
const EDITED_BEFORE: &str = "func main() {\n\ta := 1\n}\n";
const EDITED_AFTER: &str = "func main() {\n\ta := 10\n}\n";
/// Workspaces a move goes to, below the scenario's root.
const WORKSPACES: [&str; 3] = ["ws0", "ws1", "ws2"];
/// The native tools calls name. `mcp__smelt__sim_tool` reaches smelt's own tool.
const TOOLS: [&str; 14] = [
    "Bash",
    "Read",
    "Edit",
    "Write",
    "Agent",
    "ToolSearch",
    "AskUserQuestion",
    "ExitPlanMode",
    "EnterPlanMode",
    "TaskStop",
    "Monitor",
    "Glob",
    "SendMessage",
    "mcp__smelt__sim_tool",
];

// ---------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Input {
    setup: Setup,
    policy: Policy,
    ops: Vec<Op>,
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
struct Setup {
    ephemeral: bool,
    headless: bool,
    /// Whether the model calls tools; without them Claude Code runs bare.
    no_tools: bool,
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
struct Policy {
    /// How the host answers native tool evaluations.
    native: Answer,
    /// How the host answers smelt tool evaluations.
    smelt: Answer,
    /// How the user answers permission prompts.
    permission: Answer,
    /// How smelt tools Claude Code calls finish.
    dispatch: Answer,
}

#[derive(Arbitrary, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Answer {
    Yes,
    No,
    Ask,
    Hold,
}

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
struct ToolSpec {
    tool: u8,
    arg: u8,
    /// Reuse the ID of an earlier call.
    reuse: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Op {
    // What the user does.
    Start {
        kind: u8,
        words: u8,
        model: u8,
        effort: u8,
        fast: bool,
    },
    Steer {
        words: u8,
    },
    Withdraw {
        pick: u8,
    },
    Note {
        words: u8,
    },
    Cancel,
    SetMode {
        mode: u8,
    },
    SetModel {
        model: u8,
    },
    SetEffort {
        effort: u8,
    },
    SetFast {
        on: bool,
    },
    Move {
        workspace: u8,
    },
    StopAgent {
        pick: u8,
    },
    StopShell {
        pick: u8,
    },
    ReadShell {
        pick: u8,
    },
    Background {
        pick: u8,
    },
    Resolve {
        slot: u8,
        outcome: u8,
    },
    Advance {
        centis: u16,
    },
    End,
    // What Claude Code sends.
    Init {
        ok: bool,
    },
    Reply {
        pick: u8,
        how: u8,
    },
    Take {
        pick: u8,
        how: u8,
    },
    State {
        state: u8,
    },
    Stream {
        op: u8,
        words: u8,
    },
    Assistant {
        text: Option<u8>,
        thinking: Option<u8>,
        tools: Vec<ToolSpec>,
        usage: bool,
    },
    ApiError {
        limit: u8,
    },
    RateLimit {
        rejected: bool,
        resets_in: u16,
    },
    ToolResult {
        pick: u8,
        outcome: u8,
    },
    Hook {
        pick: u8,
    },
    CanUse {
        pick: u8,
    },
    Edited {
        pick: u8,
    },
    Mcp {
        kind: u8,
    },
    CancelControl {
        pick: u8,
    },
    Result {
        kind: u8,
    },
    Compact {
        phase: u8,
        tokens: u16,
    },
    TaskStart {
        agent: bool,
        pick: u8,
        background: bool,
        restart: bool,
    },
    TaskUpdate {
        pick: u8,
        patch: u8,
    },
    TaskNotify {
        pick: u8,
        status: u8,
        waiting: u8,
    },
    TaskProgress {
        pick: u8,
    },
    TasksChanged {
        mask: u8,
    },
    Child {
        pick: u8,
        kind: u8,
    },
    PeerMessage {
        words: u8,
        repeat: bool,
    },
    Mutate {
        base: u8,
        key: u8,
        value: Json,
    },
    Garbage {
        kind: u8,
    },
    Exit,
}

// ---------------------------------------------------------------------------
// Running a scenario
// ---------------------------------------------------------------------------

/// Run one scenario against the Claude Code backend and check every oracle.
pub fn run(input: Input) {
    simulate(input, false, drop);
}

/// Run a scenario and return its normalized event trace, for determinism checks.
pub fn trace(input: Input) -> Vec<String> {
    simulate(input, true, |sim| sim.trace)
}

fn simulate<T>(input: Input, record_trace: bool, finish: impl FnOnce(Sim) -> T) -> T {
    crate::runtime::with_engine_runtime(async move |root| {
        let mut sim = Sim::new(input, root);
        sim.record_trace = record_trace;
        sim.run().await;
        finish(sim)
    })
}

// ---------------------------------------------------------------------------
// The in-process Claude Code
// ---------------------------------------------------------------------------

/// A user message smelt wrote that Claude Code has not taken.
struct Message {
    uuid: Option<String>,
    marker: Option<String>,
    followup: bool,
    message: Value,
}

/// A control request Claude Code sent smelt.
struct Own {
    id: String,
    /// It asks whether a native tool may run, which smelt's policy decides.
    gate: bool,
    answers: u32,
    cancelled: bool,
}

struct Call {
    id: String,
    name: &'static str,
    args: Value,
    /// The launch call of the agent that made it; `None` for the main agent.
    parent: Option<String>,
    done: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Block {
    Text,
    Thinking,
    Tool,
}

struct Stream {
    message: String,
    next_index: u64,
    open: Vec<(u64, Block)>,
}

struct Task {
    id: String,
    agent: bool,
    launch: Option<String>,
    background: bool,
    /// Claude Code still runs it.
    live: bool,
    /// smelt tracks it: started, or listed among background tasks.
    tracked: bool,
    run: u32,
    /// A patch already gave it a final status.
    patched_terminal: bool,
    /// Its run already reported.
    reported: bool,
    /// The main agent launched it, so its reports join the main transcript.
    root_owned: bool,
}

struct Peer {
    lines: mpsc::UnboundedReceiver<String>,
    reader: tokio::task::JoinHandle<()>,
    stdout: Option<DuplexStream>,
    cwd: PathBuf,
    /// smelt closed its end.
    closed: bool,
    initialized: bool,
    /// smelt's control requests not answered yet, in arrival order.
    requests: Vec<(String, Value)>,
    /// While the directory change awaits a reply, results belong to the move.
    move_request: Option<String>,
    inbox: Vec<Message>,
    own: Vec<Own>,
    calls: Vec<Call>,
    stream: Option<Stream>,
    compacting: bool,
    tasks: Vec<Task>,
    /// Claude Code works on something.
    busy: bool,
    /// smelt interrupted Claude Code, which still owes the result.
    interrupted: bool,
}

impl Peer {
    fn new(launched: Launched) -> Self {
        Self {
            lines: launched.lines,
            reader: launched.reader,
            stdout: Some(launched.stdout),
            cwd: launched.cwd,
            closed: false,
            initialized: false,
            requests: Vec::new(),
            move_request: None,
            inbox: Vec::new(),
            own: Vec::new(),
            calls: Vec::new(),
            stream: None,
            compacting: false,
            tasks: Vec::new(),
            busy: false,
            interrupted: false,
        }
    }

    fn alive(&self) -> bool {
        self.stdout.is_some() && !self.closed
    }

    /// What Claude Code waits on or owes; a settled peer has none of it.
    fn outstanding(&self) -> Vec<String> {
        let mut owed = Vec::new();
        owed.extend(self.requests.iter().map(|(id, _)| format!("request {id}")));
        owed.extend(
            self.own
                .iter()
                .filter(|own| own.answers == 0 && !own.cancelled)
                .map(|own| format!("control {}", own.id)),
        );
        owed.extend(self.inbox.iter().map(|m| format!("message {:?}", m.marker)));
        owed.extend(
            self.tasks
                .iter()
                .filter(|task| task.live)
                .map(|task| format!("task {}", task.id)),
        );
        if self.busy {
            owed.push("busy".into());
        }
        owed
    }
}

// ---------------------------------------------------------------------------
// Host model
// ---------------------------------------------------------------------------

enum Pending {
    NativeEval(oneshot::Sender<ToolEvaluation>),
    SmeltEval(u64),
    Permission {
        request_id: u64,
        native: bool,
    },
    Dispatch {
        request_id: u64,
        invocation_id: InvocationId,
        call_id: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Complete,
    Interrupted,
    Error,
}

struct Turn {
    id: u64,
    marker: Option<String>,
    outcome: Option<Outcome>,
    cancelled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SteerAnswer {
    Steered,
    Withdrawn,
}

struct SteerRecord {
    id: SteerId,
    marker: String,
    turn: u64,
    answer: Option<SteerAnswer>,
}

/// A note that must join history once: smelt took it, or Claude Code sent it.
struct Expected {
    marker: String,
    kind: NoteKind,
}

#[derive(Debug, PartialEq, Eq)]
enum NoteKind {
    PeerMessage,
    SentNote,
    BackgroundReport,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// The plain channel: the open turn's events.
    Turn,
    /// Wrapped in `NativeSessionEvent`: the session's events outside a turn.
    Session,
}

struct Tool {
    /// The turn the tool started in, for a tool started on the turn channel.
    turn: Option<u64>,
    finished: bool,
}

struct Sim {
    setup: Setup,
    policy: Policy,
    ops: Vec<Op>,
    handle: EngineHandle,
    clock: Arc<VirtualClock>,
    launcher: Arc<Launcher>,
    peer: Option<Peer>,
    root: PathBuf,
    mode: AgentMode,
    model: usize,
    pending: Vec<Pending>,
    history: Vec<HistoryItem>,
    turns: Vec<Turn>,
    active: Option<u64>,
    steers: Vec<SteerRecord>,
    /// Steers Claude Code echoed while smelt held them, in echo order.
    echoed: Vec<SteerId>,
    /// Native tool calls the policy or the user allowed and smelt has not
    /// reported to Claude Code as allowed.
    grants: u32,
    /// Steers committed, in commit order.
    committed: Vec<SteerId>,
    /// Markers of follow-ups smelt wrote, in order.
    followups_written: Vec<u64>,
    /// How often smelt wrote each marker as the input of a message.
    written: HashMap<String, u32>,
    expected: Vec<Expected>,
    /// Markers that must never join history.
    forbidden: Vec<String>,
    /// Compaction boundaries Claude Code reported.
    compactions: usize,
    tools: HashMap<InvocationId, Tool>,
    held_notes: Vec<HistoryNote>,
    /// The latest `NativeSessionState`: whether a process runs and works.
    state: Option<(bool, bool)>,
    agent_generations: HashMap<String, u64>,
    next_marker: u64,
    next_id: u64,
    record_trace: bool,
    trace: Vec<String>,
    trace_ids: crate::trace::TraceIds,
}

impl Sim {
    fn new(input: Input, root: &Path) -> Self {
        let cwd = root.join(WORKSPACES[0]);
        for workspace in WORKSPACES {
            let dir = root.join(workspace);
            std::fs::create_dir_all(&dir).expect("create workspace");
            std::fs::write(dir.join(EDITED_FILE), EDITED_BEFORE).expect("write edited file");
        }
        let clock = Arc::new(VirtualClock::new(
            Instant::now(),
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        ));
        let launcher = Arc::new(Launcher::default());
        let config = EngineConfig {
            transport: Some(Arc::new(NoProvider)),
            agent_launcher: Some(launcher.clone()),
            ..EngineConfig::new(cwd, clock.clone())
        };
        let handle = engine::start(config, Box::new(smelt_kernel::NoTools));
        Self {
            setup: input.setup,
            policy: input.policy,
            ops: input.ops.into_iter().take(MAX_OPS).collect(),
            handle,
            clock,
            launcher,
            peer: None,
            root: root.to_owned(),
            mode: AgentMode::read(),
            model: 0,
            pending: Vec::new(),
            history: Vec::new(),
            turns: Vec::new(),
            active: None,
            steers: Vec::new(),
            echoed: Vec::new(),
            grants: 0,
            committed: Vec::new(),
            followups_written: Vec::new(),
            written: HashMap::new(),
            expected: Vec::new(),
            forbidden: Vec::new(),
            compactions: 0,
            tools: HashMap::new(),
            held_notes: Vec::new(),
            state: None,
            agent_generations: HashMap::new(),
            next_marker: 1,
            next_id: 1,
            record_trace: false,
            trace: Vec::new(),
            trace_ids: Default::default(),
        }
    }

    async fn run(&mut self) {
        self.quiesce().await;
        for op in std::mem::take(&mut self.ops) {
            if std::env::var_os("SMELT_SIM_TRACE").is_some() {
                eprintln!("op {op:?}");
            }
            self.apply(op).await;
            self.quiesce().await;
        }
        self.settle().await;
    }

    fn marker(&mut self, kind: &str) -> String {
        let marker = format!("[{kind}-{}]", self.next_marker);
        self.next_marker += 1;
        marker
    }

    fn id(&mut self, kind: &str) -> String {
        let id = format!("{kind}-{}", self.next_id);
        self.next_id += 1;
        id
    }

    fn cwd(&self) -> PathBuf {
        self.peer
            .as_ref()
            .map_or_else(|| self.root.join(WORKSPACES[0]), |peer| peer.cwd.clone())
    }

    fn live_peer(&mut self) -> Option<&mut Peer> {
        self.peer.as_mut().filter(|peer| peer.alive())
    }

    // -- What the user does --------------------------------------------------

    async fn apply(&mut self, op: Op) {
        match op {
            Op::Start {
                kind,
                words,
                model,
                effort,
                fast,
            } => self.start(kind, words, model, effort, fast),
            Op::Steer { words } => {
                if let Some(turn) = self.active {
                    let id = SteerId::new(self.next_marker);
                    let marker = self.marker("steer");
                    self.handle.send(UiCommand::Steer {
                        id,
                        input: StartTurnInput::user(Content::text(format!(
                            "{marker} {}",
                            words_text(words)
                        ))),
                    });
                    self.steers.push(SteerRecord {
                        id,
                        marker,
                        turn,
                        answer: None,
                    });
                }
            }
            Op::Withdraw { pick } => {
                let open: Vec<SteerId> = self
                    .steers
                    .iter()
                    .filter(|steer| Some(steer.turn) == self.active && steer.answer.is_none())
                    .map(|steer| steer.id)
                    .collect();
                if let Some(id) = pick_from(&open, pick) {
                    self.handle.send(UiCommand::Withdraw { ids: vec![*id] });
                }
            }
            Op::Note { words } => {
                if self.active.is_some() {
                    let marker = self.marker("note");
                    let note = HistoryNote::notice(format!("{marker} {}", words_text(words)));
                    self.handle.send(UiCommand::AppendHistoryItem {
                        append: HistoryAppend {
                            item: HistoryItem::note(note),
                            policy: HistoryAppendPolicy::Append,
                        },
                    });
                }
            }
            Op::Cancel => {
                if let Some(turn) = self.active {
                    self.turn_mut(turn).cancelled = true;
                }
                self.handle.send(UiCommand::Cancel);
                self.quiesce().await;
                self.check_queue_cleared();
            }
            Op::SetMode { mode } => {
                self.mode =
                    AgentMode::parse(MODES[usize::from(mode) % MODES.len()]).expect("known mode");
                self.handle.send(UiCommand::SetMode {
                    mode: self.mode.clone(),
                });
            }
            Op::SetModel { model } => {
                self.model = usize::from(model) % MODELS.len();
                self.handle.send(UiCommand::SetTurnModel {
                    target: Box::new(target(self.model, false, false)),
                    system_prompt: String::new(),
                });
            }
            Op::SetEffort { effort } => self.handle.send(UiCommand::SetReasoningEffort {
                effort: reasoning(effort),
            }),
            Op::SetFast { on } => self.handle.send(UiCommand::SetFastMode { enabled: on }),
            Op::Move { workspace } => {
                let cwd = self
                    .root
                    .join(WORKSPACES[usize::from(workspace) % WORKSPACES.len()]);
                self.handle
                    .send(UiCommand::UpdateAgentProjectContext(Box::new(
                        protocol::AgentProjectContext {
                            cwd,
                            system_prompt: String::new(),
                            tools: sim_tools(),
                        },
                    )));
            }
            Op::StopAgent { pick } => {
                if let Some(id) = self.task_id(pick, true) {
                    let action = self.action();
                    self.handle.send(UiCommand::StopAgent {
                        session_id: SESSION.into(),
                        agent_id: format!("{PROVIDER}:{id}"),
                        action,
                    });
                }
            }
            Op::StopShell { pick } => {
                if let Some(id) = self.task_id(pick, false) {
                    let action = self.action();
                    self.handle.send(UiCommand::StopNativeProcess {
                        session_id: SESSION.into(),
                        id: format!("{PROVIDER}:{id}"),
                        action,
                    });
                }
            }
            Op::ReadShell { pick } => {
                if let Some(id) = self.task_id(pick, false) {
                    self.handle.send(UiCommand::ReadNativeProcess {
                        session_id: SESSION.into(),
                        id: format!("{PROVIDER}:{id}"),
                    });
                }
            }
            Op::Background { pick } => {
                let calls: Vec<String> = self
                    .peer
                    .iter()
                    .flat_map(|peer| &peer.calls)
                    .filter(|call| call.parent.is_none() && !call.done)
                    .map(|call| call.id.clone())
                    .collect();
                if let Some(call_id) = pick_from(&calls, pick).cloned() {
                    let action = self.action();
                    self.handle.send(UiCommand::BackgroundNativeCall {
                        session_id: SESSION.into(),
                        call_id,
                        action,
                    });
                }
            }
            Op::Resolve { slot, outcome } => {
                if !self.pending.is_empty() {
                    let index = usize::from(slot) % self.pending.len();
                    let pending = self.pending.remove(index);
                    self.resolve(pending, outcome);
                }
            }
            Op::Advance { centis } => {
                self.advance(Duration::from_millis(u64::from(centis) * 10))
                    .await
            }
            Op::End => self.handle.send(UiCommand::EndNativeSession),
            Op::Exit => self.exit(),
            op => self.claude_code(op).await,
        }
    }

    fn action(&mut self) -> protocol::ActionId {
        self.next_id += 1;
        protocol::ActionId::new(self.next_id)
    }

    fn task_id(&self, pick: u8, agent: bool) -> Option<String> {
        let ids: Vec<String> = self
            .peer
            .iter()
            .flat_map(|peer| &peer.tasks)
            .filter(|task| task.agent == agent)
            .map(|task| task.id.clone())
            .collect();
        pick_from(&ids, pick).cloned()
    }

    fn start(&mut self, kind: u8, words: u8, model: u8, effort: u8, fast: bool) {
        if self.active.is_some() {
            return;
        }
        let turn_id = self.turns.len() as u64 + 1;
        let marker = self.marker("turn");
        let text = format!("{marker} {}", words_text(words));
        let (content, marker, bad_target) = match kind % 8 {
            0..=2 => (Content::text(text), Some(marker), false),
            3 => (Content::text(""), None, false),
            4 => (
                Content::Parts(vec![
                    ContentPart::Text { text },
                    ContentPart::ImageUrl {
                        url: "data:image/png;base64,iVBORw0KGgo=".into(),
                        label: None,
                    },
                ]),
                Some(marker),
                false,
            ),
            5 => (
                Content::Parts(vec![
                    ContentPart::Text { text },
                    ContentPart::ImageUrl {
                        url: "https://example.invalid/image.png".into(),
                        label: None,
                    },
                ]),
                // The turn fails before Claude Code sees it.
                None,
                false,
            ),
            6 => (Content::text(text), Some(marker), true),
            _ => (Content::text(text), Some(marker), false),
        };
        self.model = usize::from(model) % MODELS.len();
        self.turns.push(Turn {
            id: turn_id,
            marker,
            outcome: None,
            cancelled: false,
        });
        self.active = Some(turn_id);
        let tool_visibility = if self.setup.headless {
            ToolVisibility::Headless
        } else {
            ToolVisibility::Interactive
        };
        self.handle
            .send(UiCommand::StartTurn(Box::new(StartTurnPayload {
                turn_id,
                input: StartTurnInput::user(content),
                mode: self.mode.clone(),
                model_target: target(self.model, bad_target, self.setup.no_tools),
                request_config: Default::default(),
                reasoning_effort: reasoning(effort),
                fast_mode: fast,
                control_env: Default::default(),
                history: TurnHistory::Identity(protocol::HistoryIdentity::of(&self.history)),
                session_id: SESSION.into(),
                artifact_dir: self.root.join("artifacts"),
                ephemeral: self.setup.ephemeral,
                system_prompt: String::new(),
                native_prompt: Default::default(),
                tool_visibility,
                tools: sim_tools(),
            })));
    }

    fn turn_mut(&mut self, id: u64) -> &mut Turn {
        self.turns
            .iter_mut()
            .find(|turn| turn.id == id)
            .expect("a turn the host started")
    }

    async fn advance(&mut self, by: Duration) {
        self.clock.advance(by);
        tokio::time::advance(by).await;
    }

    /// Answers a host obligation: a policy evaluation, a permission prompt,
    /// or a smelt tool Claude Code called.
    fn resolve(&mut self, pending: Pending, outcome: u8) {
        match pending {
            Pending::NativeEval(reply) => {
                let evaluation = evaluation(outcome);
                self.grants += u32::from(evaluation.decision == Decision::Allow);
                let _ = reply.send(evaluation);
            }
            Pending::SmeltEval(request_id) => self.handle.send(UiCommand::ToolEvaluationResponse {
                request_id,
                evaluation: evaluation(outcome),
            }),
            Pending::Permission { request_id, native } => {
                let approved = outcome.is_multiple_of(2);
                self.grants += u32::from(approved && native);
                self.handle.send(UiCommand::PermissionDecision {
                    request_id,
                    approved,
                    message: None,
                });
            }
            Pending::Dispatch {
                request_id,
                invocation_id,
                call_id,
            } => self.handle.send(UiCommand::ToolResult {
                request_id,
                invocation_id,
                call_id,
                outcome: protocol::ToolOutcome::new(
                    "simulated output".into(),
                    outcome % 2 == 1,
                    None,
                ),
            }),
        }
    }

    /// Answers the obligations the policy answers on its own.
    fn apply_policies(&mut self) -> bool {
        let mut progressed = false;
        for pending in std::mem::take(&mut self.pending) {
            let answer = match &pending {
                Pending::NativeEval(_) => self.policy.native,
                Pending::SmeltEval(_) => self.policy.smelt,
                Pending::Permission { .. } => self.policy.permission,
                Pending::Dispatch { .. } => self.policy.dispatch,
            };
            let outcome = match answer {
                Answer::Yes => 0,
                Answer::No => 3,
                Answer::Ask
                    if matches!(pending, Pending::NativeEval(_) | Pending::SmeltEval(_)) =>
                {
                    1
                }
                Answer::Ask => 1,
                Answer::Hold => {
                    self.pending.push(pending);
                    continue;
                }
            };
            self.resolve(pending, outcome);
            progressed = true;
        }
        progressed
    }

    // -- Delivering output ----------------------------------------------------

    /// Delivers engine output, Claude Code's input and the policy's answers
    /// until nothing changes for several scheduler turns. Native edits read
    /// files on blocking threads, which a short sleep waits for: paused time
    /// does not advance while they run.
    async fn quiesce(&mut self) {
        let mut idle = 0;
        let mut waited = false;
        for _ in 0..QUIESCENCE_ROUND_LIMIT {
            let mut progressed = false;
            while let Ok(output) = self.handle.try_recv_output() {
                self.absorb_output(output);
                progressed = true;
            }
            progressed |= self.pump_peer();
            progressed |= self.apply_policies();
            tokio::task::yield_now().await;
            if progressed {
                idle = 0;
                waited = false;
                continue;
            }
            idle += 1;
            if idle < QUIESCENCE_IDLE_YIELDS {
                continue;
            }
            if waited {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
            waited = true;
            idle = 0;
        }
        panic!("the session never quiesced");
    }

    /// Takes up processes the engine launched and reads what smelt wrote them.
    fn pump_peer(&mut self) -> bool {
        let mut progressed = false;
        for launched in self.launcher.drain() {
            assert!(
                launched.args.iter().any(|arg| arg == "stream-json"),
                "Claude Code launched without stream-json: {:?}",
                launched.args
            );
            // A settings change can replace the pipes before the old reader
            // task gets its next poll to observe EOF.
            if let Some(previous) = self.peer.take() {
                previous.reader.abort();
            }
            self.peer = Some(Peer::new(launched));
            progressed = true;
        }
        while let Some(peer) = self.peer.as_mut() {
            match peer.lines.try_recv() {
                Ok(line) => {
                    progressed = true;
                    let message: Value = serde_json::from_str(&line)
                        .unwrap_or_else(|e| panic!("smelt wrote invalid JSON ({e}): {line}"));
                    self.receive(message);
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    if !peer.closed {
                        peer.closed = true;
                        progressed = true;
                    }
                    break;
                }
            }
        }
        progressed
    }

    /// Follows a message smelt wrote to Claude Code.
    fn receive(&mut self, message: Value) {
        let peer = self.peer.as_mut().expect("a peer reads");
        match message["type"].as_str() {
            Some("control_request") => peer.receive_request(&message),
            Some("control_response") => {
                let id = message["response"]["request_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let own = peer
                    .own
                    .iter_mut()
                    .find(|own| own.id == id)
                    .unwrap_or_else(|| {
                        panic!("smelt answered control request {id} it was never sent: {message}")
                    });
                own.answers += 1;
                assert_eq!(own.answers, 1, "smelt answered control request {id} twice");
                let answer = &message["response"]["response"];
                let allowed = answer["behavior"] == "allow"
                    || answer["hookSpecificOutput"]["permissionDecision"] == "allow";
                if own.gate && allowed {
                    assert!(
                        self.grants > 0,
                        "smelt let a native tool run that nobody allowed\n{message}"
                    );
                    self.grants -= 1;
                }
            }
            Some("user") => {
                let content = &message["message"]["content"];
                let text = content
                    .as_array()
                    .and_then(|blocks| blocks.iter().rev().find(|block| block["type"] == "text"))
                    .and_then(|block| block["text"].as_str())
                    .unwrap_or_default();
                let marker = leading_marker(text);
                let followup = message["priority"] == "next";
                if let Some(marker) = &marker {
                    let count = self.written.entry(marker.clone()).or_default();
                    *count += 1;
                    assert_eq!(*count, 1, "smelt sent Claude Code {marker} twice");
                    if followup {
                        let number = marker_number(marker);
                        if let Some(previous) = self.followups_written.last() {
                            assert!(
                                *previous < number,
                                "smelt sent follow-up {marker} after a later one"
                            );
                        }
                        self.followups_written.push(number);
                    }
                }
                let peer = self.peer.as_mut().expect("a peer reads");
                peer.inbox.push(Message {
                    uuid: message["uuid"].as_str().map(str::to_owned),
                    marker,
                    followup,
                    message: message["message"].clone(),
                });
            }
            _ => panic!("smelt wrote Claude Code an unknown message: {message}"),
        }
    }

    fn absorb_output(&mut self, output: EngineOutput) {
        match output {
            EngineOutput::Event(EngineEvent::NativeSessionEvent { session_id, event }) => {
                assert_eq!(session_id, SESSION, "event of another session");
                self.absorb(*event, Scope::Session);
            }
            EngineOutput::Event(event) => self.absorb(event, Scope::Turn),
            EngineOutput::HostCall(HostCall::NativeToolEvaluation {
                turn_id,
                session_id,
                reply,
                ..
            }) => {
                assert_eq!(session_id, SESSION, "evaluation for another session");
                assert!(turn_id > 0, "evaluation names no turn");
                self.pending.push(Pending::NativeEval(reply));
            }
            EngineOutput::HostCall(HostCall::ModelHistory {
                identity, reply, ..
            }) => {
                let answer = (identity.len <= self.history.len()
                    && protocol::HistoryIdentity::of(&self.history[..identity.len]) == identity)
                    .then(|| ModelHistorySource::items(self.history[..identity.len].to_vec()))
                    .ok_or_else(|| "history changed".to_owned());
                let _ = reply.send(answer);
            }
            EngineOutput::HostCall(_) => {}
        }
    }
}

/// Answers no provider request: Claude Code turns never make one.
struct NoProvider;

impl smelt_llm::ChatTransport for NoProvider {
    fn send(
        &self,
        _request: reqwest::Request,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<reqwest::Response, String>> + Send>,
    > {
        Box::pin(async { Err("the simulation has no provider".into()) })
    }
}

fn pick_from<T>(items: &[T], pick: u8) -> Option<&T> {
    (!items.is_empty()).then(|| &items[usize::from(pick) % items.len()])
}

fn words_text(words: u8) -> String {
    (0..=usize::from(words % 5))
        .map(|index| format!("word{index}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The marker a message's text starts with, such as `[turn-3]`.
fn leading_marker(text: &str) -> Option<String> {
    let start = text.find('[')?;
    let end = start + text[start..].find(']')?;
    let marker = &text[start..=end];
    ["[turn-", "[steer-", "[note-"]
        .iter()
        .any(|prefix| marker.starts_with(prefix))
        .then(|| marker.to_owned())
}

fn marker_number(marker: &str) -> u64 {
    marker
        .trim_end_matches(']')
        .rsplit('-')
        .next()
        .and_then(|n| n.parse().ok())
        .expect("markers end in their number")
}

fn reasoning(effort: u8) -> ReasoningEffort {
    match effort % 3 {
        0 => ReasoningEffort::Off,
        1 => ReasoningEffort::Low,
        _ => ReasoningEffort::High,
    }
}

fn evaluation(outcome: u8) -> ToolEvaluation {
    let decision = match outcome % 4 {
        0 => Decision::Allow,
        1 => Decision::Ask,
        2 => Decision::Deny,
        _ => Decision::Error("rejected by the simulated policy".into()),
    };
    ToolEvaluation {
        decision,
        metadata: ToolMetadata::default(),
    }
}

fn target(model: usize, bad: bool, no_tools: bool) -> ModelTarget {
    ModelTarget {
        model: MODELS[model % MODELS.len()].into(),
        api_base: String::new(),
        // Claude Code uses its own login; a key is a configuration error.
        api_key: if bad { "key".into() } else { String::new() },
        provider_type: PROVIDER.into(),
        provider: PROVIDER.into(),
        config: ModelConfig {
            supports_fast_mode: Some(model == 1),
            tool_calling: no_tools.then_some(false),
            ..ModelConfig::default()
        },
        agent: None,
    }
}

fn sim_tools() -> Vec<ToolDef> {
    let tool = |name: &str| ToolDef {
        name: name.into(),
        description: "simulated tool".into(),
        parameters: json!({"type": "object", "properties": {}}),
        modes: None,
        execution_mode: ToolExecutionMode::Concurrent,
        headless: true,
        claude_code: None,
    };
    vec![
        tool("sim_tool"),
        tool("ask_user_question"),
        tool("present_plan"),
    ]
}

#[cfg(test)]
mod tests;
