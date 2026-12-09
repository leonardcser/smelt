pub(crate) mod agent;
pub(crate) mod appearance;
pub(crate) mod attachment_preview;
pub(crate) use agent::CommandScope;
pub(crate) mod cmdline;
pub(crate) mod cmdline_edit;
pub(crate) mod cmdline_history;
pub(crate) mod content_keys;
pub(crate) mod conversation;
pub(crate) mod cwd;
pub(crate) mod dialog;
pub(crate) mod document;
pub(crate) mod drafts;
pub(crate) mod engine_events;
pub mod ephemeral_dir;
pub(crate) mod events;
#[cfg(test)]
mod harness_tests;
pub(crate) mod history;
pub(crate) mod history_archive;
pub(crate) mod host_dispatch;
mod latest_worker;
pub(crate) mod lua_bridge;
pub(crate) mod lua_handlers;
pub(crate) mod lua_lifecycle;
pub(crate) mod managed_models;
pub(crate) mod mouse;
pub(crate) mod overlay_runtime;
pub(crate) mod pane_focus;
pub(crate) mod platform_runtime;
pub(crate) mod prompt_runtime;
pub(crate) mod queue;
pub(crate) mod render_loop;
pub(crate) mod reveal;
pub(crate) mod runtime_sync;
pub(crate) mod scope_actions;
pub(crate) mod search;
pub(crate) mod session_document;
pub(crate) mod session_load;
pub(crate) mod session_preview;
pub(crate) mod shell_panel;
pub(crate) mod stream_reveal;
#[cfg(any(test, feature = "harness"))]
pub mod test_harness;
pub(crate) mod transcript;
pub(crate) mod transcript_detail;
pub(crate) mod transcript_record_loader;
pub(crate) mod transcript_scroll;
pub(crate) mod transcript_scroll_trace;
pub(crate) mod transcript_search;
pub(crate) mod transcript_work;
pub(crate) mod ui_host;
pub(crate) mod well_known;

use crate::input::{PromptCut, PromptState};
use crate::smelt_edit::Owner;
use engine::EngineHandle;
use protocol::Content;
use smelt_core::history::History;
use smelt_core::ConfirmRequest;
use smelt_core::FrontendKind;
use smelt_transcript::transcript_model::Block;
use std::sync::Arc;

use crossterm::{event, terminal};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(crate) const READY_QUEUE_DRAIN_MAX_ITEMS_PER_FRAME: usize = 64;
const READY_QUEUE_DRAIN_MAX_DURATION: Duration = Duration::from_millis(8);
const BACKGROUND_WORKER_SHUTDOWN_DEADLINE: Duration = Duration::from_millis(50);
pub(crate) const DOCKED_DIALOG_TRANSCRIPT_ROWS: u16 = 5;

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
pub struct RuntimeControllerStatus {
    pub mcp: Option<smelt_core::mcp::McpControllerStatus>,
    pub lsp: smelt_core::lsp::LspControllerStatus,
    pub auto_reload: ControllerRevisionStatus,
    pub context_window: ControllerRevisionStatus,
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

#[derive(Clone, Debug)]
pub struct SharedSessionState {
    /// The command that reopens the session, `None` while there is
    /// nothing to resume.
    pub resume_argv: Option<Vec<String>>,
}

#[derive(Debug)]
pub enum SessionPersistence {
    Persistent,
    Ephemeral(ephemeral_dir::EphemeralDir),
}

impl SessionPersistence {
    pub fn persistent() -> Self {
        Self::Persistent
    }

    pub fn ephemeral() -> std::io::Result<Self> {
        ephemeral_dir::EphemeralDir::create().map(Self::Ephemeral)
    }

    fn is_ephemeral(&self) -> bool {
        matches!(self, Self::Ephemeral(_))
    }

    /// The directory that holds every session's artifacts.
    fn artifacts_root(&self, sessions: &smelt_core::session::SessionStorage) -> std::path::PathBuf {
        match self {
            Self::Persistent => sessions.store().artifacts_dir(),
            Self::Ephemeral(ephemeral) => ephemeral.path().to_path_buf(),
        }
    }

    fn artifact_dir(
        &self,
        sessions: &smelt_core::session::SessionStorage,
        session: &smelt_core::session::Session,
    ) -> std::path::PathBuf {
        match self {
            Self::Persistent => sessions.artifact_dir_for(session),
            Self::Ephemeral(ephemeral) => ephemeral.path().to_path_buf(),
        }
    }

    fn transcript_store_address(
        &self,
        sessions: &smelt_core::session::SessionStorage,
        session: &smelt_core::session::Session,
    ) -> Option<crate::app::transcript::TranscriptStoreAddress> {
        matches!(self, Self::Persistent).then(|| sessions.address(session.id.clone()))
    }
}

/// What ends the app once it quits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ExitKind {
    /// The user, or Lua through `smelt.quit()`, quit.
    #[default]
    Quit,
    /// `smelt.restart()` continues the session in a new process.
    Restart,
    /// A signal or the lost terminal ended the app, not the user.
    Terminated,
}

impl ExitKind {
    /// `reason` of the exit-time `unload` event.
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Quit => "quit",
            Self::Restart => "restart",
            Self::Terminated => "terminated",
        }
    }
}

/// How the process should exit after the app quits, from `smelt.quit(opts)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuitExit {
    pub code: i32,
    pub message: Option<String>,
}

