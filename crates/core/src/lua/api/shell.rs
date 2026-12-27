//! `smelt.shell` - shell command quoting and parsing.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use mlua::prelude::*;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "shell",
        "POSIX shell command quoting and parsing.",
        Tier::Host,
    )?;
    m.fn_(
        "join",
        "Quote `argv`, such as `{ \"git\", \"commit\", \"-m\", \"a b\" }`, into one POSIX shell command line that runs it. Raises when an argument contains a NUL byte.",
        &["argv"],
        |_, argv: Vec<String>| {
            smelt_tools::process::shell_join(&argv).ok_or_else(|| {
                mlua::Error::runtime("smelt.shell.join: arguments cannot contain NUL bytes")
            })
        },
    )?;
    m.fn_(
        "parse",
        "Split a command line into the arguments of each command: `\"git log | head -5\"` gives `{ { \"git\", \"log\" }, { \"head\", \"-5\" } }`. Commands may be joined by `|`, `&&`, `||`, `;` and newlines; `2>&1` is left out. Returns `nil` for any other shell syntax, such as variables, globs, assignments or redirections.",
        &["command"],
        |_, command: String| Ok(smelt_tools::shell::parse(&command)),
    )?;
    Ok(())
}
