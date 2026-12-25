//! UiHost-tier Lua API bindings (require a terminal UI context).
//! Host-tier bindings are registered first via `smelt_core::lua::api::register_host_api`.

mod buf;
pub(crate) mod confirm;
pub(crate) mod dialog;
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
mod program;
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
mod worktree;

use super::{LuaRuntime, LuaShared};
use lua_doc_derive::LuaOpts;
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
        "Functions of `smelt` itself, such as reloading, restarting and spawning tasks.",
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
/// Options of `smelt.quit`.
#[derive(LuaOpts)]
#[lua(name = "smelt.QuitOpts")]
struct QuitOpts {
    /// Exit status of the process. Defaults to 0.
    code: Option<i32>,
    /// Text for stderr once the terminal is restored, such as why a subcommand could not run.
    message: Option<String>,
}

/// Options of `smelt.reload`.
#[derive(LuaOpts)]
#[lua(name = "smelt.ReloadOpts")]
struct ReloadOpts {
    /// Reload the session before the turn's next model request, instead of
    /// after the turn.
    now: Option<bool>,
}

/// Options of `smelt.restart`.
#[derive(LuaOpts)]
#[lua(name = "smelt.RestartOpts")]
struct RestartOpts {
    /// Restart at once and cancel a running turn, instead of continuing it.
    now: Option<bool>,
}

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
            "Functions of `smelt` itself, such as reloading, restarting and spawning tasks.",
            ApiVisibility::Public,
        );
        record_module_doc(
            "smelt.build",
            "Which build of smelt runs.\n\
             \n\
             | Field | Description |\n\
             | --- | --- |\n\
             | `version` | Version number, for comparisons. |\n\
             | `display` | Name to show, such as `v0.5.0` or `v0.5.0-122-97dce0e8`. |\n\
             | `release` | `true` for official builds, `false` for source builds. |\n\
             | `tag`, `commits` | Latest Git tag, if any, and the number of commits since. |\n\
             | `sha`, `date` | Git commit and its date, if known. |\n\
             | `dirty` | Whether a release-profile source build has uncommitted changes. |\n\
             | `target` | Rust target triple. |",
            ApiVisibility::Public,
        );
        record_module_doc(
            "smelt.input",
            "First-class single-line input widget. `smelt.input.new(opts)` returns a handle with `:win()`, `:buf()`, `:text()`, `:set_text()`, `:on()`, and `:key()`; editing keys and paste use the shared line-input core.",
            ApiVisibility::Public,
        );
        record_module_doc(
            "smelt.banner",
            "Startup banner extension point. `smelt.banner.source(name, fn, opts?)` adds subtitle lines under the logo, ordered by `opts.order`, and returns a `Reg` that removes them. `smelt.banner.refresh()` rebuilds the banner after a source's lines change.",
            ApiVisibility::Public,
        );
        record_module_doc(
            "smelt.bar",
            "Bars: rows of items from named sources, laid out as a filled strip or a rule. `smelt.bar.new(opts)` returns a `smelt.bar.Bar` that owns its window; place it in a layout with `bar:node()`. `smelt.statusline`, `smelt.headerline`, `smelt.prompt.aux`, `smelt.prompt.top` and `smelt.prompt.bottom` are bars. Items are `smelt.bar.Item`, a bar's look is `smelt.bar.Config`, and the bar itself is `smelt.bar.Bar`; all are documented in Types.",
            ApiVisibility::Public,
        );
        record_module_doc(
            "smelt.tips",
            "Discovery tips shown in the prompt bar and banner. `smelt.tips.register(tip)` adds or replaces a prompt tip by `id`. The prompt shows one tip until the next turn, least read first, and a tip retires after it was read twice; `/tip` still shows it. `smelt.settings.show_tips = false` hides all tips.",
            ApiVisibility::Public,
        );
        record_module_doc(
            "smelt.list",
            "Selectable list of arbitrary items. `smelt.list.new(opts)` returns a `smelt.list.List` that owns its buffer and list window and maps the selection to the original items, with optional filtering; place `list:win()` in a dialog or layout.",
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
            "Pickers: choose one item from a list. `smelt.picker.new(spec)` opens a picker and returns a `smelt.picker.Picker`; `picker:wait()` yields for the choice.",
            ApiVisibility::Public,
        );
        work::register(lua, &smelt)?;
        image::register(lua, &smelt)?;
        prompt::register(lua, &smelt)?;
        confirm::register(lua, &smelt)?;
        layout::register(lua, &smelt, shared)?;
        paint::register(lua, &smelt, shared)?;
        history::register(lua, &smelt, shared)?;
        input::register(lua, &smelt, shared)?;
        session::register(lua, &smelt, shared)?;
        worktree::register(lua, &smelt, shared)?;
        program::register(lua, &smelt, shared)?;
        terminal::register(lua, &smelt, shared)?;
        transcript::register(lua, &smelt)?;
        references::register_transcript(lua, &smelt, shared)?;
        vim::register(lua, &smelt)?;

        // Cross-cutting UiHost-tier additions to host modules.
        let cmd = LuaMod::extend(lua, smelt.get("cmd")?, "smelt.cmd", Tier::UiHost);
        let command_shared = Arc::clone(shared);
        cmd.live_only_fn(
            "ex",
            "Schedule a terminal Ex command after this callback. Pass the text after `:`, for example `close` or `!git log`. Only local UI code can submit Ex commands.",
            &["text"],
            move |_, text: String| -> LuaResult<()> {
                smelt_core::lua::require_local()?;
                if smelt_core::lua::current_tool_invocation().is_some() {
                    return Err(LuaError::runtime("tools cannot dispatch user commands"));
                }
                command_shared
                    .queue_deferred(super::DeferredCommand::Ex(text))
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
            "Close smelt after the current handler returns. The session ends with it, unless another UI shows the session. In a session that UIs of other processes show, end the session and close them.",
            &["opts"],
            |_, opts: Option<QuitOpts>| -> LuaResult<()> {
                let exit = opts.map(|opts| crate::app::QuitExit {
                    code: opts.code.unwrap_or(0),
                    message: opts.message,
                });
                crate::lua::with_app(|app| app.request_quit(exit))?;
                Ok(())
            },
        )?;
        smelt_root.live_only_fn(
            "detach",
            "Close this UI and keep the session running in the background. `smelt --resume <id>` shows it again, in any terminal. From then on, closing its UI leaves the session running too. With `session`, the ID of another one, the UI shows that session next, started if it is not running. Raises an error if the session runs in this terminal's own process, as with `--ephemeral` and on Windows, and in a Lua subcommand.",
            &["session"],
            |_, session: Option<String>| -> LuaResult<()> {
                crate::lua::with_app(|app| app.request_detach(session))?
                    .map_err(LuaError::RuntimeError)
            },
        )?;
        smelt_root.live_only_fn(
            "reload",
            "Read the Lua config again, and what the agent starts with, such as AGENTS.md, skills and `--system-prompt`. The new config loads in a fresh Lua runtime and replaces commands, keymaps, tools, hooks, timers, signals, providers, settings and UI resources only once it loaded without error.\n\
             \n\
             It reloads both the session and the UIs on its machine, or the UI that calls it. A UI reloads as soon as no dialog is open, also during a turn. The session waits until the turn ends. `{ now = true }` reloads it before the turn's next model request, when no question waits for an answer. A native agent such as Claude Code cannot stop there, so its session waits all the same. Returns `true` when this call queued a new reload and `false` when one was already pending.",
            &["opts"],
            |_, opts: Option<ReloadOpts>| -> LuaResult<bool> {
                let now = opts.and_then(|opts| opts.now).unwrap_or(false);
                Ok(crate::lua::try_with_app(|app| app.request_reload(now)).unwrap_or(false))
            },
        )?;
        smelt_root.live_only_fn(
            "restart",
            "Restart the session in a new process and show it again. The new process runs the executable installed where this one started, so it picks up an upgrade, and so do the UIs on this machine that show the session.\n\
             \n\
             A running turn goes on in the new process: smelt restarts before the turn's next model request, once no command, agent, approval or question it waits for is left. A native agent such as Claude Code cannot stop there, so smelt restarts at the end of its turn. `{ now = true }` restarts at once and cancels the turn. Queued messages, the unsent prompt and the stash stay, and background commands that do not notify on completion run again; everything else that runs stops.\n\
             \n\
             The exit-time `unload` event sees `reason == \"restart\"`. The new process keeps the command-line flags this one started with, except the message, `--prompt-file`, `-C`, `--worktree` and `--resume`; `--model`, `--mode` and `--reasoning-effort` keep their current values. Returns a `Reg` that withdraws a restart still waiting for the turn. Raises an error while there is unsaved work (see `smelt.unsaved_check`), in a session that is not saved (`--ephemeral`) or in a Lua subcommand.",
            &["opts"],
            |lua, opts: Option<RestartOpts>| -> LuaResult<smelt_core::lua::reg::LuaReg> {
                if let Some(reason) = crate::lua::unsaved_reason(lua)? {
                    return Err(LuaError::RuntimeError(reason));
                }
                let now = opts.and_then(|opts| opts.now).unwrap_or(false);
                crate::lua::with_app(|app| app.request_restart(now))?
                    .map_err(LuaError::RuntimeError)?;
                Ok(smelt_core::lua::reg::LuaReg::new(|| {
                    crate::lua::try_with_app(|app| app.withdraw_restart()).unwrap_or(false)
                }))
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
        Color::Rgb { r, g, b } => Some(smelt_core::style::rgb_to_ansi256(r, g, b)),
        named => smelt_core::palette::ansi_index(named),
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
