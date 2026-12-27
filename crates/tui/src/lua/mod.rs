//! Lua bindings. Wraps the `api::*` surface so users can script smelt
//! from `~/.config/smelt/init.lua`.

#![allow(clippy::arc_with_non_send_sync)]

pub(crate) mod api;
pub(crate) use api::vim::LuaVimMode;
pub mod app_ref;
pub(crate) mod keymaps;
pub(crate) mod paint;
pub(crate) mod parse;
mod tasks;
pub(crate) mod ui_ops;

pub(crate) use app_ref::{scope_app, try_with_app, with_app};

pub(crate) use smelt_core::lua::LuaHandle;

use mlua::prelude::*;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Stash a Lua callable in `shared.callbacks` under a fresh u64 id.
/// Used by every `smelt.win.*` binding that takes a callback.
pub(crate) fn register_callback_handle(
    shared: &Arc<LuaShared>,
    lua: &Lua,
    func: mlua::Function,
) -> mlua::Result<u64> {
    let handle = smelt_core::lua::LuaHandle::from_func(lua, func)?;
    let id = shared
        .services
        .next_callback_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut cbs) = shared.callbacks.lock() {
        cbs.insert(id, handle);
    }
    Ok(id)
}

/// Drop the Lua handle displaced by a `win_set_keymap` / `win_clear_*` call, if any.
pub(crate) fn drop_displaced_lua_handle(
    app: &mut crate::app::TuiApp,
    displaced: Option<smelt_edit::Callback>,
) {
    if let Some(smelt_edit::Callback::Lua(smelt_edit::LuaHandle(old))) = displaced {
        app.release_lua_callbacks([old]);
    }
}

/// Callback invocation queued while `&mut Ui` is held.
/// Drained by `TuiApp` after the UI call returns, with the frontend host in scope.
pub(crate) struct PendingInvocation {
    pub(crate) handle: smelt_edit::LuaHandle,
    pub(crate) win: smelt_edit::WinId,
    pub(crate) payload: smelt_edit::Payload,
}

struct TranscriptViewWatcher {
    id: u64,
    callback: LuaHandle,
    last_view_revision: Option<u64>,
}

#[derive(Default)]
pub(crate) struct TranscriptViewWatchers {
    next_id: std::sync::atomic::AtomicU64,
    entries: Mutex<Vec<TranscriptViewWatcher>>,
}

impl TranscriptViewWatchers {
    pub(crate) fn register(&self, lua: &Lua, callback: mlua::Function) -> LuaResult<u64> {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let callback = LuaHandle::from_func(lua, callback)?;
        self.entries
            .lock()
            .map_err(|_| mlua::Error::external("transcript view watcher registry poisoned"))?
            .push(TranscriptViewWatcher {
                id,
                callback,
                last_view_revision: None,
            });
        Ok(id)
    }

    pub(crate) fn remove(&self, id: u64) -> bool {
        let Ok(mut entries) = self.entries.lock() else {
            return false;
        };
        let before = entries.len();
        entries.retain(|entry| entry.id != id);
        entries.len() != before
    }

    pub(crate) fn pending_callbacks(&self, lua: &Lua, view_revision: u64) -> Vec<mlua::Function> {
        let Ok(mut entries) = self.entries.lock() else {
            return Vec::new();
        };
        entries
            .iter_mut()
            .filter(|entry| entry.last_view_revision != Some(view_revision))
            .filter_map(|entry| {
                let callback = lua
                    .registry_value::<mlua::Function>(&entry.callback.key)
                    .ok()?;
                entry.last_view_revision = Some(view_revision);
                Some(callback)
            })
            .collect()
    }
}

pub(crate) use smelt_core::lua::{LuaWorkGuard, LUA_WORK_BATCH};

/// The callback that renders a window.
pub(crate) struct WinRenderer {
    pub(crate) handle: LuaHandle,
    pub(crate) dirty: bool,
    /// Content width and window bounds used by the last render. A popup
    /// can switch sides of its input without changing size.
    pub(crate) rendered_geometry: Option<[u16; 5]>,
}

/// TUI-specific state shared by Lua callbacks and the app loop.
pub(crate) struct LuaShared {
    pub(crate) core: Arc<smelt_core::lua::LuaShared>,
    pub(crate) pending_invocations: Mutex<std::collections::VecDeque<PendingInvocation>>,
    pending_commands: Mutex<std::collections::VecDeque<DeferredCommand>>,
    layout_refresh_pending: AtomicBool,
    pending_focus: Mutex<Option<smelt_edit::WinId>>,
    pub(crate) transcript_view_watchers: Arc<TranscriptViewWatchers>,
    keymaps: Mutex<crate::keymap::Keymaps>,
    /// Retained render callbacks of windows. A callback runs after
    /// registration, explicit invalidation, or a resolved size change; its
    /// backing buffer remains authoritative between runs.
    win_renderers: Mutex<HashMap<smelt_edit::WinId, WinRenderer>>,
    /// Transcript block roles bound to each vim block-motion key (`[u`, `]u`).
    transcript_block_kinds: Mutex<HashMap<char, Vec<&'static str>>>,
    /// Rows at the top of the transcript viewport that overlays cover; block
    /// jumps and reveals keep their target below them.
    transcript_top_inset: AtomicU64,
    /// Last terminal title declaration made while this generation was a
    /// candidate. `Some(None)` means clear the title at commit.
    pub(crate) staged_terminal_title: Mutex<Option<Option<String>>>,
    appearance: Mutex<crate::app::appearance::Appearance>,
}

impl Default for LuaShared {
    fn default() -> Self {
        Self::with_core(Arc::new(smelt_core::lua::LuaShared::default()))
    }
}

impl std::ops::Deref for LuaShared {
    type Target = smelt_core::lua::LuaShared;
    fn deref(&self) -> &Self::Target {
        &self.core
    }
}

use smelt_core::lua::MAX_PENDING_LUA_COMMANDS;

/// Work a Lua callback schedules for the app once it returns.
pub(crate) enum DeferredCommand {
    Run(smelt_core::lua::Invocation),
    Ex(String),
    /// Submit the prompt as Enter (`Turn`) or steer (`Request`) does, after
    /// replacing its text when given.
    SubmitPrompt {
        text: Option<String>,
        stage: crate::app::QueueStage,
    },
}

impl LuaShared {
    fn with_core(core: Arc<smelt_core::lua::LuaShared>) -> Self {
        Self {
            core,
            pending_invocations: Mutex::new(std::collections::VecDeque::new()),
            pending_commands: Mutex::new(std::collections::VecDeque::new()),
            layout_refresh_pending: AtomicBool::new(false),
            pending_focus: Mutex::new(None),
            transcript_view_watchers: Arc::new(TranscriptViewWatchers::default()),
            keymaps: Mutex::default(),
            win_renderers: Mutex::default(),
            transcript_block_kinds: Mutex::default(),
            transcript_top_inset: AtomicU64::new(0),
            staged_terminal_title: Mutex::new(None),
            appearance: Mutex::default(),
        }
    }

    pub(crate) fn keymaps(&self) -> MutexGuard<'_, crate::keymap::Keymaps> {
        lock(&self.keymaps)
    }

    pub(crate) fn win_renderers(&self) -> MutexGuard<'_, HashMap<smelt_edit::WinId, WinRenderer>> {
        lock(&self.win_renderers)
    }

    /// Marks the renderer of window `win` dirty and requests the frame that
    /// repaints it. Returns `false` when the window has no renderer.
    pub(crate) fn invalidate_win_renderer(&self, win: smelt_edit::WinId) -> bool {
        let mut renderers = self.win_renderers();
        let Some(renderer) = renderers.get_mut(&win) else {
            return false;
        };
        renderer.dirty = true;
        self.request_frame();
        true
    }

    /// Marks every renderer dirty and requests the frame that repaints them.
    pub(crate) fn invalidate_win_renderers(&self) {
        for renderer in self.win_renderers().values_mut() {
            renderer.dirty = true;
        }
        self.request_frame();
    }

    /// Bind the block-motion key `kind` to transcript blocks of `roles`; none
    /// removes the binding.
    pub(crate) fn set_transcript_block_kind(&self, kind: char, roles: Vec<&'static str>) {
        let mut kinds = lock(&self.transcript_block_kinds);
        if roles.is_empty() {
            kinds.remove(&kind);
        } else {
            kinds.insert(kind, roles);
        }
    }

    /// Transcript block roles bound to the block-motion key `kind`.
    pub(crate) fn transcript_block_roles(&self, kind: char) -> Option<Vec<&'static str>> {
        lock(&self.transcript_block_kinds).get(&kind).cloned()
    }

    pub(crate) fn set_transcript_top_inset(&self, rows: u64) {
        self.transcript_top_inset.store(rows, Ordering::Release);
    }

    /// Rows at the top of the transcript viewport that overlays cover.
    pub(crate) fn transcript_top_inset(&self) -> u64 {
        self.transcript_top_inset.load(Ordering::Acquire)
    }

    pub(crate) fn bind_window_lifetimes(self: &Arc<Self>, ui: &mut smelt_edit::Ui) {
        let owner = Arc::downgrade(self);
        ui.on_window_removed(move |win| {
            if let Some(shared) = owner.upgrade() {
                shared.win_renderers().remove(&win);
            }
        });
    }

    pub(crate) fn appearance(
        &self,
    ) -> std::sync::MutexGuard<'_, crate::app::appearance::Appearance> {
        self.appearance.lock().unwrap()
    }

    pub(crate) fn queue_command(&self, command: smelt_core::lua::Invocation) -> Result<(), String> {
        self.queue_deferred(DeferredCommand::Run(command))
    }

    pub(crate) fn queue_prompt_submit(
        &self,
        text: Option<String>,
        stage: crate::app::QueueStage,
    ) -> Result<(), String> {
        self.queue_deferred(DeferredCommand::SubmitPrompt { text, stage })
    }

    fn queue_deferred(&self, command: DeferredCommand) -> Result<(), String> {
        let mut commands = self
            .pending_commands
            .lock()
            .map_err(|_| "deferred Lua command queue is unavailable".to_string())?;
        if commands.len() >= MAX_PENDING_LUA_COMMANDS {
            return Err(format!(
                "deferred Lua command queue is full ({MAX_PENDING_LUA_COMMANDS})"
            ));
        }
        commands.push_back(command);
        Ok(())
    }

    pub(crate) fn pop_command(&self) -> Option<DeferredCommand> {
        self.pending_commands.lock().ok()?.pop_front()
    }

    pub(crate) fn has_pending_commands(&self) -> bool {
        self.pending_commands
            .lock()
            .is_ok_and(|commands| !commands.is_empty())
    }

    pub(crate) fn has_pending_callbacks(&self) -> bool {
        self.pending_invocations
            .lock()
            .is_ok_and(|callbacks| !callbacks.is_empty())
    }

    pub(crate) fn begin_work(self: &Arc<Self>) -> LuaWorkGuard {
        self.core.begin_work()
    }

    pub(crate) fn request_layout_refresh(&self) {
        self.layout_refresh_pending.store(true, Ordering::Release);
    }

    pub(crate) fn take_layout_refresh(&self) -> bool {
        self.layout_refresh_pending.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn layout_refresh_pending(&self) -> bool {
        self.layout_refresh_pending.load(Ordering::Acquire)
    }

    pub(crate) fn request_focus_after_layout(&self, win: smelt_edit::WinId) {
        if let Ok(mut pending) = self.pending_focus.lock() {
            *pending = Some(win);
        }
    }

    pub(crate) fn take_focus_after_layout(&self) -> Option<smelt_edit::WinId> {
        self.pending_focus.lock().ok()?.take()
    }
}

/// VM-facing TUI runtime handle used while the owning app is mutably lent to Lua.
pub struct LuaExecution {
    core: smelt_core::lua::runtime::LuaExecution,
    shared: Arc<LuaShared>,
}

impl std::ops::Deref for LuaExecution {
    type Target = smelt_core::lua::runtime::LuaExecution;

    fn deref(&self) -> &Self::Target {
        &self.core
    }
}

impl LuaExecution {
    pub(super) fn shared(&self) -> &LuaShared {
        &self.shared
    }

    pub(crate) fn defer_dialog(&self) -> bool {
        let result = (|| {
            let smelt: mlua::Table = self.core.lua.globals().get("smelt")?;
            let dialog: mlua::Table = smelt.get("dialog")?;
            dialog.get::<mlua::Function>("defer")?.call::<bool>(())
        })();
        result.unwrap_or_else(|error| {
            // A broken preference must not strand a pending decision. The
            // modal focus and accidental-key guards still apply.
            self.core
                .record_error(format!("smelt.dialog.defer: {error}"));
            false
        })
    }

    pub(crate) fn fire_confirm_open(
        &self,
        request: std::rc::Rc<smelt_core::signals::ConfirmRequested>,
    ) -> bool {
        let result: mlua::Result<()> = (|| {
            let smelt: mlua::Table = self.core.lua.globals().get("smelt")?;
            let confirm: mlua::Table = smelt.get("confirm")?;
            let open: mlua::Function = confirm.get("open")?;
            open.call(api::confirm::LuaRequest(request))
        })();
        if let Err(error) = result {
            self.core
                .record_error(format!("smelt.confirm.open: {error}"));
            return false;
        }
        true
    }

    pub(crate) fn dispatch_ex(&self, name: &str, bang: bool, arg: Option<&str>) -> bool {
        let mut fields = vec![("command", name.to_owned())];
        if bang {
            fields.push(("bang", "!".into()));
        }
        if let Some(arg) = arg {
            fields.push(("arg", arg.to_owned()));
        }
        api::keymap::run_action(&self.core.lua, &self.shared, "ex", &fields).unwrap_or_else(
            |error| {
                self.core.record_error(format!(":{name}: {error}"));
                // An error must not fall through to the default close action.
                true
            },
        )
    }

    /// Call `function` of the `smelt.editor` module, which returns whether
    /// it took over.
    pub(crate) fn call_editor(&self, function: &str, args: impl mlua::IntoLuaMulti) -> bool {
        let result = (|| {
            let require: mlua::Function = self.core.lua.globals().get("require")?;
            let editor: mlua::Table = require.call("smelt.editor")?;
            editor.get::<mlua::Function>(function)?.call(args)
        })();
        result.unwrap_or_else(|error: mlua::Error| {
            self.core.record_error(format!("editor: {error}"));
            false
        })
    }

    /// Whether the user's request to quit goes through: see
    /// `smelt.quit_check`. A broken check never keeps the app open.
    pub(crate) fn confirm_quit(&self) -> bool {
        let result = smelt_core::lua::module::internal_api_function(
            &self.core.lua,
            "smelt.lifecycle",
            "confirm_quit",
        )
        .and_then(|confirm| confirm.call::<bool>(()));
        result.unwrap_or_else(|error| {
            self.core.record_error(format!("quit: {error}"));
            true
        })
    }

    /// Whether the user was just asked for a second request to quit.
    pub(crate) fn quit_armed(&self) -> bool {
        let result = smelt_core::lua::module::internal_api_function(
            &self.core.lua,
            "smelt.lifecycle",
            "quit_armed",
        )
        .and_then(|armed| armed.call::<bool>(()));
        result.unwrap_or_else(|error| {
            self.core.record_error(format!("quit: {error}"));
            false
        })
    }
}

/// TUI-specific Lua runtime. Wraps [`smelt_core::lua::LuaRuntime`] and adds
/// the callback queue and statusline rendering.
pub struct LuaRuntime {
    core: smelt_core::lua::LuaRuntime,
    shared: Arc<LuaShared>,
}

impl std::ops::Deref for LuaRuntime {
    type Target = smelt_core::lua::LuaRuntime;
    fn deref(&self) -> &Self::Target {
        &self.core
    }
}

impl std::ops::DerefMut for LuaRuntime {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.core
    }
}

/// Collect what `module` has and `other` lacks, below `path`. Tables without a
/// metatable or a list are modules; anything else that is not a function is a
/// value.
fn missing_names(
    path: &str,
    module: &mlua::Table,
    other: Option<mlua::Table>,
    out: &mut Vec<String>,
) -> mlua::Result<()> {
    for pair in module.pairs::<mlua::Value, mlua::Value>() {
        let (mlua::Value::String(name), value) = pair? else {
            continue;
        };
        let name = name.to_str()?.to_owned();
        if name.starts_with('_') {
            continue;
        }
        let existing = match &other {
            Some(other) => other.raw_get(name.as_str())?,
            None => mlua::Value::Nil,
        };
        let path = format!("{path}.{name}");
        match value {
            // Another name of the module, as `smelt.here` is.
            mlua::Value::Table(child) if child == *module => {}
            mlua::Value::Table(child) if child.metatable().is_none() && child.raw_len() == 0 => {
                let existing = existing.as_table().cloned();
                missing_names(&path, &child, existing, out)?;
            }
            _ if !existing.is_nil() => {}
            mlua::Value::Function(_) => out.push(format!("{path}()")),
            _ => out.push(path),
        }
    }
    Ok(())
}

impl LuaRuntime {
    /// Attach TUI bindings to the VM that evaluated launch-time CLI declarations.
    pub fn from_core(core: smelt_core::lua::LuaRuntime) -> Self {
        let shared = LuaShared::with_core(Arc::clone(core.shared()));
        Self::with_shared(core, shared)
    }

