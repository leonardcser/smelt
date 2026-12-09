//! `smelt.ui` - composable layout-tree primitives for the main TUI, overlays,
//! dialogs and decorations.
//!
//! Plugins register a composer with `smelt.ui.set_layout(fn)`. The host
//! retains its layout tree until terminal or prompt dimensions change or Lua
//! calls `smelt.ui.invalidate()`. The composer receives a state table and
//! returns a tree built from `vbox` / `hbox` / `frame` / `leaf`.
//!
//! The same constructors produce the node userdata accepted by
//! `smelt.overlay.new` via `opts.layout`.

use crate::lua::LuaShared;
use mlua::prelude::*;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;
use smelt_core::lua::LuaHandle;
use std::sync::Arc;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    // `smelt.ui` composes the screen. It's distinct from `smelt.layout`, which
    // composes block content inside transcript messages for tool renderers.
    let ui = LuaMod::supported(
        lua,
        smelt,
        "ui",
        "Screen layout: leaf, frame, box and split nodes for overlays, dialogs, decorations and the main layout composer.",
        Tier::UiHost,
    )?;

    super::overlay_layout::register_layout_constructors(&ui)?;

    {
        let s = shared.clone();
        ui.advanced_fn(
            "set_layout",
            "Register the retained main layout composer. The callback receives a state \
table (`term_w`, `term_h`, `prompt_input_rows`, plus `dialog` while a root dialog is active) and \
returns a node built from `smelt.ui.vbox`, `hbox`, `frame` and `leaf`. `state.dialog` is an \
opaque transcript-dialog stage with host-owned sizing and expansion behavior. While a root dialog \
is active, the returned tree must include the current stage exactly once and no retained dialog \
stages from earlier calls; otherwise the host uses the safe transcript-dialog-statusline fallback. \
Passing `nil` clears the composer and reverts to the engine's hardcoded layout. The tree is retained \
until dimensions change or `smelt.ui.invalidate()` is called.",
            &["composer"],
            move |lua, composer: Option<mlua::Function>| -> LuaResult<()> {
                let handle = match composer {
                    Some(f) => Some(LuaHandle::from_func(lua, f)?),
                    None => None,
                };
                if let Ok(mut slot) = s.main_layout_composer.lock() {
                    *slot = handle;
                }
                s.request_layout_refresh();
                Ok(())
            },
        )?;
    }

    {
        let shared = shared.clone();
        ui.advanced_fn(
            "invalidate",
            "Invalidate the retained main layout so its composer runs during the next frame. Use this after changing closed-over state that affects layout structure or constraints.",
            &[],
            move |_, ()| -> LuaResult<()> {
                shared.request_layout_refresh();
                Ok(())
            },
        )?;
    }

    Ok(())
}
