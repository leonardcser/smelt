//! An approval capability goes only to the opener for that invocation.
//! Public signal IDs correlate events but cannot authorize a decision.

use mlua::prelude::*;

use smelt_core::lua::doc::{record_class, visibility_for_type, Tier};
use smelt_core::lua::lua_type::LuaClassDecl;
use smelt_core::lua::module::LuaMod;
use smelt_transcript::transcript_model::ConfirmChoice;

use super::buf::LuaBuf;

pub(crate) struct LuaRequest(pub(crate) std::rc::Rc<smelt_core::signals::ConfirmRequested>);

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    LuaMod::public(
        lua,
        smelt,
        "confirm",
        "Confirm dialog primitives - preview dispatch and choice resolution. UiHost-only.",
        Tier::UiHost,
    )?;

    record_class(LuaClassDecl {
        name: "smelt.confirm.Request",
        visibility: visibility_for_type("smelt.confirm.Request"),
        doc: "One pending permission request. Only the opener receives this handle.",
        fields: smelt_core::class_methods! {
            "smelt.confirm.Request";
            "info" => fn() -> mlua::Table, "A fresh copy of this request's snapshot: `handle_id`, `tool_name`, `summary`, `args`, `access`, `path`, `intent`, `protected` and `scope`. Later requests do not change it.",
            "preview" => fn(width: Option<u16>) -> Option<LuaBuf>, "Render a read-only tool preview at the given width or terminal width. Nil if unavailable or stale.",
            "resolve" => fn(decision: String, message: Option<String>) -> bool, "Decide once from the active blocking modal: `yes`, `no`, `session`, or `session_path` when a scope exists. False if invalid, guarded, covered, or stale.",
        },
    });
    Ok(())
}

impl mlua::UserData for LuaRequest {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("info", |lua, this, ()| this.0.to_lua(lua));
        methods.add_method(
            "preview",
            |lua, this, width: Option<u16>| -> LuaResult<Option<LuaBuf>> {
                let Some(request) = crate::lua::with_app(|app| {
                    app.core.confirms.get(this.0.handle_id).map(|entry| {
                        (
                            entry.req.tool_name.clone(),
                            entry.req.args.clone(),
                            entry.req.invocation_id,
                        )
                    })
                })?
                else {
                    return Ok(None);
                };
                let preview_shared = super::current_shared(lua)?;
                let layout = match smelt_core::lua::LuaRuntime::call_tool_preview(
                    lua,
                    &preview_shared.core,
                    &request.0,
                    &request.1,
                    Some(request.2),
                ) {
                    Ok(Some(layout)) => layout,
                    Ok(None) => return Ok(None),
                    Err(error) => {
                        smelt_core::lua::LuaRuntime::record_error_with(
                            lua,
                            &preview_shared.core,
                            error,
                        );
                        return Ok(None);
                    }
                };
                let preview = match smelt_view::display_layout::compile_layout_ir(&layout) {
                    Ok(preview) => preview,
                    Err(error) => {
                        smelt_core::lua::LuaRuntime::record_error_with(
                            lua,
                            &preview_shared.core,
                            format!("tool preview `{}`: {error}", request.0),
                        );
                        return Ok(None);
                    }
                };
                let width = width
                    .filter(|width| *width > 0)
                    .unwrap_or_else(|| smelt_view::term_width() as u16);
                let id = super::buf::create_or_open(&preview_shared, Default::default())?;
                crate::lua::with_app(|app| {
                    let ui = &mut app.ui;
                    let theme = ui.theme().clone();
                    let buffer = ui.buf_mut(id)?;
                    buffer.readonly = true;
                    smelt_transcript::content::builder::render_into(
                        buffer,
                        width,
                        &theme,
                        |sink| {
                            smelt_view::display_renderers::render_layout_ir_into(
                                sink,
                                &preview,
                                width,
                                &Default::default(),
                            );
                        },
                    );
                    Some(LuaBuf { id })
                })
            },
        );
        methods.add_method(
            "resolve",
            |_, this, (decision, message): (String, Option<String>)| {
                smelt_core::lua::require_local()?;
                let choice = match decision.as_str() {
                    "yes" => ConfirmChoice::Yes,
                    "no" => ConfirmChoice::No,
                    "session" => ConfirmChoice::Session,
                    "session_path" => ConfirmChoice::SessionPath,
                    _ => return Ok(false),
                };
                crate::lua::with_app(|app| app.answer_confirm(this.0.handle_id, choice, message))
            },
        );
    }
}

/// Stable string label for the `confirm_resolved` event.
pub(crate) fn decision_label(choice: ConfirmChoice) -> &'static str {
    match choice {
        ConfirmChoice::Yes => "yes",
        ConfirmChoice::No => "no",
        ConfirmChoice::Session => "session",
        ConfirmChoice::SessionPath => "session_path",
    }
}