    /// A runtime that no app drives, with the bundled declarations and
    /// without the user's config.
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::isolated(smelt_harness::session::api::register)
    }

    /// Adds the API of the session, `session_api`, as the binary does.
    fn isolated(session_api: smelt_core::lua::LuaApi) -> Self {
        let core = smelt_core::lua::LuaRuntime::new().with_api(session_api);
        let mut runtime = Self::from_core(core);
        if runtime.load_error.is_none() {
            let lua = runtime.core.lua.clone();
            smelt_core::lua::doc::with_ui_host_declarations(&lua, || {
                runtime.core.load_full_bootstrap()
            });
        }
        runtime
    }

    /// Load bundled declarations in an isolated fixture. UI listeners remain
    /// detached because no terminal host is active in this runtime.
    #[cfg(test)]
    fn load_autoload(&mut self) {
        let lua = self.core.lua.clone();
        smelt_core::lua::doc::with_ui_host_declarations(&lua, || self.core.load_autoload());
    }

    fn with_shared(mut core: smelt_core::lua::LuaRuntime, shared: LuaShared) -> Self {
        let shared = Arc::new(shared);
        if core.load_error.is_none() {
            if let Err(error) = Self::register_api(&core.lua, &shared) {
                core.load_error = Some(error.to_string());
            }
        }
        if core.load_error.is_none() {
            core.enable_ui_bootstrap();
        }
        Self { core, shared }
    }

    /// Register the full API surface (host + UiHost) and bundled bootstrap
    /// chunks without spinning up the full runtime state.
    /// Used by `gen-lua-docs` to harvest the doc registry.
    pub fn register_for_docs(session_api: smelt_core::lua::LuaApi) -> mlua::Result<()> {
        match Self::isolated(session_api).load_error() {
            Some(error) => Err(mlua::Error::external(error.to_string())),
            None => Ok(()),
        }
    }

    /// Public names a runtime without a terminal UI lacks, a function's ending
    /// in `()`. `gen-lua-docs` writes them for the headless stand-ins.
    pub fn ui_only_api(session_api: smelt_core::lua::LuaApi) -> mlua::Result<Vec<String>> {
        let full = Self::isolated(session_api);
        let mut session = smelt_core::lua::LuaRuntime::new();
        session.load_host_bootstrap();
        let session = session.with_api(session_api);
        if let Some(error) = full.load_error().or(session.load_error()) {
            return Err(mlua::Error::external(error.to_string()));
        }
        let mut out = Vec::new();
        missing_names(
            "smelt",
            &full.lua().globals().get("smelt")?,
            session.lua.globals().get("smelt")?,
            &mut out,
        )?;
        out.sort();
        Ok(out)
    }

    /// Clone the VM-facing state needed to invoke Lua while the app owns the
    /// runtime controller but is mutably lent to host callbacks.
    pub fn execution(&self) -> LuaExecution {
        LuaExecution {
            core: self.core.execution(),
            shared: Arc::clone(&self.shared),
        }
    }

    /// Borrow the shared state (e.g. to clone the `Arc` into tokio tasks).
    pub(crate) fn shared(&self) -> &Arc<LuaShared> {
        &self.shared
    }

    /// Borrow the underlying `smelt_core` shared registry. Used by the
    /// main binary to read `cli_flag_specs` after `early.lua` runs and
    /// write back parsed `cli_flag_values`.
    pub(crate) fn core_shared(&self) -> &Arc<smelt_core::lua::LuaShared> {
        &self.shared.core
    }

    pub(crate) fn lua(&self) -> &Lua {
        &self.core.lua
    }
}

impl smelt_core::lua::PartRuntime for LuaRuntime {
    fn base(&self) -> &smelt_core::lua::LuaRuntime {
        &self.core
    }

    fn base_mut(&mut self) -> &mut smelt_core::lua::LuaRuntime {
        &mut self.core
    }

    fn next_generation(&self, target_cwd: Option<&std::path::Path>) -> Self {
        let core = self.core.next_generation(target_cwd);
        let shared = LuaShared {
            appearance: Mutex::new(self.shared.appearance().next_generation()),
            ..LuaShared::with_core(Arc::clone(core.shared()))
        };
        Self::with_shared(core, shared)
    }

    /// Bindings of actions their scope does not have: such a key does what it
    /// would without the binding.
    fn config_warnings(&self) -> Vec<String> {
        let keymaps = self.shared.keymaps();
        let unknown = keymaps.unknown_actions().into_iter().map(|row| {
            let hint = row
                .similar
                .map(|name| format!("; did you mean `{name}`?"))
                .unwrap_or_default();
            format!(
                "keymap `{}`: scope `{}` has no action `{}`{hint}",
                crate::keymap::display_chord_sequence(row.chord),
                row.scope,
                row.action,
            )
        });
        unknown.collect()
    }

    fn retire(&self) {
        self.shared.keymaps().clear();
        self.shared.win_renderers().clear();
        self.core.retire();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::{mode_char, Frame, Keymaps};
    use crate::lua::keymaps::KeymapResult;
    use smelt_core::lua::{TaskDriveOutput, ToolCallIds, ToolEnv, ToolExecResult};

    /// The global scope, as a key in `vim_mode` looks it up.
    fn global_frames(vim_mode: Option<&str>) -> [Frame<'static>; 1] {
        [Frame {
            scope: "",
            mode: vim_mode.map_or("", |mode| mode_char(mode).unwrap_or("n")),
        }]
    }

    fn run_global(
        rt: &LuaRuntime,
        chord: &str,
        vim_mode: Option<&str>,
        ctx: &[(&str, String)],
    ) -> KeymapResult {
        rt.execution()
            .run_keymap(&global_frames(vim_mode), chord, ctx, &mut |_, _| None)
    }
    use smelt_transcript::content::block_layout::{
        BlockLayout, CapKeep, CapMarker, ContentRenderSpec, LuaLeaf, TextSpec,
    };
    use smelt_transcript::transcript_content::ContentId;
    use smelt_transcript::transcript_model::{Block, BlockId, ToolOutput, ToolState, ToolStatus};

    /// Stub `smelt.notify.info` / `smelt.notify.error` to push into `_G.test_log` / `_G.test_err`.
    fn install_test_notify(rt: &LuaRuntime) {
        rt.lua
            .load(
                r#"
                    _G.test_log = {}
                    _G.test_err = {}
                    _G.test_warn = {}
                    smelt.notify.info = function(msg) table.insert(_G.test_log, msg) end
                    smelt.notify.error = function(msg) table.insert(_G.test_err, msg) end
                    smelt.notify.warn = function(msg) table.insert(_G.test_warn, msg) end
                "#,
            )
            .exec()
            .expect("install_test_notify");
    }

    fn test_env() -> ToolEnv<'static> {
        static EMPTY_PATH: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        let p = EMPTY_PATH.get_or_init(std::path::PathBuf::new);
        ToolEnv {
            mode: protocol::AgentMode::parse("write").unwrap(),
            session_id: "",
            artifact_dir: p,
        }
    }

    fn drain_notifications(rt: &LuaRuntime) -> Vec<String> {
        let log: mlua::Table = match rt.lua.globals().get("test_log") {
            Ok(t) => t,
            Err(_) => return Vec::new(),
        };
        let out: Vec<String> = log
            .sequence_values::<String>()
            .filter_map(|r| r.ok())
            .collect();
        let _ = rt
            .lua
            .globals()
            .set("test_log", rt.lua.create_table().unwrap());
        out
    }

    fn drain_errors(rt: &LuaRuntime) -> Vec<String> {
        let log: mlua::Table = match rt.lua.globals().get("test_err") {
            Ok(t) => t,
            Err(_) => return Vec::new(),
        };
        let out: Vec<String> = log
            .sequence_values::<String>()
            .filter_map(|r| r.ok())
            .collect();
        let _ = rt
            .lua
            .globals()
            .set("test_err", rt.lua.create_table().unwrap());
        out
    }

    fn drain_warnings(rt: &LuaRuntime) -> Vec<String> {
        let log: mlua::Table = match rt.lua.globals().get("test_warn") {
            Ok(t) => t,
            Err(_) => return Vec::new(),
        };
        let out: Vec<String> = log
            .sequence_values::<String>()
            .filter_map(|r| r.ok())
            .collect();
        let _ = rt
            .lua
            .globals()
            .set("test_warn", rt.lua.create_table().unwrap());
        out
    }

    #[test]
    fn invoke_callback_runs_registered_fn_with_selection_payload() {
        let rt = LuaRuntime::new();
        rt.lua
            .load(
                r#"
                _G.recorded = nil
                _G.test_cb = function(ctx) _G.recorded = ctx.index end
            "#,
            )
            .exec()
            .unwrap();
        let func: mlua::Function = rt.lua.load("test_cb").eval().unwrap();
        let id = rt.register_callback(func).unwrap();
        rt.invoke_callback(
            smelt_edit::LuaHandle(id),
            smelt_edit::WinId(0),
            &smelt_edit::Payload::Selection { index: 2 },
        );
        let recorded: u64 = rt.lua.load("return _G.recorded").eval().unwrap();
        assert_eq!(recorded, 3); // Selection is 0-indexed; Lua gets 1-based.
    }

    #[test]
    fn invoke_callback_text_payload() {
        let rt = LuaRuntime::new();
        rt.lua
            .load(
                r#"
                _G.t = nil
                _G.cb = function(ctx) _G.t = ctx.text end
            "#,
            )
            .exec()
            .unwrap();
        let func: mlua::Function = rt.lua.load("cb").eval().unwrap();
        let id = rt.register_callback(func).unwrap();
        rt.invoke_callback(
            smelt_edit::LuaHandle(id),
            smelt_edit::WinId(0),
            &smelt_edit::Payload::Text {
                content: std::sync::Arc::new("hi".into()),
            },
        );
        let t: String = rt.lua.load("return _G.t").eval().unwrap();
        assert_eq!(t, "hi");
    }

    #[test]
    fn text_events_release_rust_snapshots_before_lua_collection() {
        let rt = LuaRuntime::new();
        let content = std::sync::Arc::new(String::from("saved"));
        for source in [
            "function() called = true end",
            "function(...) saved_event = ... end",
        ] {
            let id = rt
                .register_callback(rt.lua.load(source).eval().unwrap())
                .unwrap();
            rt.invoke_callback(
                smelt_edit::LuaHandle(id),
                smelt_edit::WinId(0),
                &smelt_edit::Payload::Text {
                    content: content.clone(),
                },
            );
            assert_eq!(std::sync::Arc::strong_count(&content), 1);
        }
        rt.lua
            .load("assert(called and saved_event.text == 'saved')")
            .exec()
            .unwrap();
    }

    #[test]
    fn invoke_callback_unknown_handle_is_noop() {
        let rt = LuaRuntime::new();
        // Nothing registered under id 9999 - should silently succeed.
        rt.invoke_callback(
            smelt_edit::LuaHandle(9999),
            smelt_edit::WinId(0),
            &smelt_edit::Payload::None,
        );
    }

    /// Every code path dropping a Lua callback must call `remove_callback`; otherwise the
    /// registry grows unbounded. Invariant: register inserts, remove evicts, invoke is a no-op.
    #[test]
    fn remove_callback_evicts_handle_from_registry() {
        let rt = LuaRuntime::new();
        rt.lua
            .load(
                r#"
                _G.fired = 0
                _G.cb = function() _G.fired = _G.fired + 1 end
            "#,
            )
            .exec()
            .unwrap();
        let func: mlua::Function = rt.lua.load("cb").eval().unwrap();
        let id = rt.register_callback(func).unwrap();
        assert_eq!(rt.shared.callbacks.lock().unwrap().len(), 1);

        rt.remove_callback(id);
        assert!(rt.shared.callbacks.lock().unwrap().is_empty());

        // Dropped handle must not fire.
        rt.invoke_callback(
            smelt_edit::LuaHandle(id),
            smelt_edit::WinId(0),
            &smelt_edit::Payload::None,
        );
        let fired: u64 = rt.lua.load("return _G.fired").eval().unwrap();
        assert_eq!(fired, 0);
    }

    // Theme role-mapping and error logic are tested in `lua::api::tests`.

