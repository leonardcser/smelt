//! `smelt.overlay` - Overlay handle. UiHost-only.
//!
//! `smelt.overlay.new(opts)` opens an overlay rendered from `opts.layout`
//! (a `smelt.ui.Node` tree) and returns an `Overlay`
//! userdata. `opts.name` opts the overlay into hot-reload survival.
//! `opts.scope` puts the overlay in a keymap scope, whose bindings fire when
//! any leaf of the overlay holds focus, with `opts.actions` implementing it.

use mlua::prelude::*;
use smelt_core::lua::doc::{record_class, Tier};
use smelt_core::lua::lua_type::{LuaClassDecl, LuaClassField, LuaType};
use smelt_core::lua::module::LuaMod;

/// Options accepted by `smelt.overlay.new(opts)`.
struct LuaOverlayNewOpts(mlua::Table);

impl LuaType for LuaOverlayNewOpts {
    fn lua_type() -> String {
        record_class(LuaClassDecl {
            name: "smelt.overlay.NewOpts",
            visibility: smelt_core::lua::doc::visibility_for_type("smelt.overlay.NewOpts"),
            doc: "Options for `smelt.overlay.new(opts)`. Unknown options and fields that do not apply to the chosen anchor raise an error.",
            fields: vec![
                LuaClassField { name: "layout", ty: "smelt.ui.Node".into(), optional: false, doc: "Layout tree to render inside the overlay." },
                LuaClassField { name: "name", ty: "string".into(), optional: true, doc: "Reopen this overlay in place. User resizing survives; omitted options, including scope, reset to their defaults." },
                LuaClassField { name: "title", ty: "string | smelt.Span | (string | smelt.Span)[]".into(), optional: true, doc: "Optional title rendered in the overlay border." },
                LuaClassField { name: "border", ty: "boolean | string | table".into(), optional: true, doc: "Border style override; parsed with the shared border vocabulary." },
                LuaClassField { name: "anchor", ty: "\"dock_bottom\"|\"dock_top\"|\"dock_left\"|\"dock_right\"|\"center\"|\"cursor\"|\"screen_at\"|\"win\"|\"region\"|\"popup\"".into(), optional: true, doc: "Defaults to `dock_bottom`. `region` sizes and aligns inside a named screen region. `popup` fits above it, or below if the region starts at the top. Missing regions hide non-modal overlays; modals fall back to the screen." },
                LuaClassField { name: "above_rows", ty: "integer".into(), optional: true, doc: "Rows to keep clear above the bottom dock, typically the statusline height." },
                LuaClassField { name: "target", ty: "smelt.win.Win | integer | string".into(), optional: true, doc: "Target window for `win`, or the name passed to `smelt.ui.region` for `region` and `popup`." },
                LuaClassField { name: "attach", ty: "string".into(), optional: true, doc: "Alignment point for `win` or `region` such as `nw`, `center`, or `se`." },
                LuaClassField { name: "fallback", ty: "smelt.win.Win".into(), optional: true, doc: "Window to follow when a `popup`'s target region is absent or empty." },
                LuaClassField { name: "row", ty: "integer".into(), optional: true, doc: "Screen row offset for `anchor = \"screen_at\"`." },
                LuaClassField { name: "col", ty: "integer".into(), optional: true, doc: "Screen column offset for `anchor = \"screen_at\"`." },
                LuaClassField { name: "row_offset", ty: "integer".into(), optional: true, doc: "Row offset for `anchor = \"win\"` or `\"cursor\"`." },
                LuaClassField { name: "col_offset", ty: "integer".into(), optional: true, doc: "Column offset for `anchor = \"win\"` or `\"cursor\"`." },
                LuaClassField { name: "corner", ty: "string".into(), optional: true, doc: "Corner used by `screen_at` and `cursor` (`nw`, `ne`, `sw`, or `se`)." },
                LuaClassField { name: "width", ty: "integer | string | table".into(), optional: true, doc: "Overlay width constraint. Accepts cells, `\"N%\"`, `\"fit\"`, `\"fill\"`, `\"min:N\"`, `\"max:N\"`, `\"ratio:N/M\"`, or long table form." },
                LuaClassField { name: "height", ty: "integer | string | table".into(), optional: true, doc: "Overlay height constraint. Same vocabulary as `width`." },
                LuaClassField { name: "max_width", ty: "integer | string | table".into(), optional: true, doc: "Optional upper bound applied after width resolves." },
                LuaClassField { name: "max_height", ty: "integer | string | table".into(), optional: true, doc: "Optional upper bound applied after height resolves." },
                LuaClassField { name: "min_width", ty: "integer | string | table".into(), optional: true, doc: "Optional lower bound applied after width resolves." },
                LuaClassField { name: "min_height", ty: "integer | string | table".into(), optional: true, doc: "Optional lower bound applied after height resolves." },
                LuaClassField { name: "modal", ty: "boolean".into(), optional: true, doc: "Whether the overlay takes focus and blocks input behind it. Defaults to false. Cannot be combined with `transparent` or `input`." },
                LuaClassField { name: "on_close", ty: "fun()".into(), optional: true, doc: "Called once when the overlay closes, not when its layout changes. Reopening a named overlay replaces this callback." },
                LuaClassField { name: "blocks_agent", ty: "boolean".into(), optional: true, doc: "Whether the overlay should block agent progress while open." },
                LuaClassField { name: "reserve", ty: "boolean".into(), optional: true, doc: "Keep navigation targets below this top-anchored window overlay. Uses its clipped bottom edge; overlapping reservations are not added. Does not move or stack overlays. Defaults to false." },
                LuaClassField { name: "transparent", ty: "boolean".into(), optional: true, doc: "Draw the overlay as a see-through layer: its rect is not cleared, so only the cells its leaves draw cover what is under it, and the mouse passes through. Not modal by default; cannot be modal, draggable or resizable." },
                LuaClassField { name: "z", ty: "integer".into(), optional: true, doc: "Z-index. Higher overlays render above lower overlays." },
                LuaClassField { name: "draggable", ty: "boolean | smelt.overlay.DragConfig".into(), optional: true, doc: "Enable or configure mouse dragging." },
                LuaClassField { name: "resizable", ty: "boolean | smelt.overlay.ResizeConfig".into(), optional: true, doc: "Enable or configure mouse resize handles." },
                LuaClassField { name: "input", ty: "smelt.win.Win".into(), optional: true, doc: "Borrow an external input's focus for this non-modal overlay. Its scope follows the input's own scope. Clicking outside the input and overlay requests dismissal." },
                LuaClassField { name: "scope", ty: "string".into(), optional: true, doc: "Keymap scope of the overlay. Its bindings fire while any leaf of the overlay has focus, after the focused window's own scope." },
                LuaClassField { name: "actions", ty: "table<string, fun(ctx: table): boolean?>".into(), optional: true, doc: "Implementations of the scope's actions, by action name. Requires `scope`." },
            ],
        });
        "smelt.overlay.NewOpts".into()
    }
}

