//! How the UI runs the user's config.

use super::{TuiApp, PROMPT_EDIT_BUF, PROMPT_WIN, TRANSCRIPT_WIN};
use crate::lua::LuaRuntime;
use smelt_control::Action;
use smelt_core::config::ResolvedSettings;
use smelt_core::lua::{BringUpKind, LuaBringUpError, LuaCandidate, LuaGeneration};
use smelt_core::part::Part;
use smelt_core::{Core, RuntimeState};
use smelt_harness::lifecycle::{
    commit_generation, install_config, Configured, CwdCause, CwdChange, Lifecycle, LuaTransition,
    ReloadScope,
};
use smelt_harness::managed_models::ManagedModels;
use smelt_view::display_layout::{set_kitty_graphics_setting, KittyGraphics};
use smelt_worktree::ProjectContext;
use std::path::PathBuf;

/// The UI state a candidate Lua generation declares into, staged while it
/// loads and swapped in at commit.
pub struct Staged {
    ui: smelt_edit::Ui,
    paint_registry: crate::lua::paint::PaintRegistry,
    placeholders: super::placeholders::Placeholders,
}

impl Part for TuiApp {
    type Runtime = LuaRuntime;

    fn parts(&self) -> (&Core, &smelt_core::lua::LuaController<LuaRuntime>) {
        (&self.core, &self.lua)
    }

    fn parts_mut(&mut self) -> (&mut Core, &mut smelt_core::lua::LuaController<LuaRuntime>) {
        (&mut self.core, &mut self.lua)
    }

    fn enter<R>(&mut self, body: impl FnOnce() -> R) -> R {
        crate::lua::scope_app(self, body)
    }

    fn flush_lua_callbacks(&mut self) {
        self.run_queued_lua();
    }

    fn queues_lua_work(&self) -> bool {
        self.ui.has_closed_handlers()
            || self.lua.shared().has_pending_callbacks()
            || self.lua.shared().has_pending_commands()
    }

    fn before_lua(&mut self) {
        self.deliver_window_events();
    }
}

impl Configured for TuiApp {
    type CwdOwner = ();
    type Staged = Staged;

    fn lifecycle(&self) -> &Lifecycle<()> {
        &self.lifecycle
    }

    fn lifecycle_mut(&mut self) -> &mut Lifecycle<()> {
        &mut self.lifecycle
    }

    fn is_safe_point(&self, _transition: &LuaTransition<()>) -> bool {
        self.ui.active_modal().is_none()
    }

    fn load(
        &mut self,
        candidate: LuaCandidate<LuaRuntime>,
    ) -> (Result<LuaGeneration<LuaRuntime>, LuaBringUpError>, Staged) {
        let committed = self.stage_candidate(candidate.runtime().shared());
        let loaded = self.enter(|| candidate.load());
        let mut staged = self.unstage_candidate(committed);
        if let Ok(generation) = &loaded {
            for callback in staged.ui.finish_lua_generation() {
                generation.remove_callback(callback);
            }
            staged.paint_registry.finish_lua_generation();
            staged.placeholders.retain_windows(&staged.ui);
        }
        (loaded, staged)
    }

    /// Every Lua callback retires with the generation, so a modal left open
    /// could never close. The safe point waits for modals; this closes any
    /// that a forced reload finds.
    fn before_retiring(&mut self, kind: BringUpKind) {
        if self.ui.active_modal().is_none() {
            return;
        }
        protocol::log::entry(
            protocol::log::Level::Error,
            "lua_bring_up_with_open_modal",
            &serde_json::json!({ "kind": kind.name() }),
        );
        while self.close_active_modal() {}
    }

