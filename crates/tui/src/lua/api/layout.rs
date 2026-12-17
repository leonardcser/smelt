//! `smelt.ui` - composable layout-tree primitives for the main TUI, overlays,
//! dialogs and decorations.
//!
//! Lua composes the screen from `smelt.ui.source` registrations. The host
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
use std::sync::Arc;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    // `smelt.ui` composes the screen. It's distinct from `smelt.layout`, which
    // composes block content inside transcript messages for tool renderers.
    let ui = LuaMod::public(
        lua,
        smelt,
        "ui",
        "Screen layout: leaf, frame, box and split nodes for overlays, dialogs, decorations and the main layout composer.",
        Tier::UiHost,
    )?;

    super::overlay_layout::register_layout_constructors(&ui)?;

    ui.private_fn(
        "mounted_windows",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            // Snapshot before allocating Lua objects: a finalizer may re-enter the UI.
            let mut windows = crate::lua::with_ui_host(|host| {
                host.with_ui(|ui| {
                    ui.iter_wins()
                        .filter_map(|(id, window)| {
                            let rect = ui
                                .paint_rect(id.into())
                                .or_else(|| window.viewport.map(|v| v.rect))?;
                            let owner = if let Some(overlay) = ui.overlay_for_leaf(id) {
                                format!("overlay:{}", overlay.0)
                            } else if let Some(modal) = ui.modal_for_leaf(id) {
                                format!("dialog:{}", modal.0)
                            } else if let Some(decoration) = ui.decoration_for_leaf(id) {
                                format!("decoration:{}", decoration.0)
                            } else {
                                "screen".to_owned()
                            };
                            let scopes = ui
                                .window_scopes(id)
                                .into_iter()
                                .map(|(_, name)| name.to_owned())
                                .chain(ui.base_scope(id).map(str::to_owned))
                                .collect::<Vec<_>>();
                            Some((id, rect, owner, scopes, ui.focus() == Some(id)))
                        })
                        .collect::<Vec<_>>()
                })
            })?;
            windows.sort_by_key(|(id, ..)| id.0);
            let out = lua.create_table()?;
            for (id, rect, owner, scopes, focused) in windows {
                let row = lua.create_table()?;
                row.set("win", super::win::LuaWin { id })?;
                row.set("rect", crate::lua::parse::rect_to_lua(lua, rect)?)?;
                row.set("owner", owner)?;
                row.set("scopes", scopes)?;
                row.set("focused", focused)?;
                out.push(row)?;
            }
            Ok(out)
        },
    )?;

    {
        let shared = shared.clone();
        ui.declaration_fn(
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
