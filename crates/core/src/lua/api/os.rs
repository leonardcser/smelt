//! `smelt.os` - environment and system primitives (getenv, setenv, platform, cwd, pid, etc.).

use crate::lua::doc::Tier;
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
    let m = LuaMod::supported(
        lua,
        smelt,
        "os",
        "Environment and system primitives: getenv, setenv, platform, cwd, pid, etc.",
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

    m.fn_(
        "arch",
        "Return the target CPU architecture as reported by `std::env::consts::ARCH` (e.g. `\"x86_64\"`, `\"aarch64\"`).",
        &[],
        |_, ()| Ok(std::env::consts::ARCH),
    )?;

    m.fn_(
        "tempdir",
        "Return the platform temporary directory path.",
        &[],
        |_, ()| Ok(std::env::temp_dir().to_string_lossy().into_owned()),
    )?;

    let home_context = Arc::clone(shared);
    m.fn_(
        "home",
        "Return the runtime home directory.",
        &[],
        move |_, ()| Ok(home_context.runtime_home().to_string_lossy().into_owned()),
    )?;

    let cwd_context = Arc::clone(shared);
    m.fn_(
        "cwd",
        "Return the current working directory as `(path, nil)`, or `(nil, err_string)` on failure.",
        &[],
        move |_, ()| {
            Ok((
                Some(cwd_context.evaluation_cwd().to_string_lossy().into_owned()),
                None::<String>,
            ))
        },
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

    m.fn_("pid", "Return the runtime process id.", &[], |_, ()| {
        Ok(crate::host::try_with_core(|core| core.env.pid()).unwrap_or_default())
    })?;

    let open_url_context = Arc::clone(shared);
    m.live_only_fn(
        "open_url",
        "Open `url` in the system's default browser when the host environment can auto-open one. Only `http(s)://`, `mailto:`, and `file://` URLs are accepted. Returns `{ opened = bool, error = string?, reason = string? }`: `reason` says why auto-open is unavailable (for example over SSH or without a display), and `error` reports a rejected scheme or a launcher failure.",
        &["url"],
        move |lua, url: String| -> LuaResult<mlua::Table> {
            let result = lua.create_table()?;
            let cwd = open_url_context.evaluation_cwd();
            match engine::opener::open_url_if_available_in(&url, &cwd) {
                engine::opener::OpenResult::Opened => {
                    result.set("opened", true)?;
                }
                engine::opener::OpenResult::Unavailable(reason) => {
                    result.set("opened", false)?;
                    result.set("reason", reason)?;
                }
                engine::opener::OpenResult::Failed(err) => {
                    result.set("opened", false)?;
                    result.set("error", err)?;
                }
            }
            Ok(result)
        },
    )?;

    Ok(())
}
