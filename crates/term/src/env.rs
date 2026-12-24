//! The environment of the terminal on standard output.
//!
//! A program that stays while terminals come and go, as with `tmux attach`,
//! has the environment of the one it started on. It passes the environment of
//! each later terminal to [`attach`], and whatever depends on the terminal
//! looks here instead of at `std::env`.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::sync::{PoisonError, RwLock};

/// `None` while the terminal the process started on is still the one in use.
static ATTACHED: RwLock<Option<HashMap<OsString, OsString>>> = RwLock::new(None);

/// Use `vars`, the whole environment of the terminal that now shows this
/// process. Forgets what was detected about the last one.
pub fn attach(vars: impl IntoIterator<Item = (OsString, OsString)>) {
    *ATTACHED.write().unwrap_or_else(PoisonError::into_inner) = Some(vars.into_iter().collect());
    crate::color_depth::forget();
    crate::kitty::forget_tmux_layers();
}

/// What [`attach`] was last called with, for a process that takes over from
/// this one.
pub fn attached() -> Option<HashMap<OsString, OsString>> {
    ATTACHED
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// The variable `name`, or `None` when it is unset.
pub fn var_os(name: impl AsRef<OsStr>) -> Option<OsString> {
    let attached = ATTACHED.read().unwrap_or_else(PoisonError::into_inner);
    match attached.as_ref() {
        Some(vars) => vars.get(name.as_ref()).cloned(),
        None => std::env::var_os(name),
    }
}

/// The variable `name`, or `None` when it is unset or not UTF-8.
pub fn var(name: impl AsRef<OsStr>) -> Option<String> {
    var_os(name)?.into_string().ok()
}

/// Run `command` where the terminal is, so a clipboard tool or a browser finds
/// its display.
pub fn inherit(command: &mut std::process::Command) -> &mut std::process::Command {
    let attached = ATTACHED.read().unwrap_or_else(PoisonError::into_inner);
    match attached.as_ref() {
        Some(vars) => command.env_clear().envs(vars),
        None => command,
    }
}