impl FromLua for LuaOverlayNewOpts {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        Ok(Self(mlua::Table::from_lua(value, lua)?))
    }
}

/// Lua-side handle for an `OverlayId`.
#[derive(Clone, Copy, Debug)]
pub struct LuaOverlay {
    pub(crate) id: crate::smelt_edit::OverlayId,
}

impl LuaType for LuaOverlay {
    fn lua_type() -> String {
        "smelt.overlay.Overlay".into()
    }
}

impl FromLua for LuaOverlay {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        Ok(*mlua::AnyUserData::from_lua(value, lua)?.borrow::<Self>()?)
    }
}

/// Resolve plugin views before borrowing the UI. Commit their ownership only
/// after the host accepts the new tree, including a named overlay reopening.
fn mount_layout(
    lua: &Lua,
    node: mlua::AnyUserData,
    previous: Option<LuaOverlay>,
    on_close: Option<mlua::Function>,
    mount: impl FnOnce(mlua::AnyUserData) -> LuaResult<Option<LuaOverlay>>,
) -> LuaResult<Option<LuaOverlay>> {
    let prepare =
        smelt_core::lua::module::internal_api_function(lua, "smelt.ui", "prepare_layout")?;
    let (resolved, finish): (mlua::AnyUserData, mlua::Function) =
        prepare.call((node, previous.map(|overlay| overlay.id.0), on_close))?;
    let result = mount(resolved);
    if let Ok(Some(overlay)) = &result {
        super::overlay_layout::mount_layout(
            lua,
            crate::smelt_edit::ScopeOwner::Overlay(overlay.id),
            finish.call(overlay.id.0)?,
        )?;
    } else {
        finish.call::<()>(())?;
    }
    result
}