    fn commit(&mut self, generation: LuaGeneration<LuaRuntime>, mut staged: Staged) {
        // The unload handlers can still change what the user picked for this
        // run after the candidate loaded.
        let picked = self.lua.shared().appearance().session();
        let theme = generation.shared().appearance().set_session(picked);
        if let Some(theme) = theme {
            staged.ui.set_theme(theme);
        }
        self.scroll.cancel();
        commit_generation(self, generation);
        self.show_staged(staged);
        self.offer_session_commands();
        self.command_catalog
            .activate(self.lua.command_names_handle());
        if let Some(prompt) = self.ui.buf_mut(PROMPT_EDIT_BUF) {
            prompt.invalidate_render_cache();
        }
        let shared = std::sync::Arc::clone(self.lua.shared());
        if let Err(error) = crate::lua::api::terminal::commit_staged_title(&shared) {
            self.notify_workspace_error_sticky(format!("terminal title: {error}"));
        }
    }

    fn install_runtime(
        &mut self,
        runtime: RuntimeState,
        _managed_models: ManagedModels,
        project: ProjectContext,
        _launch: bool,
    ) {
        install_config(self, runtime);
        self.core.activate_project(project);
    }

    fn settings_changed(&mut self, old: &ResolvedSettings) {
        let settings = self.core.config.settings.clone();
        if settings.vim != old.vim {
            for win in [PROMPT_WIN, TRANSCRIPT_WIN] {
                if let Some(win) = self.ui.win_mut(win) {
                    win.configure(|config| config.vim_enabled = settings.vim);
                }
            }
        }
        if settings.system_clipboard != old.system_clipboard {
            self.clipboard.use_terminal(settings.system_clipboard);
        }
        if old.show_prediction && !settings.show_prediction {
            self.clear_prompt_prediction();
        }
        let graphics = settings.kitty_graphics != old.kitty_graphics;
        if graphics {
            set_kitty_graphics_setting(KittyGraphics::from_setting(&settings.kitty_graphics));
        }
        if graphics
            || settings.math_rendering != old.math_rendering
            || settings.file_icons != old.file_icons
            || settings.file_icon_colors != old.file_icon_colors
        {
            self.sync_inline_options();
            self.sync_transcript_renderer_generation();
        }
    }

    fn runtime_installed(&mut self, _refresh: bool) {
        self.publish_status_signals();
        self.publish_diff_signals();
    }

    fn cwd_changed(&mut self, _cause: CwdCause) {
        let cwd = self.lifecycle.workspace.cwd_path().to_owned();
        self.prompt.input.set_cwd(cwd);
        self.sync_inline_options();
    }

    /// A reload that the user asked for is over once the session has the config
    /// too, which says so.
    fn announces_reload(&self, scope: ReloadScope) -> bool {
        scope == ReloadScope::Config || !self.session_is_here()
    }

    /// A Lua subcommand such as `smelt diff` is a one-off tool, so it never
    /// watches the config for edits.
    fn watches_config(&self) -> bool {
        self.shows_session()
    }

    /// Handlers may open overlays or query `Win:rect()`.
    fn before_ready(&mut self) {
        self.refresh_main_layout();
    }
}

impl TuiApp {
    /// Read the config again wherever it runs: in the session, and in this UI
    /// or the ones on the session's machine. A running turn delays the session,
    /// with `now` only until its next provider request. Returns whether the
    /// reload here is a new one.
    pub(crate) fn request_reload(&mut self, now: bool) -> bool {
        self.act_in_session("reload the session", Action::Reload { now });
        self.reload_here()
    }

    /// Reads the config of this UI again. A Lua subcommand never does.
    pub(super) fn reload_here(&mut self) -> bool {
        self.shows_session() && self.request_reload_of(LuaTransition::reload(ReloadScope::Full))
    }

    /// Works in the directory of the session, whose project may have a config
    /// of its own.
    pub(super) fn follow_cwd(&mut self, cwd: &str) {
        self.withdraw_cwd_change("the session moved on");
        if cwd == self.lifecycle.workspace.cwd() {
            return;
        }
        // The session tells about a directory that is gone.
        if let Ok(target) = self.resolve_cwd(PathBuf::from(cwd)) {
            self.request_transition(LuaTransition::cwd(CwdChange {
                target,
                cause: CwdCause::Restore,
                owner: (),
            }));
        }
    }

