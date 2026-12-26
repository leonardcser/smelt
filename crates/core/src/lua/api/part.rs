//! Functions of `smelt` itself: ending, reloading and restarting the session
//! or the UI that Lua runs in.

use crate::host::{try_with_part, with_part, ExitStatus};
use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::reg::LuaReg;
use lua_doc_derive::LuaOpts;
use mlua::prelude::*;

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

/// What ending this Lua state would lose, from `smelt.unsaved_check`.
fn unsaved_reason(lua: &Lua) -> LuaResult<Option<String>> {
    crate::lua::module::internal_api_function(lua, "smelt.lifecycle", "unsaved_reason")?.call(())
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::extend(lua, smelt.clone(), "smelt", Tier::Host);
    m.live_only_fn(
        "quit",
        "Close smelt after the current handler returns. The session ends with it, unless another UI shows the session. In a session that UIs of other processes show, end the session and close them.",
        &["opts"],
        |_, opts: Option<QuitOpts>| -> LuaResult<()> {
            let status = opts.map(|opts| ExitStatus {
                code: opts.code.unwrap_or(0),
                message: opts.message,
            });
            with_part(|part| part.quit(status))
        },
    )?;
    m.live_only_fn(
        "detach",
        "Close this UI and keep the session running in the background. `smelt --resume <id>` shows it again, in any terminal. From then on, closing its UI leaves the session running too. With `session`, the ID of another one, the UI shows that session next, started if it is not running. Raises an error in a Lua subcommand.",
        &["session"],
        |_, session: Option<String>| -> LuaResult<()> {
            with_part(|part| part.detach(session))?
                .map_err(LuaError::RuntimeError)
        },
    )?;
    m.live_only_fn(
        "reload",
        "Read the Lua config again, and what the agent starts with, such as AGENTS.md, skills and `--system-prompt`. The new config loads in a fresh Lua runtime and replaces commands, keymaps, tools, hooks, timers, signals, providers, settings and UI resources only once it loaded without error.\n\
         \n\
         It reloads both the session and the UIs on its machine, or the UI that calls it. A UI reloads as soon as no dialog is open, also during a turn. The session waits until the turn ends. `{ now = true }` reloads it before the turn's next model request, when no question waits for an answer. A native agent such as Claude Code cannot stop there, so its session waits all the same. Returns `true` when this call queued a new reload and `false` when one was already pending.",
        &["opts"],
        |_, opts: Option<ReloadOpts>| -> LuaResult<bool> {
            let now = opts.and_then(|opts| opts.now).unwrap_or(false);
            Ok(try_with_part(|part| part.reload(now)).unwrap_or(false))
        },
    )?;
    m.live_only_fn(
        "restart",
        "Restart the session in a new process and show it again. The new process runs the executable installed where this one started, so it picks up an upgrade, and so do the UIs on this machine that show the session.\n\
         \n\
         A running turn goes on in the new process: smelt restarts before the turn's next model request, once no command, agent, approval or question it waits for is left. A native agent such as Claude Code cannot stop there, so smelt restarts at the end of its turn. `{ now = true }` restarts at once and cancels the turn. Queued messages, the unsent prompt and the stash stay, and background commands that do not notify on completion run again; everything else that runs stops.\n\
         \n\
         The exit-time `unload` event sees `reason == \"restart\"`. The new process keeps the command-line flags this one started with, except the message, `--prompt-file`, `-C`, `--worktree` and `--resume`; `--model`, `--mode` and `--reasoning-effort` keep their current values. Returns a `Reg` that withdraws a restart still waiting for the turn. Raises an error while there is unsaved work (see `smelt.unsaved_check`), in a session that is not saved (`--ephemeral`) or in a Lua subcommand.",
        &["opts"],
        |lua, opts: Option<RestartOpts>| -> LuaResult<LuaReg> {
            if let Some(reason) = unsaved_reason(lua)? {
                return Err(LuaError::RuntimeError(reason));
            }
            let now = opts.and_then(|opts| opts.now).unwrap_or(false);
            with_part(|part| part.restart(now))?
                .map_err(LuaError::RuntimeError)?;
            Ok(LuaReg::new(|| {
                try_with_part(|part| part.withdraw_restart()).unwrap_or(false)
            }))
        },
    )?;
    Ok(())
}
