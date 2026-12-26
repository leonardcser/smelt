pub(crate) mod appearance;
pub(crate) mod config;
pub(crate) mod content_keys;
pub(crate) mod dialog;
pub(crate) mod document;
pub(crate) mod editor_windows;
pub(crate) mod events;
mod exit;
pub mod handoff;
#[cfg(test)]
mod harness_tests;
pub(crate) mod lua_bridge;
mod lua_prompt;
pub(crate) mod mouse;
pub(crate) mod overlay_runtime;
pub(crate) mod pane_focus;
mod placeholders;
pub(crate) mod program_windows;
pub(crate) mod prompt_runtime;
pub(crate) mod render_loop;
pub(crate) mod reveal;
mod role;
mod run;
pub(crate) mod scope_actions;
mod screen;
pub(crate) mod scroll;
pub(crate) mod search;
pub(crate) mod session_preview;
mod signals;
pub(crate) mod stream_reveal;
#[cfg(any(test, feature = "harness"))]
pub mod test_harness;
pub(crate) mod transcript;
pub(crate) mod transcript_pane;
pub(crate) mod transcript_scroll;
pub(crate) mod transcript_seek;
pub(crate) mod viewer;
pub(crate) mod well_known;

use crate::input::{History, PromptCut, PromptState};
use role::Role;
pub use run::RunOptions;
pub use screen::ScreenOptions;
use smelt_core::lua::{LuaController, LuaGeneration};
use smelt_core::part::Part;
pub(crate) use smelt_core::signals::{NoticeInvalidation, NotificationOperation};
use smelt_harness::lifecycle::exit::Program;
use smelt_harness::lifecycle::{AutoReload, Lifecycle, WatchPaths, Workspace};
pub(crate) use smelt_kernel::queue::QueueStage;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
pub use viewer::{Opening, SessionFlags, Viewer};

pub(crate) const READY_QUEUE_DRAIN_MAX_ITEMS: usize = 64;
const READY_QUEUE_DRAIN_MAX_DURATION: Duration = Duration::from_millis(8);

#[derive(Default)]
pub struct TuiAppOptions {
    pub events: Option<(UnboundedSender<AppEvent>, UnboundedReceiver<AppEvent>)>,
    /// Remembered startup selections applied after generation-zero Lua has
    /// declared the final model and mode catalogs.
    pub startup_selections: smelt_core::RuntimeSelections,
    /// The session to show. A Lua subcommand has none.
    pub viewer: Option<Viewer>,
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
    dialog: Option<smelt_edit::ContainerId>,
    dialog_buffers: Vec<(smelt_edit::BufId, u64)>,
}

/// The UI: it draws, and takes what the user does. The session it shows runs in
/// another process, which sends its state and does what the user asks for.
pub struct TuiApp {
    pub(crate) core: smelt_core::Core,
    pub(crate) lua: LuaController<crate::lua::LuaRuntime>,
    /// The candidate generation while it loads against staged TUI state.
    loading_lua: Option<Arc<crate::lua::LuaShared>>,
    pub(crate) lifecycle: Lifecycle<()>,
    command_catalog: Arc<smelt_core::commands::CommandCatalog>,
    pub(crate) transcript: transcript_pane::TranscriptPane,
    pub(crate) clipboard: smelt_buffer::Clipboard,
    pub(crate) prompt: crate::app::prompt_runtime::PromptRuntime,
    pub(crate) overlays: crate::app::overlay_runtime::OverlayRuntime,
    /// What a command shown to the user, or a new process, runs.
    program: Program,
    /// The requested exit, once there is one.
    exit: Option<exit::Exit>,
    pub(crate) role: Role,
    pub(crate) paint_registry: crate::lua::paint::PaintRegistry,
    pub(crate) paint_timeline: crate::lua::paint::PaintTimeline,
    scroll: scroll::ScrollState,
    /// Leaf under the pointer while hover events are subscribed.
    pub(crate) hovered_leaf: Option<smelt_edit::WinId>,
    /// A mouse button held down on a program.
    program_press: Option<program_windows::ProgramPress>,
    /// Resolved viewport rectangles read by mouse hit-testing and scroll estimation.
    pub(crate) layout: crate::content::layout::LayoutState,
    /// Inputs that produced the retained root layout tree.
    pub(crate) main_layout_inputs: Option<MainLayoutInputs>,
    events: UnboundedReceiver<AppEvent>,
    event_sender: UnboundedSender<AppEvent>,
    screen: screen::Screen,
    session_preview: crate::app::session_preview::SessionPreviewRuntime,
    pub(crate) frame_scheduler: crate::app::render_loop::FrameScheduler,
    /// The last composed frame, presented again while only present-time
    /// effects change.
    composed: Option<smelt_edit::ComposedFrame>,
    /// Paces the text that the transcript gains.
    reveal: stream_reveal::StreamReveal<smelt_transcript::transcript_model::BlockId>,
    pub(crate) plugin_streams: Vec<crate::lua::api::transcript::WeakTranscriptStream>,
    pub(crate) last_width: u16,
    pub(crate) last_height: u16,
    pub(crate) app_focus: AppFocus,
    pub(crate) ui: smelt_edit::Ui,
    /// Timers + chord state observed and updated by event dispatch.
    pub(crate) timers: Timers,
}

