//! UiHost-tier Lua API bindings (require a terminal UI context).
//! Host-tier bindings are registered first via `smelt_core::lua::api::register_host_api`.

mod buf;
pub(crate) mod confirm;
mod dialog;
mod editor;
mod engine;
mod history;
pub(crate) mod image;
mod input;
pub(super) mod keymap;
mod layout;
mod model;
mod overlay;
pub(crate) mod overlay_layout;
mod paint;
mod prompt;
mod references;
mod session;
mod settings;
pub(crate) mod terminal;
pub(crate) mod text;
pub(crate) mod theme;
pub(crate) mod transcript;
pub(crate) mod vim;
pub(crate) mod win;
mod work;
mod workspace;
mod worktree;

use super::{LuaRuntime, LuaShared};
use mlua::prelude::*;
use smelt_core::lua::doc::{record_module_doc, ApiVisibility, Tier};
use smelt_core::lua::module::LuaMod;
use std::sync::Arc;

/// Identifier for the current alpha Lua API, exposed as `smelt.api_version`.
pub const API_VERSION: &str = "1";

/// Build identity, exposed as `smelt.build`. `version` is sourced from
/// `CARGO_PKG_VERSION` (for programmatic semver comparison); the rest come
/// from the build script (`build.rs`). `DISPLAY` is the single canonical
/// user-facing identity string consumed by the banner, `/version`,
/// `/upgrade`, and `--version`.
pub(crate) const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const BUILD_SHA: &str = env!("SMELT_BUILD_SHA");
pub(crate) const BUILD_DATE: &str = env!("SMELT_BUILD_DATE");
pub const BUILD_TARGET: &str = env!("SMELT_TARGET");
pub const BUILD_TAG: &str = env!("SMELT_BUILD_TAG");
pub(crate) const BUILD_COMMITS: &str = env!("SMELT_BUILD_COMMITS");
pub(crate) const BUILD_DIRTY: &str = env!("SMELT_BUILD_DIRTY");
pub const DISPLAY: &str = env!("SMELT_DISPLAY");
/// Package version committed in manifests. Release runners replace it with
/// the tag version, so any other value marks a release build.
pub const SOURCE_BUILD_VERSION: &str = "0.0.0-dev";

/// True when this binary was built by the release pipeline.
pub fn is_release_build() -> bool {
    APP_VERSION != SOURCE_BUILD_VERSION
}

/// `"unknown"` collapses to Lua nil so plugins can branch on `smelt.build.sha == nil`
/// rather than string-matching a sentinel.
fn optional_str(s: &str) -> Option<&str> {
    if s.is_empty() || s == "unknown" {
        None
    } else {
        Some(s)
    }
}

fn register_build_metadata(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let build = lua.create_table()?;
    build.set("version", APP_VERSION)?;
    build.set("sha", optional_str(BUILD_SHA))?;
    build.set("date", optional_str(BUILD_DATE))?;
    build.set("target", BUILD_TARGET)?;
    build.set("tag", optional_str(BUILD_TAG))?;
    build.set("commits", BUILD_COMMITS.parse::<u32>().unwrap_or(0))?;
    build.set("dirty", BUILD_DIRTY == "1")?;
    build.set("display", DISPLAY)?;
    build.set("release", is_release_build())?;
    smelt.set("build", build)?;
    smelt.set("api_version", API_VERSION)
}

pub(super) fn register_host_extensions(
    lua: &Lua,
    smelt: &mlua::Table,
    keymap: &mlua::Table,
    shared: &Arc<smelt_core::lua::LuaShared>,
) -> LuaResult<()> {
    record_module_doc(
        "smelt",
        "Root smelt namespace. Host-tier bindings are registered first; UiHost-tier bindings are injected when a TUI is active.",
        ApiVisibility::Public,
    );
    register_build_metadata(lua, smelt)?;
    keymap::register(lua, keymap, shared)?;
    model::register(lua, smelt)?;
    settings::register(lua, smelt, shared)?;
    text::register(lua, smelt)?;
    references::register_text(lua, smelt)?;
    theme::register(lua, smelt)?;
    smelt.set("keymap", keymap.clone())?;
    let host_root = LuaMod::extend(lua, smelt.clone(), "smelt", Tier::Host);
    let running = if is_release_build() {
        APP_VERSION
    } else {
        BUILD_TAG
    };
    let running = semver::Version::parse(running.trim_start_matches('v'))
        .unwrap_or_else(|_| semver::Version::new(0, 0, 0));
    let sink = shared.resume_sink();
    host_root.private_live_only_fn(
        "__release_notes",
        &["task_id", "refresh"],
        move |_, (id, refresh): (u64, bool)| {
            let running = running.clone();
            sink.clone().spawn_resolve(id, async move {
                crate::releases::changelog(&running, refresh).await
            });
            Ok(())
        },
    )?;
    host_root.private_fn("__check_delay_ms", &["failed"], |_, failed: bool| {
        Ok(1000
            * if failed {
                crate::releases::RETRY
            } else {
                crate::releases::HOUR
            })
    })?;
    host_root.private_fn("__ui_host_available", &[], |_, ()| {
        Ok(crate::lua::app_ref::ui_host_available())
    })?;
    host_root.fn_(
        "ns",
        "Look up or allocate a stable namespace id for `name`. Namespaces scope `buf:mark` / `buf:clear_ns` calls so plugins can repaint their region without disturbing others.",
        &["name"],
        |_, name: String| -> LuaResult<u32> {
            Ok(smelt_core::buffer::create_namespace(&name).0)
        },
    )?;
    Ok(())
}

