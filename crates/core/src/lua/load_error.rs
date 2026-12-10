//! One-line messages for errors raised while loading config files.
//!
//! Lua reports `file:line: problem`, then stack tracebacks and, for a failed
//! `require`, every path it searched. Users need the first line only.

use mlua::Error as LuaError;
use std::path::Path;

/// `file:line: problem` for an error raised while loading `file`. Lua puts
/// the position in its own messages; errors from smelt functions have none,
/// so they get the line of the Lua code that called them, or else `file`.
pub(crate) fn describe(error: &LuaError, file: &Path) -> String {
    let (message, traceback) = innermost(error, None);
    let message = message.lines().next().unwrap_or_default().trim_end();
    // A trailing colon introduces detail lines, such as `require`'s search list.
    let message = message.strip_suffix(':').unwrap_or(message);
    if has_location(message) {
        return message.to_string();
    }
    let location = traceback
        .and_then(caller)
        .unwrap_or_else(|| smelt_tools::path_display::display_path(&file.to_string_lossy()));
    format!("{location}: {message}")
}

/// Chunk name that makes Lua report positions as `<path>:<line>`.
pub(crate) fn chunk_name(file: &Path) -> String {
    format!(
        "@{}",
        smelt_tools::path_display::display_path(&file.to_string_lossy())
    )
}

/// The original message and the traceback closest to where it was raised.
fn innermost<'a>(error: &'a LuaError, traceback: Option<&'a str>) -> (String, Option<&'a str>) {
    match error {
        LuaError::CallbackError { traceback, cause } => innermost(cause, Some(traceback)),
        LuaError::WithContext { cause, .. } => innermost(cause, traceback),
        LuaError::SyntaxError { message, .. } | LuaError::RuntimeError(message) => {
            (message.clone(), traceback)
        }
        LuaError::ExternalError(error) => (error.to_string(), traceback),
        other => (other.to_string(), traceback),
    }
}

/// Whether `message` starts with Lua's `source:line: ` position prefix.
fn has_location(message: &str) -> bool {
    message.match_indices(':').any(|(colon, _)| {
        let rest = &message[colon + 1..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        colon > 0 && digits > 0 && rest[digits..].starts_with(": ")
    })
}

/// `source:line` of the innermost Lua frame in a traceback.
fn caller(traceback: &str) -> Option<String> {
    traceback.lines().find_map(|frame| {
        let frame = frame.trim().trim_start_matches('>');
        let (location, _) = frame.split_once(": in ")?;
        let (source, line) = location.rsplit_once(':')?;
        (source != "[C]" && !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit()))
            .then(|| location.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlua::Lua;

    fn load_error(source: &str) -> String {
        let lua = Lua::new();
        let settings = lua
            .create_function(|_, ()| -> mlua::Result<()> {
                Err(LuaError::external("smelt.settings.vim: expected a boolean"))
            })
            .unwrap();
        lua.globals().set("set_vim", settings).unwrap();
        let file = Path::new("/nowhere/init.lua");
        let error = lua
            .load(source)
            .set_name(chunk_name(file))
            .exec()
            .unwrap_err();
        describe(&error, file)
    }

    #[test]
    fn errors_read_as_one_located_line() {
        assert_eq!(
            load_error("local x = = 1"),
            "/nowhere/init.lua:1: unexpected symbol near '='"
        );
        assert_eq!(
            load_error("local x\nx.y = 1"),
            "/nowhere/init.lua:2: attempt to index a nil value (local 'x')"
        );
        assert_eq!(
            load_error("\n\nrequire('missing.module')"),
            "/nowhere/init.lua:3: module 'missing.module' not found"
        );
        assert_eq!(
            load_error("\nset_vim()"),
            "/nowhere/init.lua:2: smelt.settings.vim: expected a boolean"
        );
        assert_eq!(load_error("error('plain', 0)"), "/nowhere/init.lua: plain");
    }
}
