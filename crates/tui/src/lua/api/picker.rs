//! `smelt.picker` - native picker overlay. UiHost-only.
//!
//! The public `smelt.picker.new(spec)` lives in bundled Lua. It drives the
//! internal handle registered here: a list-style window in an overlay whose
//! rows the native picker materializes as its view scrolls.

use mlua::prelude::*;
use smelt_core::lua::doc::{record_class, Tier};
use smelt_core::lua::lua_type::{LuaClassDecl, LuaClassField, LuaType};
use smelt_core::lua::module::LuaMod;

/// Options of the internal picker constructor: `items` (non-empty rows) and
/// `placement` (`center`, `bottom`, `cursor` or `prompt_docked`).
struct LuaPickerOpts(mlua::Table);

impl LuaType for LuaPickerOpts {
    fn lua_type() -> String {
        "table".into()
    }
}

impl FromLua for LuaPickerOpts {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        Ok(Self(mlua::Table::from_lua(value, lua)?))
    }
}

/// Internal handle for a native picker overlay. Backed by a `WinId` - the
/// picker is a list-style win wrapped in an overlay. Selections are 1-based.
#[derive(Clone, Copy, Debug)]
pub struct LuaPicker {
    pub(crate) win: crate::smelt_edit::WinId,
}

impl LuaType for LuaPicker {
    fn lua_type() -> String {
        "any".into()
    }
}

fn to_index(selected: i64) -> usize {
    (selected.max(1) - 1) as usize
}

impl mlua::UserData for LuaPicker {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, ()| {
            Ok(format!("Picker#{}", this.win.0))
        });

        methods.add_method("win", |_, this, ()| Ok(super::win::LuaWin { id: this.win }));
        methods.add_method(
            "scope",
            |lua, this, (scope, actions): (String, mlua::Table)| {
                let id = crate::lua::with_ui_host(|host| {
                    host.with_ui(|ui| ui.overlay_for_leaf(this.win))
                })
                .ok_or_else(|| LuaError::external("picker is closed"))?;
                super::keymap::install_scope(
                    lua,
                    crate::smelt_edit::ScopeOwner::Overlay(id),
                    scope,
                    Some(actions),
                )
            },
        );

        methods.add_method("close", |_, this, ()| -> LuaResult<()> {
            crate::lua::with_ui_host(|host| host.close_overlay_leaf(this.win));
            Ok(())
        });

        // Replace the rows and land the cursor on `selected` (default 1) in
        // one step, so the selection never flashes to the first row.
        methods.add_method(
            "set_items",
            |_, this, (items, selected): (mlua::Table, Option<i64>)| -> LuaResult<()> {
                crate::lua::with_ui_host(|host| {
                    host.set_picker_items(this.win, &items, to_index(selected.unwrap_or(1)))
                })
                .map_err(LuaError::RuntimeError)
            },
        );

        methods.add_method("selected", |_, this, ()| -> LuaResult<Option<i64>> {
            Ok(
                crate::lua::try_with_ui_host(|host| host.picker_selected(this.win))
                    .flatten()
                    .map(|index| index as i64 + 1),
            )
        });

        methods.add_method("set_selected", |_, this, selected: i64| -> LuaResult<()> {
            crate::lua::with_ui_host(|host| host.set_picker_selected(this.win, to_index(selected)));
            Ok(())
        });

        methods.add_method("move", |_, this, delta: i64| -> LuaResult<()> {
            crate::lua::with_ui_host(|host| host.move_picker_selected(this.win, delta as isize));
            Ok(())
        });
    }
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "picker",
        "Pickers: choose one item from a list. `smelt.picker.new(spec)` opens a picker and returns a `smelt.picker.Picker`; `picker:wait()` yields for the choice. UiHost-only.",
        Tier::UiHost,
    )?;

    record_class(LuaClassDecl {
        name: "smelt.picker.Item",
        visibility: smelt_core::lua::doc::visibility_for_type("smelt.picker.Item"),
        doc: "Row accepted by pickers. A bare string is also accepted and is treated as `{ label = string }`.",
        fields: vec![
            LuaClassField { name: "label", ty: "string".into(), optional: false, doc: "Primary text shown for this row." },
            LuaClassField { name: "description", ty: "string".into(), optional: true, doc: "Secondary text shown next to the label." },
            LuaClassField { name: "current", ty: "boolean".into(), optional: true, doc: "Show a check after the label without moving the selection." },
            LuaClassField { name: "prefix", ty: "string".into(), optional: true, doc: "Small prefix rendered before the label." },
            LuaClassField { name: "prefix_style", ty: "string | smelt.Style".into(), optional: true, doc: "Shared style for the prefix: a theme group or style table." },
            LuaClassField { name: "label_style", ty: "string | smelt.Style".into(), optional: true, doc: "Shared style for the label: a theme group or style table." },
            LuaClassField { name: "search_terms", ty: "string".into(), optional: true, doc: "Extra text considered by fuzzy pickers." },
        ],
    });

    m.private_fn(
        "open",
        &["opts"],
        |lua, (opts,): (LuaPickerOpts,)| -> LuaResult<LuaPicker> {
            let cleanup = opts.0.get::<Option<mlua::Function>>("cleanup")?;
            let win = crate::lua::with_ui_host(|host| host.open_picker(opts.0))
                .map_err(|e| LuaError::RuntimeError(format!("picker: {e}")))?;
            if cleanup.is_some() {
                let id =
                    crate::lua::with_ui_host(|host| host.with_ui(|ui| ui.overlay_for_leaf(win)))
                        .expect("new picker belongs to an overlay");
                super::overlay_layout::mount_layout(
                    lua,
                    crate::smelt_edit::ScopeOwner::Overlay(id),
                    cleanup,
                )?;
            }
            Ok(LuaPicker { win })
        },
    )?;

    Ok(())
}