/// The generation that owns this VM, independent of any scoped terminal host.
fn current_shared(lua: &Lua) -> LuaResult<Arc<LuaShared>> {
    lua.app_data_ref::<Arc<LuaShared>>()
        .map(|shared| Arc::clone(&shared))
        .ok_or_else(|| LuaError::runtime("no TUI generation registered"))
}

impl LuaRuntime {
    pub(super) fn register_api(
        lua: &Lua,
        shared: &Arc<LuaShared>,
        paths: &smelt_core::lua::runtime::LuaLoadPaths,
    ) -> LuaResult<()> {
        lua.set_app_data(Arc::clone(shared));
        smelt_core::lua::doc::install_ui_host_availability(
            lua,
            crate::lua::app_ref::ui_host_available,
        );
        let smelt = lua.create_table()?;
        let smelt_keymap = lua.create_table()?;

        record_module_doc(
            "smelt",
            "Root smelt namespace. Host-tier bindings are registered first; UiHost-tier bindings are injected when a TUI is active.",
            ApiVisibility::Public,
        );
        record_module_doc(
            "smelt.build",
            "Compile-time build identity and version metadata for plugins. Fields: `version` (CARGO_PKG_VERSION, for semver comparison), `sha` (short git commit or nil), `date` (committer ISO timestamp or nil), `target` (Rust target triple), `tag` (most recent reachable git tag or nil), `commits` (number of commits since that tag), `dirty` (true for tracked changes in a release-profile source build; always false in dev and test builds), `display` (canonical user-facing identity), and `release` (true for builds from the release pipeline, false for source builds). `display` is `v0.5.0-alpha.2` for a clean tagged build or `v0.5.0-alpha.2-122-97dce0e8` for a dev build. Shared by the banner, `/version`, `/upgrade`, and `smelt --version`.",
            ApiVisibility::Public,
        );
        record_module_doc(
            "smelt.input",
            "First-class single-line input widget. `smelt.input.new(opts)` returns a handle with `:win()`, `:buf()`, `:text()`, `:set_text()`, `:on()`, and `:key()`; editing keys and paste use the shared line-input core. UiHost-only.",
            ApiVisibility::Public,
        );
        record_module_doc(
            "smelt.banner",
            "Startup banner extension point. `smelt.banner.source(name, fn, opts?)` adds subtitle lines under the logo, ordered by `opts.order`, and returns a `Reg` that removes them. `smelt.banner.refresh()` rebuilds the banner after a source's lines change. UiHost-only.",
            ApiVisibility::Public,
        );
        record_module_doc(
            "smelt.bar",
            "Bars: rows of items from named sources, laid out as a filled strip or a rule. `smelt.bar.new(opts)` returns a `smelt.bar.Bar` that owns its window; place it in a layout with `bar:node()`. `smelt.statusline`, `smelt.headerline`, `smelt.prompt.aux`, `smelt.prompt.top` and `smelt.prompt.bottom` are bars. Items are `smelt.bar.Item`, a bar's look is `smelt.bar.Config`, and the bar itself is `smelt.bar.Bar`; all are documented in Types. UiHost-only.",
            ApiVisibility::Public,
        );
        record_module_doc(
            "smelt.tips",
            "Discovery tips shown in the prompt bar and banner. `smelt.tips.register(tip)` adds or replaces a prompt tip by `id`. The prompt shows one tip until the next turn, least read first, and a tip retires after it was read twice; `/tip` still shows it. `smelt.settings.show_tips = false` hides all tips. UiHost-only.",
            ApiVisibility::Public,
        );
        record_module_doc(
            "smelt.list",
            "Selectable list of arbitrary items. `smelt.list.new(opts)` returns a `smelt.list.List` that owns its buffer and list window and maps the selection to the original items, with optional filtering; place `list:win()` in a dialog or layout. UiHost-only.",
            ApiVisibility::Public,
        );

        smelt_core::lua::api::register_host_api(lua, &smelt, &smelt_keymap, &shared.core, paths)?;

        register_host_extensions(lua, &smelt, &smelt_keymap, &shared.core)?;

        // UiHost-tier bindings
        buf::register(lua, &smelt, shared)?;
        editor::register(lua, shared)?;
        win::register(lua, &smelt)?;
        dialog::register(lua, &smelt)?;
        engine::register(lua, &smelt)?;
        overlay::register(lua, &smelt)?;
        record_module_doc(
            "smelt.picker",
            "Pickers: choose one item from a list. `smelt.picker.new(spec)` opens a picker and returns a `smelt.picker.Picker`; `picker:wait()` yields for the choice. UiHost-only.",
            ApiVisibility::Public,
        );
        work::register(lua, &smelt)?;
        image::register();
        prompt::register(lua, &smelt)?;
        confirm::register(lua, &smelt)?;
        layout::register(lua, &smelt, shared)?;
        paint::register(lua, &smelt, shared)?;
        history::register(lua, &smelt, shared)?;
        input::register(lua, &smelt, shared)?;
        session::register(lua, &smelt, shared)?;
        workspace::register(lua, &smelt)?;
        worktree::register(lua, &smelt, shared)?;
        terminal::register(lua, &smelt, shared)?;
        transcript::register(lua, &smelt)?;
        references::register_transcript(lua, &smelt, shared)?;
        vim::register(lua, &smelt)?;

        // Cross-cutting UiHost-tier additions to host modules.
        let cmd_tbl: mlua::Table = smelt.get("cmd")?;
        let command_shared = Arc::clone(shared);
        let cmd = LuaMod::extend(lua, cmd_tbl, "smelt.cmd", Tier::UiHost);
        cmd.live_only_fn(
            "cancel_shell",
            "Cancel the supervised `:!` job identified by a `shell` event. Returns false if the job already ended or a different command is running.",
            &["id"],
            |_, id: u64| crate::lua::with_app(|app| app.overlays.cancel_shell(id)),
        )?;
        cmd.live_only_fn(
            "run",
            "Schedule a slash command (with or without `/`), Ex command (`:`), or supervised shell command. `!command` appends to the transcript. `:!command` emits `shell` events with an `id` and a `kind`: `start` includes `command`, `output` includes live `text`, and `exit` includes bounded final `text`, optional `exit_code` and `termination` (exited, signaled, oom, stopped or failed). The app executes the command after the current Lua callback returns.",
            &["line"],
            move |_, line: String| -> LuaResult<()> {
                command_shared
                    .queue_command(line)
                    .map_err(LuaError::RuntimeError)
            },
        )?;
        LuaMod::extend(lua, smelt.get("mode")?, "smelt.mode", Tier::UiHost)
            .live_only_fn(
            "set",
            "Set the active agent mode. The change is applied immediately to the UI and persisted according to the active remember policy.",
            &["mode"],
            |_, mode: String| -> LuaResult<()> {
                let mode = protocol::AgentMode::parse(&mode)
                    .ok_or_else(|| LuaError::RuntimeError(format!("invalid mode `{mode}`")))?;
                crate::lua::with_app(|app| app.set_mode(mode, true))?;
                Ok(())
            },
        )?;
        LuaMod::extend(
            lua,
            smelt.get("reasoning")?,
            "smelt.reasoning",
            Tier::UiHost,
        )
        .live_only_fn(
            "set",
            "Set the active reasoning effort. The change is applied immediately to the UI and persisted according to the active remember policy.",
            &["effort"],
            |_, effort: String| -> LuaResult<()> {
                let effort = protocol::ReasoningEffort::parse(&effort).ok_or_else(|| {
                    LuaError::RuntimeError("reasoning effort must not be empty".into())
                })?;
                crate::lua::with_app(|app| app.set_reasoning_effort(effort, true))?
                    .map_err(LuaError::RuntimeError)
            },
        )?;
        let smelt_root = LuaMod::extend(lua, smelt.clone(), "smelt", Tier::UiHost);
        smelt_root.declaration_fn(
            "focus",
            "Return which top-level pane currently has focus: `\"transcript\"` or `\"prompt\"`.",
            &[],
            |_, ()| -> LuaResult<String> {
                Ok(crate::lua::try_with_app(|app| {
                    match app.app_focus {
                        crate::app::AppFocus::Content => "transcript",
                        crate::app::AppFocus::Prompt => "prompt",
                    }
                    .to_string()
                })
                .unwrap_or_default())
            },
        )?;
        smelt_root.live_only_fn(
            "quit",
            "Request a clean shutdown of the app. The quit fires on the next tick after the current handler returns. `opts.code` sets the process exit status (default 0) and `opts.message` is printed to stderr once the terminal is restored, such as the reason a subcommand could not run.",
            &["opts"],
            |_, opts: Option<mlua::Table>| -> LuaResult<()> {
                let exit = opts
                    .map(|opts| -> LuaResult<_> {
                        Ok(crate::app::QuitExit {
                            code: opts.get::<Option<i32>>("code")?.unwrap_or(0),
                            message: opts.get::<Option<String>>("message")?,
                        })
                    })
                    .transpose()?;
                crate::lua::with_app(|app| app.request_quit(exit))?;
                Ok(())
            },
        )?;
        smelt_root.live_only_fn(
            "reload",
            "Queue a transactional reload of the Lua config and prompt inputs such as AGENTS.md, skills and `--system-prompt` for the next safe point. The candidate evaluates in a fresh Lua runtime and replaces commands, keymaps, tools, hooks, timers, signals, providers, settings and generation-owned UI resources only after it loads and resolves. The reload waits until the agent is idle and no dialog is open. Returns `true` when this call queued a new reload and `false` when one was already pending.",
            &[],
            |_, ()| -> LuaResult<bool> {
                Ok(crate::lua::try_with_app(|app| app.schedule_lua_reload()).unwrap_or(false))
            },
        )?;
        smelt_root.live_only_fn(
            "restart",
            "Request a clean shutdown, then start smelt again in this terminal and resume this session. The new process runs the executable installed where this one started, so it picks up an upgrade. It gets the unsent prompt and the stash, and runs the background commands that do not notify on completion again; everything else that runs stops. The exit-time `unload` event sees `reason == \"restart\"`. The new process keeps the command-line flags this one started with, except the message, `--prompt-file`, `-C`, `--worktree` and `--resume`; `--model`, `--mode` and `--reasoning-effort` keep their current values. Raises an error while there is unsaved work (see `smelt.unsaved_check`), in a session that is not saved (`--ephemeral`) or in a Lua subcommand.",
            &[],
            |lua, ()| -> LuaResult<()> {
                if let Some(reason) = crate::lua::unsaved_reason(lua)? {
                    return Err(LuaError::RuntimeError(reason));
                }
                crate::lua::with_app(|app| app.request_restart())?
                    .map_err(LuaError::RuntimeError)
            },
        )?;

        lua.globals().set("smelt", smelt)?;
        Ok(())
    }
}