    /// Settings from the user's own config, loaded as a launch loads it but
    /// into a UI without a terminal or a session. Fails with the config's
    /// first load error.
    pub fn user_settings(
        lua: smelt_core::lua::LuaRuntime,
        env: std::sync::Arc<smelt_core::env::RuntimeEnv>,
    ) -> Result<ResolvedSettings, String> {
        let startup = smelt_harness::startup::resolve(
            &Default::default(),
            lua.to_config(),
            &lua.mode_names(),
        )?;
        let mut app = Self::new(
            startup.runtime,
            startup.overrides,
            LuaRuntime::from_core(lua),
            std::sync::Arc::new(protocol::clock::RealClock),
            env,
            super::TuiAppOptions::default(),
        );
        app.load_user_settings()
    }

    /// The generation whose Lua code runs against the TUI: a candidate while
    /// it loads, otherwise the committed one. Host operations that drop
    /// displaced callbacks or queue follow-up work act on this generation, so
    /// a candidate never mutates the committed one.
    pub(crate) fn lua_owner(&self) -> &std::sync::Arc<crate::lua::LuaShared> {
        self.loading_lua.as_ref().unwrap_or(self.lua.shared())
    }

    /// Drop Lua callbacks the UI no longer holds from the generation that
    /// registered them: the loading candidate, or else the committed one.
    pub(crate) fn release_lua_callbacks(&self, ids: impl IntoIterator<Item = u64>) {
        let owner = self.lua_owner();
        for id in ids {
            owner.remove_callback(id);
        }
    }

    /// Whether a candidate generation is loading against staged TUI state.
    pub(crate) fn lua_candidate_loading(&self) -> bool {
        self.loading_lua.is_some()
    }

    /// Stage the TUI state a candidate declares into, so its module bodies
    /// can declare buffers, windows, overlays, paint slots, callbacks and
    /// theme without any change showing before the Lua transaction commits.
    /// The staged state keeps every resource and the whole view, but nothing
    /// the committed generation declared stays in effect: the theme starts
    /// from the default under the session's appearance, host windows from
    /// their own configuration, and placeholders, scroll links and source
    /// marks from none.
    fn stage_candidate(&mut self, candidate: &std::sync::Arc<crate::lua::LuaShared>) -> Staged {
        let mut candidate_ui = self.ui.begin_lua_generation();
        candidate.bind_window_lifetimes(&mut candidate_ui);
        let candidate_paint_registry = self.paint_registry.begin_lua_generation();
        let candidate_placeholders = self
            .prompt
            .placeholders
            .begin_lua_generation(&mut candidate_ui);
        candidate_ui.set_theme(candidate.appearance().current());
        self.loading_lua = Some(std::sync::Arc::clone(candidate));
        Staged {
            ui: std::mem::replace(&mut self.ui, candidate_ui),
            paint_registry: std::mem::replace(&mut self.paint_registry, candidate_paint_registry),
            placeholders: std::mem::replace(&mut self.prompt.placeholders, candidate_placeholders),
        }
    }

    /// Restore the committed TUI state after candidate evaluation and return
    /// the isolated candidate state for either commit or discard.
    fn unstage_candidate(&mut self, committed: Staged) -> Staged {
        self.loading_lua = None;
        let candidate = Staged {
            ui: std::mem::replace(&mut self.ui, committed.ui),
            paint_registry: std::mem::replace(&mut self.paint_registry, committed.paint_registry),
            placeholders: std::mem::replace(&mut self.prompt.placeholders, committed.placeholders),
        };
        self.sync_prompt_placeholder_display();
        candidate
    }

    fn show_staged(&mut self, mut candidate: Staged) {
        candidate.ui.adopt_host_callbacks(&mut self.ui);
        self.ui = candidate.ui;
        self.cancel_search_preview();
        self.paint_registry = candidate.paint_registry;
        self.prompt.placeholders = candidate.placeholders;
        if self
            .hovered_leaf
            .is_some_and(|leaf| self.ui.win(leaf).is_none())
        {
            self.hovered_leaf = None;
        }
        self.apply_theme_change();
        self.sync_prompt_placeholder_display();
    }
}
