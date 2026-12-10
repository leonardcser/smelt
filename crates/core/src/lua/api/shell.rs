//! `smelt.shell` - shell command quoting.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use mlua::prelude::*;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::supported(
        lua,
        smelt,
        "shell",
        "POSIX shell command quoting.",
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
    Ok(())
}
