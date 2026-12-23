//! `smelt.transcript` host-tier renderer hooks.

use crate::lua::{LuaHandle, LuaShared};
use mlua::prelude::*;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::lua::doc::{record_module_doc, ApiVisibility, Tier};
use crate::lua::module::LuaMod;
use crate::lua::reg::LuaReg;
use crate::lua::shared::lock;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "transcript",
        "Transcript display policy and rendered transcript inspection. Host-tier renderer hooks are layered with UiHost read APIs when a TUI is active.",
        Tier::Host,
    )?;
    record_module_doc(
        "smelt.transcript.groups",
        "Declarative transcript display grouping. Register adjacent-run group rules while the host owns deterministic planning and the composed root renderer presents resulting group nodes.",
        ApiVisibility::Public,
    );

    let shared_set = Arc::clone(shared);
    m.private_fn(
        "__set_renderer",
        &["renderer"],
        move |lua, renderer: mlua::Function| -> LuaResult<u64> {
            let handle = LuaHandle::from_func(lua, renderer)?;
            let mut slot = shared_set
                .transcript_renderer
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *slot = Some(handle);
            Ok(shared_set
                .session
                .transcript_renderer_generation
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1))
        },
    )?;

    let shared_invalidate = Arc::clone(shared);
    m.private_fn(
        "__invalidate_renderer",
        &[],
        move |_, ()| -> LuaResult<u64> {
            Ok(shared_invalidate
                .session
                .transcript_renderer_generation
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1))
        },
    )?;

    let shared_generation = Arc::clone(shared);
    m.private_fn(
        "__renderer_generation",
        &[],
        move |_, ()| -> LuaResult<u64> {
            Ok(shared_generation
                .session
                .transcript_renderer_generation
                .load(Ordering::Acquire))
        },
    )?;

    let shared_tool_view = Arc::clone(shared);
    m.private_fn(
        "__set_tool_view",
        &["name", "view"],
        move |_, (name, view): (String, Option<String>)| -> LuaResult<()> {
            let view = view
                .map(super::transcript_groups::parse_view_state)
                .transpose()?;
            let mut views = shared_tool_view
                .transcript_tool_views
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match view {
                Some(view) => views.insert(name, view),
                None => views.remove(&name),
            };
            Ok(())
        },
    )?;

    let shared_groups = Arc::clone(shared);
    m.private_fn(
        "__register_group",
        &["spec"],
        move |lua, spec: mlua::Table| -> LuaResult<LuaReg> {
            let spec = super::transcript_groups::parse_group(lua, spec)?;
            let name = spec.name.clone();
            let token = lock(&shared_groups.transcript_groups).register(&name, spec);
            bump_groups(&shared_groups);
            let shared = Arc::clone(&shared_groups);
            Ok(LuaReg::new(move || {
                let removed = lock(&shared.transcript_groups).remove(&name, token);
                bump_groups(&shared);
                removed
            }))
        },
    )?;

    Ok(())
}

/// Plan the transcript's groups again.
fn bump_groups(shared: &LuaShared) {
    shared
        .session
        .transcript_groups_generation
        .fetch_add(1, Ordering::AcqRel);
}
