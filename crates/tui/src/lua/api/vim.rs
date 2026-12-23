//! `smelt.vim` bindings - the focused-pane `VimMode` and `/` search highlights.

use lua_doc_derive::LuaAlias;
use mlua::prelude::*;
use smelt_core::lua::doc::{record_class, visibility_for_type, Tier};
use smelt_core::lua::lua_type::{LuaClassDecl, LuaType};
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

struct LuaSearch(u64);

impl LuaType for LuaSearch {
    fn lua_type() -> String {
        "smelt.vim.Search".into()
    }
}

impl mlua::UserData for LuaSearch {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("preview", |_, this, query: String| {
            crate::lua::with_app(|app| app.preview_search(this.0, query))
        });
        methods.add_method("confirm", |_, this, query: String| {
            crate::lua::with_app(|app| app.finish_search_preview(this.0, Some(query)))
        });
        methods.add_method("cancel", |_, this, ()| {
            crate::lua::with_app(|app| app.finish_search_preview(this.0, None))
        });
    }
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "vim",
        "Vim state: the mode of the focused vim-enabled surface and the highlights of `/` and `?` search. UiHost-only.",
        Tier::UiHost,
    )?;
    m.declaration_fn(
        "mode",
        "Return the vim mode of the focused surface, or `nil` if it isn't vim-enabled.",
        &[],
        |_, ()| -> LuaResult<Option<LuaVimMode>> {
            Ok(
                crate::lua::try_with_app(|app| app.focused_vim_mode().map(LuaVimMode::from))
                    .flatten(),
            )
        },
    )?;
    m.live_only_fn(
        "set_mode",
        "Switch the vim mode of the focused vim-enabled window. Raises on unknown values.",
        &["mode"],
        |_, mode: LuaVimMode| -> LuaResult<()> {
            let target = mode.into();
            crate::lua::with_app(|app| app.set_focused_vim_mode(target))?;
            Ok(())
        },
    )?;
    m.fn_(
        "command_mode",
        "True when the focused window treats printable keys as commands and Vim isn't waiting for a follow-up key.",
        &[],
        |_, ()| crate::lua::with_app(|app| {
            app.ui
                .focused_window()
                .is_some_and(|win| win.plain_keys_are_commands() && !win.vim_has_pending_input())
        }),
    )?;
    m.fn_(
        "search_active",
        "True if a search is installed or navigation is pending in the focused window.",
        &[],
        |_, ()| {
            crate::lua::with_app(|app| app.ui.focus().is_some_and(|win| app.search_active(win)))
        },
    )?;
    m.live_only_fn(
        "repeat_search",
        "Move to the next match in the focused window, reversing the search direction when requested. Returns whether the request was handled.",
        &["reverse"],
        |_, reverse: Option<bool>| crate::lua::with_app(|app| app.ui.focus().is_some_and(|win| app.repeat_search(win, reverse.unwrap_or(false)))),
    )?;
    m.live_only_fn(
        "search_word",
        "Search for the whole word at or after the cursor. Returns whether a search started. Pass true for backward search.",
        &["backward"],
        |_, backward: Option<bool>| crate::lua::with_app(|app| app.search_word(backward.unwrap_or(false))),
    )?;
    record_class(LuaClassDecl {
        name: "smelt.vim.Search",
        visibility: visibility_for_type("smelt.vim.Search"),
        doc: "Live literal search bound to its original document and cursor. Methods return false once replaced, confirmed or cancelled.",
        fields: smelt_core::class_methods! {
            "smelt.vim.Search";
            "preview" => fn(query: String) -> bool, "Preview matches from the original position. Supersedes older pending results.",
            "confirm" => fn(query: String) -> bool, "Commit the final query and keep its highlights. An empty query cancels.",
            "cancel" => fn() -> bool, "Cancel pending work and restore the original view.",
        },
    });
    m.live_only_fn(
        "begin_search",
        "Begin an incremental search before moving focus into a search input. Returns nil if no searchable view is active. Pass true to search backward.",
        &["backward"],
        |_, backward: Option<bool>| Ok(crate::lua::with_app(|app| app.start_search_preview(backward.unwrap_or(false)))?.map(LuaSearch)),
    )?;
    m.live_only_fn(
        "clear_search",
        "End the active `/` or `?` search and remove its highlights from the searched window, like `:nohlsearch`.",
        &[],
        |_, ()| -> LuaResult<()> { crate::lua::with_app(|app| app.clear_search()) },
    )?;
    Ok(())
}