#[derive(Debug)]
pub enum AppEvent {
    SessionPreviewRead(crate::app::session_preview::SessionPreviewRead),
    /// The program of a window did something.
    Program {
        win: smelt_edit::WinId,
        event: smelt_pty::Event,
    },
    /// A signal asks the app to end.
    Terminate,
    TerminalClosed,
    #[cfg(unix)]
    TerminalResized,
}

pub(crate) use well_known::{PROMPT_EDIT_BUF, TRANSCRIPT_DOCUMENT};
pub use well_known::{PROMPT_WIN, TRANSCRIPT_WIN};

/// Which pane currently holds focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppFocus {
    Prompt,
    Content,
}

impl AppFocus {
    /// The window that shows this pane.
    pub(crate) fn win(self) -> smelt_edit::WinId {
        match self {
            Self::Prompt => PROMPT_WIN,
            Self::Content => TRANSCRIPT_WIN,
        }
    }
}

pub(crate) enum EventOutcome {
    Noop,
    Quit,
    CancelAgent,
    Submit {
        text: smelt_edit::AttachedText,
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
    pub(crate) vim_mode_at_start: Option<smelt_edit::VimMode>,
    pub(crate) policy: PendingChordPolicy,
    /// The program that gets the keys if they complete no binding.
    pub(crate) program: Option<smelt_edit::WinId>,
}

impl PendingChord {
    pub(crate) fn tokens(&self) -> Vec<String> {
        let tokens = self.keys.iter().copied();
        tokens.filter_map(crate::keymap::chord_string).collect()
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

impl TuiApp {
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

    /// Puts `text` into the prompt, above the draft.
    pub(super) fn put_back(&mut self, text: smelt_edit::AttachedText) {
        let cpos = text.text().len();
        let mut pctx = crate::input::prompt_ctx_mut(&mut self.ui);
        self.prompt.input.restore_attached(&mut pctx, text, cpos);
        let _ = self.queue_prompt_text_changed_if_dirty();
    }

    /// Forgets the prediction of what the user sends next.
    pub(crate) fn clear_prompt_prediction(&mut self) {
        self.clear_placeholder(PROMPT_WIN);
    }

    pub fn new(
        config: smelt_core::RuntimeState,
        startup_overrides: smelt_core::StartupOverrides,
        lua: crate::lua::LuaRuntime,
        clock: Arc<dyn protocol::clock::Clock>,
        env: Arc<smelt_core::env::RuntimeEnv>,
        options: TuiAppOptions,
    ) -> Self {
        lua.core_shared().set_clock(Arc::clone(&clock));
        let TuiAppOptions {
            events,
            startup_selections,
            viewer,
        } = options;
        let role = match viewer {
            Some(viewer) => Role::Viewer(Box::new(viewer)),
            None => {
                let command = lua.core_shared().cli_command.lock();
                let command = command.unwrap_or_else(|e| e.into_inner()).clone();
                Role::Command(command.unwrap_or_default())
            }
        };
        let command_catalog = Arc::new(smelt_core::commands::CommandCatalog::new(
            lua.command_names_handle(),
        ));
        let input = PromptState::new_for_runtime(env.cwd(), env.runtime_dir().to_path_buf());
        let vim_enabled = config.settings.vim;
        let cwd = env.cwd().to_string_lossy().into_owned();
        let workspace = Workspace::new(cwd.clone());
        let project = smelt_worktree::project_context(
            workspace.cwd_path(),
            Some(std::path::Path::new(&config.settings.worktree_root)),
        );
        let (term_w, term_h) = smelt_term::size().unwrap_or((80, 24));
        let mut clipboard = smelt_buffer::Clipboard::internal();
        clipboard.use_terminal(config.settings.system_clipboard);
        let placeholders = placeholders::Placeholders::default();
        let prompt_placeholder_display = placeholders.prompt_display();
        let ui = {
            let mut ui = smelt_edit::Ui::new();
            lua.shared().bind_window_lifetimes(&mut ui);
            let ui_clock = Arc::clone(&clock);
            ui.set_clock(Arc::new(move || ui_clock.instant_now()));
            ui.set_terminal_size(term_w, term_h);
            ui.set_theme(lua.shared().appearance().current());
            let input_display_buf = ui
                .buf_create_with_id(
                    crate::app::PROMPT_EDIT_BUF,
                    smelt_edit::BufCreateOpts::default(),
                )
                .expect("PROMPT_EDIT_BUF slot is free");
            let parser: std::sync::Arc<dyn smelt_edit::BufferParser> = std::sync::Arc::new(
                smelt_view::prompt_parser::PromptBufferParser::with_placeholder(
                    prompt_placeholder_display.clone(),
                    Arc::clone(&command_catalog),
                ),
            );
            if let Some(b) = ui.buf_mut(input_display_buf) {
                b.set_parser(parser);
                b.hold_attachments();
            }
            let transcript_display_buf = ui.buf_create(smelt_edit::BufCreateOpts::default());
            let transcript_copier: std::sync::Arc<dyn smelt_edit::BufferCopy> =
                std::sync::Arc::new(smelt_view::transcript_buf::TranscriptCopier);
            if let Some(b) = ui.buf_mut(transcript_display_buf) {
                b.readonly = true;
                b.set_copier(transcript_copier);
            }
            assert!(ui.win_open_split_at(
                crate::app::TRANSCRIPT_WIN,
                transcript_display_buf,
                smelt_edit::WindowConfig {
                    gutters: smelt_edit::Gutters {
                        pad_left: 0,
                        pad_right: 0,
                        scrollbar: true,
                    },
                    // Transcript blocks (code, diff) stamp `SourceLine` per row;
                    // `LineNumberGutter` is strict - text/markdown rows leave no
                    // stamp and contribute no gutter width.
                    gutter: Some(std::sync::Arc::new(
                        smelt_edit::gutter::LineNumberGutter::new(),
                    )),
                    surface: smelt_edit::WindowSurface::readonly_text(),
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
                smelt_edit::WindowConfig {
                    gutters: smelt_edit::Gutters {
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
                ui.set_layout(smelt_edit::LayoutTree::vbox(Vec::new()));
            }
            ui
        };

        let inline_options = smelt_transcript::content::highlight::InlineOptions {
            file_icons: smelt_transcript::content::file_icons::FileIconOptions::new(
                config.settings.file_icons,
                config.settings.file_icon_colors,
                ui.theme().is_light(),
                Some(std::path::PathBuf::from(&cwd)),
            ),
            math_graphics: config.settings.math_rendering == "graphics",
        };
        let mut transcript = transcript_pane::TranscriptPane::default();
        transcript.set_inline_options(inline_options);

        let started_at = clock.instant_now();
        let auto_reload = config.settings.auto_reload && role.shows_session();
        let prompt_history = History::load(smelt_store::Store::new(env.state_dir()));
        let options = smelt_core::CoreOptions::new(lua.core_shared(), startup_overrides, project);
        let mut core = smelt_core::Core::new(config, clock, env, options);
        if role.shows_session() {
            core.signals.show_session_elsewhere();
        }
        let (event_sender, events) = events.unwrap_or_else(tokio::sync::mpsc::unbounded_channel);
        let lua = LuaController::new(LuaGeneration::early(lua, Some(std::path::Path::new(&cwd))));
        let watched = WatchPaths::from_manifest(
            lua.manifest.roots.clone(),
            lua.manifest.target_cwd.as_deref(),
        );
        let lifecycle = Lifecycle::new(
            workspace,
            AutoReload::new(auto_reload, watched),
            startup_selections,
        );
        Self {
            core,
            lua,
            loading_lua: None,
            lifecycle,
            command_catalog,
            transcript,
            clipboard,
            prompt: crate::app::prompt_runtime::PromptRuntime::new(
                prompt_history,
                input,
                placeholders,
            ),
            overlays: crate::app::overlay_runtime::OverlayRuntime::default(),
            program: Program::resolve(),
            exit: None,
            role,
            paint_registry: crate::lua::paint::PaintRegistry::default(),
            paint_timeline: crate::lua::paint::PaintTimeline::default(),
            scroll: scroll::ScrollState::default(),
            hovered_leaf: None,
            program_press: None,
            layout: crate::content::layout::LayoutState::default(),
            main_layout_inputs: None,
            events,
            event_sender,
            screen: Default::default(),
            session_preview: crate::app::session_preview::SessionPreviewRuntime::default(),
            frame_scheduler: crate::app::render_loop::FrameScheduler::default(),
            composed: None,
            reveal: Default::default(),
            plugin_streams: Vec::new(),
            last_width: term_w,
            last_height: term_h,
            app_focus: AppFocus::Prompt,
            ui,
            timers: Timers {
                last_prompt_clear: None,
                last_keypress: None,
                dialog_key_guard: None,
                last_input: started_at,
                pending_transcript_fold_chord: None,
                pending_chord: None,
            },
        }
    }

    pub(crate) fn expire_pending_keymap_chord(&mut self) {
        let now = self.core.clock.instant_now();
        let expired = self.timers.pending_chord.take_if(|pending| {
            let expires_at = pending.policy.expires_at();
            expires_at.is_some_and(|expires_at| expires_at <= now)
        });
        if let Some(pending) = expired {
            self.release_chord(pending);
        }
    }

    fn pending_keymap_chord_expiry_delay(&self) -> Option<Duration> {
        let expires_at = self.timers.pending_chord.as_ref()?.policy.expires_at()?;
        Some(expires_at.saturating_duration_since(self.core.clock.instant_now()))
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

    pub(crate) fn sync_prompt_placeholder_display(&mut self) {
        if self.prompt.placeholders.sync_prompt_display() {
            if let Some(buf) = self.ui.buf_mut(crate::app::PROMPT_EDIT_BUF) {
                buf.invalidate_render_cache();
            }
        }
    }

    /// Returns the current placeholder text on `win`, if any.
    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn placeholder_text(&mut self, win: smelt_edit::WinId) -> Option<String> {
        if let Some(text) = self.prompt.placeholders.text(win) {
            return Some(text.to_string());
        }
        let buf = self.ui.win_buf_mut(win)?;
        crate::content::prompt_buf::placeholder_text(buf)
    }

    /// Set the placeholder text on `win`. Empty text clears any prior placeholder.
    pub(crate) fn set_placeholder(&mut self, win: smelt_edit::WinId, text: String) {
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
    pub fn clear_placeholder(&mut self, win: smelt_edit::WinId) {
        self.prompt.placeholders.clear(win);
        if win == crate::app::PROMPT_WIN {
            self.sync_prompt_placeholder_display();
        }
        if let Some(buf) = self.ui.win_buf_mut(win) {
            crate::content::prompt_buf::set_placeholder_extmark(buf, None);
        }
    }

    pub(crate) fn transcript_win(&self) -> &smelt_edit::Window {
        self.ui.win(TRANSCRIPT_WIN).expect("transcript window")
    }

    pub(crate) fn transcript_win_mut(&mut self) -> &mut smelt_edit::Window {
        self.ui.win_mut(TRANSCRIPT_WIN).expect("transcript window")
    }

    pub(crate) fn prompt_buf(&self) -> &smelt_edit::Buffer {
        self.ui
            .buf(crate::app::PROMPT_EDIT_BUF)
            .expect("prompt edit buffer")
    }

    pub(crate) fn prompt_win(&self) -> &smelt_edit::Window {
        self.ui.win(crate::app::PROMPT_WIN).expect("prompt window")
    }

    pub(crate) fn prompt_win_mut(&mut self) -> &mut smelt_edit::Window {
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
        let win = smelt_edit::WinId(raw_id);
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
        let paint_id = smelt_edit::layout::PaintId(raw_id);
        if self.paint_registry.contains(paint_id) {
            return Some(crate::lua::paint::LeafKind::Paint(paint_id));
        }
        None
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
            let mut lua_invoke = |handle, win, payload: &smelt_edit::Payload| {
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
}
