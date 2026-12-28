//! `smelt.trust` - query and mutate the per-project content trust store.

use crate::lua::doc::{Home, Tier};
use crate::lua::module::LuaMod;
use crate::lua::LuaShared;
use mlua::prelude::*;
use std::path::Path;
use std::sync::Arc;

pub(super) fn register(
    lua: &Lua,
    smelt: &mlua::Table,
    shared: &Arc<LuaShared>,
    state_root: &Path,
) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "trust",
        "Query and mutate the per-project content trust store.",
        Tier::Host,
    )?;
    let trust_store = crate::trust::TrustStore::new(state_root.to_path_buf());
    let status_store = trust_store.clone();
    let status_context = Arc::clone(shared);
    m.at(Home::Session).fn_(
        "status",
        "Return the trust state of the current working directory: `\"trusted\"`, `\"untrusted\"`, or `\"no_content\"`.",
        &[],
        move |_, ()| -> LuaResult<&'static str> {
            Ok(match status_store.project_trust_state(&status_context.evaluation_cwd()) {
                crate::trust::TrustState::Trusted { .. } => "trusted",
                crate::trust::TrustState::Untrusted { .. } => "untrusted",
                crate::trust::TrustState::NoContent => "no_content",
            })
        },
    )?;

    let mark_context = Arc::clone(shared);
    m.at(Home::Change).live_only_fn(
        "mark",
        "Mark the current working directory as trusted, persisting it in the user's trust store.",
        &[],
        move |_, ()| -> LuaResult<String> {
            crate::lua::require_local()?;
            trust_store
                .mark_trusted(&mark_context.evaluation_cwd())
                .map_err(LuaError::RuntimeError)
        },
    )?;

    Ok(())
}