pub struct TuiAppOptions {
    pub app_events: Option<(
        tokio::sync::mpsc::UnboundedSender<AppEvent>,
        tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
    )>,
    pub managed_models: Option<smelt_core::ManagedModels>,
    pub skills: Option<Arc<engine::SkillLoader>>,
    pub mcp: Option<Arc<smelt_core::mcp::McpManager>>,
    pub prompt_inputs: Option<crate::prompt_inputs::PromptInputs>,
    /// Remembered startup selections applied after generation-zero Lua has
    /// declared the final model and mode catalogs.
    pub startup_selections: smelt_core::RuntimeSelections,
    pub session_persistence: SessionPersistence,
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
            session_persistence: SessionPersistence::persistent(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum SessionAccess {
    Opening,
    WaitingForOwnership,
    Owned,
    ReadOnly { reason: String },
}

impl SessionAccess {
    fn is_read_only(&self) -> bool {
        !matches!(self, Self::Owned)
    }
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
    pub(crate) document_render_cache: crate::app::document::DocumentRenderCache,
    pub(crate) prompt: crate::app::prompt_runtime::PromptRuntime,
    pub(crate) overlays: crate::app::overlay_runtime::OverlayRuntime,
    pub(crate) workspace: crate::app::cwd::WorkspaceState,
    pub(crate) task_label: Option<String>,
    pub(crate) pending_quit: bool,
    pub(crate) exit_kind: ExitKind,
    pub(crate) pending_session_save: bool,
    /// Exit status and message requested by `smelt.quit(opts)`.
    pub(crate) quit_exit: Option<QuitExit>,
    /// The Lua subcommand, such as `smelt diff`, that the app runs instead
    /// of an agent session. The Lua launch inputs name it.
    pub(crate) standalone: Option<smelt_core::lua::CommandArgs>,
    pub(crate) paint_registry: crate::lua::paint::PaintRegistry,
    pub(crate) paint_timeline: crate::lua::paint::PaintTimeline,
    /// Leaf under the pointer while hover events are subscribed.
    pub(crate) hovered_leaf: Option<crate::smelt_edit::WinId>,
    pub(crate) working: smelt_core::working::WorkingState,
    host_work: host_dispatch::HostWorkState,
    native_ui: engine_events::NativeSessionUi,
    /// Resolved viewport rectangles read by mouse hit-testing and scroll estimation.
    pub(crate) layout: crate::content::layout::LayoutState,
    /// Inputs that produced the retained root layout tree.
    pub(crate) main_layout_inputs: Option<MainLayoutInputs>,
    platform: crate::app::platform_runtime::PlatformRuntime,
    transcript_window_loader: Option<crate::app::transcript_record_loader::TranscriptWindowLoader>,
    transcript_detail: crate::app::transcript_detail::TranscriptDetailRuntime,
    session_load: crate::app::session_load::SessionLoadRuntime,
    pending_rewind: Option<crate::app::history::PendingRewind>,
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
    /// API base endpoint-shape warnings already surfaced this session.
    pub(crate) api_base_normalization_warnings: HashSet<String>,
    startup_selections: smelt_core::RuntimeSelections,
    pub(crate) app_focus: AppFocus,
    /// On-disk inputs that feed the agent's system prompt. Single
    /// home for `AGENTS.md`, the [`engine::SkillLoader`] section, and
    /// the `--system-prompt` file content; refreshed in place by
    /// `/reload`.
    pub(crate) prompt_inputs: crate::prompt_inputs::PromptInputs,
    /// Latest-desired owner for filesystem watcher setup and events.
    pub(crate) auto_reload: crate::auto_reload::AutoReloadController,
    pub(crate) ui: crate::smelt_edit::Ui,
    /// The layers `ui`'s theme is composed from.
    pub(crate) appearance: crate::app::appearance::Appearance,
    pub(crate) well_known: WellKnown,
    /// Timers + chord state observed and updated by event dispatch.
    pub(crate) timers: Timers,
    /// Mode and reasoning choices the engine has not heard of yet.
    pub(crate) runtime_sync: runtime_sync::RuntimeSync,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PromptResizeDrag {
    pub(crate) start_row: u16,
    pub(crate) start_input_rows: u16,
    pub(crate) dragged: bool,
}

#[derive(Clone, Copy, Debug)]
struct PromptResizeClick {
    x: u16,
    y: u16,
    at: Instant,
}

#[derive(Debug)]
pub(crate) struct PromptHeightState {
    rows: u16,
    manual_rows: Option<u16>,
    drag: Option<PromptResizeDrag>,
    last_click: Option<PromptResizeClick>,
}

impl Default for PromptHeightState {
    fn default() -> Self {
        Self {
            rows: 1,
            manual_rows: None,
            drag: None,
            last_click: None,
        }
    }
}

impl PromptHeightState {
    const DOUBLE_CLICK_WINDOW: std::time::Duration = std::time::Duration::from_millis(500);

    #[cfg(test)]
    pub(crate) fn rows(&self) -> u16 {
        self.rows
    }

    #[cfg(test)]
    pub(crate) fn manual_rows(&self) -> Option<u16> {
        self.manual_rows
    }

    #[cfg(test)]
    pub(crate) fn set_manual_rows(&mut self, rows: Option<u16>) {
        self.manual_rows = rows;
    }

    pub(crate) fn max_auto_rows(term_height: u16) -> u16 {
        (term_height / 2).max(1)
    }

    pub(crate) fn max_manual_rows(term_height: u16) -> u16 {
        ((term_height as u32 * 7) / 10).max(1) as u16
    }

    pub(crate) fn resolve_rows(&mut self, wrapped_rows: u16, term_height: u16) -> u16 {
        self.rows = match self.manual_rows {
            Some(rows) => rows.clamp(1, Self::max_manual_rows(term_height)),
            None => wrapped_rows.clamp(1, Self::max_auto_rows(term_height)),
        };
        self.rows
    }

    pub(crate) fn drag(&self) -> Option<PromptResizeDrag> {
        self.drag
    }

    pub(crate) fn start_drag(&mut self, row: u16, visible_rows: u16) {
        self.drag = Some(PromptResizeDrag {
            start_row: row,
            start_input_rows: visible_rows.max(1),
            dragged: false,
        });
    }

    pub(crate) fn resize_drag_to(&mut self, row: u16, term_height: u16) -> bool {
        let Some(mut drag) = self.drag else {
            return false;
        };
        self.last_click = None;
        drag.dragged = true;
        self.drag = Some(drag);
        let delta = drag.start_row as i32 - row as i32;
        let rows = (drag.start_input_rows as i32 + delta)
            .clamp(1, Self::max_manual_rows(term_height) as i32) as u16;
        self.manual_rows = Some(rows);
        self.rows = rows;
        true
    }

    pub(crate) fn finish_drag(&mut self) -> bool {
        let Some(drag) = self.drag.take() else {
            return false;
        };
        if drag.dragged && self.manual_rows == Some(1) {
            self.reset();
        }
        true
    }

    pub(crate) fn register_click(&mut self, x: u16, y: u16, now: Instant) -> bool {
        let double_click = self.last_click.is_some_and(|last| {
            last.x == x
                && last.y == y
                && now.saturating_duration_since(last.at) <= Self::DOUBLE_CLICK_WINDOW
        });
        if double_click {
            self.reset();
            return true;
        }
        self.last_click = Some(PromptResizeClick { x, y, at: now });
        false
    }

    pub(crate) fn reset(&mut self) {
        self.manual_rows = None;
        self.drag = None;
        self.last_click = None;
    }
}

#[derive(Debug)]
pub enum AppEvent {
    ManagedModelsRefreshCompleted {
        token: smelt_core::RefreshToken,
        outcome: engine::auth::ManagedModelsRefreshOutcome,
    },
    ManagedModelsRetry {
        provider: engine::auth::AuthProvider,
        auth_revision: u64,
        desired_revision: u64,
    },
    ClaudeCodeModelsListed(Result<Vec<protocol::ModelMetadata>, String>),
    ManagedAuthChecked {
        snapshots: Vec<(
            engine::auth::AuthProvider,
            Option<u64>,
            Vec<protocol::ModelMetadata>,
        )>,
    },
    McpStartupReady {
        busy_token: u64,
        readiness: smelt_core::mcp::McpReadiness,
    },
    TranscriptSearchCompleted(crate::app::transcript_search::TranscriptSearchWorkerResult),
    TranscriptWindowLoaded(Box<crate::app::transcript_record_loader::TranscriptWindowLoadResult>),
    TurnInputPrepared(Box<crate::app::agent::TurnInputPrepared>),
    SessionLoadCompleted(Box<crate::app::session_load::SessionLoadWorkerResult>),
    OwnershipRecoveryReady,
    RewindPrepared(Box<crate::app::history::RewindWorkerResult>),
    SessionPreviewCompleted(crate::app::session_preview::SessionPreviewWorkerResult),
    ShutdownSignal,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum NotificationOperation {
    CwdChange,
    SessionLoad,
    SessionPersistence(String),
    TurnStart,
    ModelCredentials,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum NotificationScope {
    Application,
    Workspace,
    Transient,
    Session(String),
    Turn,
    Operation(NotificationOperation),
}

impl NotificationScope {
    fn is_replaced_by_workspace(&self) -> bool {
        matches!(self, Self::Workspace)
    }

    fn is_replaced_by_session(&self) -> bool {
        !matches!(self, Self::Application | Self::Workspace)
    }

    fn is_replaced_by_turn(&self) -> bool {
        matches!(
            self,
            Self::Transient | Self::Turn | Self::Operation(NotificationOperation::TurnStart)
        )
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SuspendedNotification {
    pub(crate) lifetime: SuspendedNotificationLifetime,
    pub(crate) kind: smelt_core::messages::MessageKind,
    pub(crate) summary: String,
    pub(crate) scope: NotificationScope,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum SuspendedNotificationLifetime {
    Timed(Duration),
    Sticky,
}

#[derive(Clone, Debug)]
pub(crate) struct Notification {
    pub(crate) win: crate::smelt_edit::WinId,
    pub(crate) lifetime: NotificationLifetime,
    pub(crate) kind: smelt_core::messages::MessageKind,
    pub(crate) summary: String,
    pub(crate) scope: NotificationScope,
    pub(crate) rendered_width: usize,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum NotificationLifetime {
    Timed { expires_at: Instant },
    Sticky,
}

impl NotificationLifetime {
    fn timed(now: Instant) -> Self {
        Self::Timed {
            expires_at: now + Duration::from_millis(NOTIFICATION_TTL_MS),
        }
    }

    fn is_sticky(self) -> bool {
        matches!(self, Self::Sticky)
    }

    fn is_expired(self, now: Instant) -> bool {
        match self {
            Self::Timed { expires_at } => expires_at <= now,
            Self::Sticky => false,
        }
    }

    fn expiry_delay(self, now: Instant) -> Option<Duration> {
        match self {
            Self::Timed { expires_at } => Some(expires_at.saturating_duration_since(now)),
            Self::Sticky => None,
        }
    }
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

/// Per-window dispatch policy for a placeholder. Set via Lua's
/// `Win:placeholder(text, opts)`; the dispatcher consults it on key events.
#[derive(Default, Clone)]
pub struct PlaceholderOpts {
    pub accept_keys: Vec<crate::smelt_edit::KeyBind>,
    pub dismiss_keys: Vec<crate::smelt_edit::KeyBind>,
}

#[derive(Clone)]
pub(crate) struct PlaceholderState {
    prompt_display: Arc<Mutex<Option<String>>>,
    text: HashMap<crate::smelt_edit::WinId, String>,
    options: HashMap<crate::smelt_edit::WinId, PlaceholderOpts>,
}

impl Default for PlaceholderState {
    fn default() -> Self {
        Self {
            prompt_display: Arc::new(Mutex::new(None)),
            text: HashMap::new(),
            options: HashMap::new(),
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

    pub(crate) fn options(&self, win: crate::smelt_edit::WinId) -> Option<&PlaceholderOpts> {
        self.options.get(&win)
    }

    pub(crate) fn set_options(&mut self, win: crate::smelt_edit::WinId, options: PlaceholderOpts) {
        debug_assert!(self.text.contains_key(&win));
        self.options.insert(win, options);
    }

    pub(crate) fn set_text(&mut self, win: crate::smelt_edit::WinId, text: String) {
        debug_assert!(!text.is_empty());
        self.text.insert(win, text);
    }

    pub(crate) fn clear(&mut self, win: crate::smelt_edit::WinId) {
        self.text.remove(&win);
        self.options.remove(&win);
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn contains_options(&self, win: crate::smelt_edit::WinId) -> bool {
        self.options.contains_key(&win)
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn option_windows(&self) -> impl Iterator<Item = crate::smelt_edit::WinId> + '_ {
        self.options.keys().copied()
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
            options: HashMap::new(),
        }
    }

    pub(crate) fn retain_windows(&mut self, ui: &crate::smelt_edit::Ui) {
        self.text.retain(|win, _| ui.win(*win).is_some());
        self.options.retain(|win, _| ui.win(*win).is_some());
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

/// Well-known stable `WinId`s for the always-present split-tree windows.
/// Prompt input and the transcript stay engine-owned; the prompt chrome and
/// statusline are Lua-allocated by `runtime/lua/smelt/prompt_chrome.lua` and
/// `runtime/lua/smelt/statusline.lua`.
pub(crate) struct WellKnown {
    pub(crate) prompt: crate::smelt_edit::WinId,
    pub(crate) transcript: crate::smelt_edit::WinId,
    pub(crate) cmdline: Option<crate::smelt_edit::WinId>,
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
    Redraw,
    Quit,
    CancelAgent,
    /// Cancel the running agent and immediately start a new turn with the next queued item.
    InterruptWithQueued,
    /// Start a new turn without adding prompt text.
    ContinueTurn,
    Submit {
        submission: crate::input::PromptSubmission,
        cut: PromptCut,
    },
    Exec(crate::commands::ExecHandle),
}

pub(crate) enum CommandAction {
    Continue,
    Exec(crate::commands::ExecHandle),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ShellPanel {
    pub(crate) overlay: crate::smelt_edit::OverlayId,
    pub(crate) win: crate::smelt_edit::WinId,
    pub(crate) buf: crate::smelt_edit::BufId,
}

pub(crate) enum InputOutcome {
    Continue,
    StartAgent,
    Command(String),
}

/// Mutable timer state shared across event handlers.
pub(crate) struct Timers {
    /// When Ctrl+C last cleared the prompt.
    pub(crate) last_prompt_clear: Option<Instant>,
    pub(crate) last_keypress: Option<Instant>,
    /// Last key, paste or mouse event, or the app's start.
    pub(crate) last_input: Instant,
    /// Pending `Ctrl-W` pane chord; next key navigates panes instead of flowing to input.
    pub(crate) pending_pane_chord: Option<Instant>,
    /// Pending transcript `z` fold chord while content pane is focused.
    /// This is a content-viewer chord because global Lua keymaps intentionally
    /// run before focus-specific transcript dispatch.
    pub(crate) pending_transcript_fold_chord: Option<Instant>,
    /// Active Lua-keymap chord sequence; `None` between chords.
    pub(crate) pending_chord: Option<PendingChord>,
}

/// State carried between keys of a multi-key chord. See [`Timers::pending_chord`].
pub(crate) struct PendingChord {
    pub(crate) tokens: Vec<String>,
    /// Vim mode captured before the first key was dispatched; surfaced to chord handlers.
    pub(crate) vim_mode_at_start: Option<crate::smelt_edit::VimMode>,
    pub(crate) policy: PendingChordPolicy,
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

/// Idle time after which a pending Esc-led Lua keymap chord expires.
pub(crate) const ESC_CHORD_TIMEOUT_MS: u64 = 500;

/// Idle time after the last keypress before showing a deferred permission dialog.
pub(crate) const CONFIRM_DEFER_MS: u64 = 1500;

/// How long a timed notification toast stays visible without user interaction.
pub(crate) const NOTIFICATION_TTL_MS: u64 = 5000;

pub(crate) enum DeferredDialog {
    Confirm(Box<ConfirmRequest>),
}

#[derive(Default)]
pub(crate) struct DeferredDialogs {
    queue: VecDeque<DeferredDialog>,
}

impl DeferredDialogs {
    pub(crate) fn defer_confirm(&mut self, request: Box<ConfirmRequest>) {
        self.queue.push_back(DeferredDialog::Confirm(request));
    }

    pub(crate) fn cancel_invocation(&mut self, invocation_id: protocol::InvocationId) {
        self.queue.retain(|dialog| match dialog {
            DeferredDialog::Confirm(request) => request.invocation_id != invocation_id,
        });
    }

    pub(crate) fn pop(&mut self) -> Option<DeferredDialog> {
        self.queue.pop_front()
    }

    pub(crate) fn clear(&mut self) {
        self.queue.clear();
    }

    pub(crate) fn is_pending(&self) -> bool {
        !self.queue.is_empty()
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn len(&self) -> usize {
        self.queue.len()
    }
}

pub(crate) enum SessionControl {
    Continue,
    NeedsConfirm(Box<ConfirmRequest>),
    Done,
    Error {
        kind: Option<protocol::EngineAskErrorKind>,
        retry_at_ms: Option<u64>,
    },
}

/// How the active turn is ending. Drives whether queued inputs are preserved
/// and whether the next queued turn is auto-started.
#[derive(Clone, Copy)]
pub(crate) enum TurnEnd {
    /// Clean completion: queue may chain into the next turn.
    Complete,
    /// User cancelled: queue is drained back to the prompt.
    Cancelled,
    /// Provider/engine error: queue is preserved so the user can retry.
    Errored {
        kind: Option<protocol::EngineAskErrorKind>,
        retry_at_ms: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommandTurnStart {
    Fresh,
    ContinueFromLast,
}

pub(crate) struct PendingTool {
    pub(crate) invocation_id: protocol::InvocationId,
    pub(crate) name: String,
}

#[derive(Clone)]
pub(crate) struct PendingHistoryAppend {
    item: protocol::HistoryItem,
    coalescing_note_kind: Option<protocol::HistoryNoteKind>,
    context_name: Option<String>,
    clear_context: bool,
    delivery: PendingHistoryDelivery,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingHistoryLifecycle {
    TurnScoped,
    SessionScoped,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingHistoryDelivery {
    HistoryOnly,
    FollowUpIfUnconsumed,
}

impl PendingHistoryAppend {
    pub(crate) fn mode_change(mode: String, text: String) -> Self {
        Self {
            item: protocol::HistoryItem::note(protocol::HistoryNote::mode_change_for_mode(
                mode, text,
            )),
            coalescing_note_kind: Some(protocol::HistoryNoteKind::ModeChange),
            context_name: None,
            clear_context: false,
            delivery: PendingHistoryDelivery::HistoryOnly,
        }
    }

    pub(crate) fn context(name: String, text: String) -> Self {
        Self {
            item: protocol::HistoryItem::note(protocol::HistoryNote::named_context(
                name.clone(),
                text,
            )),
            coalescing_note_kind: Some(protocol::HistoryNoteKind::Context),
            context_name: Some(name),
            clear_context: false,
            delivery: PendingHistoryDelivery::HistoryOnly,
        }
    }

    pub(crate) fn clear_context(name: String) -> Self {
        Self {
            item: protocol::HistoryItem::note(protocol::HistoryNote::named_context(
                name.clone(),
                String::new(),
            )),
            coalescing_note_kind: Some(protocol::HistoryNoteKind::Context),
            context_name: Some(name),
            clear_context: true,
            delivery: PendingHistoryDelivery::HistoryOnly,
        }
    }

    pub(crate) fn delivered(note: protocol::HistoryNote) -> Self {
        Self {
            item: protocol::HistoryItem::note(note),
            coalescing_note_kind: None,
            context_name: None,
            clear_context: false,
            delivery: PendingHistoryDelivery::FollowUpIfUnconsumed,
        }
    }

    #[cfg(test)]
    pub(crate) fn history_item(&self) -> protocol::HistoryItem {
        self.item.clone()
    }

    pub(crate) fn transcript_block(&self, lua: &crate::lua::LuaRuntime) -> Option<Block> {
        crate::app::history::history_note_to_block(
            lua,
            self.item
                .as_note()
                .expect("pending history appends are notes"),
        )
    }

    pub(crate) fn coalescing_note_kind(&self) -> Option<protocol::HistoryNoteKind> {
        self.coalescing_note_kind
    }

    pub(crate) fn item(&self) -> &protocol::HistoryItem {
        &self.item
    }

    pub(crate) fn context_name(&self) -> Option<&str> {
        self.context_name.as_deref()
    }

    fn same_coalescing_target(&self, other: &Self) -> bool {
        match (&self.context_name, &other.context_name) {
            (Some(a), Some(b)) => a == b,
            (Some(_), None) | (None, Some(_)) => false,
            (None, None) => {
                self.coalescing_note_kind.is_some()
                    && self.coalescing_note_kind == other.coalescing_note_kind
            }
        }
    }

    pub(crate) fn mode(&self) -> Option<&str> {
        self.item.as_note().and_then(protocol::HistoryNote::mode)
    }

    pub(crate) fn lifecycle(&self) -> PendingHistoryLifecycle {
        if self.coalescing_note_kind == Some(protocol::HistoryNoteKind::ModeChange) {
            PendingHistoryLifecycle::SessionScoped
        } else {
            PendingHistoryLifecycle::TurnScoped
        }
    }

    pub(crate) fn delivery(&self) -> PendingHistoryDelivery {
        self.delivery
    }

    pub(crate) fn history_append(
        &self,
        mode_base: Option<protocol::AgentMode>,
    ) -> protocol::HistoryAppend {
        match self.coalescing_note_kind {
            Some(protocol::HistoryNoteKind::ModeChange) => {
                let note = self.item.as_note().expect("mode history appends are notes");
                let mode = note.mode().expect("mode history appends require a mode");
                let base = note
                    .base_mode()
                    .and_then(protocol::AgentMode::parse)
                    .or(mode_base)
                    .expect("mode history appends require a base mode");
                let item =
                    protocol::HistoryItem::note(protocol::HistoryNote::mode_change_for_transition(
                        base.as_str(),
                        mode,
                        note.text(),
                    ));
                protocol::HistoryAppend::mode_change(item, base)
            }
            Some(protocol::HistoryNoteKind::Context) => {
                let name = self
                    .context_name
                    .clone()
                    .unwrap_or_else(|| protocol::DEFAULT_CONTEXT_NOTE_NAME.to_string());
                if self.clear_context {
                    protocol::HistoryAppend::clear_context(name)
                } else {
                    protocol::HistoryAppend::set_context(self.item.clone(), name)
                }
            }
            Some(kind) => protocol::HistoryAppend::replace_note_kind(self.item.clone(), kind),
            None => protocol::HistoryAppend::append(self.item.clone()),
        }
    }

    pub(crate) fn matches_history_item(&self, item: &protocol::HistoryItem) -> bool {
        if &self.item == item {
            return true;
        }
        let Some(expected) = self.item.as_note() else {
            return false;
        };
        let Some(actual) = item.as_note() else {
            return false;
        };
        expected.kind() == actual.kind()
            && expected.context_name() == actual.context_name()
            && expected.text() == actual.text()
    }
}

impl TuiApp {
    /// Whether a key was pressed within `CONFIRM_DEFER_MS`, by the app clock.
    pub(crate) fn typed_within_confirm_defer(&self) -> bool {
        self.timers.last_keypress.is_some_and(|pressed| {
            self.core
                .clock
                .instant_now()
                .saturating_duration_since(pressed)
                < Duration::from_millis(CONFIRM_DEFER_MS)
        })
    }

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

    pub(crate) fn active_context_token_identity(
        &self,
    ) -> smelt_core::session::ContextTokenIdentity {
        let active = self.core.config.active_model();
        smelt_core::session::ContextTokenIdentity {
            model: active.map(|model| model.model_name.clone()),
            api_base: active.map(|model| model.api_base.clone()),
            provider_type: active.map(|model| model.provider_type.clone()),
        }
    }

    pub(crate) fn active_provider_supports_mid_turn_reasoning_changes(&self) -> bool {
        self.core.config.active_model().is_some_and(|model| {
            smelt_provider::BackendKind::from_config_and_url(&model.provider_type, &model.api_base)
                .supports_mid_turn_reasoning_changes()
        })
    }

    pub(crate) fn reasoning_effort_pending(&self) -> bool {
        self.conversation.applied_reasoning_effort() != &self.core.config.reasoning_effort
    }

    pub(crate) fn mode_pending(&self) -> bool {
        self.active_agent_turn_id().is_some()
            && self.conversation.applied_mode() != &self.core.config.mode
    }

    pub(crate) fn sync_agent_mode_applied(&mut self) {
        self.conversation
            .set_applied_mode(self.core.config.mode.clone());
    }

    pub(crate) fn sync_reasoning_effort_applied(&mut self) {
        self.conversation
            .set_applied_reasoning_effort(self.core.config.reasoning_effort.clone());
    }

    pub(crate) fn active_agent_turn_id(&self) -> Option<u64> {
        self.conversation.active_id()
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
            .turn_pause()
            .is_some_and(|pause| pause.kind != Some(protocol::EngineAskErrorKind::Cancelled))
        {
            PromptWorkState::Paused
        } else {
            PromptWorkState::Idle
        }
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
        if let Some(live) = self.conversation.live_session() {
            return live.any_transcript_visible_before(live.history_len());
        }
        Ok(self
            .conversation
            .session()
            .history
            .iter()
            .any(protocol::HistoryItem::is_transcript_visible))
    }

    pub(crate) fn has_visible_session_history(&mut self) -> bool {
        match self.visible_session_history() {
            Ok(visible) => visible,
            Err(err) => {
                smelt_perf::perf::record_value("live_session:visible_scan_error", 1);
                self.notify_session_error_sticky(format!("failed to read session history: {err}"));
                false
            }
        }
    }

    pub(crate) fn ephemeral(&self) -> bool {
        self.conversation.is_ephemeral()
    }

    pub(crate) fn current_artifact_dir(&self) -> std::path::PathBuf {
        self.conversation.current_artifact_dir()
    }

    pub(crate) fn publish_shared_session_state(&self) {
        self.conversation.publish_shared_state();
    }

    pub(crate) fn can_continue_turn(&mut self) -> bool {
        self.has_visible_session_history()
    }

    /// Explicit submissions authorize accepted queued work after cancellation, not error recovery.
    pub(crate) fn queue_explicit_submission(
        &mut self,
        queued: QueuedInput,
        target: QueueStage,
    ) -> bool {
        let accepted = match target {
            QueueStage::Turn => self.prompt.try_queue_turn(queued),
            QueueStage::Request => self.queue_input_for_request(queued),
        };
        if accepted {
            self.clear_cancelled_pause();
        }
        accepted
    }

    fn clear_cancelled_pause(&mut self) {
        if self
            .conversation
            .turn_pause()
            .is_some_and(|pause| pause.kind == Some(protocol::EngineAskErrorKind::Cancelled))
        {
            self.conversation.set_turn_pause(None);
        }
    }

    pub(crate) fn queue_input_for_request(&mut self, queued: QueuedInput) -> bool {
        if self
            .conversation
            .turn_pause()
            .is_some_and(|pause| pause.kind != Some(protocol::EngineAskErrorKind::Cancelled))
        {
            return self.prompt.try_queue_request(queued);
        }
        if !self.turn_input_is_active() {
            return self.prompt.try_queue_turn(queued);
        }
        if !self.prompt.try_queue_request(queued) {
            return false;
        }
        self.steer_queued_requests();
        true
    }

    /// Hands the active turn every queued request it does not have yet.
    pub(crate) fn steer_queued_requests(&mut self) {
        for (id, input) in self.prompt.steer_requests() {
            self.core
                .engine
                .send(protocol::UiCommand::Steer { id, input });
        }
    }

    /// Sends every queued input back to the prompt. Steers the engine holds
    /// return once it withdraws them; those it commits stay in the transcript
    /// instead. Returns whether any input was queued.
    pub(crate) fn drain_queued_inputs_into_prompt(&mut self) -> bool {
        if self.prompt.queue_is_empty() {
            return false;
        }
        let ids = self.prompt.return_to_prompt();
        if !ids.is_empty() {
            self.core.engine.send(protocol::UiCommand::Withdraw { ids });
        }
        self.restore_returned_inputs();
        true
    }

    /// Puts the input returning to the prompt there, once the engine answered
    /// for every steer among it.
    pub(crate) fn restore_returned_inputs(&mut self) {
        let queued = self.prompt.take_returned();
        if queued.is_empty() {
            return;
        }
        let mut pctx = crate::input::prompt_ctx_mut(&mut self.ui);
        let mut text = crate::smelt_edit::AttachedText::default();
        for (index, input) in queued.into_iter().enumerate() {
            if index > 0 {
                text.push_str("\n");
            }
            text.push(&input.prompt_replay().into_attached());
        }
        let cpos = text.text().len();
        self.prompt.restore_attached(&mut pctx, text, cpos);
    }

    pub(crate) fn clear_prompt_prediction(&mut self) {
        self.clear_placeholder(self.well_known.prompt);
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
        let last_is_mode_change = if let Some(live) = self.conversation.live_session() {
            live.history_range(len.saturating_sub(1)..len)?
                .last()
                .is_some_and(|item| {
                    item.note_kind() == Some(protocol::HistoryNoteKind::ModeChange)
                        && item
                            .as_note()
                            .and_then(protocol::HistoryNote::mode)
                            .is_some()
                })
        } else {
            self.conversation
                .session()
                .history
                .last()
                .is_some_and(|item| {
                    item.note_kind() == Some(protocol::HistoryNoteKind::ModeChange)
                        && item
                            .as_note()
                            .and_then(protocol::HistoryNote::mode)
                            .is_some()
                })
        };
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
        let fallback = self
            .conversation
            .session()
            .mode
            .as_deref()
            .unwrap_or("read");
        let mode = if let Some(live) = self.conversation.live_session() {
            live.effective_mode_at(hist_idx, fallback)?
        } else {
            protocol::effective_mode_at(&self.conversation.session().history, hist_idx, fallback)
                .to_string()
        };
        Ok(protocol::AgentMode::parse(&mode).unwrap_or_else(protocol::AgentMode::read))
    }

    pub(crate) fn current_context_note_text(&self) -> String {
        self.workspace.context_note()
    }

    fn latest_context_note_text(&self, name: &str) -> Option<&str> {
        if let Some(text) = self.conversation.pending_context_note(name) {
            return text;
        }
        self.conversation
            .session()
            .history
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
            Some(text) => PendingHistoryAppend::context(name, text),
            None => PendingHistoryAppend::clear_context(name),
        };
        let has_visible_history = if self.agent_is_running() {
            true
        } else {
            match self.visible_session_history() {
                Ok(visible) => visible,
                Err(err) => {
                    smelt_perf::perf::record_value("live_session:visible_scan_error", 1);
                    self.notify_session_error_sticky(format!(
                        "failed to read session history: {err}"
                    ));
                    return;
                }
            }
        };
        if has_visible_history {
            self.queue_history_append(append);
        } else if let Err(err) = self.conversation.replace_or_push_history_append(append) {
            smelt_perf::perf::record_value("live_session:history_append_plan_error", 1);
            self.notify_session_error_sticky(format!("failed to update session context: {err}"));
        }
    }

    pub(crate) fn mode_append_base(&self) -> Result<protocol::AgentMode, String> {
        if self.agent_is_running() {
            Ok(self.conversation.applied_mode().clone())
        } else {
            self.mode_history_base()
        }
    }

    pub(crate) fn queue_history_append(&mut self, append: PendingHistoryAppend) {
        let mode_base = match append.mode() {
            Some(_) => match self.mode_append_base() {
                Ok(mode) => Some(mode),
                Err(err) => {
                    smelt_perf::perf::record_value("live_session:mode_scan_error", 1);
                    self.notify_session_error_sticky(format!("failed to read session mode: {err}"));
                    return;
                }
            },
            None => None,
        };
        let history_append = append.history_append(mode_base);
        let coalescing_note_kind = history_append.coalescing_note_kind();

        if self.agent_is_running() {
            let pending_append =
                if coalescing_note_kind == Some(protocol::HistoryNoteKind::ModeChange) {
                    PendingHistoryAppend {
                        item: history_append.item.clone(),
                        coalescing_note_kind: append.coalescing_note_kind,
                        context_name: None,
                        clear_context: false,
                        delivery: append.delivery,
                    }
                } else {
                    append.clone()
                };
            if let Err(err) = self.conversation.queue_history_append(
                pending_append,
                match &history_append.policy {
                    protocol::HistoryAppendPolicy::ModeChange { base } => Some(base),
                    _ => None,
                },
            ) {
                smelt_perf::perf::record_value("live_session:history_append_plan_error", 1);
                self.notify_session_error_sticky(format!("failed to queue session history: {err}"));
                return;
            }
            self.core
                .engine
                .send(protocol::UiCommand::AppendHistoryItem {
                    append: history_append,
                });
            return;
        }

        match self.visible_session_history() {
            Ok(true) => {
                let result = self.apply_history_append_to_history(&history_append);
                if let Some(block) = append.transcript_block(&self.lua) {
                    self.commit_history_append_block(block, coalescing_note_kind, result);
                }
            }
            Ok(false) if coalescing_note_kind.is_some() => {
                self.conversation.remove_matching_history_append(&append);
            }
            Ok(false) => {}
            Err(err) => {
                smelt_perf::perf::record_value("live_session:visible_scan_error", 1);
                self.notify_session_error_sticky(format!("failed to read session history: {err}"));
            }
        }
    }

    pub(crate) fn run_queued_command_line(&mut self, line: &str, sent_at_ms: u64) {
        crate::commands::run_command_with_context(
            self,
            line,
            crate::commands::CommandContext::prompt().with_sent_at_ms(sent_at_ms),
        );
    }

    pub(crate) fn start_queued_input(&mut self, queued: QueuedInput) -> Result<(), QueuedInput> {
        self.clear_prompt_prediction();
        let retry = queued.clone();
        let recovery = matches!(queued, QueuedInput::Request(_)).then(|| {
            crate::app::prompt_runtime::PendingPromptRecovery::for_queued_request(
                queued.prompt_replay(),
            )
        });
        let started = match queued {
            QueuedInput::Request(req) => {
                let req = *req;
                match req.turn_options {
                    QueuedTurnOptions::CustomCommand { scope } => {
                        let text = req.content.text_content().into_owned();
                        let turn = self.begin_command_request_turn(
                            req.display,
                            text,
                            *scope,
                            CommandTurnStart::Fresh,
                            req.sent_at_ms,
                        );
                        let started = turn.is_some() || self.turn_submission_is_pending();
                        self.conversation.set_active(turn);
                        started
                    }
                    QueuedTurnOptions::Default if !req.content.is_empty() => {
                        let placement = req.image_placement();
                        let turn = self.begin_agent_turn_with_placement(
                            &req.display,
                            req.content,
                            req.sent_at_ms,
                            placement,
                        );
                        let started = turn.is_some() || self.turn_submission_is_pending();
                        self.conversation.set_active(turn);
                        started
                    }
                    QueuedTurnOptions::Default => true,
                }
            }
            QueuedInput::Command {
                line, sent_at_ms, ..
            } => {
                self.run_queued_command_line(&line, sent_at_ms);
                true
            }
            QueuedInput::Delivery(note) if !note.text().is_empty() => {
                let turn = self.begin_delivery_turn(note);
                let started = turn.is_some() || self.turn_submission_is_pending();
                self.conversation.set_active(turn);
                started
            }
            QueuedInput::Delivery(_) => true,
        };
        if started {
            if let Some(recovery) = recovery {
                self.preserve_pending_prompt_submission(recovery);
            }
            Ok(())
        } else {
            Err(retry)
        }
    }

    pub(crate) fn start_next_queued_input_if_idle(&mut self) -> bool {
        if self.prompt_input_is_busy() {
            return false;
        }
        self.start_next_queued_input()
    }

    /// Starts the next queued input, even while background work is busy.
    pub(crate) fn start_next_queued_input(&mut self) -> bool {
        if self.conversation.turn_pause().is_some() || self.prompt.queue_is_empty() {
            return false;
        }
        let Some((stage, queued)) = self.prompt.pop_next_for_turn() else {
            return false;
        };
        let was_animating = self.working.is_animating();
        if !was_animating
            && self.working.last_outcome() == Some(smelt_core::working::TurnOutcome::Done)
        {
            self.working
                .continue_from_last(smelt_core::working::TurnPhase::Working);
        }
        if let Err(queued) = self.start_queued_input(queued) {
            self.prompt.queue_front(stage, queued);
        }
        if self.working.is_animating()
            && !self.conversation.is_active()
            && !self.turn_submission_is_pending()
        {
            self.working.finish(smelt_core::working::TurnOutcome::Done);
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
        let (availability, reason) =
            match selection.active.as_ref().map(|model| &model.availability) {
                Some(smelt_core::ModelAvailability::Available) => ("available", None),
                Some(smelt_core::ModelAvailability::StaleCatalog) => ("stale_catalog", None),
                Some(smelt_core::ModelAvailability::Unavailable { reason }) => {
                    ("unavailable", Some(reason.status_reason().to_string()))
                }
                None if selection.requested_key.is_some() => ("pending", None),
                None => ("none", None),
            };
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
        }
    }

    pub fn runtime_controller_status(&self) -> RuntimeControllerStatus {
        let (auto_desired, auto_observed, auto_error) = self.auto_reload.status();
        RuntimeControllerStatus {
            mcp: self
                .core
                .mcp
                .as_ref()
                .map(|manager| manager.controller_status()),
            lsp: self.lua.shared().session.lsp.controller_status(),
            auto_reload: ControllerRevisionStatus {
                desired_revision: auto_desired,
                observed_revision: auto_observed,
                error: auto_error,
            },
            context_window: self.platform.context_window_status(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: smelt_core::RuntimeState,
        startup_overrides: smelt_core::StartupOverrides,
        engine: EngineHandle,
        shared_session: Arc<Mutex<Option<SharedSessionState>>>,
        lua: crate::lua::LuaRuntime,
        clock: Arc<dyn engine::clock::Clock>,
        env: Arc<engine::env::RuntimeEnv>,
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
        } = options;
        let standalone = lua
            .core_shared()
            .cli_command
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let agent_session = standalone.is_none();
        let managed_models = managed_models.unwrap_or_else(smelt_core::ManagedModels::empty);
        let command_catalog = Arc::new(smelt_core::commands::CommandCatalog::new(
            lua.command_names_handle(),
        ));
        let input = PromptState::new_for_runtime(env.cwd(), env.runtime_dir().to_path_buf());
        let vim_enabled = config.settings.vim;

        let cwd = env.cwd().to_string_lossy().into_owned();
        let workspace = crate::app::cwd::WorkspaceState::new(
            cwd.clone(),
            env.home().clone(),
            std::path::Path::new(&config.settings.worktree_root),
        );

        let runtime_state = config;

        let (term_w, term_h) = terminal::size().unwrap_or((80, 24));
        let placeholder_state = PlaceholderState::default();
        let prompt_placeholder_display = placeholder_state.prompt_display();
        // Start from the baked default theme. `run()` replaces it after
        // detecting light/dark, and Lua's `theme.apply(...)` later swaps to the
        // user's colorscheme - but until then every render path sees a
        // working theme. Tests that construct TuiApp without calling run()
        // rely on this.
        let appearance =
            crate::app::appearance::Appearance::new(crate::theme::default_baked().as_ref().clone());
        let (ui, well_known) = {
            let mut ui = crate::smelt_edit::Ui::new();
            let ui_clock = Arc::clone(&clock);
            ui.set_clock(Arc::new(move || ui_clock.instant_now()));
            ui.set_terminal_size(term_w, term_h);
            ui.set_theme(appearance.compose());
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
                b.history = crate::smelt_edit::UndoHistory::new(Some(100));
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
                        // The reserved scrollbar column doubles as the right gutter
                        // when content fits, so `pad_right` stays 0 to avoid a
                        // double-wide gap. When content overflows, the scrollbar
                        // paints in that column and `pad_left` keeps the input
                        // off the left edge.
                        pad_left: 1,
                        pad_right: 0,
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
            if agent_session {
                // Seed a minimal splits tree (transcript + prompt) so overlay
                // anchors resolve before the first render frame. The Lua
                // composer (registered by `runtime/lua/smelt/layout.lua`)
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
            (
                ui,
                WellKnown {
                    prompt: crate::app::PROMPT_WIN,
                    transcript: crate::app::TRANSCRIPT_WIN,
                    cmdline: None,
                },
            )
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
        let mut session = smelt_core::session::Session::new(env.pid(), env.cwd());
        session.fast_mode = Some(runtime_state.settings.fast_mode);
        let prompt_history = History::load(smelt_store::Store::new(env.state_dir()));
        let prompt_inputs =
            prompt_inputs.unwrap_or_else(|| crate::prompt_inputs::PromptInputs::for_runtime(&env));
        let frontend = lua.core_shared().frontend();
        debug_assert_eq!(
            frontend,
            FrontendKind::Tui,
            "TuiApp needs a TUI Lua runtime"
        );
        let mut core = smelt_core::Core::new(
            runtime_state,
            startup_overrides,
            engine,
            frontend,
            clock,
            env,
        );
        core.permissions.set_project(&workspace.project_context());
        core.permissions
            .set_artifacts(session_persistence.artifacts_root(&core.sessions));
        core.skills = skills;
        core.mcp = mcp;
        let sessions = core.sessions.clone();
        let (job_completion_tx, job_completion_rx) = tokio::sync::mpsc::unbounded_channel();
        core.jobs.set_completion_sender(job_completion_tx);
        let platform = crate::app::platform_runtime::PlatformRuntime::new(
            &core.env,
            agent_session,
            sessions.clone(),
            job_completion_rx,
            app_events,
        );
        let lua = crate::lua::LuaGeneration::early(lua, Some(std::path::Path::new(&cwd)));
        let lua = crate::app::lua_lifecycle::LuaRuntimeController::new(lua);
        let watch_paths = crate::auto_reload::WatchPaths::from_manifest(
            lua.manifest.roots.clone(),
            lua.manifest.target_cwd.as_deref(),
        );
        let auto_reload =
            crate::auto_reload::AutoReloadController::new(auto_reload_enabled, watch_paths);
        Self {
            core,
            conversation: crate::app::conversation::ConversationRuntime::new(
                session,
                transcript,
                resume_preview_cache,
                shared_session,
                crate::app::agent::TurnLifecycle::new(initial_agent_mode, initial_reasoning_effort),
                sessions,
                session_persistence,
            ),
            lua,
            loading_lua: None,
            command_catalog,
            document_render_cache: crate::app::document::DocumentRenderCache::new(),
            prompt: crate::app::prompt_runtime::PromptRuntime::new(
                prompt_history,
                input,
                placeholder_state,
            ),
            overlays: crate::app::overlay_runtime::OverlayRuntime::default(),
            workspace,
            task_label: None,
            pending_quit: false,
            exit_kind: ExitKind::Quit,
            pending_session_save: false,
            quit_exit: None,
            standalone,
            paint_registry: crate::lua::paint::PaintRegistry::default(),
            paint_timeline: crate::lua::paint::PaintTimeline::default(),
            hovered_leaf: None,
            working: smelt_core::working::WorkingState::new(working_clock),
            host_work: host_dispatch::HostWorkState::default(),
            native_ui: engine_events::NativeSessionUi::default(),
            layout: crate::content::layout::LayoutState::default(),
            main_layout_inputs: None,
            platform,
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
            api_base_normalization_warnings: HashSet::new(),
            startup_selections,
            app_focus: AppFocus::Prompt,
            prompt_inputs,
            auto_reload,
            appearance,
            ui,
            well_known,
            timers: Timers {
                last_prompt_clear: None,
                last_keypress: None,
                last_input: started_at,
                pending_pane_chord: None,
                pending_transcript_fold_chord: None,
                pending_chord: None,
            },
            runtime_sync: Default::default(),
        }
    }

    pub(crate) fn native_system_prompt(&self) -> protocol::NativeSystemPrompt {
        engine::build_native_system_prompt(
            self.prompt_inputs.system_prompt_override.as_deref(),
            self.prompt_inputs.instructions.as_ref(),
            self.core
                .skills
                .as_ref()
                .and_then(|skills| skills.native_prompt_section()),
            &self.lua.system_prompt_fragments(),
        )
    }

    /// Returns the frontend-owned prompt text; native presets stay CLI-owned.
    pub(crate) fn assemble_system_prompt(&self) -> String {
        if self
            .core
            .config
            .active_model()
            .is_some_and(|model| smelt_provider::BackendKind::is_claude_code(&model.provider_type))
        {
            return self.native_system_prompt().append;
        }
        let mut prompt = engine::assemble_system_prompt(
            self.prompt_inputs.system_prompt_override.as_deref(),
            engine::SystemPromptBehavior::Interactive,
            engine::SystemPromptCapabilities::from_tool_calling(
                self.core
                    .config
                    .active_model()
                    .is_none_or(|model| model.config.tool_calling()),
            ),
            self.prompt_inputs.instructions_text(),
            self.prompt_inputs.skill_section.as_deref(),
        );
        let fragments = self.lua.system_prompt_fragments();
        if !fragments.is_empty() {
            prompt.push_str("\n\n");
            prompt.push_str(&fragments.join("\n\n"));
        }
        prompt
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
            .map(|pending| crate::lua::display_chord_sequence(&pending.tokens.concat()))
            .unwrap_or_default()
    }

    pub(crate) fn expire_pending_keymap_chord(&mut self) -> bool {
        let now = self.core.clock.instant_now();
        let expired = self
            .timers
            .pending_chord
            .as_ref()
            .and_then(|pending| pending.policy.expires_at())
            .is_some_and(|expires_at| expires_at <= now);
        if expired {
            self.timers.pending_chord = None;
            return true;
        }
        false
    }

    fn pending_keymap_chord_expiry_delay(&self) -> Option<Duration> {
        let expires_at = self.timers.pending_chord.as_ref()?.policy.expires_at()?;
        Some(expires_at.saturating_duration_since(self.core.clock.instant_now()))
    }

    /// Publish prompt, mode, keymap, transcript navigation, time, notification,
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
        let prompt_queue_revision = self.prompt.queue_revision();
        self.core.signals.publish_if_changed("fast_mode", fast_mode);
        self.publish_selection_signals();
        self.core
            .signals
            .publish_if_changed("prompt_queue_revision", prompt_queue_revision);
        self.core
            .signals
            .publish_if_changed("prompt_stashed", self.prompt.has_stash());
        self.core.signals.publish_if_changed(
            "transcript_pending_revision",
            self.conversation.pending_history_revision(),
        );
        let now_secs = self
            .core
            .clock
            .system_now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.core.signals.publish_if_changed("now", now_secs);
        let tps = self.working.display_tps().unwrap_or(0.0);
        self.core.signals.publish_if_changed("tps", tps);

        self.publish_workspace_signals();

        let task_label = self.task_label.clone().unwrap_or_default();
        self.core
            .signals
            .publish_if_changed("task_label", task_label);
        self.core.signals.publish_if_changed(
            "session_title",
            self.conversation
                .session()
                .title
                .clone()
                .unwrap_or_default(),
        );
        self.core.signals.publish_if_changed(
            "session_slug",
            self.conversation.session().slug.clone().unwrap_or_default(),
        );
        self.core.signals.publish_if_changed(
            "settings_terminal_title",
            self.core.config.settings.terminal_title,
        );

        let running_procs = self.core.running_process_count() as u32;
        self.core
            .signals
            .publish_if_changed("running_procs", running_procs);
        let running_agents =
            self.core
                .running_agent_count(&self.conversation.session().id) as u32;
        self.core
            .signals
            .publish_if_changed("running_agents", running_agents);

        let permission_pending = self.overlays.has_deferred_dialog();
        self.core
            .signals
            .publish_if_changed("permission_pending", permission_pending);

        self.core.signals.publish_if_changed(
            "notification_visible",
            self.overlays.notification_is_visible(),
        );
        self.publish_prompt_resize_state();
        self.publish_work_signals();
    }

    /// Publish where the focused window's cursor and viewport are. Their rows
    /// and columns follow edits only once the window is laid out for the
    /// frame, so the render loop calls this after syncing the views.
    pub(crate) fn publish_view_signals(&mut self) {
        let cursor = self.focused_cursor_pos();
        let viewport = self.focused_viewport_pos();
        self.core.signals.publish_if_changed("cursor_pos", cursor);
        self.core
            .signals
            .publish_if_changed("viewport_pos", viewport);
    }

    pub(crate) fn publish_prompt_resize_state(&mut self) {
        let active = self.prompt.resize_drag().is_some();
        self.core
            .signals
            .publish_if_changed("prompt_resize_active", active);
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
        let viewport_rows = w.viewport.map(|v| v.rect.height).unwrap_or(1);
        let metrics = crate::smelt_edit::ViewportMetrics::new(
            w.scroll_top(),
            w.scroll_row_total(buf),
            viewport_rows,
        );
        smelt_core::signals::ViewportPos {
            scroll_pct: metrics.scroll_pct,
        }
    }

    fn continuation_is_scheduled(&self) -> bool {
        self.conversation.continuation_token().is_some_and(|token| {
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
    pub(crate) fn resolve_work_state(&self) -> (smelt_core::working::WorkState, String) {
        use smelt_core::working::{TurnOutcome, WorkState};
        let engine = self.working.engine_state();
        let busy_label = self.busy_stack.top_label();
        let outcome = self.working.last_outcome();

        let state = if let Some(s) = engine {
            s
        } else if self.busy_stack.is_busy() {
            WorkState::Busy
        } else {
            match outcome {
                Some(TurnOutcome::Done) if self.continuation_is_scheduled() => WorkState::Working,
                Some(TurnOutcome::Done) => WorkState::Done,
                Some(TurnOutcome::Cancelled | TurnOutcome::Errored) => WorkState::Interrupted,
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

    /// Derive and publish the `work_*` signals from `WorkingState` and the
    /// per-app busy stack.
    fn publish_work_signals(&mut self) {
        use smelt_core::working::{TurnOutcome, WorkState};

        let (state, label) = self.resolve_work_state();
        let outcome_str = match (state, self.working.last_outcome()) {
            (WorkState::Working, _) => "",
            (_, Some(TurnOutcome::Done)) => "done",
            (_, Some(TurnOutcome::Cancelled | TurnOutcome::Errored)) => "interrupted",
            _ => "",
        };

        let elapsed_ms = if self.working.is_animating() {
            self.working.elapsed()
        } else if self.busy_stack.is_busy() {
            self.busy_stack.elapsed()
        } else {
            self.working.elapsed()
        }
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

        let (retry_attempt, retry_remaining_ms) = self.working.retry_info().unwrap_or((0, 0));

        self.core
            .signals
            .publish_if_changed("work_state", state.as_str().to_string());
        self.core
            .signals
            .publish_if_changed("agent_status", self.agent_status().to_string());
        self.core.signals.publish_if_changed("work_label", label);
        self.core.signals.publish_if_changed(
            "work_continuation_token",
            self.conversation.continuation_token().unwrap_or(0),
        );
        self.core.signals.publish_if_changed(
            "work_pause_kind",
            self.conversation
                .turn_pause()
                .map(|pause| pause.kind.map_or("other", |kind| kind.as_str()))
                .unwrap_or("")
                .to_string(),
        );
        self.core
            .signals
            .publish_if_changed("work_elapsed_ms", elapsed_ms);
        self.core
            .signals
            .publish_if_changed("work_outcome", outcome_str.to_string());
        self.core
            .signals
            .publish_if_changed("work_retry_attempt", retry_attempt);
        self.core
            .signals
            .publish_if_changed("work_retry_remaining_ms", retry_remaining_ms);
        self.core
            .signals
            .publish_if_changed("work_busy", self.busy_stack.entries_snapshot());
    }

    /// Publish the `model`, `agent_mode` and `reasoning` signals from config.
    /// Call it right after changing any of them, so Lua and tool snapshots
    /// see the new value before the next frame.
    pub(crate) fn publish_selection_signals(&mut self) {
        let model = self
            .core
            .config
            .active_model()
            .map(|model| model.key.clone());
        let mode = self.core.config.mode.as_str().to_string();
        let reasoning = self.core.config.reasoning_effort.label().to_string();
        let signals = &mut self.core.signals;
        signals.publish_if_changed("model", model);
        signals.publish_if_changed("agent_mode", mode);
        signals.publish_if_changed("reasoning", reasoning);
    }

    /// The public status from the user's side: `blocked` while the agent
    /// waits on them (a permission request or question, shown or queued),
    /// `working` while it works or will continue on its own, else `idle`.
    fn agent_status(&self) -> &'static str {
        use smelt_core::public_status::{PublicReason, PublicState};

        match self.public_status_state_reason() {
            (
                PublicState::NeedsAttention,
                Some(PublicReason::Permission | PublicReason::Question),
            ) => "blocked",
            (PublicState::Busy | PublicState::Waiting, _) => "working",
            _ => "idle",
        }
    }

    fn public_attention_reason(&self) -> Option<smelt_core::public_status::PublicReason> {
        use smelt_core::public_status::PublicReason;

        if !self.core.confirms.is_clear() {
            Some(PublicReason::Permission)
        } else if self.modal_blocks_agent() {
            Some(PublicReason::Question)
        } else if self.overlays.has_deferred_dialog() {
            Some(PublicReason::Permission)
        } else {
            None
        }
    }

    fn public_status_state_reason(
        &self,
    ) -> (
        smelt_core::public_status::PublicState,
        Option<smelt_core::public_status::PublicReason>,
    ) {
        use smelt_core::public_status::{PublicReason, PublicState};
        use smelt_core::working::WorkState;

        if let Some(reason) = self.public_attention_reason() {
            return (PublicState::NeedsAttention, Some(reason));
        }

        let (work_state, _) = self.resolve_work_state();
        match work_state {
            WorkState::Working | WorkState::Retrying | WorkState::Paused | WorkState::Busy => {
                (PublicState::Busy, None)
            }
            WorkState::Done | WorkState::Idle | WorkState::Interrupted
                if self.conversation.turn_pause().is_some() && self.continuation_is_scheduled() =>
            {
                (PublicState::Waiting, None)
            }
            WorkState::Done | WorkState::Idle
                if self
                    .core
                    .session_control
                    .is_completed(&self.conversation.session().id) =>
            {
                (PublicState::Completed, None)
            }
            WorkState::Done | WorkState::Idle if self.core.has_pending_continuation() => {
                (PublicState::Waiting, None)
            }
            WorkState::Done if !self.platform.terminal_is_focused() => (
                PublicState::NeedsAttention,
                Some(PublicReason::TurnComplete),
            ),
            WorkState::Done => (PublicState::Idle, Some(PublicReason::TurnComplete)),
            WorkState::Interrupted => match self.working.last_outcome() {
                Some(smelt_core::working::TurnOutcome::Errored) => {
                    (PublicState::NeedsAttention, Some(PublicReason::Error))
                }
                _ => (PublicState::Idle, Some(PublicReason::Interrupted)),
            },
            WorkState::Idle => (PublicState::Idle, None),
        }
    }

    fn publish_public_status(&mut self) {
        use smelt_core::public_status::{FocusState, StatusUpdate};

        let focus = if self.platform.terminal_is_focused() {
            FocusState::Focused
        } else {
            FocusState::Unfocused
        };
        let (state, reason) = self.public_status_state_reason();
        self.platform.publish_status(StatusUpdate {
            state,
            reason,
            focus,
            cwd: Some(self.workspace.cwd().to_owned()),
            session_id: Some(self.conversation.session().id.clone()),
            mode: self.conversation.session().mode.clone(),
            headless: false,
        });
    }

    /// Drain pending signal notifications and invoke subscribers.
    pub(crate) fn drain_signals_pending(&mut self) {
        if !self.core.signals.has_pending() {
            return;
        }
        let work = self.lua.shared().begin_work();
        for _ in 0..crate::lua::LUA_WORK_BATCH {
            if !self.core.signals.has_pending() || !self.lua.shared().claim_work() {
                break;
            }
            let Some(fire) = self.core.signals.pop_pending_callback() else {
                break;
            };
            self.lua.shared().request_frame();
            let callback = fire.callbacks.front().expect("one pending callback");
            if let Err(error) = self.call_signal_callback(&fire, callback) {
                let lua = self.lua.execution();
                crate::lua::scope_app(self, move || {
                    lua.record_error(format!("cell `{}`: {error}", fire.name));
                });
            }
        }
        self.finish_lua_work(&work);
    }

    /// Call one subscriber of `fire` in the committed generation's VM. State
    /// handlers get `(value, previous, name)`, event handlers
    /// `(payload, name)`, glob handlers `(name, value, previous)`.
    pub(crate) fn call_signal_callback(
        &mut self,
        fire: &smelt_core::signals::PendingFire,
        callback: &smelt_core::signals::PendingCallback,
    ) -> mlua::Result<()> {
        let lua = self.lua.lua();
        let value = self.core.signals.project_to_lua(&*fire.value, lua);
        let prev = fire
            .prev
            .as_deref()
            .map(|prev| self.core.signals.project_to_lua(prev, lua));
        let smelt_core::signals::SubscriberKind::Lua(handle) = &callback.kind;
        let Ok(func) = lua.registry_value::<mlua::Function>(&handle.key) else {
            return Ok(());
        };
        let is_glob = callback.is_glob;
        let name = fire.name.clone();
        crate::lua::scope_app(self, move || {
            let _perf = smelt_perf::perf::begin("lua:cell_cb");
            match prev {
                _ if is_glob => func.call::<()>((name, value, prev)),
                Some(prev) => func.call::<()>((value, prev, name)),
                None => func.call::<()>((value, name)),
            }
        })
    }

    pub(crate) fn sync_prompt_placeholder_display(&mut self) {
        if self.prompt.sync_prompt_placeholder_display() {
            if let Some(buf) = self.ui.buf_mut(crate::app::PROMPT_EDIT_BUF) {
                buf.invalidate_render_cache();
            }
        }
    }

    /// Returns the current placeholder text on `win`, if any.
    pub(crate) fn placeholder_text(&mut self, win: crate::smelt_edit::WinId) -> Option<String> {
        if let Some(text) = self.prompt.placeholder_text(win) {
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
            self.prompt.set_placeholder_text(win, text);
            self.sync_prompt_placeholder_display();
            return;
        }
        if self.ui.win(win).is_none() {
            return;
        }
        self.prompt.set_placeholder_text(win, text.clone());
        if let Some(buf) = self.ui.win_buf_mut(win) {
            crate::content::prompt_buf::set_placeholder_extmark(buf, Some(text));
        }
    }

    pub(crate) fn set_placeholder_options(
        &mut self,
        win: crate::smelt_edit::WinId,
        options: PlaceholderOpts,
    ) {
        self.prompt.set_placeholder_options(win, options);
    }

    /// Clear the placeholder on `win` (text + opts). Idempotent.
    pub fn clear_placeholder(&mut self, win: crate::smelt_edit::WinId) {
        self.prompt.clear_placeholder(win);
        if win == crate::app::PROMPT_WIN {
            self.sync_prompt_placeholder_display();
        }
        if let Some(buf) = self.ui.win_buf_mut(win) {
            crate::content::prompt_buf::set_placeholder_extmark(buf, None);
        }
    }

    /// Match a key against the placeholder dispatch policy for `win`.
    /// Returns `Some(Redraw)` if the key was consumed by accept/dismiss,
    /// `None` otherwise.
    ///
    /// Accept replaces the buffer with the first line of the placeholder text
    /// (multi-line predictions collapse to a single line for safety) and fires
    /// `WinEvent::PlaceholderAccepted`. Dismiss clears the placeholder and fires
    /// `WinEvent::PlaceholderDismissed`. Both run only when the buffer is empty
    /// - the same visibility rule that gates rendering.
    pub(crate) fn dispatch_placeholder_key(
        &mut self,
        win: crate::smelt_edit::WinId,
        code: crossterm::event::KeyCode,
        mods: crossterm::event::KeyModifiers,
    ) -> Option<EventOutcome> {
        let text = self.placeholder_text(win)?;
        let opts = self.prompt.placeholder_options(win)?.clone();
        let buf_empty = self
            .ui
            .win_buf_mut(win)
            .map(|b| b.source().is_empty())
            .unwrap_or(true);
        if !buf_empty {
            return None;
        }
        let kb = crate::smelt_edit::KeyBind::new(code, mods);
        if opts.accept_keys.contains(&kb) {
            self.clear_placeholder(win);
            if win == self.well_known.prompt {
                let mut pctx = crate::input::prompt_ctx_mut(&mut self.ui);
                self.prompt.replace_text(&mut pctx, text.clone());
            }
            self.fire_placeholder_event(
                win,
                crate::smelt_edit::WinEvent::PlaceholderAccepted,
                text,
            );
            return Some(EventOutcome::Redraw);
        }
        if opts.dismiss_keys.contains(&kb) {
            self.clear_placeholder(win);
            self.fire_placeholder_event(
                win,
                crate::smelt_edit::WinEvent::PlaceholderDismissed,
                text,
            );
            return Some(EventOutcome::Redraw);
        }
        None
    }

    fn fire_placeholder_event(
        &mut self,
        win: crate::smelt_edit::WinId,
        event: crate::smelt_edit::WinEvent,
        text: String,
    ) {
        let lua = &self.lua;
        let mut lua_invoke = |handle: crate::smelt_edit::LuaHandle,
                              w: crate::smelt_edit::WinId,
                              payload: &crate::smelt_edit::Payload| {
            lua.queue_invocation(handle, w, payload);
        };
        self.ui.fire_win_event(
            win,
            event,
            crate::smelt_edit::Payload::Text { content: text },
            &mut lua_invoke,
        );
        self.flush_lua_callbacks();
    }

    pub(crate) fn transcript_win(&self) -> &crate::smelt_edit::Window {
        self.ui
            .win(self.well_known.transcript)
            .expect("transcript window")
    }

    pub(crate) fn transcript_win_mut(&mut self) -> &mut crate::smelt_edit::Window {
        self.ui
            .win_mut(self.well_known.transcript)
            .expect("transcript window")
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
            .win_content_width(self.well_known.transcript)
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
        if let Some(report) = self.conversation.drain_persistence_report() {
            let session_id = self.conversation.session().id.clone();
            if let Some(Err(cause)) = &report.startup {
                self.fail_pending_turn_submission(&cause.message);
                self.notify_writer_startup_failure(cause);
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
                let unavailable = self
                    .core
                    .mcp
                    .as_ref()
                    .map(|manager| {
                        manager
                            .unavailable_servers()
                            .into_iter()
                            .map(|(name, status)| format!("{name} ({})", status.as_str()))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                self.busy_stack.release(busy_token);
                self.start_next_queued_input_if_idle();
                if !unavailable.is_empty() {
                    let reason =
                        if matches!(readiness, smelt_core::mcp::McpReadiness::TimedOut { .. }) {
                            "discovery is still in progress"
                        } else {
                            "discovery failed"
                        };
                    self.notify_warn(format!(
                        "MCP tool {reason} for {}; continuing without those tools",
                        unavailable.join(", ")
                    ));
                }
            }
            AppEvent::TranscriptSearchCompleted(result) => {
                self.handle_transcript_search_worker_result(result)
            }
            AppEvent::TranscriptWindowLoaded(result) => {
                let current = self
                    .transcript_window_loader
                    .as_ref()
                    .is_some_and(|loader| loader.is_current(&result));
                if current {
                    let redraw = self.conversation.install_transcript_window_load(*result);
                    if !self.conversation.transcript_window_load_is_pending() {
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
            AppEvent::OwnershipRecoveryReady => self.poll_ownership_recovery(),
            AppEvent::RewindPrepared(result) => self.handle_rewind_worker_result(*result),
            AppEvent::SessionPreviewCompleted(result) => {
                self.handle_session_preview_worker_result(result)
            }
            AppEvent::ShutdownSignal => self.terminate(),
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
        self.record_notice_with_lifetime(
            smelt_core::messages::MessageKind::Error,
            "smelt".into(),
            message,
            NotificationLifetime::Sticky,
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

    pub(crate) fn notify_operation_error(
        &mut self,
        operation: NotificationOperation,
        message: String,
    ) {
        self.record_notice_with_lifetime(
            smelt_core::messages::MessageKind::Error,
            "smelt".into(),
            message,
            NotificationLifetime::timed(self.core.clock.instant_now()),
            NotificationScope::Operation(operation),
        );
    }

    pub(crate) fn notify_session_save_failure(&mut self, session_id: &str, message: &str) {
        engine::log::entry(
            engine::log::Level::Error,
            "session_save_failed",
            &serde_json::json!({
                "session_id": session_id,
                "message": message,
            }),
        );
        // A prefix still resumes the session and leaves the one-line notice room for the cause.
        let short_id = session_id.get(..8).unwrap_or(session_id);
        self.record_notice_with_lifetime(
            smelt_core::messages::MessageKind::Error,
            "smelt".into(),
            format!("failed to save session {short_id}: {message}"),
            NotificationLifetime::Sticky,
            NotificationScope::Operation(NotificationOperation::SessionPersistence(
                session_id.to_string(),
            )),
        );
    }

    pub(crate) fn notify_session_persistence_failure(
        &mut self,
        session_id: &str,
        cause: &crate::persist::PersistenceCause,
    ) {
        let message = match cause.class {
            crate::persist::PersistenceFailureClass::Ownership => cause.message.clone(),
            crate::persist::PersistenceFailureClass::Invariant
            | crate::persist::PersistenceFailureClass::Environment
            | crate::persist::PersistenceFailureClass::Unavailable => format!(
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
        let Some(hint) = smelt_provider::api_base_normalization_hint(&active.api_base) else {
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

    /// Append `body` to the persistent message log AND surface the first
    /// line of `body` as a toast clipped to the terminal width. Every
    /// user-visible toast in the TUI goes through here so `/messages`
    /// stays a faithful audit log and no toast can ever wrap past its
    /// reserved row.
    pub(crate) fn record_notice(
        &mut self,
        kind: smelt_core::messages::MessageKind,
        source: String,
        body: String,
    ) {
        self.record_notice_with_lifetime(
            kind,
            source,
            body,
            NotificationLifetime::timed(self.core.clock.instant_now()),
            NotificationScope::Transient,
        );
    }

    fn record_notice_with_lifetime(
        &mut self,
        kind: smelt_core::messages::MessageKind,
        source: String,
        body: String,
        lifetime: NotificationLifetime,
        scope: NotificationScope,
    ) {
        if let Ok(mut messages) = self.lua.core_shared().session.messages.lock() {
            messages.append(kind, source, body.clone());
        }
        self.open_notification(kind, &body, lifetime, scope);
    }

    fn open_notification(
        &mut self,
        kind: smelt_core::messages::MessageKind,
        body: &str,
        lifetime: NotificationLifetime,
        scope: NotificationScope,
    ) {
        if let Some(notification) = self.overlays.take_notification() {
            self.close_overlay_leaf(notification.win);
        }

        let summary = body.lines().next().unwrap_or("");
        if self.has_docked_dialog() {
            let now = self.core.clock.instant_now();
            let lifetime = match lifetime {
                NotificationLifetime::Timed { expires_at } => {
                    SuspendedNotificationLifetime::Timed(expires_at.saturating_duration_since(now))
                }
                NotificationLifetime::Sticky => SuspendedNotificationLifetime::Sticky,
            };
            self.overlays
                .install_suspended_notification(SuspendedNotification {
                    lifetime,
                    kind,
                    summary: summary.to_string(),
                    scope,
                });
            return;
        }

        let width = crate::content::layout::prompt_chrome_width(&self.ui) as usize;
        let buf = self
            .ui
            .buf_create(crate::smelt_edit::BufCreateOpts::default());
        Self::write_notification_buf(&mut self.ui, buf, kind, summary, width);

        let Some(win) = self.ui.win_open_split(
            buf,
            crate::smelt_edit::WindowConfig {
                surface: crate::smelt_edit::WindowSurface::selectable_text(),
                ..Default::default()
            },
        ) else {
            return;
        };

        let layout = crate::smelt_edit::LayoutTree::vbox(vec![(
            crate::smelt_edit::Constraint::Length(1),
            crate::smelt_edit::LayoutTree::hbox(vec![(
                crate::smelt_edit::Constraint::Percentage(100),
                crate::smelt_edit::LayoutTree::leaf(win),
            )]),
        )]);
        // Float over the prompt's auxiliary row (or above the prompt input
        // on cold start, before Lua has allocated it), as wide as it.
        // Anchoring against the window keeps the toast in place when queued
        // or stash rows grow the prompt block, and inside the prompt's column
        // when a layout puts a sidebar beside it. Under every floating
        // window, so a toast never obscures a dialog asking for input or a
        // game in play. A Lua subcommand has no prompt: its toast sits on
        // the bottom row, over the view that fills the terminal.
        let (anchor, z) = if self.agent_session() {
            (
                crate::content::layout::anchor_for_prompt_toast(&self.ui),
                crate::content::layout::z::NOTIFICATION,
            )
        } else {
            (
                crate::smelt_edit::Anchor::ScreenBottom { above_rows: 0 },
                crate::content::layout::z::TOOL_NOTIFICATION,
            )
        };
        let _overlay_id = self.ui.overlay_open(
            crate::smelt_edit::Overlay::new(layout, anchor)
                .with_width(crate::smelt_edit::Constraint::Percentage(100))
                .with_anchor_width(true)
                .with_z(z),
        );
        self.overlays.install_notification(Notification {
            win,
            lifetime,
            kind,
            summary: summary.to_string(),
            scope,
            rendered_width: width,
        });
    }

    fn notification_parts(
        kind: smelt_core::messages::MessageKind,
        summary: &str,
        width: usize,
    ) -> (String, u16, u16, u16, u16) {
        use smelt_core::messages::MessageKind;

        let label = match kind {
            MessageKind::Info => "info",
            MessageKind::Warning => "warn",
            MessageKind::Error => "error",
        };
        let indent = "  ";
        let gap = "  ";

        // The toast is a single visible row and clamps to the current
        // viewport width.
        let prefix_w = smelt_buffer::cell_width::joined_text_width([indent, label, gap]);
        let available = width.saturating_sub(prefix_w);
        let summary = smelt_transcript::content::width::truncate_with_right_padding(
            summary, available, 2, "…",
        );
        let line = format!("{indent}{label}{gap}{}", summary.text);

        let label_start = smelt_buffer::cell_width::text_width_u16(indent);
        let label_end = smelt_buffer::cell_width::joined_text_width_u16([indent, label]);
        let msg_start = smelt_buffer::cell_width::joined_text_width_u16([indent, label, gap]);
        let msg_end =
            smelt_buffer::cell_width::joined_text_width_u16([indent, label, gap, &summary.body]);
        (line, label_start, label_end, msg_start, msg_end)
    }

    pub(crate) fn write_notification_buf(
        ui: &mut crate::smelt_edit::Ui,
        buf: crate::smelt_edit::BufId,
        kind: smelt_core::messages::MessageKind,
        summary: &str,
        width: usize,
    ) {
        use smelt_core::messages::MessageKind;

        let (line, label_start, label_end, msg_start, msg_end) =
            Self::notification_parts(kind, summary, width);
        let label_color = match kind {
            MessageKind::Error => ui.theme().get("ErrorMsg").fg,
            MessageKind::Warning => ui.theme().get("WarningMsg").fg,
            MessageKind::Info => None,
        };
        if let Some(b) = ui.buf_mut(buf) {
            b.set_all_lines(vec![line]);
            b.add_highlight(
                0,
                label_start,
                label_end,
                crate::smelt_edit::SpanStyle {
                    fg: label_color,
                    bold: true,
                    ..Default::default()
                },
            );
            b.add_highlight(
                0,
                msg_start,
                msg_end,
                crate::smelt_edit::SpanStyle {
                    dim: true,
                    ..Default::default()
                },
            );
        }
    }

    pub(crate) fn dismiss_notification(&mut self) {
        self.overlays.clear_suspended_notification();
        if let Some(notification) = self.overlays.take_notification() {
            self.close_overlay_leaf(notification.win);
        }
    }

    fn dismiss_notification_if(&mut self, predicate: impl Fn(&NotificationScope) -> bool) -> bool {
        let active_matches = self
            .overlays
            .notification()
            .is_some_and(|notification| predicate(&notification.scope));
        let suspended_matches = self
            .overlays
            .suspended_notification()
            .is_some_and(|notification| predicate(&notification.scope));
        if suspended_matches {
            self.overlays.clear_suspended_notification();
        }
        if active_matches {
            if let Some(notification) = self.overlays.take_notification() {
                self.close_overlay_leaf(notification.win);
            }
        }
        active_matches || suspended_matches
    }

    pub(crate) fn dismiss_notification_for_workspace_change(&mut self) -> bool {
        self.dismiss_notification_if(NotificationScope::is_replaced_by_workspace)
    }

    pub(crate) fn dismiss_notification_for_session_change(&mut self) -> bool {
        self.dismiss_notification_if(NotificationScope::is_replaced_by_session)
    }

    pub(crate) fn dismiss_notification_for_turn_start(&mut self) -> bool {
        self.dismiss_notification_if(NotificationScope::is_replaced_by_turn)
    }

    pub(crate) fn dismiss_operation_notification(
        &mut self,
        operation: &NotificationOperation,
    ) -> bool {
        self.dismiss_notification_if(
            |scope| matches!(scope, NotificationScope::Operation(active) if active == operation),
        )
    }

    pub(crate) fn dismiss_session_save_failure_notification(&mut self, session_id: &str) {
        self.dismiss_notification_if(|scope| {
            matches!(
                scope,
                NotificationScope::Operation(NotificationOperation::SessionPersistence(
                    owner_session_id
                )) if owner_session_id == session_id
            )
        });
    }

    pub(crate) fn dismiss_expired_notification(&mut self) -> bool {
        let now = self.core.clock.instant_now();
        if self
            .overlays
            .notification()
            .is_some_and(|notification| notification.lifetime.is_expired(now))
        {
            self.dismiss_notification();
            return true;
        }
        false
    }

    pub(crate) fn notification_expiry_delay(&self) -> Option<Duration> {
        let now = self.core.clock.instant_now();
        self.overlays.notification_expiry_delay(now)
    }

    /// Time until the wall clock reaches its next second, while anything listens
    /// to the `now` signal. The frame that wakes then publishes the new second.
    pub(crate) fn next_second_delay(&self) -> Option<Duration> {
        if !self.core.signals.has_subscribers("now") {
            return None;
        }
        let since_epoch = self
            .core
            .clock
            .system_now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Some(Duration::from_secs(1) - Duration::from_nanos(u64::from(since_epoch.subsec_nanos())))
    }

    /// How often to repaint while feedback that follows the user's hand
    /// animates (drags, yank flashes, overlays), or `None` when nothing does.
    /// Everything else schedules its own repaints: transcript renderers with
    /// `refresh_after`, Lua with timers.
    pub(crate) fn animation_frame_interval(&self) -> Option<Duration> {
        let now = self.core.clock.instant_now();
        // A focused overlay animates only for its `tick` handlers; everything
        // else in it repaints on demand like the rest of the UI.
        let animating = (self.ui.focused_overlay().is_some() && self.ui.wants_ticks())
            || self
                .core
                .clipboard
                .kill_ring
                .yank_flash_until()
                .is_some_and(|t| t > now)
            || self.ui.yank_flash_active(now)
            || self.ui.drag_capture_window().is_some();
        animating.then(|| {
            self.ui
                .drag_autoscroll_interval()
                .unwrap_or(Duration::from_millis(16))
        })
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn notification_win(&self) -> Option<crate::smelt_edit::WinId> {
        self.overlays.notification_win()
    }

    pub(crate) fn set_task_label(&mut self, label: String) {
        self.task_label = if label.trim().is_empty() {
            None
        } else {
            Some(label)
        };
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
            let lua = &self.lua;
            if include_tick {
                self.ui.dispatch_tick(&mut |handle, win, payload| {
                    lua.queue_invocation(handle, win, payload);
                });
            }
            let mut lua_invoke =
                |handle: crate::smelt_edit::LuaHandle,
                 win: crate::smelt_edit::WinId,
                 payload: &crate::smelt_edit::Payload| {
                    changed = true;
                    lua.queue_invocation(handle, win, payload);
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
        let _ = self.core.workspace_files.warmup(self.workspace.cwd_path());
    }

    fn render_scheduled_after_startup_work(
        &mut self,
        workspace_warmup_pending: &mut bool,
        pre_first_frame_startup: &mut Option<smelt_perf::perf::Guard>,
        first_frame_pending: &mut bool,
    ) {
        if !*first_frame_pending && !self.scheduled_frame_is_due() {
            return;
        }
        self.render_normal_after_startup_work(
            workspace_warmup_pending,
            pre_first_frame_startup,
            first_frame_pending,
        );
    }

    fn render_normal_after_startup_work(
        &mut self,
        workspace_warmup_pending: &mut bool,
        pre_first_frame_startup: &mut Option<smelt_perf::perf::Guard>,
        first_frame_pending: &mut bool,
    ) {
        if *first_frame_pending {
            drop(pre_first_frame_startup.take());
        }
        let first_render_startup = if *first_frame_pending {
            smelt_perf::perf::begin("startup:first_render")
        } else {
            None
        };
        self.render_normal();
        if std::mem::take(first_frame_pending) {
            smelt_perf::perf::record_value(
                "startup:first_frame_at_us",
                smelt_perf::perf::timestamp_us(),
            );
        }
        drop(first_render_startup);
        if std::mem::take(workspace_warmup_pending) {
            self.warmup_workspace_files();
        }
    }

    pub(crate) fn finalize_graceful_shutdown(&mut self) -> Result<(), String> {
        if self.conversation.is_active() {
            self.cancel_agent();
            self.conversation.clear_active();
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

    /// Whether the app runs an agent session. A Lua subcommand such as
    /// `smelt diff` runs without one: no session control, model catalog,
    /// context window, reload or `smelt status` entry.
    /// Tell the terminal the command that reopens this session.
    fn sync_program_resume(&mut self, resume: &mut crate::program_resume::ProgramResume) {
        let target = self
            .conversation
            .resume_argv()
            .map(|argv| (argv, self.conversation.session().cwd.clone()));
        resume.sync(target, |bytes| {
            matches!(self.platform.write_terminal_control(bytes), Ok(true))
        });
    }

    pub(crate) fn agent_session(&self) -> bool {
        self.standalone.is_none()
    }

    /// A Lua subcommand's view is its only UI, so its launch `ready`
    /// handlers must open a modal one. Without one, quit with an error that names `failure`,
    /// why Lua failed to launch, if it did.
    pub(crate) fn require_standalone_view(&mut self, failure: Option<&str>) {
        let Some(command) = &self.standalone else {
            return;
        };
        if self.pending_quit || self.ui.active_modal().is_some() {
            return;
        }
        let reason = failure.unwrap_or("no view opened");
        let message = format!("smelt {}: {reason}", command.name);
        self.pending_quit = true;
        self.quit_exit = Some(QuitExit {
            code: 1,
            message: Some(message),
        });
    }

    /// Once a Lua subcommand's view closes, quit: it was the only UI. The
    /// main loop checks before it waits for the next event, so the event
    /// that closed the view ends the run.
    pub(crate) fn quit_closed_standalone(&mut self) {
        if self.standalone_without_view() {
            self.pending_quit = true;
        }
    }

    /// Whether a Lua subcommand runs and no view of it shows: before its
    /// view opens, or after it closes.
    pub(crate) fn standalone_without_view(&self) -> bool {
        self.standalone.is_some() && self.ui.active_modal().is_none()
    }

    /// Exit status and message requested by `smelt.quit(opts)`, if any.
    pub fn quit_exit(&self) -> Option<&QuitExit> {
        self.quit_exit.as_ref()
    }

    /// The command that continues this session after the app quits, when
    /// `smelt.restart()` asked for one and no signal ended the app first.
    /// `argv[0]` names the program.
    pub fn restart_argv(&self) -> Option<Vec<String>> {
        (self.exit_kind == ExitKind::Restart)
            .then(|| self.conversation.restart_argv())
            .flatten()
    }

    fn terminate(&mut self) {
        self.exit_kind = ExitKind::Terminated;
        self.pending_quit = true;
    }

    pub async fn run(
        &mut self,
        http_client: engine::HttpClient,
        initial_message: Option<String>,
        program_resume: Option<crate::program_resume::ProgramResume>,
    ) {
        let mut program_resume = program_resume.filter(|_| self.agent_session());
        smelt_view::display_layout::restore_kitty_detection(self.core.recent.state_root());
        smelt_view::display_layout::set_kitty_graphics_setting(
            smelt_view::display_layout::KittyGraphics::from_setting(
                &self.core.config.settings.kitty_graphics,
            ),
        );
        smelt_view::display_layout::update_kitty_geometry();
        let platform_startup = smelt_perf::perf::begin("startup:platform");
        let (light, probe_input) = crate::theme::detect_background();
        // Install the background-aware baked theme before Lua loads so a
        // configured colorscheme remains authoritative for the first frame.
        let is_light = light.unwrap_or_else(|| self.appearance.base().is_light());
        self.appearance
            .set_base(crate::theme::default_baked_with_background(is_light));
        self.refresh_theme();

        // PlatformRuntime owns the terminal envelope and restores it on normal
        // shutdown, early return, or panic. Lua title effects are committed only
        // after the platform has claimed the terminal.
        self.platform.start(http_client);
        let agent_session = self.agent_session();
        if agent_session {
            if let Err(error) = self.core.session_control.initialize() {
                self.notify_warn(format!("session completion unavailable: {error}"));
            }
        }
        drop(platform_startup);

        let lua_launch_startup = smelt_perf::perf::begin("startup:lua_launch");
        self.finish_lua_launch(true);
        drop(lua_launch_startup);

        let mut pre_first_frame_startup = smelt_perf::perf::begin("startup:pre_first_frame");
        let mut first_frame_pending = true;
        if agent_session {
            self.list_claude_code_models();
        }

        if !self.session_is_empty() {
            if !self.conversation.has_live_session() {
                self.restore_screen();
            }
            if let Some(ref slug) = self.conversation.session().slug {
                self.set_task_label(slug.clone());
            }
            self.finish_transcript_turn();
            self.transcript_win_mut().follow_tail();
        }
        if agent_session {
            let startup_auth_error = self.core.config.active_model().and_then(|model| {
                smelt_core::credentials::auth_error(model, self.managed_models.catalog())
            });
            if let Some(message) = startup_auth_error {
                self.notify_operation_error_sticky(
                    NotificationOperation::ModelCredentials,
                    message,
                );
            }
            self.warn_if_api_base_normalized();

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

        let mut workspace_warmup_pending = true;

        let (mut term_events, mut term_replies) =
            match crate::term_input::TerminalInput::spawn(probe_input) {
                Ok(input) => input,
                Err(e) => {
                    self.notify_error(format!("terminal input: {e}"));
                    self.platform.claim_failed_terminal();
                    self.platform.shutdown();
                    return;
                }
            };
        self.platform.set_input_pause(term_events.pause_handle());
        // The kitty graphics answer arrives through `term_replies` while the
        // loop runs, so the first frame never waits for it.
        let mut kitty_probe = crate::term_input::KittyProbe::start(&term_replies, |bytes| {
            matches!(self.platform.write_terminal_control(bytes), Ok(true))
        });
        // Independent SIGWINCH listener: crossterm's Unix signal source intermittently
        // drops resize events (signal-hook-mio counter / mio readiness race), so we keep
        // our own tokio-native handler there. Both fire on resize; the duplicate just
        // hits an idempotent `compositor.resize` and one extra full repaint.
        #[cfg(unix)]
        let mut sigwinch =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())
                .expect("install SIGWINCH listener");

        // Workspace indexing and auto-reload watcher setup are kicked off
        // after the first frame so filesystem subscription and snapshot work
        // can never leave the alternate screen blank during startup.

        // Auto-submit initial message if provided (e.g. `agent "fix the bug"`).
        if let Some(msg) = initial_message {
            let trimmed = smelt_buffer::text::trim_whitespace(&msg);
            if let Some(cmd) = trimmed.strip_prefix('!') {
                if let Some(handle) = self.start_shell_escape(cmd) {
                    self.overlays.install_execution(handle);
                }
            } else if let Some(name) = smelt_core::commands::command_name(trimmed)
                .filter(|name| self.lua.has_command(name))
            {
                if self.lua.command_startup_ok(name) == Some(true) {
                    self.apply_lua_command(trimmed);
                } else {
                    self.notify_error(format!(
                        "\"{}\" has no effect as a startup argument",
                        trimmed
                    ));
                }
            } else {
                let sent_at_ms = engine::clock::unix_time_ms(self.core.clock.as_ref());
                let content = Content::text(msg.clone());
                let pending_mcp = self
                    .core
                    .mcp
                    .as_ref()
                    .filter(|manager| !manager.controller_status().is_ready())
                    .cloned();
                if let Some(manager) = pending_mcp {
                    self.prompt.queue_front(
                        QueueStage::Turn,
                        QueuedInput::request(msg, content, sent_at_ms),
                    );
                    let busy_token = self.busy_stack.push("connecting MCP tools".into());
                    let app_event_tx = self.platform.app_event_sender();
                    tokio::spawn(async move {
                        let readiness = manager
                            .wait_until_ready(smelt_core::mcp::STARTUP_DISCOVERY_WAIT)
                            .await;
                        let _ = app_event_tx.send(AppEvent::McpStartupReady {
                            busy_token,
                            readiness,
                        });
                    });
                } else {
                    let turn = self.begin_agent_turn(&msg, content, sent_at_ms);
                    self.conversation.set_active(turn);
                }
            }
        }

        let mut animating_last_tick = false;
        'main: loop {
            self.quit_closed_standalone();
            if self.pending_quit {
                self.discard_turn(TurnEnd::Cancelled);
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

            self.start_next_queued_input_if_idle();

            if !self.conversation.is_active() && self.overlays.has_deferred_dialog() {
                self.overlays.clear_deferred_dialogs();
            }
            if self.overlays.has_deferred_dialog()
                && !self.modal_blocks_agent()
                && self.conversation.is_active()
            {
                let idle = !self.typed_within_confirm_defer();
                while idle
                    && self.overlays.has_deferred_dialog()
                    && !self.modal_blocks_agent()
                    && self.conversation.is_active()
                {
                    let deferred = self
                        .overlays
                        .pop_deferred_dialog()
                        .expect("pending deferred dialog");
                    let ctrl = match deferred {
                        DeferredDialog::Confirm(req) => SessionControl::NeedsConfirm(req),
                    };
                    let end = self
                        .with_dispatched_turn(|app, turn| app.dispatch_control(ctrl, turn))
                        .expect("deferred dialog requires active turn");
                    match end {
                        SessionControl::Continue | SessionControl::NeedsConfirm(_) => {}
                        SessionControl::Done => {
                            self.discard_turn(TurnEnd::Complete);
                        }
                        SessionControl::Error { kind, retry_at_ms } => {
                            self.discard_turn(TurnEnd::Errored { kind, retry_at_ms });
                        }
                    }
                }
            }

            self.render_scheduled_after_startup_work(
                &mut workspace_warmup_pending,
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
                .min()
                .map(|deadline| deadline.saturating_duration_since(now));
            let next_notification_delay = self.notification_expiry_delay();
            let next_keymap_delay = self.pending_keymap_chord_expiry_delay();
            let next_runtime_sync_delay = self.runtime_sync_delay();
            let next_transcript_refresh_delay = self
                .conversation
                .next_transcript_refresh_at()
                .map(|deadline| deadline.saturating_duration_since(now));
            let next_second_delay = self.next_second_delay();
            let next_idle_delay = [
                next_timer_delay,
                next_notification_delay,
                next_keymap_delay,
                next_runtime_sync_delay,
                next_transcript_refresh_delay,
                next_second_delay,
            ]
            .into_iter()
            .flatten()
            .min();
            let window_change = async {
                #[cfg(unix)]
                {
                    sigwinch.recv().await
                }
                #[cfg(not(unix))]
                {
                    std::future::pending::<Option<()>>().await
                }
            };
            if let Some(interval) = animation_interval {
                self.request_animation_render(interval);
            } else if animating_last_tick {
                // The last animated frame is stale once animation stops
                // (a flash, a closed overlay); paint the settled state.
                self.request_urgent_render();
            }
            animating_last_tick = has_animation;
            self.schedule_lua_frame();
            let next_scheduled_frame_delay = self.scheduled_frame_delay();
            let persistence_wake = self.conversation.persistence_wake();
            if let Some(resume) = &mut program_resume {
                self.sync_program_resume(resume);
            }

            tokio::select! {
                biased;

                ev = term_events.recv() => {
                    // Input ends when the terminal is gone. A hangup may never
                    // signal us (SIGHUP ignored, as under nohup), so quit here.
                    let Some(ev) = ev else {
                        self.terminate();
                        continue 'main;
                    };
                    // Coalesce scroll: batch rapid wheel ticks into a single motion + one render.
                    // Disabled when an overlay is focused so wheel events route into it.
                    let coalesce_scroll = self.ui.focused_overlay().is_none();
                    let mut scroll_delta: isize = 0;
                    let mut scroll_row: u16 = 0;
                    let mut scroll_col: u16 = 0;
                    let absorb = |ev: event::Event,
                                      delta: &mut isize,
                                      row: &mut u16,
                                      col: &mut u16|
                     -> Option<event::Event> {
                        if !coalesce_scroll {
                            return Some(ev);
                        }
                        if let event::Event::Mouse(m) = &ev {
                            match m.kind {
                                event::MouseEventKind::ScrollUp => {
                                    *delta -= 3;
                                    *row = m.row;
                                    *col = m.column;
                                    return None;
                                }
                                event::MouseEventKind::ScrollDown => {
                                    *delta += 3;
                                    *row = m.row;
                                    *col = m.column;
                                    return None;
                                }
                                _ => {}
                            }
                        }
                        Some(ev)
                    };

                    let mut needs_frame = self.event_needs_frame(&ev);
                    let drain_started_at = self.core.clock.instant_now();
                    let mut drained_events = 1usize;
                    if let Some(ev) = absorb(
                        ev,
                        &mut scroll_delta,
                        &mut scroll_row,
                        &mut scroll_col,
                    ) {
                        if self.dispatch_terminal_event(ev) {
                            break 'main;
                        }
                    }

                    while drained_events < READY_QUEUE_DRAIN_MAX_ITEMS_PER_FRAME
                        && self
                            .core
                            .clock
                            .instant_now()
                            .saturating_duration_since(drain_started_at)
                            < READY_QUEUE_DRAIN_MAX_DURATION
                    {
                        let Ok(ev) = term_events.try_recv() else {
                            break;
                        };
                        drained_events = drained_events.saturating_add(1);
                        needs_frame |= self.event_needs_frame(&ev);
                        if let Some(ev) = absorb(
                            ev,
                            &mut scroll_delta,
                            &mut scroll_row,
                            &mut scroll_col,
                        ) {
                            if self.dispatch_batched_terminal_event(ev, &mut std::io::stdout()) {
                                break 'main;
                            }
                        }
                    }

                    if scroll_delta != 0 {
                        let _ = self.scroll_at_with_transcript_intent(scroll_col, scroll_row, scroll_delta, format!("coalesced_wheel:{scroll_delta}"));
                    }

                    if needs_frame {
                        self.dispatch_ui_window_events(false);
                        self.render_normal();
                    }
                }

                event = self.platform.receive() => {
                    self.handle_platform_event(event);
                }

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
                    self.request_continuation_render();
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
                    let sink = self.overlays.execution_sink();
                    match ev {
                        crate::commands::ExecEvent::Output(line) => {
                            if let Some(sink) = sink {
                                self.append_shell_output(&line, sink);
                            }
                        }
                        crate::commands::ExecEvent::Done {
                            output,
                            exit_code,
                            termination,
                        } => {
                            if let Some(sink) = sink {
                                self.finish_shell_output(output, exit_code, termination, sink);
                            }
                            self.overlays.finish_execution();
                        }
                    }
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
                    self.dismiss_expired_notification();
                    self.expire_pending_keymap_chord();
                    self.request_continuation_render();
                }

                reply = term_replies.recv(kitty_probe.pending()) => {
                    #[cfg(unix)]
                    {
                        use crate::term_input::TerminalReply;
                        match reply {
                            TerminalReply::KittyGraphics(supported) => {
                                smelt_view::display_layout::set_kitty_detected(supported);
                                kitty_probe.answered(supported, |bytes| {
                                    matches!(self.platform.write_terminal_control(bytes), Ok(true))
                                });
                            }
                            TerminalReply::CellPixels(pixels) => {
                                smelt_view::display_layout::set_kitty_cell_pixels(Some(pixels));
                            }
                        }
                        smelt_view::display_layout::remember_kitty_detection(
                            self.core.recent.state_root(),
                        );
                        self.request_urgent_render();
                    }
                    #[cfg(not(unix))]
                    let _ = reply;
                }

                Some(_) = window_change => {
                    // A font change resizes cells without changing the grid.
                    smelt_view::display_layout::update_kitty_geometry();
                    kitty_probe.resized(&term_replies, |bytes| {
                        matches!(self.platform.write_terminal_control(bytes), Ok(true))
                    });
                    if let Ok((w, h)) = terminal::size() {
                        if w != self.last_width || h != self.last_height {
                            self.handle_resize(w, h);
                        }
                        self.render_normal();
                    }
                }

                // Continue bounded background work only after every foreground
                // event source above had a chance to run.
                _ = std::future::ready(()), if drained_idle_work => {}
            }
        }

        // Only a quit forgets the session. A terminal that restarts after a
        // signal should still reopen it, and a restart reports it again.
        if let Some(resume) = program_resume
            .as_mut()
            .filter(|_| self.exit_kind == ExitKind::Quit)
        {
            resume.sync(None, |bytes| {
                matches!(self.platform.write_terminal_control(bytes), Ok(true))
            });
        }
        let persistence_error = self.finalize_graceful_shutdown().err();
        let session_id = self.conversation.session().id.clone();
        let archive_error = tokio::time::timeout(
            crate::persist::DEFAULT_PERSISTENCE_DEADLINE,
            self.core.agents.flush(&session_id),
        )
        .await
        .unwrap_or_else(|_| Err("agent archive flush deadline elapsed".into()))
        .err();
        let persistence_error = persistence_error.or(archive_error);
        self.core.engine.shutdown().await;

        // Stop the stdin reader before releasing terminal modes so no background
        // thread can keep consuming bytes after the TUI gives the terminal back.
        drop(term_events);

        // Release platform resources last so shutdown rendering stays in TUI mode.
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
        let thread = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(500));
        });

        let started = Instant::now();
        join_background_worker(thread);

        assert!(
            started.elapsed() < Duration::from_millis(250),
            "background worker shutdown exceeded its deadline"
        );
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
        let revision = app
            .tui
            .runtime_controller_status()
            .context_window
            .desired_revision;

        app.tui.apply_context_window_update(ContextWindowUpdate {
            revision,
            target,
            result: Err("model discovery unavailable".into()),
        });

        assert_eq!(app.tui.core.config.context_window, Some(32_768));
        assert_eq!(
            app.tui.runtime_controller_status().context_window,
            ControllerRevisionStatus {
                desired_revision: revision,
                observed_revision: revision,
                error: Some("model discovery unavailable".into()),
            }
        );
    }
}
