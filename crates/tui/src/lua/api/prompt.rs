//! `smelt.prompt` bindings - the main editable input surface.
//!
//! `win` is the `Win` userdata for the prompt input so plugins can bind
//! keys / events via the chainable handle API. `text()` snapshots
//! the current buffer; `set_text(s)` replaces it.

use super::image::LuaImage;
use crate::lua::parse::LuaStyle;
use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use smelt_buffer::source_marks::SourceMark;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::lua_type::LuaCallback;
use smelt_core::lua::module::LuaMod;
use smelt_view::picture::Image;

/// Options of `smelt.prompt.mark(ns, start, opts)`: give `virt_text` or
/// `end`.
#[derive(Default, Debug, LuaOpts)]
#[lua(name = "smelt.prompt.MarkOpts")]
pub(crate) struct LuaPromptMarkOpts {
    /// Text shown at `start` that is not part of the prompt. Newlines in it
    /// start rows of their own.
    pub virt_text: Option<String>,
    /// Exclusive end of the range of `text()` that `style` styles.
    #[lua(rename = "end")]
    pub end_offset: Option<i64>,
    /// Style of the text or the range. Text defaults to `GhostText`.
    pub style: Option<LuaStyle>,
}

/// A change of `smelt.prompt.replace_ranges`: `[start, end)` of `text()`
/// replaced with `text`.
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.prompt.Change")]
pub(crate) struct LuaPromptChange {
    /// Byte offset of `text()` where the range starts.
    pub start: i64,
    /// Exclusive end of the range; `start` for an insertion.
    #[lua(rename = "end")]
    pub end_offset: i64,
    /// The text that replaces the range.
    pub text: String,
}

impl LuaPromptMarkOpts {
    fn into_mark(self, start: usize) -> LuaResult<SourceMark> {
        match (self.virt_text, self.end_offset) {
            (Some(text), None) => Ok(SourceMark::Text {
                at: start,
                text,
                hl: match self.style {
                    Some(style) => style.group(),
                    None => smelt_core::theme::intern("GhostText"),
                },
            }),
            (None, Some(end)) => {
                let style = self
                    .style
                    .ok_or_else(|| LuaError::runtime("prompt.mark: a range needs a style"))?;
                Ok(SourceMark::Style {
                    range: start..end.max(0) as usize,
                    hl: style.group(),
                })
            }
            _ => Err(LuaError::runtime(
                "prompt.mark: give either virt_text or end",
            )),
        }
    }
}

