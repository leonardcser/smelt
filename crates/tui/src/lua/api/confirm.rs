//! `smelt.confirm.__*` primitives consumed by
//! `runtime/lua/smelt/dialogs/confirm.lua`.
//!
//! The Lua side owns dialog orchestration (mount the root dialog, attach
//! keymaps, route Submit / Dismiss) and composes the title / summary /
//! preview buffers itself through `smelt.buf`. The request payload (tool
//! name / args / access) flows through the `confirm_requested` signal, so
//! the dialog reads it once via `smelt.signal.get("confirm_requested")` instead of polling
//! Rust by handle. Rust exposes:
//!
//! - `__render_preview` - dispatches to the tool's `preview` callback.
//! - `__resolve` - final pick, removes the registry entry.
//!
//! Per-panel control (`scroll_by`, `focus`, …) goes through the
//! generic `smelt.dialog._panel_*` primitives surfaced by the
//! typed panel handles in `runtime/lua/smelt/dialog.lua`.

use mlua::prelude::*;

use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;
use smelt_transcript::transcript_model::ConfirmChoice;

use super::buf::LuaBuf;

/// Register `smelt.confirm.*` primitives.
pub(super) fn register(
    lua: &Lua,
    smelt: &mlua::Table,
    shared: &std::sync::Arc<crate::lua::LuaShared>,
) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "confirm",
        "Confirm dialog primitives - preview dispatch and choice resolution. UiHost-only.",
        Tier::UiHost,
    )?;

    // Calls the tool's `preview(args) -> smelt.layout` callback if registered, extracts
    // any buffer leaves from `app.ui`, then renders the layout into the dialog's
    // preview buffer at `width` cells (default: the terminal width). Returns false if
    // the tool registered no preview or the callback returned nil / an invalid value.
    let preview_shared = std::sync::Arc::clone(shared);
    m.private_fn(
        "__render_preview",
        &["buf", "handle_id", "width"],
        move |lua, (buf, handle_id, width): (LuaBuf, u64, Option<u16>)| -> LuaResult<bool> {
            let request =
                match crate::lua::with_agent_host(|host| host.confirm_preview_request(handle_id)) {
                    Some(request) => request,
                    None => return Ok(false),
                };
            let layout = match smelt_core::lua::LuaRuntime::call_tool_preview(
                lua,
                &preview_shared.core,
                &request.0,
                &request.1,
                Some(request.2),
            ) {
                Ok(Some(layout)) => layout,
                Ok(None) => return Ok(false),
                Err(error) => {
                    smelt_core::lua::LuaRuntime::record_error_with(
                        lua,
                        &preview_shared.core,
                        error,
                    );
                    return Ok(false);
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
                    return Ok(false);
                }
            };
            let width = width
                .filter(|width| *width > 0)
                .unwrap_or_else(|| smelt_view::term_width() as u16);
            Ok(crate::lua::try_with_ui_host(|host| {
                host.with_ui(|ui| {
                    let theme = ui.theme().clone();
                    let Some(buffer) = ui.buf_mut(buf.id) else {
                        return false;
                    };
                    smelt_transcript::content::builder::render_into(
                        buffer,
                        width,
                        &theme,
                        |sink| {
                            smelt_view::display_renderers::render_layout_ir_into(
                                sink, &preview, width,
                            );
                        },
                    );
                    true
                })
            })
            .unwrap_or(false))
        },
    )?;

    // smelt.confirm.__resolve(handle_id, decision, message?).
    // `decision` matches the `confirm_resolved` cell lexicon. Removes the registry entry.
    m.private_fn(
        "__resolve",
        &["handle_id", "decision", "message"],
        |_, (handle_id, decision, message): (u64, String, Option<String>)| -> LuaResult<()> {
            crate::lua::with_agent_host(|host| {
                host.resolve_confirm(handle_id, &decision, message);
            });
            Ok(())
        },
    )?;

    Ok(())
}

/// Stable string label for the `confirm_resolved` cell payload and `__resolve` input.
pub(crate) fn decision_label(choice: ConfirmChoice) -> &'static str {
    match choice {
        ConfirmChoice::Yes => "yes",
        ConfirmChoice::No => "no",
        ConfirmChoice::Session => "session",
        ConfirmChoice::SessionPath => "session_path",
    }
}

/// Parse a decision label back into `ConfirmChoice`. Unknown labels become `No`.
pub(crate) fn parse_decision(decision: &str) -> ConfirmChoice {
    match decision {
        "yes" => ConfirmChoice::Yes,
        "session" => ConfirmChoice::Session,
        "session_path" => ConfirmChoice::SessionPath,
        _ => ConfirmChoice::No,
    }
}
