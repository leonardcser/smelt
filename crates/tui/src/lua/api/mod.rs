//! UiHost-tier Lua API bindings (require a terminal UI context).
//! Host-tier bindings are registered first via `smelt_core::lua::api::register_host_api`.

mod buf;
mod clipboard;
pub(crate) mod confirm;
pub(crate) mod dialog;
mod editor;
mod history;
pub(crate) mod image;
mod input;
pub(super) mod keymap;
mod layout;
mod overlay;
pub(crate) mod overlay_layout;
mod paint;
mod program;
mod prompt;
mod references;
mod session;
pub(crate) mod terminal;
pub(crate) mod theme;
pub(crate) mod transcript;
pub(crate) mod vim;
pub(crate) mod win;

use super::{LuaRuntime, LuaShared};
use mlua::prelude::*;
use smelt_core::lua::doc::{record_module_doc, ApiVisibility, Tier};
use smelt_core::lua::module::LuaMod;
use std::sync::Arc;

fn current_shared(lua: &Lua) -> LuaResult<Arc<LuaShared>> {
    lua.app_data_ref::<Arc<LuaShared>>()
        .map(|shared| Arc::clone(&shared))
        .ok_or_else(|| LuaError::runtime("no TUI generation registered"))
}

impl LuaRuntime {
    pub(super) fn register_api(lua: &Lua, shared: &Arc<LuaShared>) -> LuaResult<()> {
        lua.set_app_data(Arc::clone(shared));
        smelt_core::lua::doc::install_ui_host_availability(
            lua,
            crate::lua::app_ref::ui_host_available,
        );
        let smelt: mlua::Table = lua.globals().get("smelt")?;

        record_module_doc(
            "smelt.input",
            "First-class single-line input widget. `smelt.input.new(opts)` returns a handle with `:win()`, `:buf()`, `:text()`, `:set_text()`, `:on()`, and `:key()`; editing keys and paste use the shared line-input core.",
            ApiVisibility::Public,
        );
        record_module_doc(
            "smelt.banner",
            "Startup banner extension point. `smelt.banner.source(name, fn, opts?)` adds subtitle lines under the logo, ordered by `opts.order`, and returns a `Reg` that removes them. `smelt.banner.refresh()` rebuilds the banner after a source's lines change.",
            ApiVisibility::Public,
        );
        record_module_doc(
            "smelt.bar",
            "Bars: rows of items from named sources, laid out as a filled strip or a rule. `smelt.bar.new(opts)` returns a `smelt.bar.Bar` that owns its window; place it in a layout with `bar:node()`. `smelt.statusline`, `smelt.headerline`, `smelt.prompt.aux`, `smelt.prompt.top` and `smelt.prompt.bottom` are bars. Items are `smelt.bar.Item`, a bar's look is `smelt.bar.Config`, and the bar itself is `smelt.bar.Bar`; all are documented in Types.",
            ApiVisibility::Public,
        );
        record_module_doc(
            "smelt.tips",
            "Discovery tips shown in the prompt bar and banner. `smelt.tips.register(tip)` adds or replaces a prompt tip by `id`. The prompt shows one tip until the next turn, least read first, and a tip retires after it was read twice; `/tip` still shows it. `smelt.settings.show_tips = false` hides all tips.",
            ApiVisibility::Public,
        );
        record_module_doc(
            "smelt.list",
            "Selectable list of arbitrary items. `smelt.list.new(opts)` returns a `smelt.list.List` that owns its buffer and list window and maps the selection to the original items, with optional filtering; place `list:win()` in a dialog or layout.",
            ApiVisibility::Public,
        );

        smelt_harness::session::api::register(lua, &smelt, &shared.core)?;
        keymap::register(lua, &smelt, shared)?;
        theme::register(lua, &smelt)?;
        buf::register(lua, &smelt, shared)?;
        clipboard::register(lua, &smelt)?;
        editor::register(lua, shared)?;
        win::register(lua, &smelt)?;
        dialog::register(lua, &smelt)?;
        overlay::register(lua, &smelt)?;
        record_module_doc(
            "smelt.picker",
            "Pickers: choose one item from a list. `smelt.picker.new(spec)` opens a picker and returns a `smelt.picker.Picker`; `picker:wait()` yields for the choice.",
            ApiVisibility::Public,
        );
        image::register(lua, &smelt)?;
        prompt::register(lua, &smelt)?;
        confirm::register(lua, &smelt)?;
        layout::register(lua, &smelt, shared)?;
        paint::register(lua, &smelt, shared)?;
        history::register(lua, &smelt, shared)?;
        input::register(lua, &smelt, shared)?;
        session::register(lua, &smelt)?;
        program::register(lua, &smelt, shared)?;
        terminal::register(lua, &smelt, shared)?;
        transcript::register(lua, &smelt)?;
        references::register(lua, &smelt, shared)?;
        vim::register(lua, &smelt)?;

        // Cross-cutting UiHost-tier additions to host modules.
        let cmd = LuaMod::extend(lua, smelt.get("cmd")?, "smelt.cmd", Tier::UiHost);
        let command_shared = Arc::clone(shared);
        cmd.live_only_fn(
            "ex",
            "Schedule a terminal Ex command after this callback. Pass the text after `:`, for example `close` or `!git log`. Only local UI code can submit Ex commands.",
            &["text"],
            move |_, text: String| -> LuaResult<()> {
                smelt_core::lua::require_local()?;
                if smelt_core::lua::current_tool_invocation().is_some() {
                    return Err(LuaError::runtime("tools cannot dispatch user commands"));
                }
                command_shared
                    .queue_deferred(super::DeferredCommand::Ex(text))
                    .map_err(LuaError::RuntimeError)
            },
        )?;
        let smelt_root = LuaMod::extend(lua, smelt.clone(), "smelt", Tier::UiHost);
        smelt_root.declaration_fn(
            "focus",
            "Return which top-level pane currently has focus: `\"transcript\"` or `\"prompt\"`.",
            &[],
            |_, ()| -> LuaResult<String> {
                Ok(crate::lua::try_with_app(|app| {
                    match app.app_focus {
                        crate::app::AppFocus::Content => "transcript",
                        crate::app::AppFocus::Prompt => "prompt",
                    }
                    .to_string()
                })
                .unwrap_or_default())
            },
        )?;
        let host_root = LuaMod::extend(lua, smelt, "smelt", Tier::Host);
        host_root.private_fn("__ui_host_available", &[], |_, ()| {
            Ok(crate::lua::app_ref::ui_host_available())
        })?;
        host_root.fn_(
            "ns",
            "Look up or allocate a stable namespace id for `name`. Namespaces scope `buf:mark` / `buf:clear_ns` calls so plugins can repaint their region without disturbing others.",
            &["name"],
            |_, name: String| -> LuaResult<u32> {
                Ok(smelt_core::buffer::create_namespace(&name).0)
            },
        )?;
        Ok(())
    }
}

// ── color projection helpers ──────────────────────────────────────────

/// Project a `Color` to an ANSI 256 palette index. `Color::Reset` → `None`.
/// The 16 named colors map to their canonical ANSI slots; RGB triples are
/// snapped to the nearest 6×6×6 cube entry.
pub(crate) fn color_to_ansi(color: smelt_core::style::Color) -> Option<u8> {
    use smelt_core::style::Color;
    match color {
        Color::AnsiValue(v) => Some(v),
        Color::Reset => None,
        Color::Rgb { r, g, b } => Some(smelt_core::style::rgb_to_ansi256(r, g, b)),
        named => smelt_core::palette::ansi_index(named),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_core::style::Color;

    #[test]
    fn color_to_ansi_named_round_trips() {
        assert_eq!(color_to_ansi(Color::Red), Some(9));
        assert_eq!(color_to_ansi(Color::White), Some(15));
        assert_eq!(color_to_ansi(Color::Reset), None);
        assert_eq!(color_to_ansi(Color::AnsiValue(208)), Some(208));
    }
}
