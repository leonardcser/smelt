//! `smelt.vim` bindings - the focused-pane `VimMode` and `/` search highlights.

use lua_doc_derive::LuaAlias;
use mlua::prelude::*;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;

/// Vim mode string literal.
#[derive(Clone, Copy, Debug, LuaAlias)]
#[lua(name = "smelt.vim.Mode", mirror = "crate::smelt_edit::VimMode")]
pub enum LuaVimMode {
    Insert,
    Normal,
    Visual,
    VisualLine,
}

impl LuaVimMode {
    /// Snake-case label matching the `smelt.vim.Mode` Lua alias. Use this
    /// when emitting vim-mode strings into Lua-visible payloads so the
    /// value compares equal to what `smelt.vim.mode()` would return.
    pub fn label(self) -> &'static str {
        match self {
            LuaVimMode::Insert => "insert",
            LuaVimMode::Normal => "normal",
            LuaVimMode::Visual => "visual",
            LuaVimMode::VisualLine => "visual_line",
        }
    }
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::supported(
        lua,
        smelt,
        "vim",
        "Vim state: the mode of the focused vim-enabled surface and the highlights of `/` and `?` search. UiHost-only.",
        Tier::UiHost,
    )?;
    m.fn_(
        "mode",
        "Return the vim mode of the focused surface, or `nil` if it isn't vim-enabled.",
        &[],
        |_, ()| -> LuaResult<Option<LuaVimMode>> {
            Ok(crate::lua::try_with_agent_host(|host| {
                host.focused_vim_mode().map(LuaVimMode::from)
            })
            .flatten())
        },
    )?;
    m.live_only_fn(
        "set_mode",
        "Switch the vim mode of the focused vim-enabled window. Raises on unknown values.",
        &["mode"],
        |_, mode: LuaVimMode| -> LuaResult<()> {
            let target = mode.into();
            crate::lua::with_agent_host(|host| host.set_focused_vim_mode(target));
            Ok(())
        },
    )?;
    m.live_only_fn(
        "clear_search",
        "End the active `/` or `?` search and remove its highlights from the searched window, like `:nohlsearch`.",
        &[],
        |_, ()| -> LuaResult<()> {
            crate::lua::with_ui_host(|host| host.clear_search());
            Ok(())
        },
    )?;
    Ok(())
}