// ── color projection helpers ──────────────────────────────────────────

/// Project a `Color` to an ANSI 256 palette index. `Color::Reset` → `None`.
/// The 16 named colors map to their canonical ANSI slots; RGB triples are
/// snapped to the nearest 6×6×6 cube entry. Used by call sites that ship
/// colors out to Lua (e.g. `statusline.snapshot`) where mlua tables are
/// keyed by ANSI index.
pub(crate) fn color_to_ansi(color: smelt_core::style::Color) -> Option<u8> {
    use smelt_core::style::Color;
    match color {
        Color::AnsiValue(v) => Some(v),
        Color::Reset => None,
        Color::Black => Some(0),
        Color::DarkRed => Some(1),
        Color::DarkGreen => Some(2),
        Color::DarkYellow => Some(3),
        Color::DarkBlue => Some(4),
        Color::DarkMagenta => Some(5),
        Color::DarkCyan => Some(6),
        Color::Grey => Some(7),
        Color::DarkGrey => Some(8),
        Color::Red => Some(9),
        Color::Green => Some(10),
        Color::Yellow => Some(11),
        Color::Blue => Some(12),
        Color::Magenta => Some(13),
        Color::Cyan => Some(14),
        Color::White => Some(15),
        Color::Rgb { r, g, b } => Some(smelt_core::style::rgb_to_ansi256(r, g, b)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_core::style::Color;

    #[test]
    fn color_to_ansi_named_round_trips() {
        assert_eq!(color_to_ansi(Color::Red), Some(9));
        assert_eq!(color_to_ansi(Color::White), Some(15));
        assert_eq!(color_to_ansi(Color::Reset), None);
        assert_eq!(color_to_ansi(Color::AnsiValue(208)), Some(208));
    }
}
