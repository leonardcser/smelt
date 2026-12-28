//! `smelt.skills` - list/load skill content from the `SkillLoader` populated at startup.

use crate::host::{try_with_core, try_with_session_core};
use crate::lua::doc::{Home, Tier};
use crate::lua::module::LuaMod;
use crate::lua::LuaShared;
use crate::skills::SkillLoader;
use mlua::prelude::*;
use std::sync::Arc;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "skills",
        "List and load skill content from the SkillLoader populated at startup. Markdown custom commands can opt into skill discovery with `agent_skill: true` (or `agent-skill: true`) in their frontmatter; the skill name is the command file stem. Loaded command skills are static context: slash-command arguments are not included, and shell output markers are not evaluated.",
        Tier::Host,
    )?
    .at(Home::Session);
    let content_skills = Arc::clone(shared);
    m.fn_(
        "content",
        "Load the skill named `name` as the model sees it: the body wrapped in a `<skill>` tag with notes such as bundled files. Returns the text, or `nil, err` when the skill is missing or failed to load.",
        &["name"],
        move |_, name: String| -> LuaResult<(Option<String>, Option<String>)> {
            Ok(skill_text(&content_skills, |loader| loader.content(&name)))
        },
    )?;
    let body_skills = Arc::clone(shared);
    m.fn_(
        "body",
        "Return the plain markdown body of the skill named `name`, without frontmatter or the `<skill>` wrapper, such as a command that submits a skill as its prompt needs. Returns `nil, err` when the skill is missing.",
        &["name"],
        move |_, name: String| -> LuaResult<(Option<String>, Option<String>)> {
            Ok(skill_text(&body_skills, |loader| loader.body(&name)))
        },
    )?;

    let list_skills = Arc::clone(shared);
    m.fn_(
        "list",
        "Return every discovered skill as `{ name, description, source, location, shadowed }` rows sorted by name. `shadowed` lists the `{ source, location }` of same-named skills this one hides.",
        &[],
        move |lua, ()| -> LuaResult<mlua::Table> {
            let rows = skill_loader(&list_skills)
                .map(|loader| loader.info())
                .unwrap_or_default();
            let t = lua.create_table()?;
            for (i, info) in rows.into_iter().enumerate() {
                let row = lua.create_table()?;
                row.set("name", info.name)?;
                row.set("description", info.description)?;
                row.set("source", info.source.as_str())?;
                row.set("location", info.location)?;
                let shadowed = lua.create_table()?;
                for (j, shadow) in info.shadowed.into_iter().enumerate() {
                    let item = lua.create_table()?;
                    item.set("source", shadow.source.as_str())?;
                    item.set("location", shadow.location)?;
                    shadowed.set(j + 1, item)?;
                }
                row.set("shadowed", shadowed)?;
                t.set(i + 1, row)?;
            }
            Ok(t)
        },
    )?;

    Ok(())
}

fn skill_text(
    shared: &LuaShared,
    read: impl FnOnce(&SkillLoader) -> Result<String, String>,
) -> (Option<String>, Option<String>) {
    match skill_loader(shared).map(|loader| read(&loader)) {
        Some(Ok(text)) => (Some(text), None),
        Some(Err(msg)) => (None, Some(msg)),
        None => (None, Some("no skills loaded".to_string())),
    }
}

/// The skills of the session, or without one, those on disk.
fn skill_loader(shared: &LuaShared) -> Option<Arc<SkillLoader>> {
    let known = if shared.is_live() {
        try_with_session_core(|core| Arc::clone(&core.prompt_inputs.skills))
    } else {
        shared.candidate_skills()
    };
    known.or_else(|| {
        let cwd = shared.evaluation_cwd();
        try_with_core(|core| Arc::new(SkillLoader::read(&core.env, &cwd)))
    })
}
