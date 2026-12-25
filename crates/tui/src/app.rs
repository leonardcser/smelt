pub(crate) mod agent;
pub(crate) mod appearance;
pub(crate) use agent::CommandScope;
pub(crate) mod content_keys;
mod control;
pub(crate) mod conversation;
pub(crate) mod custom_commands;
pub(crate) mod cwd;
pub(crate) mod dialog;
pub(crate) mod document;
pub(crate) mod drafts;
pub(crate) mod editor_windows;
pub(crate) mod engine_events;
pub(crate) mod events;
mod exit;
pub mod handoff;
#[cfg(test)]
mod harness_tests;
pub(crate) mod history;
pub(crate) mod history_archive;
pub(crate) mod host_dispatch;
mod latest_worker;
mod lifetime;
pub(crate) mod lua_bridge;
pub(crate) mod lua_handlers;
pub(crate) mod lua_lifecycle;
mod lua_prompt;
pub(crate) mod managed_models;
pub(crate) mod mouse;
pub(crate) mod overlay_runtime;
pub(crate) mod pane_focus;
pub(crate) mod platform_runtime;
pub(crate) mod program_windows;
pub(crate) mod prompt_runtime;
pub(crate) mod queue;
pub(crate) mod remote_input;
pub(crate) mod render_loop;
pub(crate) mod reveal;
pub(crate) mod rewind;
mod role;
pub(crate) mod runtime_sync;
pub(crate) mod scope_actions;
mod screen;
pub(crate) mod scroll;
pub(crate) mod search;
mod session_frontend;
pub(crate) mod session_info;
pub(crate) mod session_load;
pub(crate) mod session_preview;
pub(crate) mod stream_reveal;
#[cfg(any(test, feature = "harness"))]
pub mod test_harness;
pub(crate) mod transcript;
pub(crate) mod transcript_detail;
pub(crate) mod transcript_mutation;
pub(crate) mod transcript_rebuild;
pub(crate) mod transcript_record_loader;
pub(crate) mod transcript_scroll;
pub(crate) mod transcript_search;
pub(crate) mod transcript_work;
pub(crate) mod viewer;
pub(crate) mod well_known;
pub(crate) mod working;

use crate::input::History;
use crate::input::{PromptCut, PromptState};
use crate::smelt_edit::Owner;
use engine::EngineHandle;
pub use lifetime::Stay;
use protocol::Content;
use protocol::HistoryAppend;
use role::Role;
pub use screen::ScreenOptions;
pub(crate) use smelt_core::signals::{
    NoticeInvalidation, NotificationOperation, NotificationScope,
};
use smelt_core::ConfirmRequest;
use std::sync::Arc;
pub use viewer::{Opening, Shows};

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(crate) const READY_QUEUE_DRAIN_MAX_ITEMS_PER_FRAME: usize = 64;
const READY_QUEUE_DRAIN_MAX_DURATION: Duration = Duration::from_millis(8);
const BACKGROUND_WORKER_SHUTDOWN_DEADLINE: Duration = Duration::from_millis(50);