fn session_epoch(app: &crate::app::TuiApp) -> u64 {
    app.core.signals.get("session_epoch").unwrap_or_default()
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "prompt",
        "The main editable input surface: win handle, text get/set, and cursor control.",
        Tier::UiHost,
    )?;
    m.fn_(
        "attachments",
        "Return the attached images in prompt order. The `prompt_attachment` signal is nil except when the painted prompt caret is on a label. It then holds the image `key`, zero-based screen `row` and `col`, and terminal `width` and `height`.",
        &[],
        |_, ()| -> LuaResult<Vec<LuaImage>> {
            Ok(crate::lua::try_with_app(|app| {
                app.prompt_buf()
                    .attachments
                    .iter()
                    .cloned()
                    .map(|image| LuaImage(Image::attachment(image)))
                    .collect()
            })
                .unwrap_or_default())
        },
    )?;
    m.fn_(
        "attachment_at_cursor",
        "Return the attached image whose label is under the prompt cursor, or nil.",
        &[],
        |_, ()| -> LuaResult<Option<LuaImage>> {
            Ok(
                crate::lua::try_with_app(|app| app.prompt_attachment_at_cursor().cloned())
                    .flatten()
                    .map(|image| LuaImage(Image::attachment(image))),
            )
        },
    )?;
    m.value(
        "win",
        "The prompt input window. Attach behaviour with `win:key(...)` and `win:on(...)`, and restyle it with `win:configure(...)`.",
        "smelt.win.Win",
        super::win::LuaWin {
            id: crate::app::PROMPT_WIN,
        },
    )?;
    m.declaration_fn(
        "set_resize_handle",
        "Make a window a mouse-drag handle for resizing the prompt. Its selectable text can still be selected and pressed; presses on its other cells resize, and a double click there resets the height. Pass false to disable it. This prompt-specific interaction is independent of the window's style and renderer, and lasts for the Lua generation that set it.",
        &["win", "enabled"],
        |_, (win, enabled): (super::win::LuaWin, Option<bool>)| -> LuaResult<()> {
            crate::lua::try_with_app(|app| { app.ui.configure_win_for_lua(win.id, |config| {
                    config.resizes = enabled.unwrap_or(true).then_some(crate::app::PROMPT_WIN);
                }) });
            Ok(())
        },
    )?;
    m.declaration_fn(
        "text",
        "Return the prompt input buffer's current text. Internal attachment markers are stripped - plugins see only the user-visible characters.",
        &[],
        |lua, ()| {
            crate::lua::try_with_app(|app| app.prompt_text(lua))
                .unwrap_or_else(|| lua.create_string(""))
        },
    )?;
    m.live_only_fn(
        "save_draft",
        "Capture the draft, attachments, cursor and undo history without changing the prompt or the user's stash. Call the returned function to restore once. It returns false after use or if the session changed.",
        &[],
        |lua, ()| -> LuaResult<LuaCallback<(), bool>> {
            let (epoch, draft) = crate::lua::with_app(|app| {
                (session_epoch(app), app.prompt.draft(crate::input::prompt_ctx_ref(&app.ui)))
            })?;
            let mut draft = Some(draft);
            let restore = lua.create_function_mut(move |_, ()| {
                let Some(draft) = draft.take() else { return Ok(false) };
                crate::lua::with_app(|app| {
                    if session_epoch(app) != epoch { return false; }
                    app.edit_prompt(|prompt, ctx| prompt.restore_draft(ctx, draft));
                    true
                })
            })?;
            LuaCallback::from_lua(LuaValue::Function(restore), lua)
        },
    )?;
    m.private_fn("__dialog_open", &[], |_, ()| {
        crate::lua::with_app(|app| app.ui.active_modal().is_some())
    })?;
    m.private_fn("__token", &[], |lua, ()| {
        crate::lua::with_app(|app| app.prompt_token(lua))?
    })?;
    m.private_fn("__command_text", &[], |lua, ()| {
        crate::lua::with_app(|app| {
            (app.prompt_first_char() == Some('/'))
                .then(|| app.prompt_text(lua))
                .transpose()
        })?
    })?;
    m.fn_(
        "is_empty",
        "True if the prompt has no text or attachments.",
        &[],
        |_, ()| -> LuaResult<bool> { crate::lua::with_app(|app| app.prompt_is_empty()) },
    )?;
    m.live_only_fn(
        "set_text",
        "Replace the prompt buffer with `text`, as one step that can be undone. The cursor lands at the end.",
        &["text"],
        |_, text: String| -> LuaResult<()> { crate::lua::with_app(|app| app.replace_prompt_text(text)) },
    )?;
    m.live_only_fn(
        "submit",
        "Submit the prompt as Enter does: send it, queue it while the agent works, or run the command it holds. With `text`, the prompt holds `text` first. The app submits after the current Lua callback returns.",
        &["text"],
        |_, text: Option<String>| -> LuaResult<()> {
            smelt_core::lua::require_local()?;
            crate::lua::with_app(|app| {
                app.lua.shared().queue_prompt_submit(text, crate::app::QueueStage::Turn)
            })?
            .map_err(LuaError::RuntimeError)
        },
    )?;
    m.live_only_fn(
        "steer",
        "Steer the current response with the prompt as Ctrl+Enter does: the agent reads it at its next request instead of waiting for the turn to end. Starts a turn when the agent is idle; does nothing when the prompt is empty. With `text`, the prompt holds `text` first. The app submits after the current Lua callback returns.",
        &["text"],
        |_, text: Option<String>| -> LuaResult<()> {
            smelt_core::lua::require_local()?;
            crate::lua::with_app(|app| {
                app.lua.shared().queue_prompt_submit(text, crate::app::QueueStage::Request)
            })?
            .map_err(LuaError::RuntimeError)
        },
    )?;
    m.fn_(
        "cursor",
        "Return the prompt cursor as a byte offset into `text()`.",
        &[],
        |_, ()| -> LuaResult<i64> { crate::lua::with_app(|app| app.prompt_cursor()) },
    )?;
    m.live_only_fn(
        "set_cursor",
        "Move the prompt cursor to byte offset `pos` in `text()`, snapped to a character boundary and clamped to the text length. Returns the resulting offset.",
        &["pos"],
        |_, pos: i64| -> LuaResult<i64> {
            crate::lua::with_app(|app| app.set_prompt_cursor(pos))
        },
    )?;
    m.live_only_fn(
        "replace_range",
        "UTF-8-safe replace of the byte range `[start, end)` in the prompt with `text`, as one step that can be undone. Endpoints are snapped to char boundaries and clamped to source length. Attachments inside the range stay in order before the replacement text. The cursor lands at `start + #text`. Returns the new cursor offset.",
        &["start", "end", "text"],
        |_, (start, end, text): (i64, i64, String)| -> LuaResult<i64> {
            crate::lua::with_app(|app| {
                app.replace_prompt_ranges(vec![(start, end, text)])
            })?
            .map_err(LuaError::RuntimeError)
        },
    )?;
    m.live_only_fn(
        "replace_ranges",
        "Replace each range of `changes`, byte ranges of `text()` as it is now that must not overlap, as one step that can be undone. Attachments inside a range stay in order before the replacement text. The cursor lands after the text of the last range. Returns the new cursor offset.",
        &["changes"],
        |_, changes: Vec<LuaPromptChange>| -> LuaResult<i64> {
            let changes: Vec<_> = changes
                .into_iter()
                .map(|change| (change.start, change.end_offset, change.text))
                .collect();
            crate::lua::with_app(|app| app.replace_prompt_ranges(changes))?
                .map_err(LuaError::RuntimeError)
        },
    )?;
    m.live_only_fn(
        "mark",
        "Show `opts.virt_text` at byte offset `start` of `text()` without adding it to the prompt, or style the range `[start, opts.end)`. The text moves with edits and wraps with the prompt; the cursor and copies skip it. Allocate `ns` via `smelt.ns(name)`.",
        &["ns", "start", "opts"],
        |_, (ns, start, opts): (u32, i64, LuaPromptMarkOpts)| -> LuaResult<()> {
            let mark = opts.into_mark(start.max(0) as usize)?;
            crate::lua::with_app(|app| {
                app.add_prompt_mark(smelt_buffer::buffer::NsId(ns), mark)
            })?;
            Ok(())
        },
    )?;
    m.live_only_fn(
        "clear_ns",
        "Remove the marks of `ns` from the prompt.",
        &["ns"],
        |_, ns: u32| -> LuaResult<()> {
            crate::lua::with_app(|app| app.clear_prompt_marks(smelt_buffer::buffer::NsId(ns)))
        },
    )?;
    m.live_only_fn(
        "unqueue",
        "Move queued messages above the current draft. Steers return only if the engine hasn't used them. Returns `false` for an empty queue.",
        &[],
        |_, ()| -> LuaResult<bool> {
            crate::lua::with_app(|app| app.unqueue())
        },
    )?;
    m.declaration_fn(
        "queued",
        "Return the queued prompts, oldest first, as `{ text, kind }` rows, including while execution is paused. `kind` is `request` for rows added to the current turn's next request, `turn` for rows waiting for the next turn, or `sending` for the last rows, which the session has not answered yet.",
        &[],
        |lua, ()| -> LuaResult<Vec<mlua::Table>> {
            let rows = crate::lua::try_with_app(|app| -> LuaResult<Vec<mlua::Table>> {
                let Some(viewer) = app.viewer() else {
                    return Ok(Vec::new());
                };
                let queued = viewer.queued().iter();
                let queued = queued.map(|input| (input.text.as_str(), input.stage.as_str()));
                let sending = viewer.sending().map(|text| (text, "sending"));
                let rows = queued.chain(sending).map(|(text, kind)| {
                    let row = lua.create_table()?;
                    row.set("text", text)?;
                    row.set("kind", kind)?;
                    Ok(row)
                });
                rows.collect()
            });
            rows.unwrap_or_else(|| Ok(Vec::new()))
        },
    )?;
    m.declaration_fn(
        "has_stash",
        "Return whether there is a stashed draft.",
        &[],
        |_, ()| -> LuaResult<bool> {
            Ok(crate::lua::try_with_app(|app| app.prompt.input.has_stash()).unwrap_or(false))
        },
    )?;
    m.live_only_fn(
        "stash",
        "Stash the Vim selection or whole draft with attachments. Returns `false` if the prompt is empty or a stash exists.",
        &[],
        |_, ()| -> LuaResult<bool> {
            crate::lua::with_app(|app| app.edit_prompt(|prompt, ctx| prompt.input.stash_scope(ctx)))
        },
    )?;
    m.live_only_fn(
        "unstash",
        "Restore the stash above existing text. An empty prompt also recovers a whole draft's undo history. Returns `false` if no stash exists.",
        &[],
        |_, ()| -> LuaResult<bool> {
            crate::lua::with_app(|app| app.edit_prompt(|prompt, ctx| prompt.input.restore_stash(ctx)))
        },
    )?;
    Ok(())
}
