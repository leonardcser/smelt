//! Host primitives for root-docked `smelt.dialog` layouts.

use mlua::prelude::*;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;
use smelt_core::lua::options::field;

struct LuaDialogOpenOpts(mlua::Table);

impl smelt_core::lua::lua_type::LuaType for LuaDialogOpenOpts {
    fn lua_type() -> String {
        "table".into()
    }
}

impl FromLua for LuaDialogOpenOpts {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        Ok(Self(mlua::Table::from_lua(value, lua)?))
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct LuaDockedDialog {
    id: crate::smelt_edit::ContainerId,
    modal: crate::smelt_edit::ModalId,
}

impl smelt_core::lua::lua_type::LuaType for LuaDockedDialog {
    fn lua_type() -> String {
        "any".into()
    }
}

impl mlua::UserData for LuaDockedDialog {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("close", |_, this, ()| {
            crate::lua::with_app(|app| app.close_docked_dialog(this.id))
        });
        methods.add_method("toggle_expanded", |_, this, ()| {
            crate::lua::with_app(|app| app.toggle_docked_dialog_expanded(this.id))
        });
        methods.add_method(
            "scope",
            |lua, this, (name, actions): (String, Option<mlua::Table>)| {
                super::keymap::install_scope(
                    lua,
                    crate::smelt_edit::ScopeOwner::Modal(this.modal),
                    name,
                    actions,
                )
            },
        );
    }
}

/// The agent's place on screen, held by one `smelt.ui.request`.
pub(crate) struct LuaDialogReservation(Option<std::rc::Rc<()>>);

impl LuaDialogReservation {
    pub(crate) fn new(reservation: std::rc::Rc<()>) -> Self {
        Self(Some(reservation))
    }
}

impl smelt_core::lua::lua_type::LuaType for LuaDialogReservation {
    fn lua_type() -> String {
        "any".into()
    }
}

impl mlua::UserData for LuaDialogReservation {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method_mut("release", |_, this, ()| {
            this.0 = None;
            Ok(())
        });
    }
}

fn optional_constraint(
    opts: &mlua::Table,
    key: &str,
) -> LuaResult<Option<crate::smelt_edit::Constraint>> {
    let value = opts.get::<mlua::Value>(key)?;
    if matches!(value, mlua::Value::Nil) {
        return Ok(None);
    }
    crate::lua::parse::constraint(Some(value), &format!("smelt.dialog.{key}"))
        .map(Some)
        .map_err(mlua::Error::external)
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let module = LuaMod::public(
        lua,
        smelt,
        "dialog",
        "Docked and centered dialogs. `smelt.dialog.new(spec)` opens one from panels of windows or `smelt.ui` nodes; `dialog:wait()` yields for its result. A docked dialog replaces the composer block. Optional viewers can also appear in screen slots. UiHost-only.",
        Tier::UiHost,
    )?;
    module.private_fn(
        "height",
        &["width", "height", "fit_cap"],
        |_, (width, height, fit_cap): (u16, u16, u16)| {
            crate::lua::with_app(|app| {
                let id = app.active_docked_dialog()?;
                app.ui.docked_surface_height(id, (width, height), fit_cap)
            })
        },
    )?;
    module.private_fn(
        "panel_scope",
        &["win", "scope", "actions"],
        |lua, (win, scope, actions): (super::win::LuaWin, String, mlua::Table)| {
            super::keymap::install_scope(
                lua,
                crate::smelt_edit::ScopeOwner::Panel(win.id),
                scope,
                Some(actions),
            )
        },
    )?;
    // The agent's place on screen until `release`, or nil when it is taken.
    module.private_fn(
        "__claim",
        &[],
        |_, ()| -> LuaResult<Option<LuaDialogReservation>> {
            crate::lua::with_app(|app| app.claim_agent_dialog())
        },
    )?;
    // Queue `open`, which gets the agent's place on screen once it is free,
    // and return an id for `__cancel_queued`.
    module.private_fn(
        "__queue",
        &["open"],
        |_, open: mlua::Function| -> LuaResult<u64> {
            crate::lua::with_app(|app| app.overlays.deferred_dialogs_mut().push_lua(open))
        },
    )?;
    module.private_fn("__cancel_queued", &["id"], |_, id: u64| -> LuaResult<()> {
        crate::lua::with_app(|app| app.overlays.deferred_dialogs_mut().cancel_lua(id))
    })?;
    module.private_fn("__close_all", &[], |_, ()| -> LuaResult<()> {
        crate::lua::with_app(|app| while app.close_active_modal() {})
    })?;
    module.private_fn(
        "__open",
        &["opts"],
        |lua, (opts,): (LuaDialogOpenOpts,)| -> LuaResult<LuaDockedDialog> {
            if smelt_core::lua::reg::RegistrationScope::active() {
                return Err(mlua::Error::external(
                    "view factories return layouts; open dialogs outside construction",
                ));
            }
            let opts = opts.0;
            let layout = opts
                .get::<mlua::AnyUserData>("layout")?
                .borrow::<super::overlay_layout::LuaUiLayout>()?
                .0
                .clone();
            let height = crate::lua::parse::constraint(
                opts.get::<mlua::Value>("height").ok(),
                "smelt.dialog.height",
            )
            .map_err(mlua::Error::external)?;
            let min_height = optional_constraint(&opts, "min_height")?;
            let max_height = optional_constraint(&opts, "max_height")?;
            let flag = |key| field::<Option<bool>, _>(&opts, key, "smelt.dialog");
            let blocks_agent = flag("blocks_agent")?.unwrap_or(false);
            let resizable = flag("resizable")?.unwrap_or(true);
            let (id, modal) = crate::lua::with_app(|app| {
                app.open_docked_dialog(
                    layout,
                    height,
                    min_height,
                    max_height,
                    blocks_agent,
                    resizable,
                )
            })?
            .map_err(mlua::Error::external)?;
            super::overlay_layout::mount_layout(
                lua,
                crate::smelt_edit::ScopeOwner::Modal(modal),
                opts.get("cleanup")?,
            )?;
            Ok(LuaDockedDialog { id, modal })
        },
    )?;
    Ok(())
}
