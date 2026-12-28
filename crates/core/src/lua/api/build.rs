//! `smelt.build` - which build of smelt runs.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use mlua::prelude::*;

/// Identifier for the current alpha Lua API, exposed as `smelt.api_version`.
const API_VERSION: &str = "1";

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "build",
        "Which build of smelt runs.\n\
         \n\
         | Field | Description |\n\
         | --- | --- |\n\
         | `version` | Version number, for comparisons. |\n\
         | `display` | Name to show, such as `v0.5.0` or `v0.5.0-122-97dce0e8`. |\n\
         | `release` | `true` for official builds, `false` for source builds. |\n\
         | `tag`, `commits` | Latest Git tag, if any, and the number of commits since. |\n\
         | `order` | Number of commits up to this one, or `nil` for source builds. The greater of two builds is newer. |\n\
         | `sha`, `date` | Git commit and its date, if known. |\n\
         | `dirty` | Whether a release-profile source build has uncommitted changes. |\n\
         | `target` | Rust target triple. |",
        Tier::Host,
    )?;
    let build = crate::build_info::current();
    m.tbl.set("version", build.version)?;
    m.tbl.set("sha", build.sha)?;
    m.tbl.set("date", build.date)?;
    m.tbl.set("target", build.target)?;
    m.tbl.set("tag", build.tag)?;
    m.tbl.set("commits", build.commits)?;
    m.tbl.set("order", build.order)?;
    m.tbl.set("dirty", build.dirty)?;
    m.tbl.set("display", build.display)?;
    m.tbl.set("release", build.is_release())?;
    smelt.set("api_version", API_VERSION)
}
