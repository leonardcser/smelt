//! `smelt.os` - environment and system primitives (environment variables, platform, cwd, executable path, opening URLs).

use crate::lua::doc::{Home, Tier};
use crate::lua::module::LuaMod;
use crate::lua::LuaShared;
use mlua::prelude::*;
use std::sync::Arc;

/// `std::env::set_var` and `remove_var` panic on empty, `=`-containing, or
/// NUL-containing names; reject them as a Lua error instead.
fn validate_env_name(api: &str, name: &str) -> LuaResult<()> {
    if name.is_empty() || name.contains('=') || name.contains('\0') {
        return Err(mlua::Error::RuntimeError(format!(
            "{api}: invalid name {name:?}"
        )));
    }
    Ok(())
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "os",
        "Environment and system primitives: environment variables, platform, cwd, executable path, opening URLs.",
        Tier::Host,
    )?;
    let env_context = Arc::clone(shared);
    m.fn_(
        "getenv",
        "Return the value of the environment variable `name`, or `nil` if it is not set.",
        &["name"],
        move |_, name: String| Ok(env_context.env_var(&name)),
    )?;

    let setenv_context = Arc::clone(shared);
    m.fn_(
        "setenv",
        "Set the process environment variable `name` to `value`. Visible to subsequent `getenv` calls and child processes. During a config reload the change is staged and applies only when the reload commits.",
        &["name", "value"],
        move |_, (name, value): (String, String)| -> LuaResult<()> {
            validate_env_name("setenv", &name)?;
            if value.contains('\0') {
                return Err(mlua::Error::RuntimeError(
                    "setenv: value contains NUL".into(),
                ));
            }
            setenv_context.set_env_var(name, Some(value));
            Ok(())
        },
    )?;

    let unsetenv_context = Arc::clone(shared);
    m.fn_(
        "unsetenv",
        "Remove the environment variable `name` from the process environment. During a config reload the removal is staged and applies only when the reload commits.",
        &["name"],
        move |_, name: String| -> LuaResult<()> {
            validate_env_name("unsetenv", &name)?;
            unsetenv_context.set_env_var(name, None);
            Ok(())
        },
    )?;

    m.fn_(
        "platform",
        "Return the target operating system as reported by `std::env::consts::OS` (e.g. `\"macos\"`, `\"linux\"`).",
        &[],
        |_, ()| Ok(std::env::consts::OS),
    )?;

    let cwd_context = Arc::clone(shared);
    m.fn_(
        "cwd",
        "Return the session's working directory.",
        &[],
        move |_, ()| Ok(cwd_context.evaluation_cwd().to_string_lossy().into_owned()),
    )?;

    m.fn_(
        "exe_path",
        "Return the filesystem path to the running smelt binary as `(path, nil)` on success, or `(nil, err_string)` on failure. Useful for plugins that re-exec the binary or report install location.",
        &[],
        |_, ()| match std::env::current_exe() {
            Ok(p) => Ok((Some(p.to_string_lossy().into_owned()), None)),
            Err(err) => Ok((None, Some(err.to_string()))),
        },
    )?;

    let open_url_context = Arc::clone(shared);
    m.live_only_fn(
        "open_url",
        "Open `url` in the system's default browser when the host environment can auto-open one. Only `http(s)://`, `mailto:`, and `file://` URLs are accepted. Returns `{ opened = bool, error = string?, reason = string? }`: `reason` says why auto-open is unavailable (for example over SSH or without a display), and `error` reports a rejected scheme or a launcher failure.",
        &["url"],
        move |lua, url: String| -> LuaResult<mlua::Table> {
            let cwd = open_url_context.evaluation_cwd();
            open_result(lua, crate::opener::open_url_if_available_in(&url, &cwd))
        },
    )?;

    let open_path_context = Arc::clone(shared);
    m.at(Home::Stays).live_only_fn(
        "open_path",
        "Open the file or directory at `path` in the application the system picks for it, when the host environment can auto-open one. Relative paths start at the session's working directory. Returns the same result as `smelt.os.open_url`.",
        &["path"],
        move |lua, path: String| -> LuaResult<mlua::Table> {
            let cwd = open_path_context.evaluation_cwd();
            let path = open_path_context.resolve_project_path(path);
            open_result(lua, crate::opener::open_path_if_available_in(&path, &cwd))
        },
    )?;

    Ok(())
}

fn open_result(lua: &Lua, opened: crate::opener::OpenResult) -> LuaResult<mlua::Table> {
    use crate::opener::OpenResult;
    let result = lua.create_table()?;
    result.set("opened", opened == OpenResult::Opened)?;
    match opened {
        OpenResult::Opened => (),
        OpenResult::Unavailable(reason) => result.set("reason", reason)?,
        OpenResult::Failed(error) => result.set("error", error)?,
    }
    Ok(result)
}