fn join_background_worker(thread: std::thread::JoinHandle<()>) {
    let deadline = Instant::now() + BACKGROUND_WORKER_SHUTDOWN_DEADLINE;
    while !thread.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    if thread.is_finished() {
        let _ = thread.join();
    } else {
        smelt_perf::perf::record_value("app:worker_shutdown:detached", 1);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ContextWindowTarget {
    pub(crate) model_key: String,
    pub(crate) model: String,
    pub(crate) api_base: String,
    pub(crate) provider_type: String,
    pub(crate) config: protocol::ModelConfig,
}

impl ContextWindowTarget {
    pub(crate) fn from_active(model: &smelt_core::ActiveModel) -> Self {
        Self {
            model_key: model.key.clone(),
            model: model.model_name.clone(),
            api_base: model.api_base.clone(),
            provider_type: model.provider_type.clone(),
            config: model.config.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContextWindowRequest {
    Reconcile,
    Refresh,
}

pub(crate) struct ContextWindowUpdate {
    pub(crate) revision: u64,
    pub(crate) target: ContextWindowTarget,
    pub(crate) result: Result<Option<u32>, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControllerRevisionStatus {
    pub desired_revision: u64,
    pub observed_revision: u64,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ManagedProviderStatusSnapshot {
    pub(crate) name: String,
    pub(crate) authenticated: bool,
    pub(crate) status: &'static str,
    pub(crate) error: Option<String>,
    pub(crate) request_id: Option<u64>,
    pub(crate) auth_revision: u64,
    pub(crate) desired_revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ModelStatusSnapshot {
    pub(crate) current: Option<String>,
    pub(crate) requested: Option<String>,
    pub(crate) availability: &'static str,
    pub(crate) reason: Option<String>,
    pub(crate) providers: Vec<ManagedProviderStatusSnapshot>,
    pub(crate) context_window: ControllerRevisionStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LuaBringUpError {
    pub(crate) message: String,
    pub(crate) location: smelt_core::lua::LuaLoadFailureLocation,
}

impl std::fmt::Display for LuaBringUpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

pub struct TuiAppOptions {
    pub app_events: Option<(
        tokio::sync::mpsc::UnboundedSender<AppEvent>,
        tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
    )>,
    pub managed_models: Option<smelt_core::ManagedModels>,
    pub skills: Option<Arc<smelt_core::skills::SkillLoader>>,
    pub mcp: Option<Arc<smelt_mcp::McpManager>>,
    pub prompt_inputs: Option<smelt_core::prompt_inputs::PromptInputs>,
    /// Remembered startup selections applied after generation-zero Lua has
    /// declared the final model and mode catalogs.
    pub startup_selections: smelt_core::RuntimeSelections,
    pub session_persistence: smelt_session::SessionPersistence,
    pub origin: smelt_session::SessionOrigin,
    /// Show this session, which another process runs, instead of running one.
    pub shows: Option<Shows>,
}

impl Default for TuiAppOptions {
    fn default() -> Self {
        Self {
            app_events: None,
            managed_models: None,
            skills: None,
            mcp: None,
            prompt_inputs: None,
            startup_selections: smelt_core::RuntimeSelections::default(),
            session_persistence: smelt_session::SessionPersistence::Persistent,
            origin: Default::default(),
            shows: None,
        }
    }
}

/// What [`TuiApp::run`] draws in, and how long it runs.
pub struct RunOptions {
    /// The use of this process's terminal. Without one, only UIs elsewhere
    /// show the session.
    pub screen: Option<ScreenOptions>,
    pub stay: Stay,
    /// Takes what the process prints to stderr while it runs.
    pub logs: std::path::PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptViewState {
    pub(crate) session_id: String,
    pub(crate) navigation_generation: u64,
    pub(crate) anchor: Option<crate::app::transcript::TranscriptSemanticAnchor>,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) content_width: u16,
    pub(crate) scrollable: bool,
    pub(crate) following_tail: bool,
    pub(crate) at_top: bool,
    pub(crate) at_bottom: bool,
    pub(crate) focused: bool,
    pub(crate) cursor_viewport_row: Option<u16>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CommittedTranscriptView {
    pub(crate) revision: u64,
    pub(crate) state: TranscriptViewState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct MainLayoutInputs {
    terminal_width: u16,
    terminal_height: u16,
    prompt_input_rows: u16,
    prompt_has_stash: bool,
    prompt_queue_revision: u64,
    dialog: Option<crate::smelt_edit::ContainerId>,
    dialog_buffers: Vec<(crate::smelt_edit::BufId, u64)>,
}

#[cfg(all(test, feature = "transcript-bench"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptReaderMetrics {
    pub(crate) metadata_readers: usize,
    pub(crate) window_readers: usize,
    pub(crate) total_readers: usize,
    pub(crate) metadata_open_attempts: usize,
    pub(crate) window_open_attempts: usize,
    pub(crate) total_open_attempts: usize,
}

pub struct TuiApp {
    pub(crate) core: smelt_core::Core,
    pub(crate) conversation: crate::app::conversation::ConversationRuntime,
    pub(crate) lua: crate::app::lua_lifecycle::LuaRuntimeController,
    /// The candidate generation while it loads against staged TUI state.
    loading_lua: Option<Arc<crate::lua::LuaShared>>,
    command_catalog: Arc<smelt_core::commands::CommandCatalog>,
    pub(crate) transcript_rows_cache: crate::app::transcript::TranscriptRowsCache,
    pub(crate) prompt: crate::app::prompt_runtime::PromptRuntime,
    pub(crate) overlays: crate::app::overlay_runtime::OverlayRuntime,
    pub(crate) workspace: crate::app::cwd::WorkspaceState,
    /// The requested exit, once there is one.
    pub(crate) exit: Option<Exit>,
    /// Whether `/control` turned local control on or off, until smelt exits.
    pub(crate) control_override: Option<bool>,
    /// A plugin takes messages from other agents.
    pub(crate) accepts_messages: bool,
    pub(crate) pending_session_save: bool,
    pub(crate) role: Role,
    pub(crate) paint_registry: crate::lua::paint::PaintRegistry,
    pub(crate) paint_timeline: crate::lua::paint::PaintTimeline,
    scroll: scroll::ScrollState,
    /// Leaf under the pointer while hover events are subscribed.
    pub(crate) hovered_leaf: Option<crate::smelt_edit::WinId>,
    /// A mouse button held down on a program.
    program_press: Option<program_windows::ProgramPress>,
    pub(crate) working: crate::app::working::WorkingState,
    host_work: host_dispatch::HostWorkState,
    native_ui: engine_events::NativeSessionUi,
    /// Resolved viewport rectangles read by mouse hit-testing and scroll estimation.
    pub(crate) layout: crate::content::layout::LayoutState,
    /// Inputs that produced the retained root layout tree.
    pub(crate) main_layout_inputs: Option<MainLayoutInputs>,
    platform: crate::app::platform_runtime::PlatformRuntime,
    screen: screen::Screen,
    lifetime: lifetime::Lifetime,
    transcript_window_loader: Option<crate::app::transcript_record_loader::TranscriptWindowLoader>,
    transcript_detail: crate::app::transcript_detail::TranscriptDetailRuntime,
    session_load: crate::app::session_load::SessionLoadRuntime,
    pending_rewind: Option<crate::app::rewind::PendingRewind>,
    rewind_operations: crate::app::session_load::SessionOperationRuntime,
    session_preview: crate::app::session_preview::SessionPreviewRuntime,
    pending_transcript_search: Option<crate::app::search::PendingTranscriptSearch>,
    pub(crate) frame_scheduler: crate::app::render_loop::FrameScheduler,
    transcript_work: crate::app::transcript_work::TranscriptWorkQueue,
    continuing_engine_ask_ids: std::collections::HashSet<u64>,
    pub(crate) stream_event_arrived_at: Option<Instant>,
    /// The last composed frame, presented again while only present-time
    /// effects change.
    composed: Option<crate::smelt_edit::ComposedFrame>,
    pub(crate) plugin_streams: Vec<crate::lua::api::transcript::WeakTranscriptStream>,
    pub(crate) last_width: u16,
    pub(crate) last_height: u16,
    managed_models: crate::app::managed_models::ManagedModelState,
    /// `smelt.work.busy` token stack. Non-empty → prompt top-bar
    /// indicator animates with the top token's label.
    pub(crate) busy_stack: BusyStack,
    /// Whether a turn already waited for the MCP servers to connect.
    mcp_awaited: bool,
    /// API base endpoint-shape warnings already surfaced this session.
    pub(crate) api_base_normalization_warnings: HashSet<String>,
    startup_selections: smelt_core::RuntimeSelections,
    pub(crate) app_focus: AppFocus,
    /// Latest-desired owner for filesystem watcher setup and events.
    pub(crate) auto_reload: crate::auto_reload::AutoReloadController,
    pub(crate) ui: crate::smelt_edit::Ui,
    /// Timers + chord state observed and updated by event dispatch.
    pub(crate) timers: Timers,
    /// Mode and reasoning choices the engine has not heard of yet.
    pub(crate) runtime_sync: runtime_sync::RuntimeSync,
}

#[derive(Debug)]
pub enum AppEvent {
    ManagedModelsRefreshCompleted {
        token: smelt_core::RefreshToken,
        outcome: smelt_llm::auth::ManagedModelsRefreshOutcome,
    },
    ManagedModelsRetry {
        provider: smelt_llm::auth::AuthProvider,
        auth_revision: u64,
        desired_revision: u64,
    },
    ClaudeCodeModelsListed(Result<Vec<protocol::ModelMetadata>, String>),
    ManagedAuthChecked {
        snapshots: Vec<(
            smelt_llm::auth::AuthProvider,
            Option<u64>,
            Vec<protocol::ModelMetadata>,
        )>,
    },
    McpStartupReady {
        busy_token: u64,
        readiness: smelt_mcp::McpReadiness,
    },
    TranscriptSearchCompleted(crate::app::transcript_search::TranscriptSearchWorkerResult),
    TranscriptWindowLoaded(Box<crate::app::transcript_record_loader::TranscriptWindowLoadResult>),
    TurnInputPrepared(Box<crate::app::agent::TurnInputPrepared>),
    SessionLoadCompleted(Box<crate::app::session_load::SessionLoadWorkerResult>),
    SessionForked(crate::app::session_load::SessionForkResult),
    OwnershipRecoveryReady,
    RewindPrepared(Box<crate::app::rewind::RewindWorkerResult>),
    SessionPreviewCompleted(crate::app::session_preview::SessionPreviewWorkerResult),
    /// The program of a window did something.
    Program {
        win: crate::smelt_edit::WinId,
        event: smelt_pty::Event,
    },
    /// A signal asks the app to end.
    Terminate,
    TerminalClosed,
    #[cfg(unix)]
    TerminalResized,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PromptWorkState {
    Idle,
    Paused,
    /// Work outside a turn holds input, such as a background plugin or Claude
    /// Code answering a monitor event. Prompts queue until it ends.
    BackgroundBusy,
    TurnActive,
}

impl PromptWorkState {
    pub(crate) fn is_busy(self) -> bool {
        matches!(self, Self::BackgroundBusy | Self::TurnActive)
    }

    pub(crate) fn turn_is_active(self) -> bool {
        matches!(self, Self::TurnActive)
    }
}

#[derive(Clone)]
pub(crate) struct PlaceholderState {
    prompt_display: Arc<Mutex<Option<String>>>,
    text: HashMap<crate::smelt_edit::WinId, String>,
}

impl Default for PlaceholderState {
    fn default() -> Self {
        Self {
            prompt_display: Arc::new(Mutex::new(None)),
            text: HashMap::new(),
        }
    }
}

impl PlaceholderState {
    fn prompt_display(&self) -> Arc<Mutex<Option<String>>> {
        Arc::clone(&self.prompt_display)
    }

    pub(crate) fn text(&self, win: crate::smelt_edit::WinId) -> Option<&str> {
        self.text.get(&win).map(String::as_str)
    }

    pub(crate) fn set_text(&mut self, win: crate::smelt_edit::WinId, text: String) {
        debug_assert!(!text.is_empty());
        self.text.insert(win, text);
    }

    pub(crate) fn clear(&mut self, win: crate::smelt_edit::WinId) {
        self.text.remove(&win);
    }

    /// Stage the placeholders of a candidate Lua generation, whose UI is
    /// `ui`: none, as only Lua sets them. The committed generation's
    /// placeholders are cleared from `ui`'s buffers.
    pub(crate) fn begin_lua_generation(&self, ui: &mut crate::smelt_edit::Ui) -> Self {
        for &win in self.text.keys() {
            if let Some(buf) = ui.win_buf_mut(win) {
                crate::content::prompt_buf::set_placeholder_extmark(buf, None);
            }
        }
        Self {
            prompt_display: self.prompt_display(),
            text: HashMap::new(),
        }
    }

    pub(crate) fn retain_windows(&mut self, ui: &crate::smelt_edit::Ui) {
        self.text.retain(|win, _| ui.win(*win).is_some());
    }

    pub(crate) fn sync_prompt_display(&self) -> bool {
        let text = self.text.get(&crate::app::PROMPT_WIN).cloned();
        let mut display = self
            .prompt_display
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *display == text {
            return false;
        }
        *display = text;
        true
    }
}

#[cfg(any(test, feature = "harness"))]
pub(crate) use queue::MAX_QUEUED_MESSAGES;
pub(crate) use queue::{QueueStage, QueuedInput, QueuedTurnOptions};
use smelt_harness::session_host::schedule;

pub(crate) use exit::Exit;
pub use exit::QuitExit;
pub use well_known::{PROMPT_EDIT_BUF, PROMPT_WIN, TRANSCRIPT_DOCUMENT, TRANSCRIPT_WIN};

/// Stack of live busy tokens, the host's and `smelt.work.busy`'s. Each
/// `push` returns a monotonic id consumed by `release`; the prompt top-bar
/// indicator animates with the most recently pushed token's label. The
/// `since` anchor marks when the stack first became non-empty so the spinner
/// glyph can advance even when no agent turn is live. Lua tokens belong to
/// the Lua generation that pushed them and retire with it.
#[derive(Default)]
pub(crate) struct BusyStack {
    state: std::rc::Rc<std::cell::RefCell<BusyStackState>>,
}

#[derive(Default)]
struct BusyStackState {
    entries: Vec<BusyStackEntry>,
    next_id: u64,
    since: Option<Instant>,
}

struct BusyStackEntry {
    id: u64,
    label: String,
    context_recalculating: bool,
    owned_by: crate::smelt_edit::Owner,
}

#[derive(Clone)]
pub(crate) struct BusyToken {
    state: std::rc::Weak<std::cell::RefCell<BusyStackState>>,
    id: u64,
}

impl BusyToken {
    pub(crate) fn is_active(&self) -> bool {
        self.state.upgrade().is_some_and(|state| {
            state
                .borrow()
                .entries
                .iter()
                .any(|entry| entry.id == self.id)
        })
    }

    pub(crate) fn release(&self) -> bool {
        self.state
            .upgrade()
            .is_some_and(|state| release_busy_entry(&mut state.borrow_mut(), self.id))
    }
}

pub use smelt_core::signals::WorkBusyEntry;

impl BusyStack {
    pub(crate) fn push(&mut self, label: String) -> u64 {
        self.push_entry(label, false, Owner::Host, Instant::now()).0
    }

    pub(crate) fn push_token(&mut self, label: String) -> BusyToken {
        self.push_owned_token(label, false, Owner::Host, Instant::now())
    }

    /// Hold `smelt.work.busy` work for the Lua generation that pushed it.
    pub(crate) fn push_lua_token(&mut self, label: String) -> BusyToken {
        self.push_owned_token(label, false, Owner::Lua, Instant::now())
    }

    pub(crate) fn push_context_recalculation_token(&mut self, label: String) -> BusyToken {
        self.push_owned_token(label, true, Owner::Host, Instant::now())
    }

    /// Holds work that continues an earlier timer: when nothing else is busy,
    /// elapsed time counts from `since` instead of now.
    pub(crate) fn push_token_since(&mut self, label: String, since: Instant) -> BusyToken {
        self.push_owned_token(label, false, Owner::Host, since)
    }

    fn push_owned_token(
        &mut self,
        label: String,
        context_recalculating: bool,
        owned_by: Owner,
        since: Instant,
    ) -> BusyToken {
        let (id, state) = self.push_entry(label, context_recalculating, owned_by, since);
        BusyToken {
            state: std::rc::Rc::downgrade(&state),
            id,
        }
    }

    fn push_entry(
        &mut self,
        label: String,
        context_recalculating: bool,
        owned_by: Owner,
        since: Instant,
    ) -> (u64, std::rc::Rc<std::cell::RefCell<BusyStackState>>) {
        let mut state = self.state.borrow_mut();
        state.next_id += 1;
        let id = state.next_id;
        if state.entries.is_empty() {
            state.since = Some(since);
        }
        state.entries.push(BusyStackEntry {
            id,
            label,
            context_recalculating,
            owned_by,
        });
        drop(state);
        (id, std::rc::Rc::clone(&self.state))
    }

    /// Drop the entry with `id`. Returns `true` if an entry was removed.
    pub(crate) fn release(&mut self, id: u64) -> bool {
        release_busy_entry(&mut self.state.borrow_mut(), id)
    }

    /// Drop every Lua token, as their generation retires.
    pub(crate) fn retire_lua(&mut self) {
        let mut state = self.state.borrow_mut();
        state.entries.retain(|entry| entry.owned_by == Owner::Host);
        if state.entries.is_empty() {
            state.since = None;
        }
    }

    pub(crate) fn is_busy(&self) -> bool {
        !self.state.borrow().entries.is_empty()
    }

    /// Whether the host holds work. Lua work never holds back a Lua reload,
    /// which retires it.
    pub(crate) fn host_busy(&self) -> bool {
        self.state
            .borrow()
            .entries
            .iter()
            .any(|entry| entry.owned_by == Owner::Host)
    }

    /// Whether `token` is the only work the stack holds.
    pub(crate) fn holds_only(&self, token: &BusyToken) -> bool {
        matches!(self.state.borrow().entries.as_slice(), [entry] if entry.id == token.id)
    }

    pub(crate) fn clear(&mut self) {
        let mut state = self.state.borrow_mut();
        state.entries.clear();
        state.since = None;
    }

    pub(crate) fn top_label(&self) -> Option<String> {
        self.state
            .borrow()
            .entries
            .last()
            .map(|entry| entry.label.clone())
    }

    pub(crate) fn context_recalculating(&self) -> bool {
        self.state
            .borrow()
            .entries
            .iter()
            .any(|entry| entry.context_recalculating)
    }

    /// Elapsed time since the first token was pushed, or `None` when empty.
    pub(crate) fn elapsed(&self) -> Option<std::time::Duration> {
        self.state.borrow().since.map(|instant| instant.elapsed())
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn since(&self) -> Option<Instant> {
        self.state.borrow().since
    }

    /// Full stack newest-last, projected onto `WorkBusyEntry`. Cheap
    /// clone of the per-entry `(id, label)` pair; called once per tick
    /// by the cell publisher.
    pub(crate) fn entries_snapshot(&self) -> Vec<WorkBusyEntry> {
        self.state
            .borrow()
            .entries
            .iter()
            .map(|entry| WorkBusyEntry {
                id: entry.id,
                label: entry.label.clone(),
            })
            .collect()
    }
}

fn release_busy_entry(state: &mut BusyStackState, id: u64) -> bool {
    if let Some(position) = state.entries.iter().position(|entry| entry.id == id) {
        state.entries.remove(position);
        if state.entries.is_empty() {
            state.since = None;
        }
        true
    } else {
        false
    }
}

/// Which pane currently holds focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppFocus {
    Prompt,
    Content,
}

impl AppFocus {
    /// The window that shows this pane.
    pub(crate) fn win(self) -> crate::smelt_edit::WinId {
        match self {
            Self::Prompt => PROMPT_WIN,
            Self::Content => TRANSCRIPT_WIN,
        }
    }
}

pub(crate) struct TurnState {
    pub(crate) turn_id: u64,
    pub(crate) pending: Vec<PendingTool>,
    pub(crate) submitted_history_idx: usize,
    pub(crate) rewind_history_idx: Option<usize>,
    pub(crate) assistant_output_started: bool,
    pub(crate) _perf: Option<smelt_perf::perf::Guard>,
}

pub(crate) enum EventOutcome {
    Noop,
    Quit,
    CancelAgent,
    /// Cancel the running agent and immediately start a new turn with the next queued item.
    InterruptWithQueued,
    /// Start a new turn without adding prompt text.
    ContinueTurn,
    Submit {
        submission: crate::input::PromptSubmission,
        cut: PromptCut,
        stage: QueueStage,
    },
}

/// Mutable timer state shared across event handlers.
pub(crate) struct Timers {
    /// When Ctrl+C last cleared the prompt.
    pub(crate) last_prompt_clear: Option<Instant>,
    pub(crate) last_keypress: Option<Instant>,
    /// Keys are ignored until then: see [`DIALOG_KEY_GUARD_MS`].
    pub(crate) dialog_key_guard: Option<Instant>,
    /// Last key, paste or mouse event, or the app's start.
    pub(crate) last_input: Instant,
    /// Pending transcript `z` fold chord while content pane is focused.
    /// This is a content-viewer chord because global Lua keymaps intentionally
    /// run before focus-specific transcript dispatch.
    pub(crate) pending_transcript_fold_chord: Option<Instant>,
    /// Active Lua-keymap chord sequence; `None` between chords.
    pub(crate) pending_chord: Option<PendingChord>,
}

/// State carried between keys of a multi-key chord. See [`Timers::pending_chord`].
pub(crate) struct PendingChord {
    /// The keys so far. Each has a chord token.
    pub(crate) keys: Vec<crossterm::event::KeyEvent>,
    /// Vim mode captured before the first key was dispatched; surfaced to chord handlers.
    pub(crate) vim_mode_at_start: Option<crate::smelt_edit::VimMode>,
    pub(crate) policy: PendingChordPolicy,
    /// The program that gets the keys if they complete no binding.
    pub(crate) program: Option<crate::smelt_edit::WinId>,
}

impl PendingChord {
    pub(crate) fn tokens(&self) -> Vec<String> {
        let tokens = self.keys.iter().copied();
        tokens.filter_map(crate::lua::chord_string).collect()
    }
}

#[derive(Clone, Copy)]
pub(crate) enum PendingChordPolicy {
    Sticky,
    Timed { expires_at: Instant },
}

impl PendingChordPolicy {
    fn expires_at(self) -> Option<Instant> {
        match self {
            Self::Sticky => None,
            Self::Timed { expires_at } => Some(expires_at),
        }
    }
}

/// How long a dialog the agent opens ignores keys, so one typed as it appears
/// cannot answer it.
pub(crate) const DIALOG_KEY_GUARD_MS: u64 = 500;

/// A dialog the agent wants to open, held back while the user is busy or
/// answers another one.
pub(crate) enum DeferredDialog {
    /// An approval that waits in [`smelt_core::confirms::Confirms`].
    Confirm {
        handle: u64,
        origin: smelt_harness::session_host::dispatch::Origin,
    },
    /// A dialog of a Lua task. `open` resumes the task with its reservation.
    Lua { id: u64, open: mlua::Function },
}

impl DeferredDialog {
    fn reason(&self) -> smelt_control::public_status::PublicReason {
        use smelt_control::public_status::PublicReason;
        match self {
            Self::Confirm { .. } => PublicReason::Permission,
            Self::Lua { .. } => PublicReason::Question,
        }
    }
}

#[derive(Default)]
pub(crate) struct DeferredDialogs {
    queue: VecDeque<DeferredDialog>,
    next_lua_id: u64,
}

impl DeferredDialogs {
    pub(crate) fn push_confirm(
        &mut self,
        handle: u64,
        origin: smelt_harness::session_host::dispatch::Origin,
    ) {
        self.queue
            .push_back(DeferredDialog::Confirm { handle, origin });
    }

    /// Queue a Lua dialog and return the id that [`Self::cancel_lua`] takes.
    pub(crate) fn push_lua(&mut self, open: mlua::Function) -> u64 {
        self.next_lua_id += 1;
        let id = self.next_lua_id;
        self.queue.push_back(DeferredDialog::Lua { id, open });
        id
    }

    pub(crate) fn cancel_lua(&mut self, cancelled: u64) {
        self.queue
            .retain(|dialog| !matches!(dialog, DeferredDialog::Lua { id, .. } if *id == cancelled));
    }

    /// The approvals that wait on behalf of `asked`.
    pub(crate) fn confirms_of(
        &self,
        asked: smelt_harness::session_host::dispatch::Origin,
    ) -> Vec<u64> {
        self.queue
            .iter()
            .filter_map(|dialog| match dialog {
                DeferredDialog::Confirm { handle, origin } => (*origin == asked).then_some(*handle),
                DeferredDialog::Lua { .. } => None,
            })
            .collect()
    }

    pub(crate) fn pop(&mut self) -> Option<DeferredDialog> {
        self.queue.pop_front()
    }

    /// The dialogs that still wait, in order. An approval can be settled while
    /// it waits.
    pub(crate) fn waiting<'a>(
        &'a self,
        confirms: &'a smelt_core::confirms::Confirms,
    ) -> impl Iterator<Item = &'a DeferredDialog> {
        self.queue.iter().filter(|dialog| match dialog {
            DeferredDialog::Confirm { handle, .. } => confirms.get(*handle).is_some(),
            DeferredDialog::Lua { .. } => true,
        })
    }
}

pub(crate) enum SessionControl {
    Continue,
    NeedsConfirm(Box<ConfirmRequest>),
    End(TurnEnd),
}

pub(crate) use smelt_harness::session_host::turn::TurnEnd;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommandTurnStart {
    Fresh,
    ContinueFromLast,
}

pub(crate) struct PendingTool {
    pub(crate) invocation_id: protocol::InvocationId,
    pub(crate) call_id: String,
    pub(crate) name: String,
    pub(crate) started_at: Instant,
    pub(crate) args: smelt_core::signals::ToolArgs,
}

impl TuiApp {
    #[cfg(all(test, feature = "transcript-bench"))]
    pub(crate) fn transcript_reader_metrics_for_harness(&self) -> TranscriptReaderMetrics {
        let transcript = self.conversation.transcript();
        let metadata_readers = transcript.retained_store_reader_count_for_harness();
        let metadata_open_attempts = transcript.store_open_attempt_count_for_harness();
        let window_readers = self
            .transcript_window_loader
            .as_ref()
            .map_or(0, |loader| loader.retained_reader_count());
        let window_open_attempts = self
            .transcript_window_loader
            .as_ref()
            .map_or(0, |loader| loader.open_attempt_count());
        TranscriptReaderMetrics {
            metadata_readers,
            window_readers,
            total_readers: metadata_readers.saturating_add(window_readers),
            metadata_open_attempts,
            window_open_attempts,
            total_open_attempts: metadata_open_attempts.saturating_add(window_open_attempts),
        }
    }

    pub(crate) fn active_context_token_identity(&self) -> smelt_session::ContextTokenIdentity {
        self.core.config.context_token_identity()
    }

    pub(crate) fn active_provider_supports_mid_turn_reasoning_changes(&self) -> bool {
        self.core.config.active_model().is_some_and(|model| {
            smelt_llm::BackendKind::from_config_and_url(&model.provider_type, &model.api_base)
                .supports_mid_turn_reasoning_changes()
        })
    }

    pub(crate) fn reasoning_effort_pending(&self) -> bool {
        if let Some(status) = self.viewer().and_then(viewer::Viewer::status) {
            return status.reasoning_pending;
        }
        self.conversation.applied_reasoning_effort != self.core.config.reasoning_effort
    }

    pub(crate) fn mode_pending(&self) -> bool {
        if let Some(status) = self.viewer().and_then(viewer::Viewer::status) {
            return status.mode_pending;
        }
        self.active_agent_turn_id().is_some()
            && self.conversation.applied_mode != self.core.config.mode
    }

    pub(crate) fn sync_agent_mode_applied(&mut self) {
        self.conversation.applied_mode = self.core.config.mode.clone();
    }

    pub(crate) fn sync_reasoning_effort_applied(&mut self) {
        self.conversation.applied_reasoning_effort = self.core.config.reasoning_effort.clone();
    }

    pub(crate) fn active_agent_turn_id(&self) -> Option<u64> {
        self.conversation.runtime.turns.active_id()
    }

    pub(crate) fn agent_is_running(&self) -> bool {
        self.active_agent_turn_id().is_some()
    }

    pub(crate) fn turn_lifecycle_is_active(&self) -> bool {
        self.agent_is_running() || self.turn_submission_is_pending()
    }

    pub(crate) fn request_urgent_render(&mut self) {
        self.frame_scheduler
            .request(crate::app::render_loop::FrameUrgency::Urgent);
    }

    pub(crate) fn request_continuation_render(&mut self) {
        self.frame_scheduler
            .request(crate::app::render_loop::FrameUrgency::Continuation);
    }

    pub(crate) fn request_animation_render(&mut self, after: Duration) {
        let at = self.core.clock.instant_now() + after;
        self.frame_scheduler
            .request(crate::app::render_loop::FrameUrgency::Animation(at));
    }

    /// Schedules the frame that paints what Lua changed, whatever timer,
    /// task, signal or command changed it.
    pub(crate) fn schedule_lua_frame(&mut self) {
        if self.lua.shared().take_frame_request() {
            self.request_continuation_render();
        }
    }

    pub(crate) fn scheduled_frame_delay(&self) -> Option<Duration> {
        self.frame_scheduler
            .next_delay(self.core.clock.instant_now())
    }

    pub(crate) fn scheduled_frame_is_due(&self) -> bool {
        self.frame_scheduler.is_due(self.core.clock.instant_now())
    }

    pub(crate) fn prompt_work_state(&self) -> PromptWorkState {
        let turn_active = self.turn_lifecycle_is_active() || self.working.is_compacting();
        if turn_active {
            PromptWorkState::TurnActive
        } else if self.busy_stack.is_busy() {
            PromptWorkState::BackgroundBusy
        } else if self
            .conversation
            .runtime
            .turns
            .pause
            .is_some_and(|pause| pause.kind != Some(protocol::ModelErrorKind::Cancelled))
        {
            PromptWorkState::Paused
        } else {
            PromptWorkState::Idle
        }
    }

    /// The running calls that wait for work they can leave in the background.
    fn foreground_wait(&self) -> Option<smelt_control::Foreground> {
        let calls = self.core.foreground_calls();
        if calls.is_empty() {
            return None;
        }
        let turn = self.conversation.active();
        let started_at = turn
            .map_or(&[][..], |turn| turn.pending.as_slice())
            .iter()
            .chain(&self.native_ui.pending)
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

    pub(crate) fn turn_input_is_active(&self) -> bool {
        self.prompt_work_state().turn_is_active()
    }

    pub(crate) fn prompt_input_is_busy(&self) -> bool {
        self.prompt_work_state().is_busy()
    }

    /// Whether a turn or the host's own background work runs.
    pub(crate) fn host_work_is_active(&self) -> bool {
        self.turn_input_is_active() || self.busy_stack.host_busy()
    }

    fn visible_session_history(&self) -> Result<bool, String> {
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

    pub(crate) fn can_continue_turn(&mut self) -> bool {
        self.has_visible_session_history()
    }

    /// Sends the user's queued input back to the prompt. Steers the engine holds
    /// return once it withdraws them; those it commits stay in the transcript
    /// instead. Returns whether any of it was queued.
    pub(crate) fn drain_queued_inputs_into_prompt(&mut self) -> bool {
        if let Some(viewer) = self.viewer() {
            return viewer.has_queued()
                && self.act_elsewhere("take the queue back", smelt_control::Action::Unqueue);
        }
        for (_, queued) in self.queue().pending() {
            if let QueuedInput::PreparingCommand(command) = queued {
                command.preparation.cancel();
            }
        }
        let Some(ids) = self.queue_mut().withdraw_for_user() else {
            return false;
        };
        self.prompt.unqueued_by = self.prompt.sender.take();
        if !ids.is_empty() {
            smelt_harness::session_host::turn::TurnControl::Withdraw { ids }.apply(self);
        }
        self.restore_returned_inputs();
        true
    }

    /// Puts the input returning to the prompt there, once the engine answered
    /// for every steer among it.
    pub(crate) fn restore_returned_inputs(&mut self) {
        let queued = self.queue_mut().take_returned();
        if queued.is_empty() {
            return;
        }
        let mut text = crate::smelt_edit::AttachedText::default();
        for (index, input) in queued.into_iter().enumerate() {
            if index > 0 {
                text.push_str("\n");
            }
            text.push(&input.into_prompt_replay().into_attached());
        }
        match self.prompt.unqueued_by.take() {
            Some(sender) => sender.give_back(&text),
            None => self.put_back(text),
        }
    }

    /// Puts `text` into the prompt, above the draft.
    pub(super) fn put_back(&mut self, text: crate::smelt_edit::AttachedText) {
        let cpos = text.text().len();
        let mut pctx = crate::input::prompt_ctx_mut(&mut self.ui);
        self.prompt.input.restore_attached(&mut pctx, text, cpos);
        let _ = self.queue_prompt_text_changed_if_dirty();
    }

    pub(crate) fn clear_prompt_prediction(&mut self) {
        self.clear_placeholder(PROMPT_WIN);
    }

    pub(crate) fn invalidate_prompt_prediction(&mut self) {
        self.clear_prompt_prediction();
        self.bump_epoch("input_epoch");
    }

    pub(crate) fn publish_input_submit(&mut self, submitted: String) {
        self.invalidate_prompt_prediction();
        if !submitted.is_empty() {
            self.core
                .signals
                .emit_dyn("input_submit", std::rc::Rc::new(submitted));
        }
        self.pump_lua();
    }

    pub(crate) fn bump_epoch(&mut self, name: &str) {
        let next = self
            .core
            .signals
            .get::<u64>(name)
            .unwrap_or_default()
            .wrapping_add(1);
        self.core.signals.set_dyn(name, std::rc::Rc::new(next));
    }

    pub(crate) fn mode_history_base(&self) -> Result<protocol::AgentMode, String> {
        let len = self.session_history_len();
        let last_is_mode_change = self
            .session_history_range(len.saturating_sub(1)..len)?
            .last()
            .and_then(protocol::HistoryItem::as_note)
            .is_some_and(|note| {
                note.kind() == protocol::HistoryNoteKind::ModeChange && note.mode().is_some()
            });
        let end = if last_is_mode_change {
            len.saturating_sub(1)
        } else {
            len
        };
        self.mode_at_history_boundary(end)
    }

    pub(crate) fn mode_at_history_boundary(
        &self,
        hist_idx: usize,
    ) -> Result<protocol::AgentMode, String> {
        self.conversation
            .open()
            .document()
            .mode_at_history_boundary(hist_idx)
    }

    pub(crate) fn current_context_note_text(&self) -> String {
        smelt_harness::context_notes::workspace_note(self.workspace.cwd_path(), &self.core)
    }

    fn latest_context_note_text(&self, name: &str) -> Option<&str> {
        if let Some(text) = self.conversation.runtime.pending.context(name) {
            return text;
        }
        self.conversation
            .document()
            .history()
            .items()
            .iter()
            .rev()
            .filter_map(protocol::HistoryItem::as_note)
            .find(|note| note.context_name() == Some(name))
            .map(protocol::HistoryNote::text)
    }

    pub(crate) fn ensure_current_context_note(&mut self) {
        let text = self.current_context_note_text();
        if self.latest_context_note_text(protocol::DEFAULT_CONTEXT_NOTE_NAME) == Some(text.as_str())
        {
            return;
        }
        self.set_context_note(protocol::DEFAULT_CONTEXT_NOTE_NAME.to_string(), Some(text));
    }

    pub(crate) fn set_context_note(&mut self, name: String, text: Option<String>) {
        let append = match text {
            Some(text) => HistoryAppend::context(name, text),
            None => HistoryAppend::clear_context(name),
        };
        let has_visible_history = if self.agent_is_running() {
            true
        } else {
            match self.visible_session_history() {
                Ok(visible) => visible,
                Err(err) => {
                    smelt_perf::perf::record_value("session:history:visible_scan_error", 1);
                    self.notify_session_error_sticky(format!(
                        "failed to read session history: {err}"
                    ));
                    return;
                }
            }
        };
        if has_visible_history {
            let _ = self.queue_history_append(append);
        } else if let Err(err) = self.conversation.queue_history_append(append) {
            smelt_perf::perf::record_value("session:history:append_plan_error", 1);
            self.notify_session_error_sticky(format!("failed to update session context: {err}"));
        }
    }

    pub(crate) fn mode_append_base(&self) -> Result<protocol::AgentMode, String> {
        if self.agent_is_running() {
            Ok(self.conversation.applied_mode.clone())
        } else {
            self.mode_history_base()
        }
    }

    fn queue_history_append(&mut self, append: HistoryAppend) -> Result<(), &'static str> {
        if self.agent_is_running() {
            if let Err(err) = self.conversation.queue_history_append(append.clone()) {
                smelt_perf::perf::record_value("session:history:append_plan_error", 1);
                self.notify_session_error_sticky(format!("failed to queue session history: {err}"));
                return Err("history append failed");
            }
            self.core
                .engine
                .send(protocol::UiCommand::AppendHistoryItem { append });
        } else if self.has_visible_session_history() {
            self.apply_history_note(&append);
        } else {
            self.conversation.runtime.pending.remove(&append);
            return Err("no visible session history");
        }
        Ok(())
    }

    pub(crate) fn start_queued_input(
        &mut self,
        mut queued: QueuedInput,
    ) -> Result<(), QueuedInput> {
        self.clear_prompt_prediction();
        match &mut queued {
            QueuedInput::Literal(literal) => {
                let reply = literal.reply.take();
                let has_receipt = reply.is_some();
                let started = self.begin_agent_turn_from(
                    &literal.content.text_content(),
                    literal.content.clone(),
                    literal.sent_at_ms,
                    queue::InputSource::Literal(reply),
                );
                // A receipt reports the refusal. Without one, the text waits.
                if !has_receipt && !started.is_accepted() {
                    return Err(queued);
                }
            }
            QueuedInput::Request(req) => {
                use agent::{TurnRejection, TurnStart};
                use prompt_runtime::PendingPromptRecovery;
                let outcome = match &req.turn_options {
                    QueuedTurnOptions::CustomCommand { scope } => self.begin_command_request_turn(
                        req.display.clone(),
                        req.content.text_content().into_owned(),
                        scope.as_ref().clone(),
                        CommandTurnStart::Fresh,
                        req.sent_at_ms,
                    ),
                    QueuedTurnOptions::Default if !req.content.is_empty() => self
                        .begin_agent_turn_from(
                            &req.display,
                            req.content.clone(),
                            req.sent_at_ms,
                            queue::InputSource::Prompt(req.image_placement()),
                        ),
                    QueuedTurnOptions::Default => return Ok(()),
                };
                match outcome {
                    TurnStart::Started => {}
                    TurnStart::Pending => self.preserve_pending_prompt_submission(
                        PendingPromptRecovery::for_request(queued.into_prompt_replay(), true),
                    ),
                    TurnStart::Rejected(TurnRejection::Invalid) => self.restore_rejected_input(
                        PendingPromptRecovery::for_request(queued.into_prompt_replay(), true),
                    ),
                    TurnStart::Rejected(TurnRejection::Unavailable) => return Err(queued),
                }
            }
            QueuedInput::PreparingCommand(command) => {
                self.begin_preparing_command_turn(command.clone(), true);
            }
            QueuedInput::Command {
                line, sent_at_ms, ..
            } => {
                self.run_prompt_command(line, *sent_at_ms);
            }
            QueuedInput::Delivery(note) if !note.text().is_empty() => {
                if !self.begin_delivery_turn(note.clone()).is_accepted() {
                    return Err(queued);
                }
            }
            QueuedInput::Delivery(_) => {}
        }
        Ok(())
    }

    pub(crate) fn start_next_queued_input_if_idle(&mut self) -> bool {
        if self.prompt_input_is_busy() {
            return false;
        }
        self.start_next_queued_input()
    }

    /// Starts the next queued input, even while background work is busy.
    pub(crate) fn start_next_queued_input(&mut self) -> bool {
        if self.quit_is_pending() {
            return false;
        }
        let Some((stage, queued)) = schedule::next(self) else {
            return false;
        };
        let was_animating = self.working.is_animating();
        if !was_animating
            && self.working.last_outcome() == Some(crate::app::working::TurnOutcome::Complete)
        {
            self.working
                .continue_from_last(crate::app::working::TurnPhase::Working);
        }
        if let Err(queued) = self.start_queued_input(queued) {
            self.queue_mut().push_front(stage, queued);
        }
        if self.working.is_animating()
            && !self.conversation.is_active()
            && !self.turn_submission_is_pending()
        {
            self.working
                .finish(crate::app::working::TurnOutcome::Complete);
        }
        true
    }

    pub(crate) fn apply_context_window_update(&mut self, update: ContextWindowUpdate) {
        if !self.platform.accept_context_window_update(&update) {
            return;
        }
        if let Ok(value) = update.result {
            if self.core.config.context_window != value {
                self.core.config.revision = self.core.config.revision.wrapping_add(1);
                self.core.config.context_window = value;
            }
        }
    }

    #[cfg(test)]
    fn prepare_context_window_for_test(&mut self, target: ContextWindowTarget) -> Option<u64> {
        self.platform.prepare_context_window_for_test(target)
    }

    pub(crate) fn model_status_snapshot(&self) -> ModelStatusSnapshot {
        let selection = &self.core.config.model_selection;
        let (availability, reason) = selection.status();
        let reason = reason.map(str::to_owned);
        let providers = smelt_core::ManagedModels::provider_kinds()
            .into_iter()
            .map(|provider| {
                let state = self.managed_models.provider(provider);
                ManagedProviderStatusSnapshot {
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
        ModelStatusSnapshot {
            current: selection.active.as_ref().map(|model| model.key.clone()),
            requested: selection.requested_key.clone(),
            availability,
            reason,
            providers,
            context_window: self.platform.context_window_status(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: smelt_core::RuntimeState,
        startup_overrides: smelt_core::StartupOverrides,
        engine: EngineHandle,
        lua: crate::lua::LuaRuntime,
        clock: Arc<dyn protocol::clock::Clock>,
        env: Arc<smelt_core::env::RuntimeEnv>,
        options: TuiAppOptions,
    ) -> Self {
        lua.core_shared().set_clock(Arc::clone(&clock));
        let TuiAppOptions {
            startup_selections,
            app_events,
            managed_models,
            skills,
            mcp,
            prompt_inputs,
            session_persistence,
            origin,
            shows,
        } = options;
        let command = lua
            .core_shared()
            .cli_command
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let role = match (command, shows) {
            (Some(command), _) => Role::Command(command),
            (None, Some(shows)) => {
                Role::Viewer(Box::new(viewer::Viewer::new(shows, clock.instant_now())))
            }
            (None, None) => Role::Session,
        };
        let managed_models = managed_models.unwrap_or_else(smelt_core::ManagedModels::empty);
        let command_catalog = Arc::new(smelt_core::commands::CommandCatalog::new(
            lua.command_names_handle(),
        ));
        let input = PromptState::new_for_runtime(env.cwd(), env.runtime_dir().to_path_buf());
        let vim_enabled = config.settings.vim;

        let cwd = env.cwd().to_string_lossy().into_owned();
        let workspace = crate::app::cwd::WorkspaceState::new(cwd.clone());
        let project = smelt_worktree::project_context(
            workspace.cwd_path(),
            Some(std::path::Path::new(&config.settings.worktree_root)),
        );

        let runtime_state = config;

        let (term_w, term_h) = smelt_term::size().unwrap_or((80, 24));
        let placeholder_state = PlaceholderState::default();
        let prompt_placeholder_display = placeholder_state.prompt_display();
        let ui = {
            let mut ui = crate::smelt_edit::Ui::new();
            lua.shared().bind_window_lifetimes(&mut ui);
            let ui_clock = Arc::clone(&clock);
            ui.set_clock(Arc::new(move || ui_clock.instant_now()));
            ui.set_terminal_size(term_w, term_h);
            ui.set_theme(lua.shared().appearance().current());
            let input_display_buf = ui
                .buf_create_with_id(
                    crate::app::PROMPT_EDIT_BUF,
                    crate::smelt_edit::BufCreateOpts::default(),
                )
                .expect("PROMPT_EDIT_BUF slot is free");
            let parser: std::sync::Arc<dyn crate::smelt_edit::BufferParser> = std::sync::Arc::new(
                smelt_view::prompt_parser::PromptBufferParser::with_placeholder(
                    prompt_placeholder_display.clone(),
                    Arc::clone(&command_catalog),
                ),
            );
            if let Some(b) = ui.buf_mut(input_display_buf) {
                b.set_parser(parser);
                b.hold_attachments();
            }
            let transcript_display_buf = ui.buf_create(crate::smelt_edit::BufCreateOpts::default());
            let transcript_copier: std::sync::Arc<dyn crate::smelt_edit::BufferCopy> =
                std::sync::Arc::new(smelt_view::transcript_buf::TranscriptCopier);
            if let Some(b) = ui.buf_mut(transcript_display_buf) {
                b.readonly = true;
                b.set_copier(transcript_copier);
            }
            assert!(ui.win_open_split_at(
                crate::app::TRANSCRIPT_WIN,
                transcript_display_buf,
                crate::smelt_edit::WindowConfig {
                    gutters: crate::smelt_edit::Gutters {
                        pad_left: 0,
                        pad_right: 0,
                        scrollbar: true,
                    },
                    // Transcript blocks (code, diff) stamp `SourceLine` per row;
                    // `LineNumberGutter` is strict - text/markdown rows leave no
                    // stamp and contribute no gutter width.
                    gutter: Some(std::sync::Arc::new(
                        crate::smelt_edit::gutter::LineNumberGutter::new(),
                    )),
                    surface: crate::smelt_edit::WindowSurface::readonly_text(),
                    vim_enabled,
                    ..Default::default()
                },
            ));
            ui.set_window_host_document(
                crate::app::TRANSCRIPT_WIN,
                Some(crate::app::TRANSCRIPT_DOCUMENT),
            );
            ui.set_base_scope(crate::app::TRANSCRIPT_WIN, Some("transcript"));
            if let Some(w) = ui.win_mut(crate::app::TRANSCRIPT_WIN) {
                // Opt the transcript into per-frame tail-follow. Plugin leaves
                // stay pinned unless a caller explicitly requests tail mode.
                w.follow_tail();
            }
            assert!(ui.win_open_split_at(
                crate::app::PROMPT_WIN,
                input_display_buf,
                crate::smelt_edit::WindowConfig {
                    gutters: crate::smelt_edit::Gutters {
                        pad_left: 1,
                        pad_right: 1,
                        ..Default::default()
                    },
                    wrap: true,
                    vim_enabled,
                    ..Default::default()
                },
            ));
            ui.set_base_scope(crate::app::PROMPT_WIN, Some("prompt"));
            if let Some(w) = ui.win_mut(crate::app::PROMPT_WIN) {
                w.wrap_cursor_padding = true;
            }
            if role.shows_session() {
                // Seed a minimal splits tree (transcript + prompt) so overlay
                // anchors resolve before the first render frame. The Lua
                // composer in `runtime/lua/smelt/ui/screen.lua`
                // replaces this on the next render once `bring_up_lua` runs
                // and `prompt_chrome.lua` / `statusline.lua` have allocated
                // their windows.
                ui.set_layout(crate::content::layout::seed_layout_tree(
                    /* prompt_input_rows */ 1,
                ));
                ui.set_focus(crate::app::PROMPT_WIN);
            } else {
                // A Lua subcommand's view is its whole screen: the root holds
                // none of the session's windows.
                ui.set_layout(crate::smelt_edit::LayoutTree::vbox(Vec::new()));
            }
            ui
        };

        let inline_options = smelt_transcript::content::highlight::InlineOptions {
            file_icons: smelt_transcript::content::file_icons::FileIconOptions::new(
                runtime_state.settings.file_icons,
                runtime_state.settings.file_icon_colors,
                ui.theme().is_light(),
                Some(std::path::PathBuf::from(&cwd)),
            ),
            math_graphics: runtime_state.settings.math_rendering == "graphics",
        };
        let mut transcript = crate::app::transcript::TranscriptDocument::new();
        transcript.set_inline_options(inline_options.clone());
        let mut resume_preview_cache = crate::app::transcript::ResumePreviewCache::new(6);
        resume_preview_cache.set_inline_options(inline_options);

        let working_clock = Arc::clone(&clock);
        let started_at = clock.instant_now();
        let managed_models =
            crate::app::managed_models::ManagedModelState::new(managed_models, clock.instant_now());
        let initial_agent_mode = runtime_state.mode.clone();
        let initial_reasoning_effort = runtime_state.reasoning_effort.clone();
        let auto_reload_enabled = runtime_state.settings.auto_reload;
        let prompt_history = History::load(smelt_store::Store::new(env.state_dir()));
        let prompt_inputs = prompt_inputs
            .unwrap_or_else(|| smelt_core::prompt_inputs::PromptInputs::for_runtime(&env));
        debug_assert_eq!(
            lua.core_shared().frontend().runs_session(),
            !matches!(role, Role::Viewer(_)),
            "the Lua runtime was made for another role"
        );
        let mut core = smelt_core::Core::new(
            runtime_state,
            engine,
            clock,
            env,
            smelt_core::CoreOptions {
                startup_overrides,
                skills,
                mcp,
                ..smelt_core::CoreOptions::new(lua.core_shared(), project, prompt_inputs)
            },
        );
        if matches!(role, Role::Viewer(_)) {
            core.signals.show_session_elsewhere();
        }
        let open_session = core.open_session(transcript, session_persistence, origin);
        let (job_completion_tx, job_completion_rx) = tokio::sync::mpsc::unbounded_channel();
        core.jobs.set_completion_sender(job_completion_tx);
        let platform = crate::app::platform_runtime::PlatformRuntime::new(
            &core.env,
            role.runs_session(),
            job_completion_rx,
            app_events,
        );
        let lua = crate::lua::LuaGeneration::early(lua, Some(std::path::Path::new(&cwd)));
        let lua = crate::app::lua_lifecycle::LuaRuntimeController::new(lua);
        let watch_paths = crate::auto_reload::WatchPaths::from_manifest(
            lua.manifest.roots.clone(),
            lua.manifest.target_cwd.as_deref(),
        );
        let auto_reload = crate::auto_reload::AutoReloadController::new(
            auto_reload_enabled,
            watch_paths,
            lua.manifest.files.clone(),
        );
        let mut conversation = crate::app::conversation::ConversationRuntime::new(
            open_session,
            resume_preview_cache,
            initial_agent_mode,
            initial_reasoning_effort,
        );
        if let Role::Viewer(viewer) = &role {
            conversation.show_elsewhere(viewer.client());
        }
        Self {
            core,
            conversation,
            lua,
            loading_lua: None,
            command_catalog,
            transcript_rows_cache: Default::default(),
            prompt: crate::app::prompt_runtime::PromptRuntime::new(
                prompt_history,
                input,
                placeholder_state,
            ),
            overlays: crate::app::overlay_runtime::OverlayRuntime::default(),
            workspace,
            exit: None,
            control_override: None,
            accepts_messages: false,
            pending_session_save: false,
            role,
            paint_registry: crate::lua::paint::PaintRegistry::default(),
            paint_timeline: crate::lua::paint::PaintTimeline::default(),
            scroll: scroll::ScrollState::default(),
            hovered_leaf: None,
            program_press: None,
            working: crate::app::working::WorkingState::new(working_clock),
            host_work: host_dispatch::HostWorkState::default(),
            native_ui: engine_events::NativeSessionUi::default(),
            layout: crate::content::layout::LayoutState::default(),
            main_layout_inputs: None,
            platform,
            screen: Default::default(),
            lifetime: Default::default(),
            transcript_window_loader: None,
            transcript_detail: crate::app::transcript_detail::TranscriptDetailRuntime::default(),
            session_load: crate::app::session_load::SessionLoadRuntime::default(),
            pending_rewind: None,
            rewind_operations: crate::app::session_load::SessionOperationRuntime::default(),
            session_preview: crate::app::session_preview::SessionPreviewRuntime::default(),
            pending_transcript_search: None,
            frame_scheduler: crate::app::render_loop::FrameScheduler::default(),
            transcript_work: crate::app::transcript_work::TranscriptWorkQueue::default(),
            continuing_engine_ask_ids: std::collections::HashSet::new(),
            stream_event_arrived_at: None,
            composed: None,
            plugin_streams: Vec::new(),
            last_width: term_w,
            last_height: term_h,
            managed_models,
            busy_stack: BusyStack::default(),
            mcp_awaited: false,
            api_base_normalization_warnings: HashSet::new(),
            startup_selections,
            app_focus: AppFocus::Prompt,
            auto_reload,
            ui,
            timers: Timers {
                last_prompt_clear: None,
                last_keypress: None,
                dialog_key_guard: None,
                last_input: started_at,
                pending_transcript_fold_chord: None,
                pending_chord: None,
            },
            runtime_sync: Default::default(),
        }
    }

    pub(crate) fn system_prompt_sections(&self) -> smelt_harness::session_host::prompt::Sections {
        smelt_harness::session_host::prompt::sections(
            &self.core,
            &self.lua,
            smelt_harness::session_host::SessionFrontend::audience(self),
        )
    }

    pub(crate) fn assemble_system_prompt(&self) -> String {
        self.system_prompt_sections().join()
    }

    pub(crate) fn stop_shell_jobs(&mut self) {
        self.core.jobs.clear();
        let _ = self.platform.drain_job_completions();
    }

    /// Fire due timer callbacks; re-arms recurring entries and drops one-shots.
    /// Tells the user about each action no report showed in time.
    fn expire_actions(&mut self) {
        for message in self.core.expire_actions() {
            self.notify_error(message);
        }
    }

    /// Shows each running tool call whose work runs in the background, as
    /// the user sees it, there.
    fn sync_tool_calls_in_background(&mut self) {
        let now = self.core.clock.instant_now();
        let core = &self.core;
        self.conversation
            .set_tools_in_background(|call| core.call_in_background(call), now);
    }

    pub(crate) fn tick_timers(&mut self) {
        let due = self.core.timers.drain_due(self.lua.lua());
        if due.is_empty() {
            return;
        }
        self.deliver_window_events();
        self.lua.shared().request_frame();
        let lua = self.lua.execution();
        crate::lua::scope_app(self, move || {
            for func in due {
                let _perf = smelt_perf::perf::begin("lua:timer");
                if let Err(e) = func.call::<()>(()) {
                    lua.record_error(format!("timer: {e}"));
                }
            }
        });
    }

    fn keymap_pending_cell_value(&self) -> String {
        self.timers
            .pending_chord
            .as_ref()
            .map(|pending| smelt_core::keymap::display_chord_sequence(&pending.tokens().concat()))
            .unwrap_or_default()
    }

    pub(crate) fn expire_pending_keymap_chord(&mut self) -> bool {
        let now = self.core.clock.instant_now();
        let expired = self.timers.pending_chord.take_if(|pending| {
            let expires_at = pending.policy.expires_at();
            expires_at.is_some_and(|expires_at| expires_at <= now)
        });
        let Some(pending) = expired else {
            return false;
        };
        self.release_chord(pending);
        true
    }

    fn pending_keymap_chord_expiry_delay(&self) -> Option<Duration> {
        let expires_at = self.timers.pending_chord.as_ref()?.policy.expires_at()?;
        Some(expires_at.saturating_duration_since(self.core.clock.instant_now()))
    }

    /// Publish prompt, mode, keymap, transcript navigation, time,
    /// and work-state signals whenever their values change.
    pub(crate) fn publish_diff_signals(&mut self) {
        let keymap_pending = self.keymap_pending_cell_value();
        self.core
            .signals
            .publish_if_changed("vim_mode", self.vim_mode_cell_value());
        self.core
            .signals
            .publish_if_changed("vim_pending_input", self.vim_pending_input_cell_value());
        self.core
            .signals
            .publish_if_changed("keymap_pending", keymap_pending);
        let fast_mode = self.fast_mode_active();
        let prompt_queue_revision = self.queue_revision();
        self.core.signals.publish_if_changed("fast_mode", fast_mode);
        self.publish_selection_signals();
        self.core
            .signals
            .publish_if_changed("mode_pending", self.mode_pending());
        self.core
            .signals
            .publish_if_changed("reasoning_pending", self.reasoning_effort_pending());
        self.core
            .signals
            .publish_if_changed("prompt_queue_revision", prompt_queue_revision);
        self.core
            .signals
            .publish_if_changed("prompt_stashed", self.prompt.input.has_stash());
        self.publish_workspace_signals();

        self.core.signals.publish_if_changed(
            "session_title",
            self.conversation
                .session()
                .title
                .clone()
                .unwrap_or_default(),
        );
        let slug = self.conversation.session().slug.clone().unwrap_or_default();
        // The label is the slug to show: empty when there is nothing to see.
        let task_label = if slug.trim().is_empty() {
            String::new()
        } else {
            slug.clone()
        };
        self.core
            .signals
            .publish_if_changed("task_label", task_label);
        self.core.signals.publish_if_changed("session_slug", slug);

        let report = self.live_report();
        self.core
            .signals
            .publish_if_changed("running_procs", report.running_procs);
        self.core
            .signals
            .publish_if_changed("running_agents", report.running_agents);

        let pending_interaction = self.deferred_dialogs().next().map(DeferredDialog::reason);
        self.core
            .signals
            .publish_if_changed("pending_interaction", pending_interaction);

        let prompt_resizing = self.prompt_resizing();
        self.core
            .signals
            .publish_if_changed("prompt_resize_active", prompt_resizing);
        self.publish_work_signals();
    }

    /// Publish where the focused window's cursor and viewport are. Their rows
    /// and columns follow edits only once the window is laid out for the
    /// frame, so the render loop calls this after syncing the views.
    pub(crate) fn publish_view_signals(&mut self, has_prompt_cursor: bool) {
        let attachment = has_prompt_cursor
            .then(|| self.prompt_attachment_position())
            .flatten();
        self.core
            .signals
            .publish_if_changed("prompt_attachment", attachment);
        let cursor = self.focused_cursor_pos();
        let viewport = self.focused_viewport_pos();
        self.core.signals.publish_if_changed("cursor_pos", cursor);
        self.core
            .signals
            .publish_if_changed("viewport_pos", viewport);
    }

    fn prompt_attachment_position(&self) -> Option<smelt_core::signals::AttachmentPosition> {
        let win = self.prompt_win();
        let buf = self.prompt_buf();
        let attachment = self.prompt_attachment_at_cursor()?;
        let rect = self.ui.split_rect(PROMPT_WIN)?;
        let (row, col) = win.caret_position(buf, rect.width, rect.height)?;
        Some(smelt_core::signals::AttachmentPosition {
            key: attachment.content_key(),
            row: rect.y + row,
            col: rect.x + col,
            screen: self.ui.terminal_size(),
        })
    }

    /// The attachment whose label is under the painted prompt caret, which a
    /// mouse press moves before `cpos`.
    pub(crate) fn prompt_attachment_at_cursor(
        &self,
    ) -> Option<&smelt_buffer::attachment::Attachment> {
        self.prompt_buf()
            .attachment_at(self.prompt_win().effective_endpoint())
    }

    /// The user is dragging the prompt's top edge.
    pub(crate) fn prompt_resizing(&self) -> bool {
        self.ui
            .active_resize()
            .is_some_and(|(owner, _)| owner == smelt_edit::ChromeOwner::Window(PROMPT_WIN))
    }

    /// User-facing vim mode label for the focused surface - or empty
    /// when no vim-enabled surface owns input. The Lua statusline reads
    /// this directly from the `vim_mode` cell.
    fn vim_mode_cell_value(&self) -> String {
        let Some(mode) = self.focused_vim_mode() else {
            return String::new();
        };
        match mode {
            crate::smelt_edit::VimMode::Insert => "INSERT",
            crate::smelt_edit::VimMode::Visual => "VISUAL",
            crate::smelt_edit::VimMode::VisualLine => "V-LINE",
            crate::smelt_edit::VimMode::Normal => "NORMAL",
        }
        .into()
    }

    fn vim_pending_input_cell_value(&self) -> String {
        self.ui
            .focused_window()
            .and_then(|w| w.vim_pending_input())
            .unwrap_or_default()
    }

    /// Cursor position of the focused window, published as `cursor_pos`.
    /// Returns the default `(0, 0, 0)` when no focused window has lines.
    fn focused_cursor_pos(&self) -> smelt_core::signals::CursorPos {
        let Some(w) = self.ui.focused_window() else {
            return smelt_core::signals::CursorPos::default();
        };
        let Some(buf) = self.ui.buf(w.buf) else {
            return smelt_core::signals::CursorPos::default();
        };
        let total = buf.line_count();
        if total == 0 {
            return smelt_core::signals::CursorPos::default();
        }
        let line_idx = w.cursor_abs_row();
        let scroll_pct = if total <= 1 {
            100u8
        } else {
            ((line_idx * 100) / (total.saturating_sub(1) as u64)).min(100) as u8
        };
        smelt_core::signals::CursorPos {
            line: (line_idx as u32) + 1,
            col: (w.cursor_col() as u32) + 1,
            scroll_pct,
        }
    }

    /// Viewport position of the focused window, published as `viewport_pos`.
    /// Row-backed transcript views report progress through their full logical extent.
    fn focused_viewport_pos(&self) -> smelt_core::signals::ViewportPos {
        let Some(w) = self.ui.focused_window() else {
            return smelt_core::signals::ViewportPos::default();
        };
        let Some(buf) = self.ui.buf(w.buf) else {
            return smelt_core::signals::ViewportPos::default();
        };
        let metrics = match w.viewport.and_then(|viewport| viewport.scrollbar) {
            Some(bar) => bar.metrics(w.scroll_top()),
            None => crate::smelt_edit::ViewportMetrics::new(
                w.scroll_top(),
                w.scroll_row_total(buf),
                w.viewport.map_or(1, |viewport| viewport.rect.height),
            ),
        };
        smelt_core::signals::ViewportPos {
            scroll_pct: metrics.scroll_pct,
        }
    }

    fn continuation_is_scheduled(&self) -> bool {
        self.conversation
            .runtime
            .turns
            .continuation
            .is_some_and(|token| {
                self.lua
                    .shared()
                    .scheduled_continuation
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|(session_id, scheduled_token)| {
                        session_id == &self.conversation.session().id && *scheduled_token == token
                    })
            })
    }

    /// Logical activity for the UI, plugins, and public status. Scheduled
    /// continuations keep working between engine turns without owning a busy
    /// token, which would prevent the scheduler from dispatching them.
    pub(crate) fn resolve_work_state(&self) -> (crate::app::working::WorkState, String) {
        use crate::app::working::{TurnOutcome, WorkState};
        let engine = self.working.engine_state();
        let busy_label = self.busy_stack.top_label();
        let outcome = self.working.last_outcome();

        let state = if let Some(s) = engine {
            s
        } else if self.busy_stack.is_busy() {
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
    pub(crate) fn work(&self) -> smelt_control::Work {
        use crate::app::working::{TurnOutcome, WorkState};

        if let Some(viewer) = self.viewer() {
            return viewer.work(self.core.clock.instant_now());
        }
        let (state, label) = self.resolve_work_state();
        let outcome = match (state, self.working.last_outcome()) {
            (WorkState::Working, _) | (_, None) => None,
            (_, Some(TurnOutcome::Complete)) => Some("done".into()),
            (_, Some(TurnOutcome::Cancelled | TurnOutcome::Failed)) => Some("interrupted".into()),
        };
        let turn = self.working.is_animating();
        let elapsed = if !turn && self.busy_stack.is_busy() {
            self.busy_stack.elapsed()
        } else {
            self.working.elapsed()
        };
        let retry = self.working.retry_info();
        smelt_control::Work {
            state: state.as_str().into(),
            label,
            outcome,
            elapsed_ms: elapsed.unwrap_or_default().as_millis() as u64,
            running: state != WorkState::Paused && (turn || self.busy_stack.is_busy()),
            retry: retry.map(|(attempt, remaining_ms)| smelt_control::Retry {
                attempt,
                remaining_ms,
            }),
            foreground: self.foreground_wait(),
            tokens_per_second: self.working.display_tps(),
        }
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
        self.core
            .signals
            .publish_if_changed("agent_status", self.agent_status().to_string());
        self.core.signals.publish_if_changed("work_label", label);
        self.core.signals.publish_if_changed(
            "work_continuation_token",
            self.conversation.runtime.turns.continuation.unwrap_or(0),
        );
        self.core.signals.publish_if_changed(
            "work_pause_kind",
            self.conversation
                .runtime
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
        self.core
            .signals
            .publish_if_changed("work_busy", self.busy_stack.entries_snapshot());
    }

    /// Publish the `model`, `mode` and `reasoning` signals from config.
    /// Call it right after changing any of them, so Lua and tool snapshots
    /// see the new value before the next frame.
    pub(crate) fn publish_selection_signals(&mut self) {
        self.core.publish_selection_signals();
    }

    /// The public status from the user's side: `blocked` while the agent
    /// waits on them (a permission request or question, shown or queued),
    /// `working` while it works or will continue on its own, else `idle`.
    fn agent_status(&self) -> &'static str {
        use smelt_control::public_status::{PublicReason, PublicState};

        let report = self.live_report();
        match (report.state, report.reason) {
            (
                PublicState::NeedsAttention,
                Some(PublicReason::Permission | PublicReason::Question),
            ) => "blocked",
            (PublicState::Busy | PublicState::Waiting, _) => "working",
            _ => "idle",
        }
    }

    fn public_attention_reason(&self) -> Option<smelt_control::public_status::PublicReason> {
        use smelt_control::public_status::PublicReason;

        if !self.core.confirms.is_clear() {
            Some(PublicReason::Permission)
        } else if !self.core.questions.is_empty() || self.modal_blocks_agent() {
            Some(PublicReason::Question)
        } else {
            self.deferred_dialogs().next().map(DeferredDialog::reason)
        }
    }

    fn public_status_state_reason(
        &self,
    ) -> (
        smelt_control::public_status::PublicState,
        Option<smelt_control::public_status::PublicReason>,
    ) {
        use crate::app::working::WorkState;
        use smelt_control::public_status::PublicState;

        if let Some(reason) = self.public_attention_reason() {
            return (PublicState::NeedsAttention, Some(reason));
        }

        let (work_state, _) = self.resolve_work_state();
        let outcome = match work_state {
            WorkState::Working | WorkState::Retrying | WorkState::Paused | WorkState::Busy => {
                return (PublicState::Busy, None)
            }
            _ if self.conversation.runtime.turns.pause.is_some()
                && self.continuation_is_scheduled() =>
            {
                return (PublicState::Waiting, None)
            }
            WorkState::Idle | WorkState::Done | WorkState::Interrupted => {
                self.working.last_outcome()
            }
        };
        self.conversation
            .runtime
            .public_state(&self.core, outcome, self.view())
    }

    /// Who sees the session, in the terminal of this process or elsewhere.
    fn view(&self) -> smelt_harness::session_host::View {
        match self.screen.focus() {
            Some(focused) => smelt_harness::session_host::View {
                window: Some(std::process::id()),
                focused: Some(focused),
            },
            None => self.conversation.runtime.view(),
        }
    }

    pub(crate) fn publish_public_status(&mut self) {
        self.platform.publish_status(self.live_report());
    }

    pub(crate) fn session_status(&self) -> smelt_core::host::SessionStatus {
        if let Some(status) = self.viewer().and_then(viewer::Viewer::status) {
            return viewer::session_status(status);
        }
        smelt_core::host::SessionStatus {
            mode_pending: self.mode_pending(),
            reasoning_pending: self.reasoning_effort_pending(),
            context_recalculating: self.working.is_compacting()
                || self.busy_stack.context_recalculating(),
            ..smelt_core::host::SessionStatus::read(&self.core, self.conversation.session())
        }
    }

    pub(crate) fn live_report(&self) -> smelt_control::public_status::StatusReport {
        if let Some(status) = self.viewer().and_then(viewer::Viewer::status) {
            return status.report.clone();
        }
        let report = self.conversation.runtime.status_report(
            &self.core,
            self.workspace.cwd().to_owned(),
            self.view(),
            self.public_status_state_reason(),
        );
        smelt_control::public_status::StatusReport {
            ending: self.quit_is_pending() && self.exit_kind() != exit::ExitKind::Restart,
            ..report
        }
    }

    /// Drain pending signal notifications and invoke subscribers.
    pub(crate) fn drain_signals_pending(&mut self) {
        let work = self.lua.shared().begin_work();
        if self.core.signals.has_pending() {
            let lua = self.lua.execution();
            crate::lua::scope_app(self, || lua.drain_signals());
        }
        self.finish_lua_work(&work);
    }

    pub(crate) fn sync_prompt_placeholder_display(&mut self) {
        if self.prompt.placeholders.sync_prompt_display() {
            if let Some(buf) = self.ui.buf_mut(crate::app::PROMPT_EDIT_BUF) {
                buf.invalidate_render_cache();
            }
        }
    }

    /// Returns the current placeholder text on `win`, if any.
    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn placeholder_text(&mut self, win: crate::smelt_edit::WinId) -> Option<String> {
        if let Some(text) = self.prompt.placeholders.text(win) {
            return Some(text.to_string());
        }
        let buf = self.ui.win_buf_mut(win)?;
        crate::content::prompt_buf::placeholder_text(buf)
    }

    /// Set the placeholder text on `win`. Empty text clears any prior placeholder.
    pub fn set_placeholder(&mut self, win: crate::smelt_edit::WinId, text: String) {
        if text.is_empty() {
            self.clear_placeholder(win);
            return;
        }
        if win == crate::app::PROMPT_WIN {
            self.prompt.placeholders.set_text(win, text);
            self.sync_prompt_placeholder_display();
            return;
        }
        if self.ui.win(win).is_none() {
            return;
        }
        self.prompt.placeholders.set_text(win, text.clone());
        if let Some(buf) = self.ui.win_buf_mut(win) {
            crate::content::prompt_buf::set_placeholder_extmark(buf, Some(text));
        }
    }

    /// Clear the placeholder on `win`. Idempotent.
    pub fn clear_placeholder(&mut self, win: crate::smelt_edit::WinId) {
        self.prompt.placeholders.clear(win);
        if win == crate::app::PROMPT_WIN {
            self.sync_prompt_placeholder_display();
        }
        if let Some(buf) = self.ui.win_buf_mut(win) {
            crate::content::prompt_buf::set_placeholder_extmark(buf, None);
        }
    }

    pub(crate) fn transcript_win(&self) -> &crate::smelt_edit::Window {
        self.ui.win(TRANSCRIPT_WIN).expect("transcript window")
    }

    pub(crate) fn transcript_win_mut(&mut self) -> &mut crate::smelt_edit::Window {
        self.ui.win_mut(TRANSCRIPT_WIN).expect("transcript window")
    }

    pub(crate) fn prompt_buf(&self) -> &crate::smelt_edit::Buffer {
        self.ui
            .buf(crate::app::PROMPT_EDIT_BUF)
            .expect("prompt edit buffer")
    }

    pub(crate) fn prompt_win(&self) -> &crate::smelt_edit::Window {
        self.ui.win(crate::app::PROMPT_WIN).expect("prompt window")
    }

    pub(crate) fn prompt_win_mut(&mut self) -> &mut crate::smelt_edit::Window {
        self.ui
            .win_mut(crate::app::PROMPT_WIN)
            .expect("prompt window")
    }

    /// Width available for transcript content (window width minus gutter and scrollbar columns).
    pub(crate) fn transcript_width(&self) -> usize {
        self.ui
            .win_content_width(TRANSCRIPT_WIN)
            .map(|width| (width as usize).max(1))
            .unwrap_or_else(|| {
                let (terminal_width, _) = self.ui.terminal_size();
                let win = self.transcript_win();
                let gutter_width = self
                    .ui
                    .buf(win.buf)
                    .map(|buf| win.gutter_width(buf))
                    .unwrap_or(0)
                    .min(terminal_width);
                let width = win
                    .config()
                    .gutters
                    .content_width_with_gutter(terminal_width, gutter_width);
                (width as usize).max(1)
            })
    }

    /// Resolves a raw leaf id to a live `Window` or a registered paint region (`None` if unrecognised).
    pub(crate) fn resolve_leaf_id(&self, raw_id: u64) -> Option<crate::lua::paint::LeafKind> {
        let win = crate::smelt_edit::WinId(raw_id);
        if self.ui.win(win).is_some() {
            // Catches a future regression where the smelt-edit allocator
            // grows past the partition boundary into paint-id space.
            debug_assert!(
                raw_id < crate::lua::paint::PAINT_ID_BASE,
                "WinId {raw_id} crossed into PaintId half (>= {})",
                crate::lua::paint::PAINT_ID_BASE
            );
            return Some(crate::lua::paint::LeafKind::Window(win));
        }
        let paint_id = crate::smelt_edit::layout::PaintId(raw_id);
        if self.paint_registry.contains(paint_id) {
            return Some(crate::lua::paint::LeafKind::Paint(paint_id));
        }
        None
    }

    pub(crate) fn notify(&mut self, message: String) {
        self.record_notice(
            smelt_core::messages::MessageKind::Info,
            "smelt".into(),
            message,
        );
    }

    pub(crate) fn drain_persist_reports(&mut self) {
        if let Some(report) = self.conversation.open_mut().drain_report() {
            let session_id = self.conversation.session().id.clone();
            match &report.startup {
                Some(Ok(())) => self.conversation.runtime.restore_waiting(),
                Some(Err(cause)) => {
                    self.fail_pending_turn_submission(&cause.message);
                    self.notify_writer_startup_failure(cause);
                }
                None => {}
            }
            if report.durable {
                self.dismiss_session_save_failure_notification(&session_id);
            }
            if let Some(cause) = &report.failure {
                self.notify_session_persistence_failure(&session_id, cause);
            }
            if let Some(warning) = report.audit_warning {
                self.notify_warn(warning);
            }
        }
        self.poll_session_adoption();
        self.poll_ownership_recovery();
        self.poll_pending_rewind();
    }

    pub(crate) fn handle_app_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::ManagedModelsRefreshCompleted { token, outcome } => {
                self.handle_managed_models_refresh(token, outcome)
            }
            AppEvent::ManagedModelsRetry {
                provider,
                auth_revision,
                desired_revision,
            } => self.handle_managed_models_retry(provider, auth_revision, desired_revision),
            AppEvent::ClaudeCodeModelsListed(models) => {
                self.handle_claude_code_models_listed(models)
            }
            AppEvent::ManagedAuthChecked { snapshots } => {
                self.handle_managed_auth_checked(snapshots)
            }
            AppEvent::McpStartupReady {
                busy_token,
                readiness,
            } => {
                let warning = self
                    .core
                    .mcp
                    .as_ref()
                    .and_then(|manager| manager.unavailable_warning(readiness));
                self.busy_stack.release(busy_token);
                self.start_next_queued_input_if_idle();
                if let Some(warning) = warning {
                    self.notify_warn(warning);
                }
            }
            AppEvent::Program { win, event } => self.handle_program_event(win, event),
            AppEvent::TranscriptSearchCompleted(result) => {
                self.handle_transcript_search_worker_result(result)
            }
            AppEvent::TranscriptWindowLoaded(result) => {
                let current = self
                    .transcript_window_loader
                    .as_ref()
                    .is_some_and(|loader| loader.is_current(&result));
                if current {
                    let redraw = self
                        .conversation
                        .transcript_mut()
                        .install_window_load(*result);
                    if !self.conversation.transcript().window_load_is_pending() {
                        self.retry_pending_transcript_search();
                    }
                    if redraw {
                        self.ui.force_redraw();
                        self.request_urgent_render();
                    }
                }
            }
            AppEvent::TurnInputPrepared(result) => self.handle_turn_input_prepared(*result),
            AppEvent::SessionLoadCompleted(result) => {
                self.handle_session_load_worker_result(*result)
            }
            AppEvent::SessionForked(result) => self.handle_session_forked(result),
            AppEvent::OwnershipRecoveryReady => self.poll_ownership_recovery(),
            AppEvent::RewindPrepared(result) => self.handle_rewind_worker_result(*result),
            AppEvent::SessionPreviewCompleted(result) => {
                self.handle_session_preview_worker_result(result)
            }
            AppEvent::Terminate => self.exit_as(exit::ExitKind::Terminated),
            AppEvent::TerminalClosed => self.terminal_closed(),
            #[cfg(unix)]
            AppEvent::TerminalResized => self.handle_terminal_resized(),
        }
    }

    pub(crate) fn notify_error(&mut self, message: String) {
        self.record_notice(
            smelt_core::messages::MessageKind::Error,
            "smelt".into(),
            message,
        );
    }

    fn notify_error_sticky(&mut self, scope: NotificationScope, message: String) {
        self.record_scoped_notice(
            smelt_core::messages::MessageKind::Error,
            "smelt".into(),
            message,
            true,
            scope,
        );
    }

    pub(crate) fn notify_application_error_sticky(&mut self, message: String) {
        self.notify_error_sticky(NotificationScope::Application, message);
    }

    pub(crate) fn notify_workspace_error_sticky(&mut self, message: String) {
        self.notify_error_sticky(NotificationScope::Workspace, message);
    }

    pub(crate) fn notify_session_error_sticky_for(&mut self, session_id: &str, message: String) {
        self.notify_error_sticky(NotificationScope::Session(session_id.to_string()), message);
    }

    pub(crate) fn notify_session_error_sticky(&mut self, message: String) {
        let session_id = self.conversation.session().id.clone();
        self.notify_session_error_sticky_for(&session_id, message);
    }

    pub(crate) fn notify_turn_error_sticky(&mut self, message: String) {
        self.notify_error_sticky(NotificationScope::Turn, message);
    }

    pub(crate) fn notify_operation_error_sticky(
        &mut self,
        operation: NotificationOperation,
        message: String,
    ) {
        self.notify_error_sticky(NotificationScope::Operation(operation), message);
    }

    pub(crate) fn notify_session_save_failure(&mut self, session_id: &str, message: &str) {
        protocol::log::entry(
            protocol::log::Level::Error,
            "session_save_failed",
            &serde_json::json!({
                "session_id": session_id,
                "message": message,
            }),
        );
        // A prefix still resumes the session and leaves the one-line notice room for the cause.
        let short_id = session_id.get(..8).unwrap_or(session_id);
        self.record_scoped_notice(
            smelt_core::messages::MessageKind::Error,
            "smelt".into(),
            format!("failed to save session {short_id}: {message}"),
            true,
            NotificationScope::Operation(NotificationOperation::SessionPersistence(
                session_id.to_string(),
            )),
        );
    }

    pub(crate) fn notify_session_persistence_failure(
        &mut self,
        session_id: &str,
        cause: &smelt_session::writer::PersistenceCause,
    ) {
        let message = match cause.class {
            smelt_session::writer::PersistenceFailureClass::Ownership => cause.message.clone(),
            smelt_session::writer::PersistenceFailureClass::Invariant
            | smelt_session::writer::PersistenceFailureClass::Environment
            | smelt_session::writer::PersistenceFailureClass::Unavailable => format!(
                "{}; fix the storage problem, then run /retry-save to continue this session",
                cause.message
            ),
        };
        self.notify_session_save_failure(session_id, &message);
    }

    pub(crate) fn notify_warn(&mut self, message: String) {
        self.record_notice(
            smelt_core::messages::MessageKind::Warning,
            "smelt".into(),
            message,
        );
    }

    pub(crate) fn warn_if_api_base_normalized(&mut self) {
        let Some(active) = self.core.config.active_model() else {
            return;
        };
        let Some(hint) = smelt_llm::api_base_normalization_hint(&active.api_base) else {
            return;
        };
        let key = format!(
            "{}\n{}\n{}",
            active.provider_type, hint.original, hint.normalized
        );
        if !self.api_base_normalization_warnings.insert(key) {
            return;
        }
        self.record_notice(
            smelt_core::messages::MessageKind::Warning,
            "config".into(),
            format!(
                "api_base includes /{}; using {} instead.\nSet api_base to the base URL to avoid ambiguity.",
                hint.endpoint, hint.normalized
            ),
        );
    }

    /// Log the full message before publishing this occurrence to the UI.
    pub(crate) fn record_notice(
        &mut self,
        kind: smelt_core::messages::MessageKind,
        source: String,
        body: String,
    ) {
        self.record_scoped_notice(kind, source, body, false, NotificationScope::Transient);
    }

    /// Lua has already recorded this occurrence in the message log.
    pub(crate) fn show_notice(&mut self, notice: smelt_core::messages::Notice) {
        self.deliver_notice(notice, false, NotificationScope::Transient);
    }

    fn record_scoped_notice(
        &mut self,
        kind: smelt_core::messages::MessageKind,
        source: String,
        body: String,
        sticky: bool,
        scope: NotificationScope,
    ) {
        let notice = smelt_core::messages::Notice { kind, source, body };
        self.lua.core_shared().log_notice(&notice);
        self.deliver_notice(notice, sticky, scope);
    }

    fn deliver_notice(
        &mut self,
        notice: smelt_core::messages::Notice,
        sticky: bool,
        scope: NotificationScope,
    ) {
        self.core.signals.emit_dyn(
            "notice",
            std::rc::Rc::new(smelt_core::signals::NoticeEvent {
                notice,
                sticky,
                scope,
            }),
        );
    }

    fn invalidate_notices(&mut self, event: NoticeInvalidation) {
        self.core
            .signals
            .emit_dyn("notice_invalidated", std::rc::Rc::new(event));
    }

    pub(crate) fn dismiss_operation_notification(&mut self, operation: NotificationOperation) {
        self.invalidate_notices(NoticeInvalidation::Operation(operation));
    }

    pub(crate) fn dismiss_session_save_failure_notification(&mut self, session_id: &str) {
        self.dismiss_operation_notification(NotificationOperation::SessionPersistence(
            session_id.to_owned(),
        ));
    }

    /// How often to repaint while feedback that follows the user's hand
    /// animates (drags, yank flashes, overlays), or `None` when nothing does.
    /// Everything else schedules its own repaints: transcript renderers with
    /// `refresh_after`, Lua with timers.
    pub(crate) fn animation_frame_interval(&self) -> Option<Duration> {
        let now = self.core.clock.instant_now();
        // A focused overlay animates only for its `tick` handlers; everything
        // else in it repaints on demand like the rest of the UI.
        if !self.screen.visible() {
            return None;
        }
        let animating = (self.ui.focused_overlay().is_some() && self.ui.wants_ticks())
            || self.ui.yank_flash_active(now)
            || self.ui.drag_capture_window().is_some();
        animating.then(|| {
            self.ui
                .drag_autoscroll_interval()
                .unwrap_or(Duration::from_millis(16))
        })
    }

    /// Deliver the window events of what the user did so far. Lua runs only
    /// after them: a key binding, task step or timer never reads a cursor or
    /// scroll the window's handlers have not seen, so a Lua write of the
    /// view can treat it as known. The loop delivers each key batch's events
    /// before anything else runs, so this matters within a batch and to
    /// callers that drive tasks or timers themselves.
    pub(crate) fn deliver_window_events(&mut self) {
        self.dispatch_ui_window_events(false);
    }

    /// Focus, resize, scroll and cursor events report a change from the
    /// last frame, often after the loop has painted it. Their handlers may
    /// change what is shown, so they get a frame of their own.
    fn dispatch_ui_window_events(&mut self, include_tick: bool) {
        let mut changed = false;
        {
            let mut enqueue = self.lua.ui_callback();
            if include_tick {
                self.ui.dispatch_tick(&mut enqueue);
            }
            let mut lua_invoke = |handle, win, payload: &crate::smelt_edit::Payload| {
                changed = true;
                enqueue(handle, win, payload);
            };
            self.ui.dispatch_focus_events(&mut lua_invoke);
            self.ui.dispatch_resize_events(&mut lua_invoke);
            self.ui.dispatch_scroll_events(&mut lua_invoke);
            self.ui.dispatch_cursor_events(&mut lua_invoke);
        }
        self.flush_lua_callbacks();
        if changed {
            self.request_continuation_render();
        }
    }

    fn warmup_workspace_files(&mut self) {
        let files = &mut self.core.workspace_files;
        self.lua.shared().configure_file_search(files);
        let _ = files.warmup(self.workspace.cwd_path());
    }

    fn render_scheduled_after_startup_work(
        &mut self,
        pre_first_frame_startup: &mut Option<smelt_perf::perf::Guard>,
        first_frame_pending: &mut bool,
    ) {
        if !std::mem::take(first_frame_pending) {
            if self.scheduled_frame_is_due() {
                self.render_scheduled();
            }
            return;
        }
        drop(pre_first_frame_startup.take());
        let first_render_startup = smelt_perf::perf::begin("startup:first_render");
        self.render_normal();
        smelt_perf::perf::record_value(
            "startup:first_frame_at_us",
            smelt_perf::perf::timestamp_us(),
        );
        drop(first_render_startup);
        self.warmup_workspace_files();
    }

    pub(crate) fn finalize_graceful_shutdown(&mut self) -> Result<(), String> {
        if self.conversation.is_active() {
            self.stop_for_exit();
        }
        self.drain_signals_pending();
        self.stop_shell_jobs();
        let shutdown = self.shutdown_persist().err();
        let unflushed = self.session_document_has_unflushed_work().then(|| {
            format!(
                "session {} still has unflushed changes",
                self.conversation.session().id
            )
        });
        match (unflushed, shutdown) {
            (Some(unflushed), Some(shutdown)) => Err(format!("{unflushed}; {shutdown}")),
            (Some(error), None) | (None, Some(error)) => Err(error),
            (None, None) => Ok(()),
        }
    }

    fn handle_platform_event(&mut self, event: crate::app::platform_runtime::PlatformEvent) {
        match event {
            crate::app::platform_runtime::PlatformEvent::App(event) => {
                let window_loaded = matches!(&event, AppEvent::TranscriptWindowLoaded(_));
                self.handle_app_event(event);
                if !window_loaded {
                    self.request_continuation_render();
                }
            }
            crate::app::platform_runtime::PlatformEvent::ContextWindow(update) => {
                self.apply_context_window_update(*update);
            }
            crate::app::platform_runtime::PlatformEvent::JobCompleted(completion) => {
                self.handle_job_completed(completion);
            }
        }
    }

    pub(crate) fn tick_runtime(&mut self) {
        self.tick_timers();
        self.expire_actions();
        self.drain_persist_reports();
        self.publish_diff_signals();
        self.publish_public_status();
        self.save_changed_queue();
        self.restart_after_turn();
        self.follow_viewer_focus();
        self.present_to_session();
        self.drain_signals_pending();
        self.drive_lua_tasks();
        for _id in self.drain_finished_blocks() {
            self.core.signals.emit_dyn(
                "block_done",
                std::rc::Rc::new(smelt_core::signals::EventStub),
            );
        }
        self.pump_lua();
        self.dispatch_ui_window_events(true);
    }

    /// A Lua subcommand's view is its only UI, so its launch `ready`
    /// handlers must open a modal one. Without one, quit with an error that names `failure`,
    /// why Lua failed to launch, if it did.
    pub(crate) fn require_standalone_view(&mut self, failure: Option<&str>) {
        let Role::Command(command) = &self.role else {
            return;
        };
        if self.quit_is_pending() || self.ui.active_modal().is_some() {
            return;
        }
        let reason = failure.unwrap_or("no view opened");
        let message = format!("smelt {}: {reason}", command.name);
        self.request_quit(Some(QuitExit {
            code: 1,
            message: Some(message),
        }));
    }

    /// Once a Lua subcommand's view closes, quit: it was the only UI. The
    /// main loop checks before it waits for the next event, so the event
    /// that closed the view ends the run.
    pub(crate) fn quit_closed_standalone(&mut self) {
        if self.standalone_without_view() {
            self.request_quit(None);
        }
    }

    /// Whether a Lua subcommand runs and no view of it shows: before its
    /// view opens, or after it closes.
    pub(crate) fn standalone_without_view(&self) -> bool {
        !self.shows_session() && self.ui.active_modal().is_none()
    }

    /// Draw with the terminal's own palette, on its light or dark background.
    fn use_terminal_colors(&mut self, colors: &smelt_term::TerminalColors) {
        smelt_core::palette::set_terminal(colors.palette());
        if let Some(light) = colors.light {
            let theme = self.lua.shared().appearance().set_background(light);
            self.show_theme(theme);
        }
    }

    /// Runs the message of the command line, as in `smelt "fix the bug"`.
    fn submit_initial_message(&mut self, message: String) {
        let trimmed = smelt_buffer::text::trim_whitespace(&message);
        if let Some(name) =
            smelt_core::commands::command_name(trimmed).filter(|name| self.lua.has_command(name))
        {
            if self.lua.command_startup_ok(name) == Some(true) {
                let sent_at_ms = protocol::clock::unix_time_ms(self.core.clock.as_ref());
                self.run_prompt_command(trimmed, sent_at_ms);
            } else {
                self.notify_error(format!("\"{trimmed}\" has no effect as a startup argument"));
            }
        } else if self.viewer().is_some() {
            self.run_in_session(message, QueueStage::Turn);
        } else if let Some(command) = trimmed.strip_prefix('!') {
            self.start_shell_escape(command);
        } else {
            let sent_at_ms = protocol::clock::unix_time_ms(self.core.clock.as_ref());
            let content = Content::text(message.clone());
            if self.wait_for_mcp_tools() {
                self.queue_mut().push_front(
                    QueueStage::Turn,
                    QueuedInput::request(message, content, sent_at_ms),
                );
            } else {
                self.begin_agent_turn(&message, content, sent_at_ms);
            }
        }
    }

    /// Holds back the first turn while MCP servers still connect, so that it
    /// gets their tools. Returns whether it does.
    pub(super) fn wait_for_mcp_tools(&mut self) -> bool {
        if std::mem::replace(&mut self.mcp_awaited, true) {
            return false;
        }
        let manager = self.core.mcp.clone();
        let Some(manager) = manager.filter(|manager| !manager.controller_status().is_ready())
        else {
            return false;
        };
        let busy_token = self.busy_stack.push("connecting MCP tools".into());
        let events = self.platform.app_event_sender();
        tokio::spawn(async move {
            let ready = manager.wait_until_ready(smelt_mcp::STARTUP_DISCOVERY_WAIT);
            let _ = events.send(AppEvent::McpStartupReady {
                busy_token,
                readiness: ready.await,
            });
        });
        true
    }

    pub async fn run(
        &mut self,
        http_client: engine::HttpClient,
        initial_message: Option<String>,
        options: RunOptions,
        handoff: Option<handoff::Handoff>,
    ) {
        smelt_view::display_layout::set_kitty_graphics_setting(
            smelt_view::display_layout::KittyGraphics::from_setting(
                &self.core.config.settings.kitty_graphics,
            ),
        );
        let platform_startup = smelt_perf::perf::begin("startup:platform");
        self.platform.start(http_client);
        // Claims the terminal before Lua loads: a configured colorscheme goes
        // over the terminal's own colors, and title effects need a terminal.
        self.lifetime = options.stay.into();
        self.screen.logs = options.logs;
        if let Some(screen) = options.screen {
            if let Err(error) = self.open_screen(screen).await {
                self.request_quit(Some(QuitExit {
                    code: 1,
                    message: Some(format!("smelt: cannot use the terminal: {error}")),
                }));
                self.release_terminal().await;
                self.platform.shutdown();
                return;
            }
        } else {
            self.set_terminal_focus(false);
        }
        self.sync_control();
        let runs_session = self.runs_session();
        if runs_session {
            if let Err(error) = self.core.session_control.initialize() {
                self.notify_warn(format!("session completion unavailable: {error}"));
            }
        }
        drop(platform_startup);

        let lua_launch_startup = smelt_perf::perf::begin("startup:lua_launch");
        let launch_failure = self.launch_lua();
        // A session that ran before keeps running, whatever changed since.
        let taken_over = handoff.is_some();
        if let Some(handoff) = handoff {
            self.take_over(handoff).await;
        }
        self.finish_lua_launch(launch_failure.as_ref());
        drop(lua_launch_startup);

        let mut pre_first_frame_startup = smelt_perf::perf::begin("startup:pre_first_frame");
        let mut first_frame_pending = true;
        if runs_session {
            self.list_claude_code_models();
        }

        if !self.session_is_empty() {
            self.finish_transcript_turn();
            self.transcript_win_mut().follow_tail();
        }
        if runs_session {
            let startup_auth_error = self.core.config.active_model().and_then(|model| {
                smelt_core::credentials::auth_error(model, self.managed_models.catalog())
            });
            if !taken_over {
                if let Some(failure) = &launch_failure {
                    self.end_unseen(&failure.to_string());
                } else if let Some(error) = &startup_auth_error {
                    self.end_unseen(error);
                } else if self.core.config.active_model().is_none() {
                    self.end_unseen("no model is available");
                }
            }
            if let Some(message) = startup_auth_error {
                self.notify_operation_error_sticky(
                    NotificationOperation::ModelCredentials,
                    message,
                );
            }
            self.warn_if_api_base_normalized();
            self.notify_unavailable_cwd();

            self.core.signals.emit_dyn(
                "session_started",
                std::rc::Rc::new(self.conversation.session().id.clone()),
            );
            self.drain_signals_pending();
        }
        if matches!(
            self.lua.project_trust,
            smelt_core::trust::TrustState::Untrusted { .. }
        ) {
            self.notify("project .smelt/ content not trusted; run /trust to load it".to_string());
        }

        // Workspace indexing and auto-reload watcher setup are kicked off
        // after the first frame so filesystem subscription and snapshot work
        // can never leave the alternate screen blank during startup.

        if let Some(message) = initial_message {
            self.submit_initial_message(message);
        }

        let mut animating_last_tick = false;
        'main: loop {
            self.quit_closed_standalone();
            if self.quit_is_pending() {
                self.stop_for_exit();
                break 'main;
            }
            self.tick_runtime();

            for update in self.platform.drain_context_window_updates() {
                self.apply_context_window_update(update);
            }

            let mut drained_idle_work = self.drain_idle_work();
            if drained_idle_work {
                self.request_continuation_render();
            }

            self.drain_ready_engine_outputs_for_frame();

            for completion in self.platform.drain_job_completions() {
                self.handle_job_completed(completion);
            }
            self.sync_background_calls();

            let drained_more_idle_work = self.drain_idle_work();
            if drained_more_idle_work {
                self.request_continuation_render();
            }
            drained_idle_work |= drained_more_idle_work;

            self.go_on_with_held_turn();
            self.start_next_queued_input_if_idle();

            self.open_deferred_dialogs();

            self.render_scheduled_after_startup_work(
                &mut pre_first_frame_startup,
                &mut first_frame_pending,
            );
            if self.auto_reload.start_pending {
                self.auto_reload.start_setup();
            }

            let now = self.core.clock.instant_now();
            let animation_interval = self.animation_frame_interval();
            let has_animation = animation_interval.is_some();
            let next_timer_delay = self
                .core
                .timers
                .next_deadline()
                .into_iter()
                .chain(self.core.actions.deadline())
                .chain(self.lua.next_task_wakeup(now))
                .min()
                .map(|deadline| deadline.saturating_duration_since(now));
            let next_keymap_delay = self.pending_keymap_chord_expiry_delay();
            let next_runtime_sync_delay = self.runtime_sync_delay();
            let next_transcript_refresh_delay = self
                .conversation
                .transcript()
                .next_refresh_at()
                .map(|deadline| deadline.saturating_duration_since(now));
            let next_idle_delay = [
                next_timer_delay,
                next_keymap_delay,
                next_runtime_sync_delay,
                next_transcript_refresh_delay,
            ]
            .into_iter()
            .flatten()
            .min();
            if let Some(interval) = animation_interval {
                self.request_animation_render(interval);
            } else if animating_last_tick {
                // The last animated frame is stale once animation stops
                // (a flash, a closed overlay); paint the settled state.
                self.request_urgent_render();
            }
            animating_last_tick = has_animation;
            if let Some(delay) = self.scroll.next_delay(now) {
                self.request_animation_render(delay);
            }
            self.schedule_lua_frame();
            let next_scheduled_frame_delay = self.scheduled_frame_delay();
            let persistence_wake = self.conversation.open().persistence_wake();
            self.sync_program_resume();
            let idle_exit_delay = self.idle_exit_delay();
            smelt_harness::session_host::feed::publish(self);

            tokio::select! {
                biased;

                event = self.screen.next() => {
                    if self.handle_screen_event(event) {
                        break 'main;
                    }
                }

                call = smelt_harness::control::Endpoint::receive(&mut self.conversation.runtime.control) => {
                    let follows = call.follows();
                    call.serve(self).await;
                    if self.quit_is_pending() {
                        break 'main;
                    }
                    if !follows {
                        self.request_continuation_render();
                    }
                }

                _ = self.conversation.runtime.viewers.lost() => self.viewer_lost(),

                event = self.platform.receive() => {
                    self.handle_platform_event(event);
                }

                news = async {
                    match self.role {
                        Role::Viewer(ref mut viewer) => viewer.news().await,
                        _ => std::future::pending().await,
                    }
                } => self.handle_news(news),

                _ = persistence_wake.notified() => {
                    self.drain_persist_reports();
                }

                Some(output) = self.core.engine.recv_output() => {
                    self.dispatch_engine_output_in_render_loop(output);
                }

                Some(_) = self.lua.receive_wakeup() => {
                    self.lua.take_wakeups();
                    self.flush_lua_callbacks();
                    self.drive_lua_tasks();
                }

                setup = async {
                    match self.auto_reload.setup.as_mut() {
                        Some(rx) => rx.await.ok(),
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some((revision, setup)) = setup {
                        self.auto_reload.apply_setup(revision, setup);
                    } else {
                        self.auto_reload.setup = None;
                    }
                }

                Some(_) = async {
                    match self.auto_reload.events.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    // Drain follow-up signals so an editor that produced
                    // a fresh burst right at the boundary doesn't queue
                    // a second reload tick we'd execute immediately.
                    if let Some(rx) = self.auto_reload.events.as_mut() {
                        while rx.try_recv().is_ok() {}
                    }
                    self.schedule_lua_config_reload();
                }

                Some(ev) = self.overlays.next_execution_event() => {
                    self.dispatch_exec_event(ev);
                }

                _ = tokio::time::sleep(next_scheduled_frame_delay.unwrap_or(Duration::MAX)), if next_scheduled_frame_delay.is_some() => {
                    if has_animation && self.tick_drag_autoscroll_with_transcript_intent() {
                        self.dispatch_ui_window_events(false);
                        self.render_normal();
                    } else {
                        self.render_scheduled();
                    }
                }

                _ = tokio::time::sleep(next_idle_delay.unwrap_or(Duration::MAX)), if next_idle_delay.is_some() => {
                    self.tick_timers();
                    self.drive_lua_tasks();
                    let now = self.core.clock.instant_now();
                    if self
                        .conversation
                        .transcript().next_refresh_at()
                        .is_some_and(|due| due <= now)
                    {
                        self.request_continuation_render();
                    }
                }

                // The next pass looks at it again.
                _ = tokio::time::sleep(idle_exit_delay.unwrap_or(Duration::MAX)), if idle_exit_delay.is_some() => {}

                // Continue bounded background work only after every foreground
                // event source above had a chance to run.
                _ = std::future::ready(()), if drained_idle_work => {}
            }
        }

        self.sync_program_resume();
        self.prepare_restart().await;
        self.publish_public_status();
        let persistence_error = self.finalize_graceful_shutdown().err();
        let session_id = self.conversation.session().id.clone();
        let archive_error = tokio::time::timeout(
            smelt_session::writer::DEFAULT_PERSISTENCE_DEADLINE,
            self.core.agents.flush(&session_id),
        )
        .await
        .unwrap_or_else(|_| Err("agent archive flush deadline elapsed".into()))
        .err();
        let persistence_error = persistence_error.or(archive_error);
        self.core.engine.shutdown().await;

        self.release_terminal().await;
        self.leave_session().await;
        self.tell_followers_the_end().await;
        self.platform.shutdown();
        if let Some(error) = persistence_error {
            eprintln!("smelt: persistence shutdown incomplete: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_active_model(app: &mut TuiApp, model: &str, api_base: &str, provider_type: &str) {
        let active = app.core.config.active_model_mut().unwrap();
        active.model_name = model.into();
        active.api_base = api_base.into();
        active.provider_type = provider_type.into();
    }

    fn active_context_target(app: &TuiApp) -> ContextWindowTarget {
        ContextWindowTarget::from_active(app.core.config.active_model().unwrap())
    }

    #[test]
    fn worker_shutdown_does_not_wait_for_a_blocked_thread() {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let (ended, end) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            blocked.recv().unwrap();
            ended.send(()).unwrap();
        });

        join_background_worker(thread);

        assert!(end.try_recv().is_err(), "the worker is still blocked");
        release.send(()).unwrap();
        smelt_test_support::wait::receive("the detached worker to end", &end);
    }

    #[test]
    fn busy_token_releases_without_a_lua_host_scope() {
        let mut stack = BusyStack::default();
        let token = stack.push_token("indexing".to_owned());

        assert!(stack.is_busy());
        assert!(token.release());
        assert!(!stack.is_busy());
    }

    #[test]
    fn busy_token_is_invalid_after_its_owner_is_replaced() {
        let mut stack = BusyStack::default();
        let token = stack.push_token("old runtime".to_owned());

        stack = BusyStack::default();

        assert!(!token.release());
        assert!(!stack.is_busy());
    }

    #[test]
    fn context_recalculation_busy_token_survives_stale_release_after_clear() {
        let mut stack = BusyStack::default();
        let cleared = stack.push_context_recalculation_token("old compaction".to_owned());
        stack.clear();
        let active = stack.push_context_recalculation_token("new compaction".to_owned());

        assert!(!cleared.release());
        assert!(stack.context_recalculating());
        assert!(active.release());
        assert!(!stack.context_recalculating());
    }

    #[test]
    fn stale_context_window_update_does_not_overwrite_current_generation() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        set_active_model(&mut app.tui, "gpt-5.5", "https://codex.example", "codex");
        app.tui.core.config.context_window = Some(272_000);
        let target = active_context_target(&app.tui);
        let stale_revision = app
            .tui
            .prepare_context_window_for_test(target.clone())
            .unwrap();
        let mut newer_target = target.clone();
        newer_target.config.max_tokens = Some(16_384);
        app.tui
            .prepare_context_window_for_test(newer_target)
            .unwrap();

        app.tui.apply_context_window_update(ContextWindowUpdate {
            revision: stale_revision,
            target,
            result: Ok(None),
        });

        assert_eq!(app.tui.core.config.context_window, Some(272_000));
    }

    #[test]
    fn current_context_window_update_applies_even_when_value_is_none() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        set_active_model(
            &mut app.tui,
            "Qwen/Qwen3.6-27B",
            "https://openai-compatible.example",
            "openai-compatible",
        );
        app.tui.core.config.context_window = Some(272_000);
        let target = active_context_target(&app.tui);
        let revision = app
            .tui
            .prepare_context_window_for_test(target.clone())
            .unwrap();

        app.tui.apply_context_window_update(ContextWindowUpdate {
            revision,
            target,
            result: Ok(None),
        });

        assert_eq!(app.tui.core.config.context_window, None);
    }

    #[test]
    fn matching_revision_with_stale_model_identity_does_not_apply() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        set_active_model(&mut app.tui, "gpt-5.5", "https://codex.example", "codex");
        app.tui.core.config.context_window = Some(272_000);
        let desired = active_context_target(&app.tui);
        let revision = app
            .tui
            .prepare_context_window_for_test(desired.clone())
            .unwrap();
        let mut stale = desired;
        stale.model_key = "other/Qwen3.6-27B".into();
        stale.model = "Qwen/Qwen3.6-27B".into();
        stale.api_base = "https://openai-compatible.example".into();
        stale.provider_type = "openai-compatible".into();

        app.tui.apply_context_window_update(ContextWindowUpdate {
            revision,
            target: stale,
            result: Ok(None),
        });

        assert_eq!(app.tui.core.config.context_window, Some(272_000));
    }

    #[test]
    fn failed_context_window_update_keeps_the_known_limit_and_records_error() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui.core.config.context_window = Some(32_768);
        let target = active_context_target(&app.tui);
        app.tui
            .request_context_window(ContextWindowRequest::Refresh);
        let revision = app.tui.platform.context_window_status().desired_revision;

        app.tui.apply_context_window_update(ContextWindowUpdate {
            revision,
            target,
            result: Err("model discovery unavailable".into()),
        });

        assert_eq!(app.tui.core.config.context_window, Some(32_768));
        assert_eq!(
            app.tui.platform.context_window_status(),
            ControllerRevisionStatus {
                desired_revision: revision,
                observed_revision: revision,
                error: Some("model discovery unavailable".into()),
            }
        );
    }
}