impl mlua::UserData for LuaOverlay {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, ()| {
            Ok(format!("Overlay#{}", this.id.0))
        });

        methods.add_method("rect", |lua, this, ()| -> LuaResult<Option<mlua::Table>> {
            crate::lua::with_app(|app| app.ui.resolved_overlay_rect(this.id))?
                .map(|rect| crate::lua::parse::rect_to_lua(lua, rect))
                .transpose()
        });

        methods.add_method(
            "set_layout",
            |lua, this, node: mlua::AnyUserData| -> LuaResult<bool> {
                if !crate::lua::with_app(|app| app.ui.overlay(this.id).is_some())? {
                    return Ok(false);
                }
                mount_layout(lua, node, Some(*this), None, |resolved| {
                    let layout = resolved.borrow::<super::overlay_layout::LuaUiLayout>()?;
                    crate::lua::with_app(|app| {
                        crate::lua::ui_ops::set_overlay_layout(app, this.id, &layout.0)
                    })?
                    .map(|open| open.then_some(*this))
                    .map_err(|e| LuaError::RuntimeError(format!("overlay:set_layout: {e}")))
                })
                .map(|mounted| mounted.is_some())
            },
        );

        methods.add_method("close", |_, this, ()| -> LuaResult<()> {
            crate::lua::with_app(|app| app.close_overlay(this.id))
        });

        methods.add_method(
            "scope",
            |lua, this, (name, actions): (String, Option<mlua::Table>)| {
                super::keymap::install_scope(
                    lua,
                    crate::smelt_edit::ScopeOwner::Overlay(this.id),
                    name,
                    actions,
                )
            },
        );
    }
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "overlay",
        "Overlay handle constructor. `smelt.overlay.new(opts)` opens an overlay from `opts.layout` (a `smelt.ui.Node`) and returns an `Overlay` userdata. \
`opts.name` opts the overlay into hot-reload survival. `opts.width` and `opts.height` size the overlay rect (per axis) using the same constraint vocabulary as `smelt.ui.vbox`/`hbox` slots - integer cells, `\"N%\"`, `\"fit\"` (default; read the layout's natural size), `\"fill\"`, `\"max:N\"`, etc. `opts.max_width`/`opts.max_height` cap the resolved size from above; `opts.min_width`/`opts.min_height` floor it from below - pair either with `\"fit\"` to express \"shrink to content, clamped between floor and cap\". `opts.draggable` accepts a boolean or `smelt.overlay.DragConfig`; `true` enables title drag plus inert-body drag. `opts.resizable` accepts a boolean or `smelt.overlay.ResizeConfig`; `true` enables floating-safe left/right/bottom handles without stealing the title row. `opts.scope` names the overlay's keymap scope and `opts.actions` implements its actions. UiHost-only.",
        Tier::UiHost,
    )?;

    record_class(LuaClassDecl {
        name: "smelt.overlay.DragConfig",
        visibility: smelt_core::lua::doc::visibility_for_type("smelt.overlay.DragConfig"),
        doc: "Overlay drag configuration table. Use `true` for the floating default: title chrome plus inert-body drag.",
        fields: vec![
            LuaClassField {
                name: "title",
                ty: "boolean".into(),
                optional: true,
                                doc: "When true, the overlay chrome moves the overlay unless a resize handle owns the cell.",
            },
            LuaClassField {
                name: "body",
                ty: "boolean | \"inert\"".into(),
                optional: true,
                                doc: "`true` moves from any body leaf; `\"inert\"` moves only from non-focusable, non-selectable leaves.",
            },
        ],
    });

    record_class(LuaClassDecl {
        name: "smelt.overlay.ResizeConfig",
        visibility: smelt_core::lua::doc::visibility_for_type("smelt.overlay.ResizeConfig"),
        doc: "Overlay resize configuration table. Use `true` for the floating default: left/right/bottom edges and corners, leaving the top chrome for drag.",
        fields: vec![
            LuaClassField {
                name: "top",
                ty: "boolean".into(),
                optional: true,
                                doc: "Enable top-edge resize.",
            },
            LuaClassField {
                name: "right",
                ty: "boolean".into(),
                optional: true,
                                doc: "Enable right-edge resize.",
            },
            LuaClassField {
                name: "bottom",
                ty: "boolean".into(),
                optional: true,
                                doc: "Enable bottom-edge resize.",
            },
            LuaClassField {
                name: "left",
                ty: "boolean".into(),
                optional: true,
                                doc: "Enable left-edge resize.",
            },
            LuaClassField {
                name: "corners",
                ty: "boolean".into(),
                optional: true,
                                doc: "Upgrade cells where two enabled edges meet into diagonal resize handles.",
            },
        ],
    });

    record_class(LuaClassDecl {
        name: "smelt.overlay.Overlay",
        visibility: smelt_core::lua::doc::visibility_for_type("smelt.overlay.Overlay"),
        doc: "Overlay handle returned by `smelt.overlay.new(opts)`.",
        fields: smelt_core::class_methods! {
            "smelt.overlay.Overlay";
            "rect" => fn() -> Option<mlua::Table>, "Return the current compositor-resolved rectangle, including chrome, or nil when closed or its anchor is unavailable.",
            "set_layout" => fn(layout: super::overlay_layout::LuaUiLayout) -> bool, "Replace the layout, keeping overlay options and unchanged slot instances. Omitted caller-owned windows become unmounted, not destroyed. Close them explicitly when no longer needed. Returns false if already closed.",
            "close" => fn() -> (), "Close the overlay. No-op if already closed.",
            "scope" => fn(name: String, actions: Option<mlua::Table>) -> (), "Put the overlay in keymap scope `name`, with `actions` mapping the scope's action names to functions. Replaces its previous scope.",
        },
    });

    m.private_declaration_fn("modal_open", &[], |_, ()| {
        Ok(
            crate::lua::try_with_app(|app| app.ui.active_modal_overlay().is_some())
                .unwrap_or(false),
        )
    })?;
    m.fn_(
        "new",
        "Open an overlay rendered from `opts.layout` (a `smelt.ui.Node`) and return an `Overlay` userdata. `opts.name` opts the overlay into hot-reload survival. `opts.width` and `opts.height` size the overlay rect (per axis) using the same constraint vocabulary as `smelt.ui.vbox`/`hbox` slots - integer cells, `\"N%\"`, `\"fit\"` (default; read the layout's natural size), `\"fill\"`, `\"max:N\"`, etc. `opts.max_width`/`opts.max_height` cap the resolved size from above; `opts.min_width`/`opts.min_height` floor it from below - pair either with `\"fit\"` to express \"shrink to content, clamped between floor and cap\". `opts.draggable` accepts a boolean or `smelt.overlay.DragConfig`; `opts.resizable` accepts a boolean or `smelt.overlay.ResizeConfig`. `opts.scope` names the overlay's keymap scope and `opts.actions` implements its actions.",
        &["opts"],
        |lua, (opts,): (LuaOverlayNewOpts,)| -> LuaResult<LuaOverlay> {
            if smelt_core::lua::reg::RegistrationScope::active() {
                return Err(LuaError::external("view factories return layouts; open overlays outside construction"));
            }
            let mut opts = smelt_core::lua::options::LuaOptions::new(opts.0, "overlay");
            let actions = opts.get::<Option<mlua::Table>>("actions")?;
            let scope = match opts.string("scope")? {
                Some(name) => Some(super::keymap::ScopeBinding::parse(name, actions)?),
                None if actions.is_some() => return Err(LuaError::RuntimeError("overlay: `actions` requires `scope`".into())),
                None => None,
            };
            let node = opts.get::<mlua::AnyUserData>("layout")
                .map_err(|_| LuaError::external("overlay: missing `layout = <smelt.ui.Node>`"))?;
            let overlay = mount_layout(lua, node, None, opts.get("on_close")?, |resolved| {
                let layout = resolved.borrow::<super::overlay_layout::LuaUiLayout>()?;
                let id = crate::lua::with_app(|app| crate::lua::ui_ops::open_overlay(app, opts, &layout.0))??;
                Ok(Some(LuaOverlay { id }))
            })?.expect("opening an overlay always returns its handle");
            if let Some(scope) = scope {
                scope.install(lua, crate::smelt_edit::ScopeOwner::Overlay(overlay.id))?;
            }
            Ok(overlay)
        },
    )?;

    Ok(())
}