    #[test]
    fn runtime_exposes_api_version_and_build_identity() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        let api: String = rt
            .lua
            .load("return smelt.api_version")
            .eval()
            .expect("eval");
        assert_eq!(api, "1");
        let app: String = rt
            .lua
            .load("return smelt.build.version")
            .eval()
            .expect("eval");
        assert_eq!(app, smelt_core::build_info::current().version);
        assert!(
            !app.is_empty() && app.chars().next().is_some_and(|c| c.is_ascii_digit()),
            "smelt.build.version should be the program version, got {app:?}"
        );
    }

    #[test]
    fn mode_registry_records_are_isolated_and_preserve_registered_notes() {
        let runtime = LuaRuntime::new();
        let (note, access, label): (String, String, String) = runtime
            .lua
            .load(
                r#"
                smelt.mode.register({
                    name = "review",
                    label = "Review",
                    note = "review carefully",
                    access = "read",
                })

                local record = smelt.mode.get("review")
                record.note = "mutated"
                record.access = "full"

                local listed = smelt.mode.list()
                for _, mode in ipairs(listed) do
                    if mode.name == "review" then mode.label = "mutated" end
                end

                local current = smelt.mode.get("review")
                return current.note, current.access, current.label
                "#,
            )
            .eval()
            .expect("mode records remain isolated from callers");

        assert_eq!(note, "review carefully");
        assert_eq!(access, "read");
        assert_eq!(label, "Review");
        assert_eq!(runtime.execution().mode_note("review"), "review carefully");
    }

    #[test]
    fn settings_are_available_without_an_active_tui_entry() {
        let runtime = LuaRuntime::new();
        runtime
            .lua
            .load(
                r#"
                assert(smelt.settings.fast_mode == false)
                smelt.settings.autoupgrade = "off"
                smelt.settings.fast_mode = true
                assert(smelt.settings.fast_mode == true)
                local seen = {}
                for key, value in pairs(smelt.settings) do
                    assert(value ~= nil, key)
                    seen[key] = true
                end
                assert(seen.vim and seen.defaults and seen.remember and seen.transcript)
                assert(not pcall(function() smelt.settings.fast_mode = "true" end))
                assert(not pcall(function() smelt.settings.unknown_setting = true end))
                "#,
            )
            .exec()
            .expect("headless settings retain defaults, overrides, iteration, and validation");
        let config = runtime.to_config();
        assert_eq!(config.settings.autoupgrade, "off");
        assert!(config.settings.fast_mode);
    }

    #[test]
    fn startup_settings_validate_fields_and_replace_whole_tables() {
        let runtime = LuaRuntime::new();
        runtime
            .lua
            .load(
                r#"
                smelt.settings.defaults = { model = "test/a", mode = "plan" }
                smelt.settings.defaults.reasoning_effort = "high"
                smelt.settings.remember = { mode = false }
                assert(smelt.settings.remember.model == true)
                assert(smelt.settings.remember.mode == false)
                local fields = {}
                for key, value in pairs(smelt.settings.defaults) do fields[key] = value end
                assert(fields.model == "test/a" and fields.reasoning_effort == "high")
                assert(not pcall(function() smelt.settings.defaults = { modle = "x" } end))
                assert(not pcall(function() smelt.settings.defaults.model = 1 end))
                assert(not pcall(function() smelt.settings.remember.mode = "no" end))
                assert(not pcall(function() return smelt.settings.defaults.modle end))
                assert(smelt.settings.defaults.model == "test/a", "a rejected table changes nothing")
                "#,
            )
            .exec()
            .expect("startup settings");
        let config = runtime.to_config();
        assert_eq!(config.defaults.model.as_deref(), Some("test/a"));
        assert_eq!(config.defaults.mode.as_deref(), Some("plan"));
        assert_eq!(config.defaults.reasoning_effort.as_deref(), Some("high"));
        assert!(config.remember.model);
        assert!(!config.remember.mode);
        assert!(config.remember.reasoning_effort);

        runtime
            .lua
            .load(r#"smelt.settings.defaults = { mode = "write" }"#)
            .exec()
            .expect("replace defaults");
        let config = runtime.to_config();
        assert_eq!(
            config.defaults.model, None,
            "replacing a table resets omitted fields"
        );
        assert_eq!(config.defaults.mode.as_deref(), Some("write"));
    }

    #[test]
    fn ui_host_apis_return_lua_errors_without_an_active_tui_entry() {
        let runtime = LuaRuntime::new();

        let registered_mode: bool = runtime
            .lua
            .load("return smelt.mode.get('read') ~= nil")
            .eval()
            .expect("bundled Host API remains available without a terminal UI entry");
        assert!(registered_mode);
        let line_count: u64 = runtime
            .lua
            .load("return smelt.text.line_count('first\\nsecond')")
            .eval()
            .expect("pure text helpers remain available without a terminal UI entry");
        assert_eq!(line_count, 2);
        let namespace: u32 = runtime
            .lua
            .load("return smelt.ns('headless_probe')")
            .eval()
            .expect("namespace allocation remains available without a terminal UI entry");
        assert!(namespace > 0);
        let models: mlua::Table = runtime
            .lua
            .load("return smelt.model.list()")
            .eval()
            .expect("model registry inspection remains available without a terminal UI entry");
        assert_eq!(models.raw_len(), 0);
        let preferred: Option<String> = runtime
            .lua
            .load("return smelt.model.preferred('headless_probe')")
            .eval()
            .expect("model preference inspection remains available without a terminal UI entry");
        assert_eq!(preferred, None);
        runtime
            .lua
            .load("smelt.cmd.register_picker('headless_probe', { items = {} })")
            .exec()
            .expect("command picker declarations remain available without a terminal UI entry");
        runtime
            .lua
            .load("smelt.keymap.set('normal', '<C-h>', function() end)")
            .exec()
            .expect("keymap declarations remain available without a terminal UI entry");
        runtime
            .lua
            .load(
                r#"
                local reg = smelt.prompt.register_completer({
                    detect = function() return nil end,
                    items = function() return {} end,
                    query = function() return "" end,
                    accept = function() end,
                })
                assert(reg:remove())
                "#,
            )
            .exec()
            .expect("prompt completer declarations remain available without a terminal UI entry");
        let notebook = |name: &str| {
            smelt_core::lua::module::internal_api_function(&runtime.lua, "smelt.notebook", name)
                .expect("internal notebook function")
        };
        let notebook_error = notebook("apply_edit")
            .call::<()>(runtime.lua.create_table().unwrap())
            .expect_err("notebook edits need a task")
            .to_string();
        assert!(
            !notebook_error.contains("requires an active terminal UI"),
            "notebook edits must remain Host-tier: {notebook_error}"
        );

        for (call, api) in [
            (
                "return smelt.transcript.watch_view(function() end)",
                "smelt.transcript.watch_view",
            ),
            ("return smelt.buf.new()", "smelt.buf.new"),
        ] {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime.lua.load(call).exec()
            }));

            let result =
                result.expect("UiHost API must not panic without an active terminal UI entry");
            let error = match result {
                Ok(()) => panic!("{api} must reject calls without an active terminal UI entry"),
                Err(error) => error,
            };
            assert!(
                error
                    .to_string()
                    .contains(&format!("{api} requires an active terminal UI")),
                "unexpected {api} error: {error}"
            );
        }
    }

    #[test]
    fn next_generation_shares_the_session_clock() {
        use smelt_core::lua::PartRuntime as _;

        let runtime = LuaRuntime::new();
        let wall_time = std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_700_000_000_123);
        let clock = Arc::new(protocol::clock::VirtualClock::new(
            std::time::Instant::now(),
            wall_time,
        ));
        let shared_clock: Arc<dyn protocol::clock::Clock> = clock.clone();
        runtime.core_shared().set_clock(shared_clock);

        let candidate = runtime.next_generation(None);
        assert_eq!(runtime.transcript_now_ms(), 1_700_000_000_123);
        assert_eq!(candidate.transcript_now_ms(), 1_700_000_000_123);

        clock.advance(std::time::Duration::from_millis(250));
        assert_eq!(runtime.transcript_now_ms(), 1_700_000_000_373);
        assert_eq!(candidate.transcript_now_ms(), 1_700_000_000_373);
    }

    #[test]
    fn layout_style_api_wraps_child() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        let layout = rt
            .lua
            .load(
                r#"
                return smelt.layout.style(smelt.layout.text("styled"), {
                  hl_group = "SmeltAccent",
                  fg = "SmeltAccent",
                  bg = "SmeltUserBg",
                  dim = true,
                  bold = true,
                  italic = true,
                })
                "#,
            )
            .eval::<mlua::AnyUserData>()
            .expect("eval style layout");
        let layout = layout
            .borrow::<smelt_core::lua::api::layout::LuaBlockLayout>()
            .unwrap();
        let BlockLayout::Style { child, spec } = &layout.0 else {
            panic!("expected style layout, got {:?}", layout.0);
        };
        assert_eq!(spec.hl_group.as_deref(), Some("SmeltAccent"));
        assert_eq!(spec.fg.as_deref(), Some("SmeltAccent"));
        assert_eq!(spec.bg.as_deref(), Some("SmeltUserBg"));
        assert!(spec.dim && spec.bold && spec.italic);
        assert_text_layout(child, "styled");
    }

    #[test]
    fn layout_refresh_api_wraps_visible_child() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        let layout = rt
            .lua
            .load(
                r#"
                return smelt.layout.refresh(smelt.layout.text("visible"), { after_ms = 250 })
                "#,
            )
            .eval::<mlua::AnyUserData>()
            .expect("eval refresh layout");
        let layout = layout
            .borrow::<smelt_core::lua::api::layout::LuaBlockLayout>()
            .unwrap();
        let BlockLayout::Refresh { child, spec } = &layout.0 else {
            panic!("expected refresh layout, got {:?}", layout.0);
        };
        assert_eq!(spec.after_ms, 250);
        assert_text_layout(child, "visible");
    }

    fn render_transcript_block(
        rt: &LuaRuntime,
        block: &Block,
        state: Option<&ToolState>,
    ) -> BlockLayout {
        let node = smelt_core::lua::runtime::transcript_block_render_node(
            BlockId::new(7),
            0,
            block,
            state,
        );
        render_transcript_node(
            rt,
            &node,
            smelt_transcript::transcript_model::ViewState::Expanded,
            1_742_573_823_000,
        )
    }

    fn render_transcript_node(
        rt: &LuaRuntime,
        node: &smelt_core::lua::runtime::TranscriptRenderNode,
        view_state: smelt_transcript::transcript_model::ViewState,
        now_ms: u64,
    ) -> BlockLayout {
        rt.render_transcript_layout(
            node,
            smelt_transcript::content::block_layout::GroupChildPart::Full,
            view_state,
            now_ms,
            80,
        )
        .layout
    }

    fn assert_text_layout(layout: &BlockLayout, expected: &str) {
        let BlockLayout::Leaf(LuaLeaf::Text(TextSpec { content, .. })) = layout else {
            panic!("expected text layout, got {layout:?}");
        };
        assert_eq!(content, expected);
    }

    fn assert_text_content_layout(layout: &BlockLayout, expected_id: ContentId, ansi: bool) {
        let BlockLayout::Leaf(LuaLeaf::Content(spec)) = layout else {
            panic!("expected retained text layout, got {layout:?}");
        };
        assert_eq!(spec.id, expected_id);
        assert!(matches!(
            &spec.render,
            ContentRenderSpec::Text {
                ansi: actual_ansi,
                ..
            } if *actual_ansi == ansi
        ));
    }

    fn assert_markdown_content_layout(layout: &BlockLayout, expected_id: ContentId) {
        let BlockLayout::Leaf(LuaLeaf::Content(spec)) = layout else {
            panic!("expected retained markdown layout, got {layout:?}");
        };
        assert_eq!(spec.id, expected_id);
        assert!(matches!(
            &spec.render,
            ContentRenderSpec::Markdown { inline: false, .. }
        ));
    }

    fn assert_line_layout(layout: &BlockLayout, expected: &str) {
        let BlockLayout::Leaf(LuaLeaf::Line(spec)) = layout else {
            panic!("expected line layout, got {layout:?}");
        };
        let text: String = spec.spans.iter().map(|span| span.text.as_str()).collect();
        assert_eq!(text, expected);
    }

    fn tool_block(name: &str, output: &str) -> (Block, ToolState) {
        (
            Block::ToolCall {
                call_id: format!("{name}-call"),
                name: name.into(),
                summary: protocol::StyledLines::from_plain(name),
                args: std::collections::HashMap::new().into(),
            },
            ToolState {
                status: ToolStatus::Ok,
                elapsed: Some(std::time::Duration::from_secs(65)),
                called_at_ms: None,
                elapsed_active: false,
                output: Some(Box::new(ToolOutput {
                    content: output.into(),
                    is_error: false,
                    metadata: None,
                    content_fields: Vec::new(),
                })),
                user_message: None,
                preview_output: None,
                in_background: false,
                background_outcome: None,
            },
        )
    }

    fn assert_tool_body_is_raw_tail(layout: &BlockLayout, expected_id: ContentId) {
        let BlockLayout::Vbox(items) = layout else {
            panic!("expected tool vbox, got {layout:?}");
        };
        assert_eq!(items.len(), 2);
        let BlockLayout::Gutter { child, .. } = &items[1] else {
            panic!("expected body gutter, got {:?}", items[1]);
        };
        let BlockLayout::Cap { child, spec } = child.as_ref() else {
            panic!("expected raw output cap, got {child:?}");
        };
        assert_eq!(
            spec.keep,
            CapKeep::Tail {
                marker: Some(CapMarker::Above)
            }
        );
        assert_text_content_layout(child, expected_id, true);
    }

    fn header_parts(mut layout: &BlockLayout) -> (String, String, &BlockLayout) {
        let mut first = String::new();
        let mut rest = String::new();
        loop {
            match layout {
                BlockLayout::RowPrefix { child, spec } => {
                    for span in &spec.first {
                        first.push_str(&span.text);
                    }
                    for span in &spec.rest {
                        rest.push_str(&span.text);
                    }
                    layout = child;
                }
                BlockLayout::Refresh { child, .. } => layout = child,
                _ => return (first, rest, layout),
            }
        }
    }

    fn assert_tool_header_has_lua_duration(layout: &BlockLayout) {
        let BlockLayout::Vbox(items) = layout else {
            panic!("expected tool vbox, got {layout:?}");
        };
        let (_, rest, child) = header_parts(&items[0]);
        assert!(!rest.is_empty(), "expected continued header indentation");
        let right = header_right_column(child);
        assert!(
            right.contains("  1m5s"),
            "unexpected header column: {right:?}"
        );
    }

    /// The text of a tool header's right column, after its runs.
    fn header_right_column(header: &BlockLayout) -> String {
        let BlockLayout::Hbox(items) = header else {
            panic!("expected Lua-owned header row, got {header:?}");
        };
        let [text, right] = items.as_slice() else {
            panic!("expected text and right column, got {items:?}");
        };
        assert!(
            matches!(text.layout, BlockLayout::Leaf(LuaLeaf::Runs(_))),
            "expected runs header text, got {:?}",
            text.layout
        );
        let BlockLayout::Leaf(LuaLeaf::Line(line)) = &right.layout else {
            panic!("expected right column line, got {:?}", right.layout);
        };
        line.spans.iter().map(|span| span.text.as_str()).collect()
    }

    #[test]
    fn tool_title_resolves_once_without_changing_body_input() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        rt.lua
            .load(
                r#"
            title_calls = 0
            smelt.transcript.register_tool("title_probe", {
                title = function()
                    title_calls = title_calls + 1
                    return ""
                end,
                body = function(tool)
                    assert(tool.summary[1][1].text == "title_probe")
                    return smelt.layout.text("body")
                end,
            })
            smelt.extend("transcript.tool_header_content", "resolved_title", function(next, tool, ctx)
                assert(tool.summary == "")
                return next(tool, ctx)
            end)
        "#,
            )
            .exec()
            .unwrap();
        let (tool, state) = tool_block("title_probe", "ignored");
        let BlockLayout::Vbox(items) = render_transcript_block(&rt, &tool, Some(&state)) else {
            panic!("expected tool layout");
        };
        assert_eq!(header_parts(&items[0]).0, "* title_probe");
        let BlockLayout::Gutter { child, .. } = &items[1] else {
            panic!("expected body gutter");
        };
        assert_text_layout(child, "body");
        assert_eq!(rt.lua.globals().get::<u32>("title_calls").unwrap(), 1);
    }

    #[test]
    fn tool_header_chrome_composes_with_default_content() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        let (tool, state) = tool_block("bash", "done");
        let prefix = |rt: &LuaRuntime| {
            let BlockLayout::Vbox(items) = render_transcript_block(rt, &tool, Some(&state)) else {
                panic!("expected tool vbox");
            };
            let (first, rest, _) = header_parts(&items[0]);
            (first, rest)
        };

        assert_eq!(prefix(&rt), ("* bash ".into(), "       ".into()));
        rt.lua
            .load(
                r#"
                header_reg = smelt.extend("transcript.tool_header", "test.chrome", function(_, block, ctx)
                    local content = smelt.transcript.render_part("tool_header_content", block, ctx)
                    return smelt.layout.row_prefix(content, {
                        first = { { text = "界 ", style = "SmeltAccent", selectable = false } },
                        rest = "   ",
                    })
                end)
                "#,
            )
            .exec()
            .unwrap();
        assert_eq!(prefix(&rt), ("界 bash ".into(), "        ".into()));
        rt.lua.load("header_reg:remove()").exec().unwrap();
        assert_eq!(prefix(&rt), ("* bash ".into(), "       ".into()));
        rt.lua
            .load(
                r#"
                smelt.extend("transcript.tool_header", "test.replace", function(_, block, ctx)
                    return smelt.transcript.render_part("tool_header_content", block, ctx)
                end)
                "#,
            )
            .exec()
            .unwrap();
        let BlockLayout::Vbox(items) = render_transcript_block(&rt, &tool, Some(&state)) else {
            panic!("expected tool vbox");
        };
        let (first, rest, content) = header_parts(&items[0]);
        assert_eq!((first.as_str(), rest.as_str()), ("bash ", "     "));
        assert!(header_right_column(content).contains("  1m5s"));
    }

    #[test]
    fn user_timestamp_refresh_and_visibility_are_lua_owned() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        let (sent_at_ms, midnight): (u64, u64) = rt
            .lua
            .load(
                r#"
                return smelt.time.from_date({ year = 2025, month = 3, day = 21, hour = 20 }),
                  smelt.time.from_date({ year = 2025, month = 3, day = 22 })
                "#,
            )
            .eval()
            .unwrap();
        let block = Block::User {
            text: "Keep the timestamp stable.".into(),
            image_labels: vec![],
            command: false,
            sent_at_ms: Some(sent_at_ms),
        };
        let node = smelt_core::lua::runtime::transcript_block_render_node(
            BlockId::new(1),
            0,
            &block,
            None,
        );
        let view = smelt_transcript::transcript_model::ViewState::Expanded;
        let before = render_transcript_node(&rt, &node, view, midnight - 500);
        assert!(matches!(before, BlockLayout::Refresh { ref spec, .. } if spec.after_ms == 500));
        assert!(serde_json::to_string(&before).unwrap().contains("20:00:00"));
        let after = render_transcript_node(&rt, &node, view, midnight + 1);
        assert!(serde_json::to_string(&after)
            .unwrap()
            .contains("mar 21 20:00:00"));

        rt.lua
            .load("smelt.settings.transcript.show_timestamps = false")
            .exec()
            .unwrap();
        let hidden = render_transcript_node(&rt, &node, view, midnight - 500);
        assert!(matches!(hidden, BlockLayout::Panel { .. }));
        assert!(!serde_json::to_string(&hidden).unwrap().contains("20:00:00"));
        let (tool, state) = tool_block("bash", "done");
        assert_tool_header_has_lua_duration(&render_transcript_block(&rt, &tool, Some(&state)));

        rt.lua
            .load("smelt.settings.transcript.show_timestamps = true")
            .exec()
            .unwrap();
        let undated = Block::User {
            sent_at_ms: None,
            text: "Older history has no timestamp.".into(),
            image_labels: vec![],
            command: false,
        };
        assert!(matches!(
            render_transcript_block(&rt, &undated, None),
            BlockLayout::Panel { .. }
        ));
    }

    #[test]
    fn timestamp_format_and_boundary_refresh_are_adaptive() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);

        let values: (String, u64, String, u64, String, bool, String, u64, String, String, u64, String) = rt
            .lua
            .load(
                r#"
                local defaults = require("smelt.transcript.defaults")
                local function ms(t) return assert(smelt.time.from_date(t)) end

                local now = ms({ year = 2025, month = 3, day = 21, hour = 12, min = 0, sec = 0 })
                local same_day, same_day_refresh = defaults.timestamp(
                  ms({ year = 2025, month = 3, day = 21, hour = 11, min = 37, sec = 3 }), now)
                local prior_day, prior_day_refresh = defaults.timestamp(
                  ms({ year = 2025, month = 3, day = 20, hour = 18, min = 42, sec = 3 }), now)
                local prior_year, prior_year_refresh = defaults.timestamp(
                  ms({ year = 2024, month = 3, day = 20, hour = 18, min = 42, sec = 3 }), now)

                local midnight = ms({ year = 2025, month = 3, day = 22, hour = 0, min = 0, sec = 0 })
                local called_today = ms({ year = 2025, month = 3, day = 21, hour = 20, min = 0, sec = 0 })
                local before_midnight, midnight_refresh = defaults.timestamp(called_today, midnight - 500)
                local after_midnight = defaults.timestamp(called_today, midnight + 1)

                local new_year = ms({ year = 2026, month = 1, day = 1, hour = 0, min = 0, sec = 0 })
                local called_this_year = ms({ year = 2025, month = 12, day = 31, hour = 20, min = 0, sec = 0 })
                local before_new_year, new_year_refresh = defaults.timestamp(called_this_year, new_year - 500)
                local after_new_year = defaults.timestamp(called_this_year, new_year + 1)

                return same_day, same_day_refresh, prior_day, prior_day_refresh,
                  prior_year, prior_year_refresh == nil, before_midnight, midnight_refresh,
                  after_midnight, before_new_year, new_year_refresh, after_new_year
                "#,
            )
            .eval()
            .unwrap();

        assert_eq!(values.0, "11:37:03");
        assert!(values.1 > 0);
        assert_eq!(values.2, "mar 20 18:42:03");
        assert!(values.3 > values.1);
        assert_eq!(values.4, "2024 mar 20 18:42:03");
        assert!(values.5);
        assert_eq!(values.6, "20:00:00");
        assert_eq!(values.7, 500);
        assert_eq!(values.8, "mar 21 20:00:00");
        assert_eq!(values.9, "20:00:00");
        assert_eq!(values.10, 500);
        assert_eq!(values.11, "2025 dec 31 20:00:00");
    }

    #[test]
    fn raw_process_outputs_use_tail_cap_once() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);

        for name in ["bash", "stop_process"] {
            let (block, state) = tool_block(name, "one\ntwo\nthree");
            let content_id = state.output.as_ref().expect("tool output").content.id();
            let layout = render_transcript_block(&rt, &block, Some(&state));
            assert_tool_body_is_raw_tail(&layout, content_id);
            assert_tool_header_has_lua_duration(&layout);
        }
    }

    #[test]
    fn default_tool_header_sets_a_provider_namespace_apart() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        let (block, state) = tool_block("claude-code/ToolSearch", "found");
        let BlockLayout::Vbox(items) = render_transcript_block(&rt, &block, Some(&state)) else {
            panic!("expected tool vbox");
        };
        let BlockLayout::RowPrefix { child, .. } = &items[0] else {
            panic!("expected header chrome, got {:?}", items[0]);
        };
        let BlockLayout::RowPrefix { spec, .. } = child.as_ref() else {
            panic!("expected semantic tool label, got {child:?}");
        };
        let name: Vec<_> = spec.first[..2]
            .iter()
            .map(|span| (span.text.as_str(), span.style.italic))
            .collect();
        assert_eq!(name, [("claude-code/", true), ("ToolSearch", false)]);
    }

    #[test]
    fn default_tool_header_refreshes_only_while_elapsed_is_active() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        let (block, mut state) = tool_block("bash", "done");
        state.status = ToolStatus::Pending;
        state.elapsed = Some(std::time::Duration::from_millis(1_250));
        state.elapsed_active = true;

        let active = render_transcript_block(&rt, &block, Some(&state));
        let BlockLayout::Vbox(items) = active else {
            panic!("expected active tool vbox");
        };
        let BlockLayout::RowPrefix { child, .. } = &items[0] else {
            panic!("expected header chrome");
        };
        let BlockLayout::Refresh { spec, .. } = child.as_ref() else {
            panic!("active elapsed content must request refresh");
        };
        assert_eq!(spec.after_ms, 100);

        state.elapsed_active = false;
        let paused = render_transcript_block(&rt, &block, Some(&state));
        let BlockLayout::Vbox(items) = paused else {
            panic!("expected paused tool vbox");
        };
        assert!(matches!(&items[0], BlockLayout::RowPrefix { .. }));

        state.status = ToolStatus::Ok;
        let terminal = render_transcript_block(&rt, &block, Some(&state));
        let BlockLayout::Vbox(items) = terminal else {
            panic!("expected terminal tool vbox");
        };
        assert!(matches!(&items[0], BlockLayout::RowPrefix { .. }));
    }

    #[test]
    fn replaced_header_parts_only_evaluate_their_own_sources() {
        let rt = LuaRuntime::new();
        rt.lua
            .load(
                r#"
                local t = smelt.transcript
                local labels, descriptions = 0, 0
                t.header:add("label", function() labels = labels + 1 end)
                t.header:add("description", function() descriptions = descriptions + 1 end)
                smelt.extend("transcript.tool_header_content", "test.replace", function(_) return smelt.layout.text("custom") end)
                smelt.extend("transcript.tool_preview", "test.replace", function(_) return smelt.layout.text("custom") end)
                local ctx = { view_state = "collapsed", width = 80 }
                local child = { name = "bash", summary_text = "echo hi" }
                t.render_part("tool_header", child, ctx)
                t.render_part("group_preview", { tools = { child } }, ctx)
                assert(labels == 0 and descriptions == 1)
                "#,
            )
            .exec()
            .unwrap();
    }

    #[test]
    fn hidden_tool_metadata_releases_space_and_refresh() {
        let rt = LuaRuntime::new();
        let (block, mut state) = tool_block("bash", "done");
        state.status = ToolStatus::Pending;
        state.elapsed_active = true;
        state.called_at_ms = Some(1_000);
        rt.lua
            .load(
                r#"
                local h = smelt.transcript.header
                h:remove("timestamp")
                h:remove("duration")
                h:remove("marker")
                h:remove("label")
                "#,
            )
            .exec()
            .unwrap();
        let layout = render_transcript_block(&rt, &block, Some(&state));
        let BlockLayout::Vbox(items) = layout else {
            panic!("expected tool vbox");
        };
        assert!(matches!(items[0], BlockLayout::Leaf(LuaLeaf::Runs(_))));
    }

    #[test]
    fn write_file_body_uses_retained_argument_content() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        rt.lua
            .load("require('smelt.tools.write_file')")
            .exec()
            .expect("load write_file tool");
        let block = Block::ToolCall {
            call_id: "write-call".into(),
            name: "write_file".into(),
            summary: protocol::StyledLines::from_plain("write generated.rs"),
            args: std::collections::HashMap::from([
                ("file_path".into(), serde_json::json!("generated.rs")),
                ("content".into(), serde_json::json!("fn generated() {}")),
            ])
            .into(),
        };
        let content_id = match &block {
            Block::ToolCall { args, .. } => args.string_field("content").unwrap().content.id(),
            _ => unreachable!(),
        };
        let state = ToolState {
            status: ToolStatus::Ok,
            elapsed: None,
            called_at_ms: None,
            elapsed_active: false,
            output: None,
            user_message: None,
            preview_output: None,
            in_background: false,
            background_outcome: None,
        };

        let node = smelt_core::lua::runtime::transcript_block_render_node(
            BlockId::new(7),
            0,
            &block,
            Some(&state),
        );
        let layout = render_transcript_node(
            &rt,
            &node,
            smelt_transcript::transcript_model::ViewState::Expanded,
            1_742_573_823_000,
        );
        let BlockLayout::Vbox(items) = layout else {
            panic!("expected write_file vbox, got {layout:?}");
        };
        let BlockLayout::Gutter { child, .. } = &items[1] else {
            panic!("expected write_file body gutter, got {:?}", items[1]);
        };
        let BlockLayout::Leaf(LuaLeaf::Content(spec)) = child.as_ref() else {
            panic!("expected retained write_file content, got {child:?}");
        };
        assert_eq!(spec.id, content_id);
        assert!(matches!(
            &spec.render,
            ContentRenderSpec::File { path, .. } if path == "generated.rs"
        ));

        let mut draft = smelt_transcript::content::tool_draft::ToolDraft::new(
            "write-stream".into(),
            Some("write-call".into()),
            "write_file".into(),
        );
        draft.append(r#"{"file_path":"draft.rs","content":"fn draft() {}"}"#.into());
        let draft_content_id = draft.string_field("content").unwrap().content.id();
        let draft_layout = render_transcript_block(&rt, &Block::ToolDraft(draft), None);
        let BlockLayout::Vbox(draft_items) = draft_layout else {
            panic!("expected write_file draft vbox, got {draft_layout:?}");
        };
        let BlockLayout::Gutter { child, .. } = &draft_items[1] else {
            panic!(
                "expected write_file draft body gutter, got {:?}",
                draft_items[1]
            );
        };
        let BlockLayout::Leaf(LuaLeaf::Content(spec)) = child.as_ref() else {
            panic!("expected retained write_file draft content, got {child:?}");
        };
        assert_eq!(spec.id, draft_content_id);
        assert!(matches!(
            &spec.render,
            ContentRenderSpec::File { path, .. } if path == "draft.rs"
        ));
    }

    #[test]
    fn structured_tool_bodies_are_not_capped_by_default() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        rt.lua
            .load(
                r#"
                smelt.transcript.register_tool("no_cap_probe", {
                  body = function() return smelt.layout.text("structured body") end,
                })
                "#,
            )
            .exec()
            .unwrap();

        let (block, state) = tool_block("no_cap_probe", "ignored");
        let layout = render_transcript_block(&rt, &block, Some(&state));
        let BlockLayout::Vbox(items) = layout else {
            panic!("expected tool vbox");
        };
        let BlockLayout::Gutter { child, .. } = &items[1] else {
            panic!("expected body gutter, got {:?}", items[1]);
        };
        assert_text_layout(child, "structured body");
    }

    #[test]
    fn public_tool_renderer_can_replace_complete_header_body_and_timing() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        rt.lua
            .load(
                r#"
                smelt.transcript.register_tool("presentation_probe", {
                  render = function(tool, ctx)
                    return smelt.layout.vbox({
                      smelt.layout.text("CUSTOM HEADER " .. tool.name),
                      smelt.layout.text(
                        "timing moved: elapsed=" .. tostring(tool.elapsed_ms)
                          .. " called=" .. tostring(tool.called_at_ms)
                          .. " now=" .. tostring(ctx.now_ms)
                      ),
                    })
                  end,
                })
                "#,
            )
            .exec()
            .unwrap();
        let (block, mut state) = tool_block("presentation_probe", "default body must not render");
        state.called_at_ms = Some(1_700_000_000_123);

        let layout = render_transcript_block(&rt, &block, Some(&state));

        let BlockLayout::Vbox(items) = layout else {
            panic!("expected complete replacement layout");
        };
        assert_eq!(items.len(), 2);
        assert_text_layout(&items[0], "CUSTOM HEADER presentation_probe");
        assert_text_layout(
            &items[1],
            "timing moved: elapsed=65000 called=1700000000123 now=1742573823000",
        );
    }

    #[test]
    fn tool_output_rows_are_scoped_to_the_registered_tool() {
        let rt = LuaRuntime::new();
        rt.lua
            .load(
                r#"
            local t = smelt.transcript
            local function body(_, ctx)
              return smelt.layout.text(tostring(ctx.limits.tool_output_rows))
            end
            assert(not pcall(t.register_tool, "short", { output_rows = 0 }))
            t.register_tool("short", { body = body, output_rows = 10 })
            t.register_tool("normal", { body = body })
            assert(t.get_tool_presentation("short").output_rows == 10)
        "#,
            )
            .exec()
            .unwrap();
        for (name, expected) in [("short", "10"), ("normal", "20")] {
            let (block, state) = tool_block(name, "ignored");
            let layout = render_transcript_block(&rt, &block, Some(&state));
            let BlockLayout::Vbox(items) = &layout else {
                panic!("{layout:?}")
            };
            let BlockLayout::Gutter { child, .. } = &items[1] else {
                panic!("{layout:?}")
            };
            assert_text_layout(child, expected);
        }
    }

    #[test]
    fn tool_presentation_registration_and_getter_are_immutable_snapshots() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        rt.lua
            .load(
                r#"
                presentation_probe = {
                  render = function() return smelt.layout.text("original") end,
                }
                smelt.transcript.register_tool("immutable_probe", presentation_probe)
                "#,
            )
            .exec()
            .unwrap();
        let generation = rt.transcript_renderer_generation();

        rt.lua
            .load(
                r#"
                presentation_probe.render = function() return smelt.layout.text("mutated original") end
                local exposed = assert(smelt.transcript.get_tool_presentation("immutable_probe"))
                exposed.render = function() return smelt.layout.text("mutated getter") end
                "#,
            )
            .exec()
            .unwrap();

        assert_eq!(rt.transcript_renderer_generation(), generation);

        let (block, state) = tool_block("immutable_probe", "ignored");
        let layout = render_transcript_block(&rt, &block, Some(&state));
        assert_text_layout(&layout, "original");
    }

    #[test]
    fn focused_tool_presentation_callbacks_override_terminal_defaults() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        rt.lua
            .load(
                r#"
                smelt.transcript.register_tool("custom_error_compact", {
                  compact = function() return smelt.layout.text("custom error compact") end,
                })
                smelt.transcript.register_tool("custom_error_body", {
                  body = function() return smelt.layout.text("custom error body") end,
                })
                smelt.transcript.register_tool("custom_denied_body", {
                  body = function() return smelt.layout.text("custom denied body") end,
                })
                "#,
            )
            .exec()
            .unwrap();

        let render = |name: &str, status: ToolStatus, view_state, is_error: bool| {
            let (block, mut state) = tool_block(name, "default output must not render");
            state.status = status;
            state.output.as_mut().unwrap().is_error = is_error;
            let node = smelt_core::lua::runtime::transcript_block_render_node(
                BlockId::new(7),
                0,
                &block,
                Some(&state),
            );
            render_transcript_node(&rt, &node, view_state, 1_742_573_823_000)
        };

        let compact = render(
            "custom_error_compact",
            ToolStatus::Err,
            smelt_transcript::transcript_model::ViewState::Collapsed,
            true,
        );
        let BlockLayout::Vbox(items) = compact else {
            panic!("expected compact tool vbox");
        };
        let BlockLayout::Gutter { child, .. } = &items[1] else {
            panic!("expected compact detail gutter, got {:?}", items[1]);
        };
        assert_text_layout(child, "custom error compact");

        for (name, status, is_error, expected) in [
            (
                "custom_error_body",
                ToolStatus::Err,
                true,
                "custom error body",
            ),
            (
                "custom_denied_body",
                ToolStatus::Denied,
                false,
                "custom denied body",
            ),
        ] {
            let expanded = render(
                name,
                status,
                smelt_transcript::transcript_model::ViewState::Expanded,
                is_error,
            );
            let BlockLayout::Vbox(items) = expanded else {
                panic!("expected expanded tool vbox");
            };
            let Some(BlockLayout::Gutter { child, .. }) = items.last() else {
                panic!("expected custom body gutter, got {:?}", items.last());
            };
            assert_text_layout(child, expected);
        }
    }

    #[test]
    fn tool_render_uses_one_presentation_version_across_callbacks() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        rt.lua
            .load(
                r#"
                smelt.transcript.register_tool("render_version_probe", {
                  title = function()
                    smelt.transcript.register_tool("render_version_probe", {
                      title = function() return "replacement title" end,
                      body = function() return smelt.layout.text("replacement body") end,
                    })
                    return "original title"
                  end,
                  body = function() return smelt.layout.text("original body") end,
                })
                "#,
            )
            .exec()
            .unwrap();
        let (block, state) = tool_block("render_version_probe", "fallback body");
        let node = smelt_core::lua::runtime::transcript_block_render_node(
            BlockId::new(7),
            0,
            &block,
            Some(&state),
        );

        let first = render_transcript_node(
            &rt,
            &node,
            smelt_transcript::transcript_model::ViewState::Expanded,
            1_742_573_823_000,
        );
        let BlockLayout::Vbox(first_items) = first else {
            panic!("expected first tool vbox");
        };
        let BlockLayout::Gutter { child, .. } = &first_items[1] else {
            panic!("expected original body gutter, got {:?}", first_items[1]);
        };
        assert_text_layout(child, "original body");

        let second = render_transcript_node(
            &rt,
            &node,
            smelt_transcript::transcript_model::ViewState::Expanded,
            1_742_573_823_000,
        );
        let BlockLayout::Vbox(second_items) = second else {
            panic!("expected second tool vbox");
        };
        let BlockLayout::Gutter { child, .. } = &second_items[1] else {
            panic!(
                "expected replacement body gutter, got {:?}",
                second_items[1]
            );
        };
        assert_text_layout(child, "replacement body");
    }

    #[test]
    fn tool_presentation_callbacks_reject_unsupported_results() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        install_test_notify(&rt);
        rt.lua
            .load(
                r#"
                smelt.transcript.register_tool("invalid_render", {
                  render = function() return 42 end,
                })
                smelt.transcript.register_tool("invalid_title", {
                  title = function() return 42 end,
                })
                smelt.transcript.register_tool("invalid_body", {
                  body = function() return "not a layout" end,
                })
                smelt.transcript.register_tool("invalid_draft", {
                  draft = function() return false end,
                })
                smelt.transcript.register_tool("invalid_compact", {
                  compact = function() return {} end,
                })
                "#,
            )
            .exec()
            .unwrap();

        for name in ["invalid_render", "invalid_title", "invalid_body"] {
            let (block, state) = tool_block(name, "output");
            let _ = render_transcript_block(&rt, &block, Some(&state));
        }
        let draft = Block::ToolDraft(smelt_transcript::content::tool_draft::ToolDraft::new(
            "draft-1".into(),
            None,
            "invalid_draft".into(),
        ));
        let draft_node = smelt_core::lua::runtime::transcript_block_render_node(
            BlockId::new(7),
            0,
            &draft,
            None,
        );
        let _ = render_transcript_node(
            &rt,
            &draft_node,
            smelt_transcript::transcript_model::ViewState::Expanded,
            1_742_573_823_000,
        );
        let (compact, compact_state) = tool_block("invalid_compact", "");
        let compact_node = smelt_core::lua::runtime::transcript_block_render_node(
            BlockId::new(8),
            0,
            &compact,
            Some(&compact_state),
        );
        let _ = render_transcript_node(
            &rt,
            &compact_node,
            smelt_transcript::transcript_model::ViewState::Collapsed,
            1_742_573_823_000,
        );

        let errors = drain_errors(&rt);
        for expected in [
            "`invalid_render`.render returned number; expected smelt.layout.Node",
            "`invalid_title`.title returned number; expected string, styled-lines table, or nil",
            "`invalid_body`.body returned string; expected smelt.layout.Node or nil",
            "`invalid_draft`.draft returned boolean; expected smelt.layout.Node or nil",
            "`invalid_compact`.compact returned table; expected string, smelt.layout.Node, or nil",
        ] {
            assert!(
                errors.iter().any(|error| error.contains(expected)),
                "missing {expected:?} in {errors:#?}"
            );
        }
    }

    #[test]
    fn root_middleware_wraps_standalone_and_group_children_placeholder() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        rt.lua
            .load(
                r#"
                smelt.extend("transcript.root", "test.replace", function(_, node, ctx)
                  if node.kind == "group" then
                    local items = {
                      smelt.layout.text("group:" .. ctx.view_state .. ":" .. tostring(ctx.now_ms)),
                    }
                    if ctx.view_state == "expanded" then
                      items[#items + 1] = smelt.layout.group_children()
                    end
                    return smelt.layout.vbox(items)
                  end
                  return smelt.layout.text(
                    node.kind .. ":" .. ctx.view_state .. ":" .. tostring(ctx.now_ms)
                  )
                end)
                smelt.extend("transcript.root", "composition_probe", function(next, node, ctx)
                  return smelt.layout.gutter(next(node, ctx), { text = "> " })
                end)
                "#,
            )
            .exec()
            .unwrap();
        let (tool, tool_state) = tool_block("probe", "");
        let tool_node = smelt_core::lua::runtime::transcript_block_render_node(
            BlockId::new(1),
            0,
            &tool,
            Some(&tool_state),
        );
        let child = smelt_transcript::transcript_model::TranscriptGroupChildMetadata {
            id: BlockId::new(1),
            kind: "tool",
            name: Some("probe".into()),
            status: Some("ok"),
            background_state: None,
            summary_text: Some("probe".into()),
            summary_lines: Some(1),
            called_at_ms: None,
            args: None,
            output: Default::default(),
            delivery: None,
        };
        let group_node = smelt_core::lua::runtime::TranscriptRenderNode::group(
            2,
            0,
            "probe-group".into(),
            "default".into(),
            "expanded",
            vec![child],
            vec![BlockId::new(1)],
        );

        let standalone = render_transcript_node(
            &rt,
            &tool_node,
            smelt_transcript::transcript_model::ViewState::Expanded,
            4_242,
        );
        let BlockLayout::Gutter { child, spec } = standalone else {
            panic!("standalone tool did not pass through middleware");
        };
        assert_eq!(spec.text, "> ");
        assert_text_layout(&child, "tool:expanded:4242");

        let collapsed = render_transcript_node(
            &rt,
            &group_node,
            smelt_transcript::transcript_model::ViewState::Collapsed,
            4_242,
        );
        let BlockLayout::Gutter { child, .. } = collapsed else {
            panic!("collapsed group did not pass through middleware");
        };
        let BlockLayout::Vbox(items) = child.as_ref() else {
            panic!("expected collapsed group body");
        };
        assert_eq!(items.len(), 1);
        assert_text_layout(&items[0], "group:collapsed:4242");

        let expanded = render_transcript_node(
            &rt,
            &group_node,
            smelt_transcript::transcript_model::ViewState::Expanded,
            4_242,
        );
        let BlockLayout::Gutter { child, .. } = expanded else {
            panic!("expanded group did not pass through middleware");
        };
        let BlockLayout::Vbox(items) = child.as_ref() else {
            panic!("expected expanded group body");
        };
        assert_text_layout(&items[0], "group:expanded:4242");
        assert!(matches!(
            &items[1],
            BlockLayout::Leaf(LuaLeaf::GroupChildren(
                smelt_transcript::content::block_layout::GroupChildPart::Full
            ))
        ));
    }

    #[test]
    fn recursive_renderer_rejects_unsupported_overrides_and_unbounded_recursion() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        install_test_notify(&rt);
        rt.lua
            .load(
                r#"
                smelt.extend("transcript.root", "test.replace", function(_, node, ctx)
                  if node.id == 1 then
                    return ctx.render(node, { now_ms = 1 })
                  end
                  return ctx.render(node)
                end)
                "#,
            )
            .exec()
            .unwrap();

        let block = Block::Text {
            content: "fallback".into(),
        };
        let override_node = smelt_core::lua::runtime::transcript_block_render_node(
            BlockId::new(1),
            0,
            &block,
            None,
        );
        let _ = render_transcript_node(
            &rt,
            &override_node,
            smelt_transcript::transcript_model::ViewState::Expanded,
            10,
        );
        assert!(drain_errors(&rt)
            .iter()
            .any(|error| error.contains("unsupported override now_ms")));

        let recursive_node = smelt_core::lua::runtime::transcript_block_render_node(
            BlockId::new(2),
            0,
            &block,
            None,
        );
        let _ = render_transcript_node(
            &rt,
            &recursive_node,
            smelt_transcript::transcript_model::ViewState::Expanded,
            10,
        );
        assert!(drain_errors(&rt)
            .iter()
            .any(|error| error.contains("maximum recursion depth exceeded")));
    }

    #[test]
    fn transcript_default_renderer_handles_simple_blocks() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);

        let assistant = Block::Text {
            content: "hello".into(),
        };
        let assistant_content_id = match &assistant {
            Block::Text { content } => content.id(),
            _ => unreachable!(),
        };
        let layout = render_transcript_block(&rt, &assistant, None);
        assert_markdown_content_layout(&layout, assistant_content_id);

        let mode = Block::Mode {
            text: "plan".into(),
            icon: "◇ ".into(),
            hl_group: "SmeltModeDefault".into(),
        };
        let layout = render_transcript_block(&rt, &mode, None);
        assert_line_layout(&layout, "◇ plan");

        let tool = Block::ToolCall {
            call_id: "call-1".into(),
            name: "bash".into(),
            summary: protocol::StyledLines::from_plain("echo hi"),
            args: std::collections::HashMap::new().into(),
        };
        let state = ToolState {
            status: ToolStatus::Ok,
            elapsed: Some(std::time::Duration::from_secs(65)),
            called_at_ms: None,
            elapsed_active: false,
            output: Some(Box::new(ToolOutput {
                content: "hi".into(),
                is_error: false,
                metadata: None,
                content_fields: Vec::new(),
            })),
            user_message: Some("done".into()),
            preview_output: None,
            in_background: false,
            background_outcome: None,
        };
        let layout = render_transcript_block(&rt, &tool, Some(&state));
        let BlockLayout::Vbox(items) = layout else {
            panic!("expected tool vbox");
        };
        assert_eq!(items.len(), 3);
    }

    #[test]
    fn transcript_renderer_parts_share_composition_and_generation() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        let generation = rt.transcript_renderer_generation();
        rt.lua
            .load(
                r#"
            local t, l = smelt.transcript, smelt.layout
            local function wrap(label)
                return function(next, block, ctx)
                    return l.gutter(next(block, ctx), { text = label })
                end
            end
            smelt.extend("transcript.user", "test.replace", function() return l.text("base") end)
            stale = smelt.extend("transcript.user", "same", wrap("old"))
            current = smelt.extend("transcript.user", "same", wrap("new"))
            stale:remove()
            root = smelt.extend("transcript.root", "same", wrap("root"))
            outer = smelt.extend("transcript.user", "outer", wrap("outer"))
            for _, point in ipairs({ "transcript.typo", "user", "list.", false }) do
                assert(not pcall(smelt.extend, point, "same", wrap("bad")))
            end
            assert(not pcall(t.render_part, "typo", {}, {}))
        "#,
            )
            .exec()
            .unwrap();
        let composed = rt.transcript_renderer_generation();
        assert!(composed > generation);
        let block = Block::User {
            text: "hello".into(),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        };
        let mut layout = render_transcript_block(&rt, &block, None);
        for label in ["root", "outer", "new"] {
            let BlockLayout::Gutter { child, spec } = layout else {
                panic!("expected {label} gutter, got {layout:?}");
            };
            assert_eq!(spec.text, label);
            layout = *child;
        }
        assert_text_layout(&layout, "base");
        rt.lua
            .load(
                r#"
            dynamic = smelt.extend("transcript.tool_header_content", "dynamic", function(next, block, ctx)
                return next(block, ctx)
            end)
        "#,
            )
            .exec()
            .unwrap();
        let extended = rt.transcript_renderer_generation();
        assert!(extended > composed);
        rt.lua.load("dynamic:remove()").exec().unwrap();
        assert!(rt.transcript_renderer_generation() > extended);
        rt.lua
            .load("root:remove(); outer:remove(); current:remove()")
            .exec()
            .unwrap();
        assert_text_layout(&render_transcript_block(&rt, &block, None), "base");
    }

    #[test]
    fn transcript_renderer_extension_composes_and_invalidates() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        let g0 = rt.transcript_renderer_generation();

        rt.lua
            .load(
                r#"
                local transcript = require("smelt.transcript")
                smelt.extend("transcript.root", "test.replace", function(_, block, ctx)
                  return smelt.layout.text("base:" .. block.kind .. ":" .. tostring(ctx.renderer_generation ~= nil))
                end)
                _G.transcript_reg = smelt.extend("transcript.root", "test_wrap", function(next, block, ctx)
                  return smelt.layout.gutter(next(block, ctx), { text = "> " })
                end)
            "#,
            )
            .exec()
            .unwrap();
        let g1 = rt.transcript_renderer_generation();
        assert!(g1 > g0);

        let block = Block::User {
            text: "hello".into(),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        };
        let layout = render_transcript_block(&rt, &block, None);
        let BlockLayout::Gutter { child, spec } = layout else {
            panic!("expected middleware gutter");
        };
        assert_eq!(spec.text, "> ");
        assert_text_layout(&child, "base:user:true");

        let removed: bool = rt
            .lua
            .load("return _G.transcript_reg:remove()")
            .eval()
            .unwrap();
        assert!(removed);
        let g2 = rt.transcript_renderer_generation();
        assert!(g2 > g1);
        let layout = render_transcript_block(&rt, &block, None);
        assert_text_layout(&layout, "base:user:true");

        rt.lua
            .load("return require('smelt.transcript').invalidate_renderer()")
            .eval::<u64>()
            .unwrap();
        assert!(rt.transcript_renderer_generation() > g2);
    }

    #[test]
    fn transcript_renderer_nil_and_errors_fall_back_but_empty_hides() {
        let rt = LuaRuntime::new();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        install_test_notify(&rt);
        let block = Block::Text {
            content: "fallback".into(),
        };
        let content_id = match &block {
            Block::Text { content } => content.id(),
            _ => unreachable!(),
        };

        rt.lua
            .load("smelt.extend('transcript.root', 'test.replace', function(_) error('boom') end)")
            .exec()
            .unwrap();
        let layout = render_transcript_block(&rt, &block, None);
        assert_markdown_content_layout(&layout, content_id);
        assert!(drain_errors(&rt).iter().any(|e| e.contains("boom")));

        rt.lua
            .load("smelt.extend('transcript.root', 'test.replace', function(_) return nil end)")
            .exec()
            .unwrap();
        let layout = render_transcript_block(&rt, &block, None);
        assert_markdown_content_layout(&layout, content_id);
        assert!(drain_errors(&rt).iter().any(|e| e.contains("returned nil")));

        rt.lua
            .load("smelt.extend('transcript.root', 'test.replace', function(_) return smelt.layout.empty() end)")
            .exec()
            .unwrap();
        let layout = render_transcript_block(&rt, &block, None);
        assert!(matches!(layout, BlockLayout::Empty));
    }

    #[test]
    fn autoload_registers_process_detach_keymap() {
        let mut rt = LuaRuntime::new();
        rt.load_autoload();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);

        let rows: mlua::Table = rt.lua.load("return smelt.keymap.list()").eval().unwrap();
        let mut found = false;
        for row in rows.sequence_values::<mlua::Table>() {
            let row = row.unwrap();
            let chord: String = row.get("chord").unwrap();
            let desc: Option<String> = row.get("description").unwrap();
            if chord == "<C-g>" {
                assert_eq!(
                    desc.as_deref(),
                    Some("move running commands and agents to background")
                );
                found = true;
            }
        }
        assert!(found, "process detach keymap should be autoloaded");
    }

    #[test]
    fn autoload_registers_export_and_copy_commands() {
        let mut rt = LuaRuntime::new();
        rt.load_autoload();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        assert!(
            rt.has_command("export"),
            "/export should be registered by the autoloaded plugin"
        );
        assert!(
            rt.has_command("copy"),
            "/copy should be registered by the autoloaded plugin"
        );
        assert!(
            rt.has_command("yank"),
            "/yank should be registered as a /copy alias"
        );
    }

    #[test]
    fn terminal_free_styles_follow_the_last_valid_theme() {
        let rt = LuaRuntime::new();
        smelt_core::lua::doc::with_ui_host_declarations(&rt.lua, || {
            rt.lua
                .load(
                    r#"
                    smelt.theme.apply({ name = "mine", groups = { Accent = { fg = {1, 2, 3} } } })
                    smelt.theme.set("Title", { bold = true })
                    assert(not pcall(smelt.theme.apply, { groups = { Cycle = "Cycle" } }))
                    assert(smelt.theme.current().name == "mine")
                    assert(smelt.theme.rgb("Accent")[2] == 2)
                    local style = smelt.style.resolve(smelt.style.merge("Title", { fg = "Accent" }))
                    assert(style.bold and style.fg[3] == 3)
                    smelt.theme.apply({ groups = {} })
                    assert(not pcall(smelt.style.resolve, "Title"))
                    "#,
                )
                .exec()
                .unwrap();
        });
    }

    #[test]
    fn terminal_free_declarations_report_invalid_themes_and_missing_hosts_to_lua() {
        let rt = LuaRuntime::new();
        smelt_core::lua::doc::with_ui_host_declarations(&rt.lua, || {
            rt.lua
                .load(
                    r#"
                    local function rejects(message, fn, ...)
                        local ok, err = pcall(fn, ...)
                        assert(not ok and tostring(err):find(message, 1, true), tostring(err))
                    end
                    rejects("unknown group: Missing", smelt.theme.apply, { groups = { Normal = "Missing" } })
                    rejects("smelt.theme.set_layer requires an active terminal UI", smelt.theme.set_layer, nil, {})
                    rejects("requires an active terminal UI", smelt.prompt.cursor)
                    local buf = smelt.buf.new()
                    rejects("requires an active terminal UI", buf.set_readonly, buf, true)
                    rejects("no host is running", smelt.work.busy, "indexing")
                    smelt.process.stop("missing")
                    "#,
                )
                .exec()
                .unwrap();
        });
    }

    #[test]
    fn terminal_free_ui_registrations_leave_no_callbacks() {
        let rt = LuaRuntime::new();
        smelt_core::lua::doc::with_ui_host_declarations(&rt.lua, || {
            rt.lua
                .load(
                    r#"
                    local function callback() end
                    local win = smelt.prompt.win
                    assert(not win:on("tick", callback):remove())
                    assert(not pcall(win.key, win, "x", callback))
                    assert(not pcall(win.scope, win, "list", { test = callback }))
                    assert(not pcall(smelt.paint.frame, callback, { map_pointer = callback }))
                    "#,
                )
                .exec()
                .unwrap();
        });
        assert!(rt.shared.callbacks.lock().unwrap().is_empty());
    }

    #[test]
    fn bars_initialize_without_a_terminal() {
        let rt = LuaRuntime::new();
        smelt_core::lua::doc::with_ui_host_declarations(&rt.lua, || {
            rt.lua
                .load(
                    r#"
                    local bar = smelt.bar.new({ name = "terminal_free" })
                    assert(bar.context.width > 0)
                    assert(bar:rows() == 1)
                    "#,
                )
                .exec()
                .unwrap();
        });
    }

    #[test]
    fn autoload_registers_builtin_commands() {
        let mut rt = LuaRuntime::new();
        rt.load_autoload();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        for name in [
            "access",
            "brief",
            "cwd",
            "fast",
            "handoff",
            "rewind",
            "workspace",
            "worktree",
            "wt",
        ] {
            assert!(
                rt.has_command(name),
                "/{name} should be registered by autoload"
            );
        }
    }

    #[test]
    fn autoload_registers_context_barrier_tools_as_sequential() {
        let mut rt = LuaRuntime::new();
        rt.load_autoload();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        let defs = rt.tool_defs(protocol::Audience::INTERACTIVE);
        for name in ["ask_user_question", "enter_worktree", "switch_cwd"] {
            let tool = defs
                .iter()
                .find(|definition| definition.name == name)
                .unwrap_or_else(|| panic!("{name} should be auto-registered"));
            assert_eq!(tool.execution_mode, protocol::ToolExecutionMode::Sequential);
        }
    }

    #[test]
    fn workspace_tool_is_opt_in_sequential_and_interactive() {
        use protocol::Audience;
        let mut rt = LuaRuntime::new();
        rt.load_autoload();
        assert!(!rt.has_tool("workspace"));
        rt.lua
            .load("require('smelt.plugins.workspace')")
            .exec()
            .unwrap();
        assert!(rt.tool_available_for("workspace", Audience::INTERACTIVE));
        assert!(!rt.tool_available_for("workspace", Audience::HEADLESS));
        let tool = rt
            .tool_defs(Audience::INTERACTIVE)
            .into_iter()
            .find(|t| t.name == "workspace")
            .unwrap();
        assert_eq!(tool.execution_mode, protocol::ToolExecutionMode::Sequential);
    }

    #[test]
    fn autoload_marks_ui_only_tools_unavailable_headless() {
        let mut rt = LuaRuntime::new();
        rt.load_autoload();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);

        let interactive = rt.tool_defs(protocol::Audience::INTERACTIVE);
        let headless = rt.tool_defs(protocol::Audience::HEADLESS);
        let interactive_names: Vec<_> = interactive.iter().map(|d| d.name.as_str()).collect();
        let headless_names: Vec<_> = headless.iter().map(|d| d.name.as_str()).collect();

        for name in ["glob", "grep"] {
            assert!(!interactive_names.contains(&name));
            assert!(!headless_names.contains(&name));
        }
        for name in ["ask_user_question", "enter_worktree", "switch_cwd"] {
            assert!(
                interactive_names.contains(&name),
                "{name} should be available interactively"
            );
            assert!(
                !headless_names.contains(&name),
                "{name} should be unavailable headless"
            );
        }
        assert!(
            headless_names.contains(&"read_file"),
            "ordinary bundled tools should remain available headless"
        );
    }

    #[test]
    fn file_edit_tools_register_as_sequential() {
        let mut rt = LuaRuntime::new();
        rt.load_autoload();
        rt.lua
            .load("require('smelt.plugins.notebook')")
            .exec()
            .unwrap();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);
        let defs = rt.tool_defs(protocol::Audience::INTERACTIVE);
        for name in ["edit_file", "edit_notebook"] {
            let tool = defs
                .iter()
                .find(|d| d.name == name)
                .unwrap_or_else(|| panic!("{name} should be auto-registered"));
            assert_eq!(tool.execution_mode, protocol::ToolExecutionMode::Sequential);
        }
        let write = defs
            .iter()
            .find(|d| d.name == "write_file")
            .expect("write_file should be auto-registered");
        assert_eq!(
            write.execution_mode,
            protocol::ToolExecutionMode::Concurrent
        );
    }

    #[test]
    fn tool_summary_comes_from_lua() {
        let rt = LuaRuntime::new();
        rt.lua
            .load(
                r#"
                smelt.tools.register({
                  name = "echo_summary",
                  description = "",
                  parameters = { type = "object", properties = {} },
                  summary = function(args) return "lua:" .. (args.label or "") end,
                  execute = function(args) return args.label or "" end,
                })
                "#,
            )
            .exec()
            .unwrap();
        let mut args = std::collections::HashMap::new();
        args.insert("label".into(), serde_json::json!("ok"));
        assert_eq!(
            rt.tool_summary("echo_summary", &args).as_plain_text(),
            "lua:ok"
        );
    }

    #[test]
    fn bash_summary_shows_background_or_timeout() {
        let mut rt = LuaRuntime::new();
        rt.load_autoload();
        for (args, label) in [
            (serde_json::json!({}), "(timeout: 2m 0s)"),
            (serde_json::json!({"timeout_ms": 2000}), "(timeout: 2s)"),
            (serde_json::json!({"run_mode": "background"}), "background"),
            (
                serde_json::json!({"run_mode": "background_no_followup"}),
                "background",
            ),
        ] {
            let mut args: std::collections::HashMap<_, _> = serde_json::from_value(args).unwrap();
            args.insert("command".into(), serde_json::json!("echo ok"));
            let summary = rt.tool_summary("bash", &args).as_plain_text();
            assert!(
                summary.starts_with("echo ok") && summary.ends_with(label),
                "{summary}"
            );
        }
    }

    #[test]
    fn agent_tools_take_the_summary_of_their_kind_of_agent() {
        let rt = LuaRuntime::new();
        rt.lua
            .load(
                r#"
                smelt.provider.register("antigravity", { type = "acp", command = "agy" })
                smelt.provider.register("work", { type = "claude-code" })
                "#,
            )
            .exec()
            .unwrap();
        let summary = |tool: &str, args: serde_json::Value| {
            let args = serde_json::from_value(args).unwrap();
            rt.tool_summary(tool, &args).as_plain_text()
        };
        assert_eq!(
            summary(
                "antigravity/execute",
                serde_json::json!({"title": "Run ls", "command": "ls"})
            ),
            "Run ls"
        );
        assert_eq!(
            summary("work/TodoWrite", serde_json::json!({"todos": []})),
            summary("claude-code/TodoWrite", serde_json::json!({"todos": []})),
        );
        assert_ne!(
            summary("work/TodoWrite", serde_json::json!({"todos": []})),
            summary("plain/TodoWrite", serde_json::json!({"todos": []})),
        );
    }

    #[test]
    fn tool_summary_receives_final_context() {
        let rt = LuaRuntime::new();
        rt.lua
            .load(
                r#"
                smelt.tools.register({
                  name = "summary_context",
                  description = "",
                  parameters = { type = "object", properties = {} },
                  summary = function(args, ctx) return ctx.final and "final" or "draft" end,
                  execute = function() return "" end,
                })
                "#,
            )
            .exec()
            .unwrap();
        let args = std::collections::HashMap::new();
        assert_eq!(
            rt.tool_summary_with_context("summary_context", &args, false)
                .as_plain_text(),
            "draft"
        );
        assert_eq!(
            rt.tool_summary("summary_context", &args).as_plain_text(),
            "final"
        );
    }

    #[test]
    fn tool_runs_as_task_immediate() {
        let rt = LuaRuntime::new();
        rt.lua
            .load(
                r#"
                smelt.tools.register({
                  name = "echo",
                  description = "",
                  parameters = { type = "object", properties = {} },
                  execute = function(args) return "hi " .. (args.who or "?") end,
                })
                "#,
            )
            .exec()
            .unwrap();
        let mut args = std::collections::HashMap::new();
        args.insert("who".into(), serde_json::json!("world"));
        match rt.execute_tool(
            "echo",
            &args,
            ToolCallIds {
                invocation_id: protocol::InvocationId::new(1),
                request_id: 1,
                call_id: "c1",
            },
            test_env(),
            std::time::Instant::now(),
        ) {
            ToolExecResult::Immediate(protocol::ToolOutcome {
                content,
                is_error,
                metadata,
                display_content,
                attachments,
            }) => {
                assert_eq!(content, "hi world");
                assert!(!is_error);
                assert!(metadata.is_none());
                assert!(display_content.is_empty());
                assert!(attachments.is_empty());
            }
            ToolExecResult::Pending => panic!("expected immediate"),
        }
    }

    #[test]
    fn tool_yield_returns_pending_then_tool_complete() {
        let rt = LuaRuntime::new();
        rt.lua
            .load(
                r#"
                smelt.tools.register({
                  name = "wait_then_yes",
                  description = "",
                  parameters = { type = "object", properties = {} },
                  execute = function()
                    smelt.sleep(0)
                    return "yes"
                  end,
                })
                "#,
            )
            .exec()
            .unwrap();
        let args = std::collections::HashMap::new();
        match rt.execute_tool(
            "wait_then_yes",
            &args,
            ToolCallIds {
                invocation_id: protocol::InvocationId::new(7),
                request_id: 7,
                call_id: "c9",
            },
            test_env(),
            std::time::Instant::now(),
        ) {
            ToolExecResult::Pending => {}
            ToolExecResult::Immediate(protocol::ToolOutcome { .. }) => {
                panic!("expected pending after yield")
            }
        }
        // sleep(0) is elapsed; task resumes and completes.
        let outs = rt.drive_tasks(std::time::Instant::now());
        let complete = outs
            .iter()
            .find(|o| matches!(o, TaskDriveOutput::ToolComplete { .. }))
            .expect("expected ToolComplete");
        match complete {
            TaskDriveOutput::ToolComplete {
                invocation,
                call_id,
                outcome:
                    protocol::ToolOutcome {
                        content,
                        is_error,
                        metadata,
                        display_content,
                        attachments,
                    },
            } => {
                assert_eq!(invocation.request_id, 7);
                assert_eq!(call_id, "c9");
                assert_eq!(content, "yes");
                assert!(!*is_error);
                assert!(metadata.is_none());
                assert!(display_content.is_empty());
                assert!(attachments.is_empty());
            }
            _ => unreachable!(),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_file_tool_accepts_utf8_split_at_sample_boundary() {
        let tmp = tempfile::NamedTempFile::new().expect("tmp");
        let path = tmp.path().to_string_lossy().into_owned();
        let content = format!("{}─\nvisible\n", "a".repeat(8191));
        std::fs::write(&path, content).expect("write fixture");

        let mut rt = LuaRuntime::new();
        rt.load_autoload();
        assert!(rt.load_error.is_none(), "load_error: {:?}", rt.load_error);

        let mut args = std::collections::HashMap::new();
        args.insert("file_path".into(), serde_json::json!(path));
        let result = rt.execute_tool(
            "read_file",
            &args,
            ToolCallIds {
                invocation_id: protocol::InvocationId::new(11),
                request_id: 11,
                call_id: "call-read-file-utf8-boundary",
            },
            ToolEnv {
                mode: protocol::AgentMode::read(),
                session_id: "sess",
                artifact_dir: tmp.path(),
            },
            std::time::Instant::now(),
        );
        assert!(matches!(result, ToolExecResult::Pending));

        let deadline = smelt_test_support::wait::deadline();
        let mut completion = None;
        while std::time::Instant::now() < deadline && completion.is_none() {
            rt.pump_task_events();
            completion = rt
                .drive_tasks(std::time::Instant::now())
                .into_iter()
                .find_map(|out| match out {
                    TaskDriveOutput::ToolComplete {
                        invocation,
                        call_id,
                        outcome:
                            protocol::ToolOutcome {
                                content, is_error, ..
                            },
                        ..
                    } if invocation.request_id == 11
                        && call_id == "call-read-file-utf8-boundary" =>
                    {
                        Some((content, is_error))
                    }
                    _ => None,
                });
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }

        let (content, is_error) = completion.expect("read_file completion");
        assert!(!is_error, "{content}");
        assert_eq!(content.lines().nth(1), Some("visible"));
    }

    #[test]
    fn notify_queues_for_drain() {
        let rt = LuaRuntime::new();
        install_test_notify(&rt);
        rt.lua
            .load("smelt.notify.info('hello from lua')")
            .exec()
            .expect("exec");
        let msgs = drain_notifications(&rt);
        assert_eq!(msgs, vec!["hello from lua".to_string()]);
        assert!(drain_notifications(&rt).is_empty());
    }

    #[test]
    fn syntax_error_captured_not_panicked() {
        let mut rt = LuaRuntime::new();
        let tmp = tempfile::NamedTempFile::new().expect("tempfile");
        std::fs::write(tmp.path(), "this is not valid lua @@@").unwrap();
        let err = rt.load_init(tmp.path());
        assert!(err.is_err(), "expected syntax error");
    }

    #[test]
    fn cmd_register_and_run() {
        let rt = LuaRuntime::new();
        install_test_notify(&rt);
        rt.lua
            .load(
                r#"
                    smelt.cmd.register("hello", function()
                        smelt.notify.info("hello world")
                    end)
                "#,
            )
            .exec()
            .expect("exec");
        assert!(rt.has_command("hello"));
        assert!(rt.run_command("hello", None));
        assert_eq!(drain_notifications(&rt), vec!["hello world".to_string()]);
        assert!(!rt.run_command("unknown", None));
    }

    /// Load the upgrade plugin against a fake `smelt upgrade`. `_G.cli.status`
    /// and `_G.cli.install` are what `smelt.process.run` returns for each
    /// subcommand; `_G.cli_calls` records every call after loading, and
    /// `_G.upgrade_lock` whether the installation lock exists. Spawned
    /// work runs inline unless `_G.after_load` swaps `smelt.spawn` once the
    /// startup status read is done. The armed check timer is `_G.upgrade_check`
    /// (`_G.check_armed`), the progress poll `_G.upgrade_progress_tick`
    /// (`_G.progress_armed`), the `autoupgrade` listener `_G.settings_changed`,
    /// the `autoupgrade_channel` listener `_G.channel_changed`,
    /// the status-file watcher `_G.upgrade_watch`, the executable's
    /// `_G.exe_watch`, the banner source `_G.upgrade_banner` (rebuilt `_G.banner_refreshes`
    /// times), and the persistent stores `_G.stores`. `_G.upgrade_ready()`
    /// runs the `ready` handlers. The restart poll is
    /// `_G.upgrade_restart_tick`, every `_G.restart_poll_ms` (nil while off);
    /// `_G.idle` holds what the idle checks read, `_G.cli.config` is what
    /// `smelt config check` returns, and `_G.restarts` counts
    /// `smelt.restart()` calls.
    fn load_upgrade_plugin(rt: &LuaRuntime, setup: &str) {
        install_test_notify(rt);
        rt.lua
            .load(format!(
                r#"
                    smelt.settings = {{ autoupgrade = "auto", autoupgrade_channel = "stable" }}
                    smelt.build.version = "0.6.2"
                    smelt.build.display = "v0.6.2"
                    smelt.build.release = true
                    smelt.frontend.shows_ui = function() return true end
                    smelt.os.exe_path = function() return "/opt/smelt/bin/smelt" end
                    _G.stores = {{ last_version = {{ version = "0.6.2" }}, restart = {{}} }}
                    smelt.state.persistent = function(name)
                      assert(_G.stores[name], name)
                      local listeners = {{}}
                      return {{
                        get = function(_, key) return _G.stores[name][key] end,
                        set = function(_, key, value)
                          _G.stores[name][key] = value
                          if listeners[key] then listeners[key](value) end
                        end,
                        on_change = function(_, key, fn) listeners[key] = fn end,
                      }}
                    end
                    local ready = {{}}
                    smelt.events.on = function(name, fn)
                      if name == "ready" then ready[#ready + 1] = fn end
                    end
                    function _G.upgrade_ready() for _, fn in ipairs(ready) do fn() end end
                    smelt.banner = smelt.banner or {{}}
                    smelt.banner.source = function(_, fn) _G.upgrade_banner = fn end
                    _G.banner_refreshes = 0
                    smelt.banner.refresh = function() _G.banner_refreshes = _G.banner_refreshes + 1 end
                    smelt.timer.every = function(ms, fn)
                      if ms == 1000 then
                        _G.upgrade_progress_tick, _G.progress_armed = fn, true
                        return {{ remove = function() _G.progress_armed = false end }}
                      end
                      _G.upgrade_restart_tick, _G.restart_poll_ms = fn, ms
                      return {{ remove = function() _G.restart_poll_ms = nil end }}
                    end
                    _G.idle = {{
                      turn = false, busy = false, focused = false, idle_ms = 0, signals = {{}}, jobs = {{}},
                    }}
                    smelt.process.list = function() return _G.idle.jobs end
                    smelt.engine.state = function() return {{ turn_active = _G.idle.turn }} end
                    smelt.work = {{ is_busy = function() return _G.idle.busy end }}
                    smelt.signal.get = function(name)
                      if name == "terminal_focused" then return _G.idle.focused end
                      return _G.idle.signals[name]
                    end
                    __smelt_internal.viewers.idle_ms = function() return _G.idle.idle_ms end
                    smelt.cli.config_args = function() return {{ "--config", "/home/u/work", "--lua", "x = 1" }} end
                    _G.restarts = 0
                    smelt.restart = function(opts)
                      _G.restarts = _G.restarts + 1
                      _G.restart_now = opts ~= nil and opts.now == true
                      return smelt.reg.new(function() _G.restarts = _G.restarts - 1 end)
                    end
                    _G.check_armed = false
                    smelt.time.now_ms = function() return 1700000000000 end
                    smelt.timer.after = function(ms, fn)
                      _G.upgrade_check, _G.check_delay_ms, _G.check_armed = fn, ms, true
                      return {{ remove = function() _G.check_armed = false end }}
                    end
                    smelt.signal.on = function(name, fn)
                      if name == "settings_autoupgrade" then _G.settings_changed = fn
                      elseif name == "settings_autoupgrade_channel" then _G.channel_changed = fn
                      elseif name == "restart" then _G.restart_changed = fn
                      else error(name) end
                    end
                    smelt.fs.watch = function(path, fn, opts)
                      assert(opts.recursive == false, path)
                      assert(path == "/opt/smelt/bin", path)
                      if opts.name == "smelt" then
                        _G.exe_watch = fn
                      else
                        assert(opts.name == ".smelt-upgrade.status.json", opts.name)
                        _G.upgrade_watch = fn
                      end
                    end
                    _G.upgrade_lock = true
                    smelt.fs.stat = function(path)
                      assert(path == "/opt/smelt/bin/.smelt-upgrade.lock", path)
                      return _G.upgrade_lock and {{ kind = "file", size = 0, mtime_ms = 0 }} or nil
                    end
                    smelt.spawn = function(fn) fn() end
                    _G.cli_calls = {{}}
                    _G.cli = {{ status = {{ exit_code = 0, stdout = '{{"current":"v0.6.2","status":null}}', stderr = "" }} }}
                    smelt.process.run = function(exe, args)
                      assert(exe == "/opt/smelt/bin/smelt", exe)
                      table.insert(_G.cli_calls, table.concat(args, " "))
                      if args[1] == "config" then return _G.cli.config end
                      return _G.cli[args[2] == "status" and "status" or args[2] == "check" and "check" or "install"]
                    end
                    function _G.report(json) return {{ exit_code = 0, stdout = json, stderr = "" }} end
                    function _G.status_report(json, current)
                      return report('{{"current":"' .. (current or "v0.6.2") .. '","status":' .. json .. '}}')
                    end
                    function _G.check_report(update, auto_install, current)
                      current = current or "v0.6.2"
                      local latest = update and "v0.6.3" or current
                      return report('{{"channel":"stable","current":"' .. current .. '","latest":"' .. latest
                        .. '","update":' .. tostring(update) .. ',"auto_install":' .. tostring(auto_install or false) .. '}}')
                    end
                    _G.cli.check = check_report(true, true)
                    _G.cli.config = report("")
                    function _G.failure(stderr) return {{ exit_code = 1, stdout = "", stderr = stderr }} end
                    function _G.tick()
                      smelt.state.get("upgrade").next_check_ms = 0
                      _G.upgrade_check()
                    end
                    {setup}
                    require("smelt.plugins.upgrade")
                    if _G.after_load then _G.after_load() end
                    _G.cli_calls = {{}}
                "#
            ))
            .set_environment(
                smelt_core::lua::module::bundled_chunk_environment(&rt.lua).unwrap(),
            )
            .exec()
            .expect("load upgrade plugin");
    }

    fn lua_eval<T: mlua::FromLua>(rt: &LuaRuntime, code: &str) -> T {
        rt.lua.load(code).eval().expect(code)
    }

    fn cli_calls(rt: &LuaRuntime) -> Vec<String> {
        let calls: Vec<String> = lua_eval(rt, "return _G.cli_calls");
        rt.lua.load("_G.cli_calls = {}").exec().unwrap();
        calls
    }

    fn upgrade_banner(rt: &LuaRuntime) -> Option<String> {
        lua_eval(
            rt,
            r#"local r = _G.upgrade_banner()
            local suffix = r and r.suffix
            if type(suffix) ~= "table" then return suffix end
            local parts = {}
            for _, span in ipairs(suffix) do parts[#parts + 1] = span.text end
            return table.concat(parts)"#,
        )
    }

    const CHECK: &str = "upgrade check --policy auto --json --channel stable";
    const MANUAL_CHECK: &str = "upgrade check --json --channel stable";
    const AUTO: &str = "upgrade --background --policy auto --json --channel stable";
    const INSTALL: &str = "upgrade --background --json --channel stable";
    const UPGRADE_STATUS: &str = "upgrade status --json --channel stable";

    const CONFIG_CHECK: &str = "config check --config /home/u/work --lua x = 1";
    const INSTALLED: &str = r#"_G.cli.status = status_report('{"operation_id":"w","stage":"installed","target":"v0.6.3","running":false}', 'v0.6.3')"#;

    fn restart_poll_ms(rt: &LuaRuntime) -> Option<i64> {
        lua_eval(rt, "return _G.restart_poll_ms")
    }

    #[test]
    fn upgrade_auto_restarts_an_idle_session_once_the_user_leaves() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(&rt, &format!("{INSTALLED}; _G.idle.focused = true"));
        assert_eq!(restart_poll_ms(&rt), Some(15_000));
        assert_eq!(
            upgrade_banner(&rt).as_deref(),
            Some("→ v0.6.3  restarts when idle")
        );
        rt.lua.load("_G.upgrade_restart_tick()").exec().unwrap();
        assert!(cli_calls(&rt).is_empty(), "the user is still here");

        rt.lua.load("_G.idle.idle_ms = 600000").exec().unwrap();
        for busy in [
            "_G.idle.turn = true",
            "_G.idle.busy = true",
            "_G.idle.signals.pending_interaction = 'question'",
            "_G.idle.jobs = { { id = 'proc_1', running = true, awaited = true } }",
            "_G.idle.signals.running_agents = 2",
            "_G.idle.signals.auto_continue_status = { phase = 'scheduled' }",
        ] {
            rt.lua
                .load(format!(
                    "local saved = _G.idle
                     _G.idle = {{ turn = false, busy = false, focused = false, idle_ms = 0, signals = {{}}, jobs = {{}} }}
                     {busy}
                     _G.upgrade_restart_tick()
                     _G.idle = saved"
                ))
                .exec()
                .unwrap();
            assert!(cli_calls(&rt).is_empty(), "{busy}");
        }

        // The new process runs servers again.
        rt.lua
            .load(
                "_G.idle.jobs = { { id = 'proc_1', running = true, awaited = false } }
                 _G.upgrade_restart_tick()",
            )
            .exec()
            .unwrap();
        assert_eq!(cli_calls(&rt), [CONFIG_CHECK]);
        assert_eq!(lua_eval::<i64>(&rt, "return _G.restarts"), 1);
        assert!(drain_warnings(&rt).is_empty());
    }

    #[test]
    fn upgrade_follows_an_executable_replaced_by_another_installer() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(&rt, "_G.upgrade_lock = false");
        rt.lua
            .load(
                r#"
                _G.cli.status = status_report('null', 'v0.6.3')
                _G.exe_watch()
                "#,
            )
            .exec()
            .unwrap();
        assert_eq!(cli_calls(&rt), [UPGRADE_STATUS]);
        assert_eq!(
            upgrade_banner(&rt).as_deref(),
            Some("→ v0.6.3  restarts when idle")
        );
        assert_eq!(restart_poll_ms(&rt), Some(15_000));
    }

    #[test]
    fn upgrade_leaves_moving_to_an_older_version_to_the_user() {
        for (running, installed, automatic) in [
            ("v0.6.2", "v0.6.1", false),
            ("v0.10.0", "v0.9.9", false),
            ("v0.6.2-12-abc1234", "v0.6.2-3-def5678", false),
            ("v0.9.9", "v0.10.0", true),
            ("v0.6.2-3-def5678", "v0.6.2-12-abc1234", true),
        ] {
            let rt = LuaRuntime::new();
            load_upgrade_plugin(
                &rt,
                &format!(
                    "smelt.build.display = '{running}'; _G.cli.status = status_report('null', '{installed}')"
                ),
            );
            assert_eq!(restart_poll_ms(&rt).is_some(), automatic, "{installed}");
            let action = if automatic {
                "restarts when idle"
            } else {
                "/restart"
            };
            assert_eq!(
                upgrade_banner(&rt),
                Some(format!("→ {installed}  {action}"))
            );
        }
    }

    #[test]
    fn upgrade_reads_the_status_again_when_the_installation_changes_meanwhile() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            "_G.pending = {}
             function _G.after_load() smelt.spawn = function(fn) table.insert(_G.pending, fn) end end",
        );
        rt.lua
            .load(
                "_G.exe_watch(); _G.exe_watch(); _G.upgrade_watch()
                 while #_G.pending > 0 do table.remove(_G.pending, 1)() end",
            )
            .exec()
            .unwrap();
        assert_eq!(cli_calls(&rt), [UPGRADE_STATUS, UPGRADE_STATUS]);
    }

    #[test]
    fn upgrade_keeps_the_session_when_the_installed_version_cannot_load_the_config() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            &format!(
                "{INSTALLED}; _G.cli.config = failure('warning: x\\nerror: init.lua:3: boom\\n')"
            ),
        );
        rt.lua.load("_G.upgrade_restart_tick()").exec().unwrap();
        assert_eq!(cli_calls(&rt), [CONFIG_CHECK]);
        assert_eq!(lua_eval::<i64>(&rt, "return _G.restarts"), 0);
        assert_eq!(
            drain_warnings(&rt),
            ["v0.6.3 installed, but this session cannot restart into it: checking your config with the installed version failed: init.lua:3: boom"]
        );
        assert_eq!(restart_poll_ms(&rt), None);
        assert_eq!(upgrade_banner(&rt).as_deref(), Some("→ v0.6.3  /restart"));
    }

    #[test]
    fn upgrade_install_mode_keeps_running_sessions_on_their_version() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            &format!("smelt.settings.autoupgrade = 'install'; {INSTALLED}"),
        );
        assert_eq!(restart_poll_ms(&rt), None);
        assert_eq!(upgrade_banner(&rt).as_deref(), Some("→ v0.6.3  /restart"));

        rt.lua
            .load("smelt.settings.autoupgrade = 'auto'; _G.settings_changed()")
            .exec()
            .unwrap();
        assert_eq!(restart_poll_ms(&rt), Some(15_000));
    }

    #[test]
    fn restart_command_waits_for_commands_and_a_pause_in_typing() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            "smelt.settings.autoupgrade = 'off'; _G.idle.focused = true
             _G.idle.jobs = { { id = 'proc_1', running = true, awaited = true } }",
        );
        assert!(rt.run_command("restart", None));
        assert!(cli_calls(&rt).is_empty());
        assert_eq!(
            drain_notifications(&rt),
            ["restarts soon · 1 command running · /restart now to stop it"]
        );
        assert_eq!(
            upgrade_banner(&rt).as_deref(),
            Some("· restarts after 1 command")
        );
        assert_eq!(restart_poll_ms(&rt), Some(2_000));

        rt.lua
            .load("_G.idle.jobs = {}; _G.upgrade_restart_tick()")
            .exec()
            .unwrap();
        assert!(cli_calls(&rt).is_empty(), "the user is typing");
        rt.lua
            .load("_G.idle.idle_ms = 3000; _G.upgrade_restart_tick()")
            .exec()
            .unwrap();
        assert_eq!(cli_calls(&rt), [CONFIG_CHECK]);
        assert_eq!(lua_eval::<i64>(&rt, "return _G.restarts"), 1);
    }

    #[test]
    fn restart_command_goes_on_with_the_running_turn() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            "smelt.settings.autoupgrade = 'off'; _G.idle.turn = true",
        );
        assert!(rt.run_command("restart", None));
        assert_eq!(cli_calls(&rt), [CONFIG_CHECK]);
        assert_eq!(lua_eval::<i64>(&rt, "return _G.restarts"), 1);
        assert!(!lua_eval::<bool>(&rt, "return _G.restart_now"));
        assert_eq!(
            lua_eval::<String>(&rt, "return require('smelt.plugins.restart').waiting()"),
            "before the next model request"
        );
        // It waits for that request only once.
        rt.lua.load("_G.upgrade_restart_tick()").exec().unwrap();
        assert_eq!(lua_eval::<i64>(&rt, "return _G.restarts"), 1);

        assert!(rt.run_command("restart", Some("cancel".into())));
        assert_eq!(lua_eval::<i64>(&rt, "return _G.restarts"), 0);
    }

    #[test]
    fn restart_now_stops_running_work() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            "_G.idle.turn = true; _G.idle.signals.running_agents = 1",
        );
        assert!(rt.run_command("restart", Some("now".into())));
        assert_eq!(cli_calls(&rt), [CONFIG_CHECK]);
        assert_eq!(lua_eval::<i64>(&rt, "return _G.restarts"), 1);
        assert!(lua_eval::<bool>(&rt, "return _G.restart_now"));
    }

    #[test]
    fn restart_all_restarts_the_session_that_asks_too() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(&rt, "smelt.settings.autoupgrade = 'off'");
        assert!(rt.run_command("restart", Some("all".into())));
        assert_eq!(
            lua_eval::<i64>(&rt, "return _G.stores.restart.requested_at_ms"),
            1_700_000_000_000
        );
        assert_eq!(lua_eval::<i64>(&rt, "return _G.restarts"), 1);
    }

    #[test]
    fn restart_cancel_keeps_the_session_on_its_version() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(&rt, &format!("{INSTALLED}; _G.idle.turn = true"));
        assert!(rt.run_command("restart", None));
        assert!(rt.run_command("restart", Some("cancel".into())));
        assert_eq!(restart_poll_ms(&rt), None);
        assert_eq!(upgrade_banner(&rt).as_deref(), Some("→ v0.6.3  /restart"));
        drain_notifications(&rt);
        assert!(rt.run_command("restart", Some("cancel".into())));
        assert_eq!(drain_notifications(&rt), ["no restart is waiting"]);
    }

    #[test]
    fn upgrade_auto_installs_in_the_background_without_toasts() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            r#"
            _G.cli.install = status_report('{"operation_id":"worker","stage":"checking","channel":"stable","running":true}')
        "#,
        );
        assert_eq!(upgrade_banner(&rt), None);
        rt.lua.load("_G.tick()").exec().unwrap();
        assert_eq!(cli_calls(&rt), [CHECK, AUTO]);
        rt.lua.load(r#"
            _G.cli.status = status_report('{"operation_id":"worker","stage":"installed","target":"v0.6.3","running":false}', 'v0.6.3')
            _G.upgrade_progress_tick()
            _G.upgrade_progress_tick()
        "#).exec().unwrap();
        assert_eq!(cli_calls(&rt), [UPGRADE_STATUS]);
        assert_eq!(
            upgrade_banner(&rt).as_deref(),
            Some("→ v0.6.3  restarts when idle")
        );
        assert!(drain_notifications(&rt).is_empty());
        assert!(drain_warnings(&rt).is_empty());
        assert!(drain_errors(&rt).is_empty());
    }

    #[test]
    fn upgrade_automatic_checks_do_not_start_installer_without_eligible_update() {
        for (update, auto_install) in [(false, false), (true, false)] {
            let rt = LuaRuntime::new();
            load_upgrade_plugin(
                &rt,
                &format!("_G.cli.check = check_report({update}, {auto_install})"),
            );
            rt.lua
                .load("_G.tick(); assert(not _G.progress_armed)")
                .exec()
                .unwrap();
            assert_eq!(cli_calls(&rt), [CHECK]);
            assert!(drain_notifications(&rt).is_empty());
            assert!(drain_warnings(&rt).is_empty());
        }
    }

    #[test]
    fn upgrade_background_failures_stay_quiet_and_use_short_banner() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            r#"
            _G.cli.install = status_report('{"operation_id":"worker","stage":"checking","running":true}')
            _G.cli.status = status_report('{"operation_id":"worker","stage":"failed","running":false,"error":"long failure details"}')
        "#,
        );
        rt.lua
            .load("_G.tick(); _G.upgrade_progress_tick()")
            .exec()
            .unwrap();
        assert_eq!(cli_calls(&rt), [CHECK, AUTO, UPGRADE_STATUS]);
        assert_eq!(
            upgrade_banner(&rt).as_deref(),
            Some("· upgrade failed · /upgrade status")
        );
        assert!(drain_notifications(&rt).is_empty());
        assert!(drain_warnings(&rt).is_empty());
        assert!(drain_errors(&rt).is_empty());
    }

    #[test]
    fn upgrade_unstable_failure_reports_the_cargo_error_not_the_exit_summary() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            r#"
                smelt.settings.autoupgrade_channel = "unstable"
                _G.cli.install = failure("building main@26c57bd with cargo install; this may take a few minutes...\nwarning: spurious network error: retrying\r\nerror: unexpected argument '--package' found\r\n\nUsage: cargo install [OPTIONS] [CRATE[@<VER>]]...\nerror: cargo install: unexpected argument '--package' found\n")
            "#,
        );

        assert!(rt.run_command("upgrade", None));
        assert_eq!(
            cli_calls(&rt),
            ["upgrade --background --json --channel unstable"]
        );
        assert_eq!(
            drain_warnings(&rt),
            ["upgrade request failed: cargo install: unexpected argument '--package' found"]
        );
        assert_eq!(upgrade_banner(&rt), None);
    }

    #[test]
    fn upgrade_notify_mode_announces_each_version_once_and_never_installs() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            r#"smelt.settings.autoupgrade = "notify"; _G.cli.check = check_report(true, false)"#,
        );

        rt.lua.load("_G.tick(); _G.tick()").exec().unwrap();

        assert_eq!(cli_calls(&rt), [CHECK, CHECK]);
        assert_eq!(
            drain_notifications(&rt),
            ["update v0.6.3 available, run /upgrade"]
        );
        assert_eq!(upgrade_banner(&rt).as_deref(), Some("→ v0.6.3  /upgrade"));

        rt.lua
            .load(r#"smelt.settings.autoupgrade = "off"; _G.settings_changed()"#)
            .exec()
            .unwrap();
        assert!(!lua_eval::<bool>(&rt, "return _G.check_armed"));
        assert!(cli_calls(&rt).is_empty());
    }

    #[test]
    fn upgrade_channel_switch_drops_the_old_result_and_checks_now() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(&rt, "_G.cli.check = check_report(true, false)");
        rt.lua.load("_G.tick()").exec().unwrap();
        assert_eq!(cli_calls(&rt), [CHECK]);
        assert_eq!(upgrade_banner(&rt).as_deref(), Some("→ v0.6.3  /upgrade"));
        assert_eq!(lua_eval::<i64>(&rt, "return _G.check_delay_ms"), 3_600_000);

        rt.lua
            .load(
                r#"
                    smelt.settings.autoupgrade_channel = "unstable"
                    _G.cli.check = report('{"channel":"unstable","current":"v0.6.2","latest":"main@abc1234","update":true,"auto_install":false}')
                    _G.channel_changed()
                "#,
            )
            .exec()
            .unwrap();
        assert_eq!(upgrade_banner(&rt), None);
        assert_eq!(lua_eval::<i64>(&rt, "return _G.check_delay_ms"), 0);

        rt.lua.load("_G.upgrade_check()").exec().unwrap();
        assert_eq!(
            cli_calls(&rt),
            ["upgrade check --policy auto --json --channel unstable"]
        );
        assert_eq!(
            upgrade_banner(&rt).as_deref(),
            Some("→ main@abc1234  /upgrade")
        );

        // Publishing the channel the last check used changes nothing.
        rt.lua.load("_G.channel_changed()").exec().unwrap();
        assert_eq!(lua_eval::<i64>(&rt, "return _G.check_delay_ms"), 3_600_000);
    }

    #[test]
    fn upgrade_drops_a_check_that_finishes_after_a_channel_switch() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            r#"
                _G.cli.check = check_report(true, false)
                _G.after_load = function()
                  local run = smelt.process.run
                  smelt.process.run = function(exe, args)
                    if args[2] == "check" then smelt.settings.autoupgrade_channel = "unstable" end
                    return run(exe, args)
                  end
                end
            "#,
        );
        rt.lua.load("_G.tick()").exec().unwrap();
        assert_eq!(cli_calls(&rt), [CHECK]);
        assert_eq!(upgrade_banner(&rt), None);
    }

    #[test]
    fn upgrade_idle_session_only_waits_for_the_next_hourly_check() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(&rt, "_G.cli.check = check_report(false, false)");
        assert_eq!(lua_eval::<i64>(&rt, "return _G.check_delay_ms"), 0);
        assert!(!lua_eval::<bool>(&rt, "return _G.progress_armed or false"));

        rt.lua.load("_G.tick()").exec().unwrap();
        assert_eq!(cli_calls(&rt), [CHECK]);
        assert!(lua_eval::<bool>(&rt, "return _G.check_armed"));
        assert_eq!(lua_eval::<i64>(&rt, "return _G.check_delay_ms"), 3_600_000);

        rt.lua
            .load(r#"smelt.settings.autoupgrade = "off"; _G.settings_changed()"#)
            .exec()
            .unwrap();
        assert!(!lua_eval::<bool>(&rt, "return _G.check_armed"));
        rt.lua
            .load(r#"smelt.settings.autoupgrade = "notify"; _G.settings_changed()"#)
            .exec()
            .unwrap();
        assert!(lua_eval::<bool>(&rt, "return _G.check_armed"));
        assert!(lua_eval::<i64>(&rt, "return _G.check_delay_ms") > 3_500_000);
        assert!(cli_calls(&rt).is_empty());
    }

    #[test]
    fn upgrade_follows_installations_announced_by_the_status_file() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(&rt, r#"smelt.settings.autoupgrade = "off""#);
        assert!(!lua_eval::<bool>(&rt, "return _G.check_armed"));

        rt.lua.load(r#"
            _G.cli.status = status_report('{"operation_id":"shell","running":true,"stage":"downloading","channel":"stable","target":"v0.6.3"}')
            _G.upgrade_watch()
        "#).exec().unwrap();
        assert_eq!(cli_calls(&rt), [UPGRADE_STATUS]);
        assert!(lua_eval::<bool>(&rt, "return _G.progress_armed"));
        assert_eq!(
            upgrade_banner(&rt).as_deref(),
            Some("→ v0.6.3  downloading")
        );

        rt.lua.load(r#"
            _G.cli.status = status_report('{"operation_id":"shell","running":false,"stage":"installed","channel":"stable","target":"v0.6.3"}', 'v0.6.3')
            _G.upgrade_progress_tick()
        "#).exec().unwrap();
        assert_eq!(cli_calls(&rt), [UPGRADE_STATUS]);
        assert!(!lua_eval::<bool>(&rt, "return _G.progress_armed"));
        assert_eq!(upgrade_banner(&rt).as_deref(), Some("→ v0.6.3  /restart"));
    }

    #[test]
    fn upgrade_startup_shows_shared_status_without_waiting_for_a_poll() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            r#"_G.cli.status = status_report('{"operation_id":"other","running":false,"stage":"failed","error":"boom"}')"#,
        );
        assert_eq!(
            upgrade_banner(&rt).as_deref(),
            Some("· upgrade failed · /upgrade status")
        );
        assert!(!lua_eval::<bool>(&rt, "return _G.progress_armed or false"));
    }

    #[test]
    fn upgrade_startup_skips_the_status_read_where_no_upgrade_ran() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            r#"
                _G.upgrade_lock = false
                _G.after_load = function() _G.startup_calls = #_G.cli_calls end
            "#,
        );
        assert_eq!(lua_eval::<i64>(&rt, "return _G.startup_calls"), 0);
        assert_eq!(upgrade_banner(&rt), None);
    }

    #[test]
    fn upgrade_commands_report_every_outcome_without_extra_notifications() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            r#"
            _G.cli.check = check_report(false, false)
        "#,
        );
        assert!(rt.run_command("upgrade", Some("check".into())));
        assert_eq!(cli_calls(&rt), [MANUAL_CHECK]);
        assert_eq!(drain_notifications(&rt), ["smelt is up to date (v0.6.2)"]);
        rt.lua.load(r#"
            _G.cli.install = status_report('{"stage":"installed","target":"v0.6.3","running":false}', 'v0.6.3')
        "#).exec().unwrap();
        assert!(rt.run_command("upgrade", None));
        assert_eq!(cli_calls(&rt), [INSTALL]);
        assert_eq!(
            upgrade_banner(&rt).as_deref(),
            Some("→ v0.6.3  restarts when idle")
        );
        assert_eq!(drain_notifications(&rt).len(), 1);
        rt.lua
            .load(
                r#"
            _G.cli.check = failure("error: github returned 503 Service Unavailable\n")
        "#,
            )
            .exec()
            .unwrap();
        assert!(rt.run_command("upgrade", Some("check".into())));
        assert_eq!(
            drain_warnings(&rt),
            ["upgrade check failed: github returned 503 Service Unavailable"]
        );
        assert!(drain_errors(&rt).is_empty());
    }

    #[test]
    fn upgrade_manual_request_is_not_lost_behind_quiet_poll() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            r#"
            smelt.settings.autoupgrade = "off"
            _G.cli.install = status_report('{"operation_id":"new-worker","stage":"checking","running":true}')
            _G.pending = {}
            function _G.after_load() smelt.spawn = function(fn) table.insert(_G.pending, fn) end end
        "#,
        );
        rt.lua.load(r#"_G.upgrade_watch()"#).exec().unwrap();
        assert!(rt.run_command("upgrade", None));
        assert!(drain_notifications(&rt).is_empty());
        rt.lua
            .load("assert(#_G.pending == 1); table.remove(_G.pending, 1)()")
            .exec()
            .unwrap();
        assert_eq!(cli_calls(&rt), [UPGRADE_STATUS]);
        rt.lua
            .load("assert(#_G.pending == 1); table.remove(_G.pending, 1)()")
            .exec()
            .unwrap();
        assert_eq!(cli_calls(&rt), [INSTALL]);
        assert_eq!(lua_eval::<usize>(&rt, "return #_G.pending"), 0);
        assert_eq!(drain_notifications(&rt).len(), 1);
    }

    #[test]
    fn upgrade_manual_check_runs_in_worker_and_failure_remains_visible() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            r#"
            _G.cli.install = status_report('{"operation_id":"worker","running":true,"stage":"checking","channel":"stable"}')
        "#,
        );
        assert!(rt.run_command("upgrade", None));
        assert_eq!(cli_calls(&rt), [INSTALL]);
        assert_eq!(
            upgrade_banner(&rt).as_deref(),
            Some("· checking for updates")
        );
        drain_notifications(&rt);
        rt.lua.load(r#"
            _G.cli.status = status_report('{"operation_id":"worker","running":false,"stage":"failed","channel":"stable","error":"github returned 503"}')
            _G.upgrade_progress_tick()
            _G.upgrade_progress_tick()
        "#).exec().unwrap();
        assert_eq!(cli_calls(&rt), [UPGRADE_STATUS]);
        assert_eq!(
            drain_errors(&rt),
            ["smelt (stable): failed: github returned 503"]
        );
        assert!(upgrade_banner(&rt).unwrap().contains("failed"));
        // An explicit retry starts a fresh worker after the failed one released its lock.
        assert!(rt.run_command("upgrade", None));
        assert_eq!(cli_calls(&rt), [INSTALL]);
    }

    #[test]
    fn standalone_check_does_not_block_manual_installation() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            r#"
            _G.cli.install = status_report('{"operation_id":"installer","stage":"checking","running":true}')
            _G.pending = {}
            function _G.after_load() smelt.spawn = function(fn) table.insert(_G.pending, fn) end end
        "#,
        );
        assert!(rt.run_command("upgrade", Some("check".into())));
        assert!(rt.run_command("upgrade", None));
        rt.lua
            .load("assert(#_G.pending == 2); table.remove(_G.pending, 2)()")
            .exec()
            .unwrap();
        assert_eq!(cli_calls(&rt), [INSTALL]);
        rt.lua.load("table.remove(_G.pending, 1)()").exec().unwrap();
        assert_eq!(cli_calls(&rt), [MANUAL_CHECK]);
        assert_eq!(
            lua_eval::<String>(
                &rt,
                "return smelt.state.get('upgrade').snapshot.status.operation_id"
            ),
            "installer"
        );
        assert!(drain_warnings(&rt).is_empty());
        assert!(drain_errors(&rt).is_empty());
    }

    #[test]
    fn upgrade_retries_even_when_cached_snapshot_still_says_running() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            r#"
            _G.cli.install = status_report('{"operation_id":"old-worker","stage":"checking","running":true}')
        "#,
        );
        assert!(rt.run_command("upgrade", None));
        rt.lua.load(r#"
            _G.cli.install = status_report('{"operation_id":"new-worker","stage":"checking","running":true}')
        "#).exec().unwrap();
        assert!(rt.run_command("upgrade", None));
        assert_eq!(cli_calls(&rt), [INSTALL, INSTALL]);
        assert_eq!(
            lua_eval::<String>(
                &rt,
                "return smelt.state.get('upgrade').snapshot.status.operation_id"
            ),
            "new-worker"
        );
        assert_eq!(drain_notifications(&rt).len(), 2);
    }

    #[test]
    fn standalone_check_does_not_start_or_observe_shared_work() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(&rt, "");
        assert!(rt.run_command("upgrade", Some("check".into())));
        assert_eq!(drain_notifications(&rt).len(), 1);
        rt.lua
            .load(
                "assert(not _G.progress_armed); assert(smelt.state.get('upgrade').observed == nil)",
            )
            .exec()
            .unwrap();
        assert_eq!(cli_calls(&rt), [MANUAL_CHECK]);
        assert!(drain_notifications(&rt).is_empty());
        assert!(drain_warnings(&rt).is_empty());
    }

    #[test]
    fn upgrade_follows_shared_progress_and_announces_completion_once() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            r#"
            _G.cli.install = status_report('{"operation_id":"other-session","running":true,"stage":"downloading","channel":"unstable","target":"main@abc1234","downloaded_bytes":1048576,"total_bytes":2097152}')
        "#,
        );
        assert!(rt.run_command("upgrade", None));
        assert_eq!(cli_calls(&rt), [INSTALL]);
        assert_eq!(
            upgrade_banner(&rt).as_deref(),
            Some("→ main@abc1234  downloading 50%")
        );
        assert!(drain_errors(&rt).is_empty());
        drain_notifications(&rt);

        rt.lua.load(r#"
            _G.cli.status = status_report('{"operation_id":"other-session","running":false,"stage":"installed","channel":"unstable","target":"v0.6.3-1-abc1234"}', 'v0.6.3-1-abc1234')
            _G.upgrade_progress_tick()
            _G.upgrade_progress_tick()
        "#).exec().unwrap();
        assert_eq!(cli_calls(&rt), [UPGRADE_STATUS]);
        assert_eq!(
            drain_notifications(&rt),
            ["v0.6.3-1-abc1234 (unstable): installed, run /restart to use it"]
        );
        assert_eq!(
            upgrade_banner(&rt).as_deref(),
            Some("→ v0.6.3-1-abc1234  restarts when idle")
        );
    }

    #[test]
    fn upgrade_status_view_refreshes_without_starting_or_cancelling_installation() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            r#"
            smelt.buf.new = function(opts)
              assert(opts.readonly)
              return {
                set_source = function() end,
                set_lines = function() _G.status_updates = (_G.status_updates or 0) + 1 end,
              }
            end
            smelt.ui.text = function()
              return {
                configure = function() end,
                set_renderer = function() end,
                content_width = function() return 60 end,
              }
            end
            smelt.dialog.new = function(spec)
              assert(spec.title == "upgrade")
              _G.close_status = spec.on_close
            end
            _G.cli.status = status_report('{"operation_id":"worker","running":true,"stage":"building","channel":"unstable","target":"main@abc1234","activity":"Compiling smelt-tui"}')
        "#,
        );
        assert!(rt.run_command("upgrade", Some("status".into())));
        assert_eq!(cli_calls(&rt), [UPGRADE_STATUS]);
        // The view paints once on open and once when the status arrives.
        assert_eq!(lua_eval::<u32>(&rt, "return _G.status_updates"), 2);
        rt.lua.load(r#"
            _G.cli.status = status_report('{"operation_id":"worker","running":false,"stage":"interrupted","channel":"unstable","target":"main@abc1234"}')
            _G.upgrade_progress_tick()
            _G.close_status()
            _G.upgrade_progress_tick()
        "#).exec().unwrap();
        assert_eq!(cli_calls(&rt), [UPGRADE_STATUS]);
        assert_eq!(lua_eval::<u32>(&rt, "return _G.status_updates"), 3);
        assert_eq!(
            drain_warnings(&rt),
            ["main@abc1234 (unstable): interrupted, run /upgrade to retry"]
        );
        assert!(drain_errors(&rt).is_empty());
    }

    #[test]
    fn changelog_shows_offline_notes_and_keeps_cached_releases_on_refresh_failure() {
        let rt = LuaRuntime::new();
        load_upgrade_plugin(
            &rt,
            r#"
            smelt.buf.new = function()
              return { set_source = function(_, text) _G.notes = text end }
            end
            smelt.ui.text = function() return { configure = function() end } end
            smelt.dialog.new = function() end
            _G.upgrade_lock = false
            smelt.task.external = function()
              if not _G.snapshot then
                _G.snapshot = true
                return { refresh = true, releases = {
                  {version='0.6.3',new=true,notes='Newest',date='2026-01-01'},
                  {version='0.6.2',running=true,notes='Installed',date='2025-12-31'},
                } }
              end
              _G.before_refresh = _G.notes
              return {}
            end
            "#,
        );
        assert!(rt.run_command("changelog", None));
        let notes = lua_eval::<String>(&rt, "return _G.before_refresh");
        assert!(notes.contains("new\n\nNewest"));
        assert!(notes.contains("running\n\nInstalled"));
        assert_eq!(lua_eval::<String>(&rt, "return _G.notes"), notes);
    }

    #[test]
    fn upgrade_banner_names_the_previous_version_on_the_first_launch_after_a_change() {
        for (release, running, seen, banner, recorded) in [
            (
                true,
                "0.6.2",
                Some("0.6.1"),
                Some("· updated from v0.6.1 · /changelog"),
                "0.6.2",
            ),
            (
                true,
                "0.6.2",
                Some("0.7.0"),
                Some("· updated from v0.7.0 · /changelog"),
                "0.6.2",
            ),
            (true, "0.6.2", Some("0.6.2"), None, "0.6.2"),
            (true, "0.6.2", None, None, "0.6.2"),
            (false, "0.0.0-dev", Some("0.6.1"), None, "0.6.1"),
        ] {
            let rt = LuaRuntime::new();
            let seen = seen.map_or("nil".to_string(), |seen| format!("{seen:?}"));
            load_upgrade_plugin(
                &rt,
                &format!(
                    r#"smelt.build.release = {release}; smelt.build.version = "{running}"; _G.stores.last_version = {{ version = {seen} }}"#
                ),
            );
            assert_eq!(
                upgrade_banner(&rt).as_deref(),
                banner,
                "{running} after {seen}"
            );
            rt.lua.load("_G.upgrade_ready()").exec().unwrap();
            assert_eq!(
                lua_eval::<String>(&rt, "return _G.stores.last_version.version"),
                recorded
            );
        }
    }

    #[test]
    fn keymap_register_and_run() {
        let rt = LuaRuntime::new();
        install_test_notify(&rt);
        rt.lua
            .load(
                r#"
                    smelt.keymap.set("n", "<C-g>", function()
                        smelt.notify.info("ctrl-g")
                    end)
                "#,
            )
            .exec()
            .expect("exec");
        assert_eq!(
            run_global(&rt, "<C-g>", Some("Normal"), &[]),
            KeymapResult::Consumed
        );
        assert_eq!(drain_notifications(&rt), vec!["ctrl-g".to_string()]);
        assert_eq!(
            run_global(&rt, "<C-g>", Some("Insert"), &[]),
            KeymapResult::NoBinding
        );
        assert_eq!(
            run_global(&rt, "<C-x>", Some("Normal"), &[]),
            KeymapResult::NoBinding
        );
    }

    #[test]
    fn retire_clears_tui_surfaces() {
        // Retirement across core (cmd) + TUI (keymap) registries. Catches the
        // case where a new surface is added to `LuaShared` and someone
        // forgets to extend `LuaShared::retire`.
        let tmp = tempfile::tempdir().unwrap();
        let init = tmp.path().join("init.lua");
        std::fs::write(
            &init,
            r#"
                smelt.cmd.register("plug_cmd", function() end)
                smelt.keymap.set("n", "<F9>", function() end)
            "#,
        )
        .unwrap();

        let mut rt = LuaRuntime::new();
        rt.load_init(&init).expect("load init.lua");

        let shared = rt.shared.clone();
        assert!(shared.commands.lock().unwrap().contains("plug_cmd"));
        let has_user_chord = |k: &Keymaps| k.effective("").iter().any(|row| row.chord == "<F9>");
        assert!(has_user_chord(&shared.keymaps()));

        smelt_core::lua::PartRuntime::retire(&rt);

        assert!(!shared.commands.lock().unwrap().contains("plug_cmd"));
        assert!(!has_user_chord(&shared.keymaps()));
    }

    #[test]
    fn keymap_wildcard_mode() {
        let rt = LuaRuntime::new();
        install_test_notify(&rt);
        rt.lua
            .load(
                r#"
                    smelt.keymap.set("", "<C-h>", function()
                        smelt.notify.info("any-mode")
                    end)
                "#,
            )
            .exec()
            .expect("exec");
        assert_eq!(
            run_global(&rt, "<C-h>", Some("Normal"), &[]),
            KeymapResult::Consumed
        );
        assert_eq!(drain_notifications(&rt), vec!["any-mode".to_string()]);
        assert_eq!(
            run_global(&rt, "<C-h>", Some("Insert"), &[]),
            KeymapResult::Consumed
        );
        assert_eq!(run_global(&rt, "<C-h>", None, &[]), KeymapResult::Consumed);
    }

    #[test]
    fn keymap_leader_applies_to_subsequent_registrations() {
        let rt = LuaRuntime::new();
        install_test_notify(&rt);
        rt.lua
            .load(
                r#"
                    smelt.keymap.set_leader("<space>")
                    smelt.keymap.set("n", "<leader>r", function() smelt.notify.info("resume") end)
                "#,
            )
            .exec()
            .expect("exec");
        assert_eq!(
            run_global(&rt, " r", Some("Normal"), &[]),
            KeymapResult::Consumed
        );
        let listed: bool = rt
            .lua
            .load(
                r#"
                    for _, row in ipairs(smelt.keymap.list({ scope = "" })) do
                        if row.chord == "<space>r" then return true end
                    end
                    return false
                "#,
            )
            .eval()
            .unwrap();
        assert!(listed, "the leader expands at registration");
        let leader: String = rt.lua.load("return smelt.keymap.leader()").eval().unwrap();
        assert_eq!(leader, "<space>");
        assert_eq!(
            run_global(&rt, "\\r", Some("Normal"), &[]),
            KeymapResult::NoBinding
        );
    }

    #[test]
    fn keymap_list_includes_optional_description() {
        let rt = LuaRuntime::new();
        rt.lua
            .load(
                r#"
                    smelt.keymap.set("n", "gd", function() end, { description = "go to definition" })
                    smelt.keymap.set("", "?", function() end)
                "#,
            )
            .exec()
            .expect("exec");

        let rows: mlua::Table = rt
            .lua
            .load(r#"return smelt.keymap.list({ scope = "" })"#)
            .eval()
            .unwrap();
        let mut found_desc = false;
        let mut found_without_desc = false;
        for row in rows.sequence_values::<mlua::Table>() {
            let row = row.unwrap();
            let chord: String = row.get("chord").unwrap();
            let desc: Option<String> = row.get("description").unwrap();
            if chord == "gd" {
                assert_eq!(desc.as_deref(), Some("go to definition"));
                found_desc = true;
            }
            if chord == "?" {
                assert_eq!(desc, None);
                found_without_desc = true;
            }
        }
        assert!(found_desc);
        assert!(found_without_desc);
    }

    #[test]
    fn keymap_prefixes_returns_effective_mode_filtered_rows() {
        let rt = LuaRuntime::new();
        rt.lua
            .load(
                r#"
                    smelt.keymap.set_leader("<space>")
                    smelt.keymap.set("", "<leader>g", function() end, { description = "global" })
                    smelt.keymap.set("n", "<leader>r", function() end, { description = "run" })
                    smelt.keymap.set("i", "<leader>i", function() end, { description = "insert" })
                "#,
            )
            .exec()
            .expect("exec");

        let rows: mlua::Table = rt
            .lua
            .load(r#"return smelt.keymap.prefixes("<space>", "normal")"#)
            .eval()
            .unwrap();
        let first: mlua::Table = rows.get(1).unwrap();
        let second: mlua::Table = rows.get(2).unwrap();
        assert_eq!(first.get::<String>("suffix").unwrap(), "g");
        assert_eq!(first.get::<String>("description").unwrap(), "global");
        assert_eq!(second.get::<String>("suffix").unwrap(), "r");
        assert_eq!(second.get::<String>("description").unwrap(), "run");
        assert_eq!(rows.raw_len(), 2);

        let insert_rows: mlua::Table = rt
            .lua
            .load(r#"return smelt.keymap.prefixes("<space>", "insert")"#)
            .eval()
            .unwrap();
        assert_eq!(insert_rows.raw_len(), 2);
        let insert_second: mlua::Table = insert_rows.get(2).unwrap();
        assert_eq!(insert_second.get::<String>("suffix").unwrap(), "i");
    }

    #[test]
    fn keymap_prefixes_report_next_key_of_longer_chords() {
        let rt = LuaRuntime::new();
        rt.lua
            .load(
                r#"
                    smelt.keymap.set_leader("<space>")
                    smelt.keymap.set("n", "<leader><C-w>v", function() end)
                    smelt.keymap.set("n", "<leader>g", function() end)
                "#,
            )
            .exec()
            .expect("exec");

        let rows: mlua::Table = rt
            .lua
            .load(r#"return smelt.keymap.prefixes("<space>", "n")"#)
            .eval()
            .unwrap();
        let first: mlua::Table = rows.get(1).unwrap();
        let second: mlua::Table = rows.get(2).unwrap();
        assert_eq!(first.get::<String>("suffix").unwrap(), "<C-w>v");
        assert_eq!(first.get::<String>("key").unwrap(), "<C-w>");
        assert_eq!(second.get::<String>("key").unwrap(), "g");
    }

    #[test]
    fn keymap_prefixes_prefers_mode_specific_over_global_same_chord() {
        let rt = LuaRuntime::new();
        rt.lua
            .load(
                r#"
                    smelt.keymap.set_leader("<space>")
                    smelt.keymap.set("", "<leader>r", function() end, { description = "global" })
                    smelt.keymap.set("n", "<leader>r", function() end, { description = "normal" })
                "#,
            )
            .exec()
            .expect("exec");

        let rows: mlua::Table = rt
            .lua
            .load(r#"return smelt.keymap.prefixes("<space>", "n")"#)
            .eval()
            .unwrap();
        assert_eq!(rows.raw_len(), 1);
        let first: mlua::Table = rows.get(1).unwrap();
        assert_eq!(first.get::<String>("chord").unwrap(), "<space>r");
        assert_eq!(first.get::<String>("suffix").unwrap(), "r");
        assert_eq!(first.get::<String>("mode").unwrap(), "n");
        assert_eq!(first.get::<String>("description").unwrap(), "normal");
    }

    #[test]
    fn keymap_accepts_plugin_friendly_spellings() {
        // Canonicalization at registration closes the shorthand → bracket-form gap.
        let rt = LuaRuntime::new();
        install_test_notify(&rt);
        rt.lua
            .load(
                r#"
                    for _, mode in ipairs({ "normal", "insert", "visual" }) do
                        smelt.keymap.set(mode, "c-r", function()
                            smelt.notify.info("history: " .. mode)
                        end)
                    end
                "#,
            )
            .exec()
            .expect("exec");
        assert_eq!(
            run_global(&rt, "<C-r>", Some("Normal"), &[]),
            KeymapResult::Consumed
        );
        assert_eq!(
            run_global(&rt, "<C-r>", Some("Insert"), &[]),
            KeymapResult::Consumed
        );
        assert_eq!(
            run_global(&rt, "<C-r>", Some("Visual"), &[]),
            KeymapResult::Consumed
        );
        let msgs = drain_notifications(&rt);
        assert_eq!(msgs.len(), 3);
    }

    #[test]
    fn keymap_chord_sequence_registers_canonical_form() {
        // Dispatcher matches against canonical concatenated form.
        let rt = LuaRuntime::new();
        install_test_notify(&rt);
        rt.lua
            .load(
                r#"
                    smelt.keymap.set("", "<Esc><Esc>", function() smelt.notify.info("esc-esc") end)
                    smelt.keymap.set("n", "gd", function() smelt.notify.info("go-def") end)
                "#,
            )
            .exec()
            .expect("exec");
        assert_eq!(
            run_global(&rt, "<Esc><Esc>", Some("Normal"), &[]),
            KeymapResult::Consumed
        );
        assert_eq!(
            run_global(&rt, "gd", Some("Normal"), &[]),
            KeymapResult::Consumed
        );
        // Single-key prefix of a multi-key chord must not fire on its own.
        assert_eq!(
            run_global(&rt, "g", Some("Normal"), &[]),
            KeymapResult::NoBinding
        );
        let msgs = drain_notifications(&rt);
        assert_eq!(msgs, vec!["esc-esc", "go-def"]);
    }

    #[test]
    fn chord_has_longer_detects_prefix_matches() {
        let rt = LuaRuntime::new();
        rt.lua
            .load(
                r#"
                    smelt.keymap.set("", "<Esc><Esc>", function() end)
                    smelt.keymap.set("n", "gd", function() end)
                "#,
            )
            .exec()
            .expect("exec");
        assert!(rt
            .shared()
            .keymaps()
            .has_longer(&global_frames(Some("Normal")), "<Esc>"));
        assert!(rt
            .shared()
            .keymaps()
            .has_longer(&global_frames(Some("Normal")), "g"));
        // Exact sequences are not strict prefixes (they fire via `run_keymap`).
        assert!(!rt
            .shared()
            .keymaps()
            .has_longer(&global_frames(Some("Normal")), "<Esc><Esc>"));
        assert!(!rt
            .shared()
            .keymaps()
            .has_longer(&global_frames(Some("Normal")), "gd"));
        assert!(!rt
            .shared()
            .keymaps()
            .has_longer(&global_frames(Some("Normal")), "j"));
        // Mode-specific chord `gd` (Normal only) doesn't surface in Insert.
        assert!(!rt
            .shared()
            .keymaps()
            .has_longer(&global_frames(Some("Insert")), "g"));
        // Global-mode chord surfaces in every mode.
        assert!(rt
            .shared()
            .keymaps()
            .has_longer(&global_frames(Some("Insert")), "<Esc>"));
        // Without vim only global-mode chords can fire, so only they pend.
        assert!(!rt.shared().keymaps().has_longer(&global_frames(None), "g"));
        assert!(rt
            .shared()
            .keymaps()
            .has_longer(&global_frames(None), "<Esc>"));
    }

    #[test]
    fn keymap_chord_handler_receives_ctx_table() {
        // Multi-key handlers receive a context table with state captured at the first key.
        let rt = LuaRuntime::new();
        install_test_notify(&rt);
        rt.lua
            .load(
                r#"
                    smelt.keymap.set("", "<Esc><Esc>", function(ctx)
                        smelt.notify.info("mode=" .. tostring(ctx.vim_mode_at_chord_start))
                    end)
                "#,
            )
            .exec()
            .expect("exec");
        let ctx_pairs: Vec<(&str, String)> =
            vec![("vim_mode_at_chord_start", "insert".to_string())];
        assert_eq!(
            run_global(&rt, "<Esc><Esc>", Some("Normal"), &ctx_pairs),
            KeymapResult::Consumed
        );
        let msgs = drain_notifications(&rt);
        assert_eq!(msgs, vec!["mode=insert"]);
    }

    #[test]
    fn keymap_set_errors_on_bad_input() {
        let rt = LuaRuntime::new();
        let err = rt
            .lua
            .load(r#"smelt.keymap.set("bogus", "c-r", function() end)"#)
            .exec()
            .expect_err("should error on unknown mode");
        assert!(format!("{err}").contains("unknown mode"), "err: {err}");
        for chord in ["c-wtf", "ctrl-", "ctrl-bogus-x", "<C-wtf>"] {
            let err = rt
                .lua
                .load(format!(
                    r#"smelt.keymap.set("n", "{chord}", function() end)"#
                ))
                .exec()
                .expect_err("should error on unknown chord");
            assert!(format!("{err}").contains("unknown chord"), "err: {err}");
        }
        for chord in ["-", "g-", "<C-->", "<c><->wtf"] {
            rt.lua
                .load(format!(
                    r#"smelt.keymap.set("n", "{chord}", function() end)"#
                ))
                .exec()
                .unwrap();
        }
    }

    #[test]
    fn callback_error_surfaces_without_panic() {
        let rt = LuaRuntime::new();
        install_test_notify(&rt);
        rt.lua
            .load(
                r#"
                    smelt.cmd.register("broken", function()
                        error("kaboom")
                    end)
                "#,
            )
            .exec()
            .expect("exec");
        assert!(rt.run_command("broken", None));
        let errs = drain_errors(&rt);
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("broken"), "err: {}", errs[0]);
    }
}
