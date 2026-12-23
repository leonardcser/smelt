//! `smelt.win` - Win handle. UiHost-only.
//!
//! `smelt.win.new(buf, opts?)` opens a split window over `buf` (a `Buf`
//! handle) and returns a `Win` userdata. `opts.name` opts the window
//! into hot-reload survival.
//!
//! Keymap / event registrations return a `Reg` userdata with a
//! single `:remove()` method that frees the binding.

use super::current_shared;
use crate::lua::parse::{LuaConstraint, LuaStyle};
use crate::lua::{parse_keybind, ui_ops};
use lua_doc_derive::{LuaAlias, LuaOpts};
use mlua::prelude::*;
use smelt_core::lua::doc::{record_class, Tier};
use smelt_core::lua::lua_type::{LuaCallback, LuaClassDecl, LuaClassField, LuaType};
use smelt_core::lua::module::LuaMod;
use smelt_core::lua::options::LuaOptions;
use smelt_core::lua::reg::LuaReg;
use smelt_core::lua::LuaHandle;
use std::sync::Arc;

/// Window-event names accepted by `win:on(event, fn)`. Maps onto the
/// internal `WinEvent` enum.
#[derive(Clone, Copy, Debug, LuaAlias)]
#[lua(name = "smelt.win.Event")]
pub enum LuaWinEvent {
    /// Window was created.
    Open,
    /// Window was closed. Runs once, after the window is gone.
    Close,
    /// Window gained focus.
    #[lua(rename = "focus")]
    FocusGained,
    /// Window lost focus.
    #[lua(rename = "blur")]
    FocusLost,
    /// Selection within a list-style window changed. Payload: `{ index }`,
    /// the new 1-based cursor row.
    SelectionChanged,
    /// User confirmed input (Enter, button click, etc.).
    Submit,
    /// Buffer text changed.
    TextChanged,
    /// User cancelled / dismissed the window.
    Dismiss,
    /// Periodic tick for animation/refresh.
    Tick,
    /// Mouse-down landed on the window. Payload: `{ x, y, button }`
    /// (0-based cell offsets from the leaf's top-left corner, `button` ∈
    /// `"left"|"right"|"middle"`).
    /// Non-focusable, non-selectable windows still receive it. A press on a
    /// border-title span with an `id` also arrives here with `title = id`.
    /// It has no matching `release`.
    Press,
    /// Mouse-up after a `Press` on this window. Fires on the leaf that owned
    /// the press, even if the pointer drifted out (capture). Same payload as
    /// `Press`.
    Release,
    /// Mouse drag (motion with button held) while this window owns the press.
    /// Same payload as `Press`; coords are leaf-relative for the new position.
    Drag,
    /// The pointer moved onto the window with no button held. Payload:
    /// `{ x, y }` (leaf-relative).
    Enter,
    /// The pointer left the window with no button held. Payload: `{ x, y }`
    /// relative to this window, so it may lie outside it.
    Leave,
    /// The pointer moved within the window with no button held. Payload: `{ x, y }`.
    Move,
    /// Window's scroll state changed from keys, mouse or layout. Payload:
    /// `{ top, follow }` where `top` is the new 1-based top row and `follow`
    /// is the pin-to-tail flag. A Lua `win:set_scroll`, `win:set_cursor` or
    /// `win:document` write is not reported: the caller acts on it. Lua
    /// runs only after the user's earlier moves are reported.
    Scrolled,
    /// Window's cursor moved, to another row or within its row, from keys,
    /// mouse or layout. Payload: `{ row }`, the 1-based cursor row. Fires at
    /// most once per frame.
    /// Lua writes are not reported, as with `scrolled`.
    CursorMoved,
    /// Leaf's viewport rect changed. Payload: `{ x, y, width, height,
    /// content_width }` for the new outer rect and inner cell budget.
    /// Fires once after the first paint and on every later resize/reflow.
    Resized,
}

impl From<LuaWinEvent> for crate::smelt_edit::WinEvent {
    fn from(e: LuaWinEvent) -> Self {
        use crate::smelt_edit::WinEvent;
        match e {
            LuaWinEvent::Open => WinEvent::Open,
            LuaWinEvent::Close => WinEvent::Close,
            LuaWinEvent::FocusGained => WinEvent::FocusGained,
            LuaWinEvent::FocusLost => WinEvent::FocusLost,
            LuaWinEvent::SelectionChanged => WinEvent::SelectionChanged,
            LuaWinEvent::Submit => WinEvent::Submit,
            LuaWinEvent::TextChanged => WinEvent::TextChanged,
            LuaWinEvent::Dismiss => WinEvent::Dismiss,
            LuaWinEvent::Tick => WinEvent::Tick,
            LuaWinEvent::Press => WinEvent::Press,
            LuaWinEvent::Release => WinEvent::Release,
            LuaWinEvent::Drag => WinEvent::Drag,
            LuaWinEvent::Enter => WinEvent::PointerEnter,
            LuaWinEvent::Leave => WinEvent::PointerLeave,
            LuaWinEvent::Move => WinEvent::PointerMove,
            LuaWinEvent::Scrolled => WinEvent::Scrolled,
            LuaWinEvent::CursorMoved => WinEvent::CursorMoved,
            LuaWinEvent::Resized => WinEvent::Resized,
        }
    }
}

/// Lua-side handle for a `WinId`.
#[derive(Clone, Copy, Debug)]
pub struct LuaWin {
    pub(crate) id: crate::smelt_edit::WinId,
}

impl LuaWin {
    /// Error for a row-cursor method on the prompt, whose cursor is a byte
    /// offset in its text.
    fn require_rows(self, method: &str) -> LuaResult<()> {
        if self.id != crate::app::PROMPT_WIN {
            return Ok(());
        }
        Err(LuaError::external(format!(
            "win:{method}: the prompt window has no row cursor; use smelt.prompt.set_cursor(byte_offset)"
        )))
    }
}

impl LuaType for LuaWin {
    fn lua_type() -> String {
        "smelt.win.Win".into()
    }
}

impl FromLua for LuaWin {
    fn from_lua(value: mlua::Value, _: &Lua) -> LuaResult<Self> {
        match value {
            mlua::Value::UserData(ud) => Ok(*ud.borrow::<LuaWin>()?),
            other => Err(mlua::Error::FromLuaConversionError {
                from: other.type_name(),
                to: "smelt.win.Win".into(),
                message: Some("expected a Win userdata (built via `smelt.win.new(...)`)".into()),
            }),
        }
    }
}

/// Built-in window ids are owned by the app shell; closing them through Lua
/// would tear down the chrome the host depends on, so `Win:close()` no-ops
/// for these. Plugin-owned overlay leaves close normally.
fn is_builtin_win(id: crate::smelt_edit::WinId) -> bool {
    matches!(id, crate::app::TRANSCRIPT_WIN | crate::app::PROMPT_WIN)
}

/// Lua-side handle for a window-owned decoration.
#[derive(Clone, Copy, Debug)]
pub struct LuaDecoration {
    pub(crate) id: crate::smelt_edit::DecorationId,
}

impl LuaType for LuaDecoration {
    fn lua_type() -> String {
        "smelt.win.Decoration".into()
    }
}

impl mlua::UserData for LuaDecoration {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, ()| {
            Ok(format!("Decoration#{}", this.id.0))
        });
        methods.add_method("close", |_, this, ()| -> LuaResult<()> {
            crate::lua::with_app(|app| app.close_decoration(this.id))
        });
    }
}

impl mlua::UserData for LuaWin {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, ()| {
            Ok(format!("Win#{}", this.id.0))
        });
        methods.add_meta_method(mlua::MetaMethod::Eq, |_, this, other: mlua::AnyUserData| {
            Ok(other
                .borrow::<LuaWin>()
                .is_ok_and(|other| other.id == this.id))
        });

        // ── close / focus ──────────────────────────────────────────
        methods.add_method("close", |_, this, ()| -> LuaResult<()> {
            if is_builtin_win(this.id) {
                return Ok(());
            }
            crate::lua::with_app(|app| app.close_overlay_leaf(this.id))?;
            Ok(())
        });

        methods.add_method("focus", |_, this, ()| -> LuaResult<()> {
            crate::lua::with_app(|app| app.focus_window_once_mounted(this.id))
        });

        methods.add_method("focused", |_, this, ()| -> LuaResult<bool> {
            crate::lua::with_app(|app| app.ui.focus() == Some(this.id))
        });

        methods.add_method(
            "resize",
            |_, this, (axis, delta): (String, i32)| -> LuaResult<bool> {
                let axis = match axis.as_str() {
                    "width" => crate::smelt_edit::layout::Axis::Horizontal,
                    "height" => crate::smelt_edit::layout::Axis::Vertical,
                    _ => return Err(LuaError::external("resize axis must be width or height")),
                };
                crate::lua::with_app(|app| app.resize_window(this.id, axis, delta))
            },
        );
        methods.add_method("equalize", |_, this, ()| -> LuaResult<bool> {
            crate::lua::with_app(|app| app.ui.equalize_window(this.id))
        });

        // ── buf - return the backing Buf handle ────────────────────
        methods.add_method(
            "buf",
            |_, this, ()| -> LuaResult<Option<super::buf::LuaBuf>> {
                let bid = crate::lua::try_with_app(|app| {
                    app.ui.win(this.id).map(|window| window.backing_buffer())
                })
                .flatten();
                Ok(bid.map(|id| super::buf::LuaBuf { id }))
            },
        );

        methods.add_function(
            "document",
            |_,
             (this_ud, source): (
                mlua::AnyUserData,
                Option<smelt_core::lua::api::document::LuaDocument>,
            )|
             -> LuaResult<mlua::AnyUserData> {
                let this = *this_ud.borrow::<LuaWin>()?;
                if is_builtin_win(this.id) {
                    return Err(LuaError::external(
                        "cannot replace a built-in window's document",
                    ));
                }
                crate::lua::with_app(|app| {
                    let ui = &mut app.ui;
                    ui.set_window_document(this.id, source.map(|source| source.0));
                    if let Some(win) = ui.win_mut(this.id) {
                        win.acknowledge_view();
                    }
                })?;
                Ok(this_ud)
            },
        );

        methods.add_function(
            "pan",
            |_, (this_ud, delta): (mlua::AnyUserData, i32)| -> LuaResult<mlua::AnyUserData> {
                let this = *this_ud.borrow::<LuaWin>()?;
                crate::lua::with_app(|app| {
                    if let Some(win) = app.ui.win_mut(this.id) {
                        if !win.wrap() {
                            let columns = win.viewport.map_or(0, |v| v.content_width);
                            win.pan_by_columns(delta as isize, columns);
                        }
                    }
                })?;
                Ok(this_ud)
            },
        );

        // ── rect - current layout-resolved bounds ──────────────────
        // Prefer `paint_rect` from the current layout tree so renderers and
        // resize handlers don't observe the previous painted viewport for one
        // frame after a layout change.
        methods.add_method("rect", |lua, this, ()| -> LuaResult<mlua::Value> {
            let rect = crate::lua::try_with_app(|app| {
                let ui = &mut app.ui;
                let window = ui.win(this.id)?;
                ui.paint_rect(this.id.into())
                    .or_else(|| window.viewport.map(|viewport| viewport.rect))
            })
            .flatten();
            match rect {
                Some(r) => Ok(mlua::Value::Table(crate::lua::parse::rect_to_lua(lua, r)?)),
                None => Ok(mlua::Value::Nil),
            }
        });

        // Inner-content width in cells, with gutter and pad_left/pad_right
        // already subtracted. Prefer the layout-resolved rect so renderers see
        // the current terminal size during the first frame of a resize, before
        // the window viewport has been refreshed by painting.
        methods.add_method("content_width", |_, this, ()| -> LuaResult<mlua::Value> {
            let w = crate::lua::try_with_app(|app| app.ui.win_content_width(this.id)).flatten();
            Ok(match w {
                Some(n) => mlua::Value::Integer(n as i64),
                None => mlua::Value::Nil,
            })
        });

        // ── decorate(opts) - owner-scoped surface ─────────────────────
        methods.add_method(
            "decorate",
            |_, this, opts: LuaDecorationOpts| -> LuaResult<LuaDecoration> {
                let id =
                    crate::lua::with_app(|app| ui_ops::open_decoration(app, this.id, opts.0))??;
                smelt_core::lua::reg::RegistrationScope::resource(
                    "decoration",
                    u64::from(id.0),
                    move || {
                        crate::lua::try_with_app(|app| {
                            app.close_decoration(id);
                            true
                        })
                        .unwrap_or(false)
                    },
                );
                Ok(LuaDecoration { id })
            },
        );

        methods.add_method(
            "project_rows",
            |_, this, (total, draw): (u64, mlua::Function)| project_rows(this.id, total, draw),
        );

        // ── cursor() / set_cursor(row) ─────────────────────────────
        methods.add_method("cursor", |_, this, ()| -> LuaResult<Option<u64>> {
            Ok(
                crate::lua::try_with_app(|app| ui_ops::cursor_row(app, this.id))
                    .flatten()
                    .map(|row| row + 1),
            )
        });

        methods.add_function(
            "set_cursor",
            |_, (this_ud, row): (mlua::AnyUserData, u64)| -> LuaResult<mlua::AnyUserData> {
                let this = *this_ud.borrow::<LuaWin>()?;
                this.require_rows("set_cursor")?;
                crate::lua::with_app(|app| {
                    ui_ops::set_cursor_row(app, this.id, row.saturating_sub(1))
                })?;
                Ok(this_ud)
            },
        );

        methods.add_method("submit_row", |_, this, ()| {
            if !is_builtin_win(this.id) {
                crate::lua::with_app(|app| ui_ops::submit_row(app, this.id))?;
            }
            Ok(())
        });

        // ── selection: rows of the active Visual selection ─────────
        methods.add_method("selection", |lua, this, ()| -> LuaResult<mlua::Value> {
            let Some((first, last)) =
                crate::lua::try_with_app(|app| ui_ops::visual_rows(app, this.id)).flatten()
            else {
                return Ok(mlua::Value::Nil);
            };
            let range = lua.create_table()?;
            range.set("first", first + 1)?;
            range.set("last", last + 1)?;
            Ok(mlua::Value::Table(range))
        });

        // ── move_cursor(delta) - chainable ─────────────────────────
        methods.add_function(
            "move_cursor",
            |_, (this_ud, delta): (mlua::AnyUserData, i64)| -> LuaResult<mlua::AnyUserData> {
                let this = *this_ud.borrow::<LuaWin>()?;
                this.require_rows("move_cursor")?;
                crate::lua::with_app(|app| ui_ops::move_cursor(app, this.id, delta as isize))?;
                Ok(this_ud)
            },
        );

        // ── reveal(row, opts?) - chainable ────────────────────────
        methods.add_function(
            "reveal",
            |_,
             (this_ud, row, opts): (mlua::AnyUserData, u64, Option<RevealOpts>)|
             -> LuaResult<mlua::AnyUserData> {
                let this = *this_ud.borrow::<LuaWin>()?;
                this.require_rows("reveal")?;
                let opts = opts.unwrap_or_default();
                let cursor = opts.cursor.unwrap_or(true);
                crate::lua::with_app(|app| {
                    if cursor && opts.jump.unwrap_or(false) {
                        app.record_viewer_jump(this.id);
                    }
                    ui_ops::reveal_position(
                        app,
                        this.id,
                        row.saturating_sub(1),
                        opts.top_padding.unwrap_or(0),
                        opts.bottom_padding.unwrap_or(0),
                        cursor,
                    )
                })?;
                Ok(this_ud)
            },
        );

        // ── jump(opts) → bool ─────────────────────────────────────
        methods.add_function(
            "jump",
            |_, (this_ud, opts): (mlua::AnyUserData, JumpOpts)| -> LuaResult<bool> {
                let this = *this_ud.borrow::<LuaWin>()?;
                this.require_rows("jump")?;
                let count = |count: Option<usize>| count.map(|count| count.max(1));
                let previous = opts.previous.unwrap_or(false);
                let jump = match (count(opts.older), count(opts.newer), previous) {
                    (Some(count), None, false) => crate::smelt_edit::JumpMove::Older(count),
                    (None, Some(count), false) => crate::smelt_edit::JumpMove::Newer(count),
                    (None, None, true) => crate::smelt_edit::JumpMove::Previous,
                    _ => {
                        return Err(mlua::Error::runtime(
                            "win:jump: pass exactly one of `older`, `newer` or `previous`",
                        ))
                    }
                };
                crate::lua::with_app(|app| app.jump_viewer(this.id, jump))
            },
        );

        methods.add_method(
            "scope",
            |lua, this, (name, actions): (String, Option<mlua::Table>)| {
                super::keymap::install_scope(
                    lua,
                    crate::smelt_edit::ScopeOwner::Win(this.id),
                    name,
                    actions,
                )
            },
        );

        // ── key(chord, fn) → Reg ───────────────────────────────────
        methods.add_function(
            "key",
            |lua,
             (this_ud, chord, func): (mlua::AnyUserData, String, LuaCallback<mlua::Table, ()>)|
             -> LuaResult<LuaReg> {
                let this = *this_ud.borrow::<LuaWin>()?;
                let Some(key) = parse_keybind(&chord) else {
                    return Err(mlua::Error::RuntimeError(format!(
                        "win:key: unknown chord `{chord}`"
                    )));
                };
                register_key(lua, this.id, key, func.into_inner())
            },
        );

        // ── configure(opts) - chainable ────────────────────────────
        methods.add_function(
            "configure",
            |lua,
             (this_ud, opts): (mlua::AnyUserData, LuaWinOpts)|
             -> LuaResult<mlua::AnyUserData> {
                let this = *this_ud.borrow::<LuaWin>()?;
                let mut reader = LuaOptions::new(opts.0, "win");
                let opts = parse_window_opts(lua, &mut reader)?;
                reader.finish()?;
                opts.check_configuration()?;
                crate::lua::with_app(|app| {
                    app.ui
                        .configure_win_for_lua(this.id, |config| opts.patch(config));
                    if let Some(placeholder) = &opts.placeholder {
                        app.set_placeholder(this.id, placeholder.clone().unwrap_or_default());
                    }
                })?;
                Ok(this_ud)
            },
        );

        // ── set_row_highlights(specs) - chainable ──────────────────
        methods.add_function(
            "set_row_highlights",
            |_,
             (this_ud, specs): (mlua::AnyUserData, Vec<RowHighlightSpec>)|
             -> LuaResult<mlua::AnyUserData> {
                let this = *this_ud.borrow::<LuaWin>()?;
                let highlights = parse_row_highlights(specs)?;
                crate::lua::with_app(|app| {
                    app.ui
                        .configure_win_for_lua(this.id, |config| config.row_highlights = highlights)
                })?;
                Ok(this_ud)
            },
        );

        // ── on(event, fn) → Reg ────────────────────────────────────
        //
        // Headless-safe: when no frontend host is in scope (e.g. autoload
        // running before `bring_up_lua`, or a unit test driving the Lua
        // runtime directly), there is no `Ui` to register against and no
        // event source to ever fire. The call silently no-ops and the
        // returned Reg is inert. Callers that need a guaranteed live
        // subscription should re-call from a `ready` handler.
        methods.add_function(
            "on",
            |lua,
             (this_ud, event, func): (
                mlua::AnyUserData,
                LuaWinEvent,
                LuaCallback<mlua::Table, Option<bool>>,
            )|
             -> LuaResult<LuaReg> {
                let this = *this_ud.borrow::<LuaWin>()?;
                register_event(lua, this.id, event.into(), func.into_inner())
            },
        );

        // ── scroll() / set_scroll(top) ─────────────────────────────
        methods.add_method(
            "scroll",
            |lua, this, ()| -> LuaResult<Option<mlua::Table>> {
                let Some(info) =
                    crate::lua::try_with_app(|app| app.window_scroll_snapshot(this.id)).flatten()
                else {
                    return Ok(None);
                };
                let left =
                    crate::lua::try_with_app(|app| app.ui.win(this.id).map(|win| win.scroll_left))
                        .flatten()
                        .unwrap_or(0);
                let t = lua.create_table()?;
                t.set("top", info.top + 1)?;
                t.set("left", left)?;
                t.set("follow", info.follow)?;
                t.set("total", info.total)?;
                t.set("viewport", info.viewport)?;
                t.set("max", info.max + 1)?;
                t.set("overflow", info.overflow)?;
                t.set("at_top", info.top == 0)?;
                t.set("at_bottom", info.at_bottom)?;
                t.set("needs_tail_repin", info.needs_tail_repin)?;
                Ok(Some(t))
            },
        );

        methods.add_function(
            "scroll_by",
            |_,
             (this_ud, rows, opts): (mlua::AnyUserData, i32, Option<ScrollOpts>)|
             -> LuaResult<mlua::AnyUserData> {
                use crate::app::transcript_scroll::WindowScrollCommand;
                let window = this_ud.borrow::<LuaWin>()?.id;
                let duration_ms = opts.and_then(|opts| opts.duration_ms).unwrap_or(0);
                crate::lua::with_app(|app| {
                    ui_ops::scroll_window(
                        app,
                        window,
                        WindowScrollCommand::By {
                            rows: rows as isize,
                            duration_ms,
                        },
                    )
                })?;
                Ok(this_ud)
            },
        );

        methods.add_function(
            "set_scroll",
            |_, (this_ud, top): (mlua::AnyUserData, ScrollTop)| -> LuaResult<mlua::AnyUserData> {
                let this = *this_ud.borrow::<LuaWin>()?;
                crate::lua::with_app(|app| ui_ops::scroll_window(app, this.id, top.0))?;
                Ok(this_ud)
            },
        );

        // ── link_scroll(...) - chainable; variadic over Win ────────
        methods.add_function(
            "link_scroll",
            |_,
             (this_ud, others): (mlua::AnyUserData, mlua::Variadic<LuaWin>)|
             -> LuaResult<mlua::AnyUserData> {
                let this = *this_ud.borrow::<LuaWin>()?;
                let mut ids: Vec<crate::smelt_edit::WinId> = vec![this.id];
                for w in others {
                    ids.push(w.id);
                }
                crate::lua::with_app(|app| app.ui.link_scroll(&ids))?;
                Ok(this_ud)
            },
        );

        // ── set_renderer(fn) - register/clear retained window renderer ──
        methods.add_function(
            "set_renderer",
            |lua,
             (this_ud, func): (mlua::AnyUserData, Option<mlua::Function>)|
             -> LuaResult<mlua::AnyUserData> {
                let this = *this_ud.borrow::<LuaWin>()?;
                let shared = current_shared(lua)?;
                if let Some(func) = func {
                    if !crate::lua::with_app(|app| app.ui.win(this.id).is_some())? {
                        return Err(LuaError::external("set_renderer requires a live window"));
                    }
                    let handle = LuaHandle::from_func(lua, func)?;
                    shared.win_renderers.lock().unwrap().insert(
                        this.id.0,
                        smelt_core::lua::RegisteredWinRenderer {
                            handle,
                            dirty: true,
                            rendered_geometry: None,
                        },
                    );
                    shared.request_frame();
                } else {
                    shared.win_renderers.lock().unwrap().remove(&this.id.0);
                }
                Ok(this_ud)
            },
        );

        methods.add_method(
            "invalidate_after",
            |lua, this, ms: u64| -> LuaResult<LuaReg> {
                let shared = current_shared(lua)?;
                let weak = Arc::downgrade(&shared.core);
                let win = this.id;
                let callback = lua.create_function(move |_, ()| {
                    if let Some(shared) = weak.upgrade() {
                        shared.invalidate_win_renderer(win.0);
                    }
                    Ok(())
                })?;
                smelt_core::lua::api::set_timer(lua, &shared.core, ms, callback)
            },
        );

        // ── invalidate() - repaint retained window content ──
        methods.add_function(
            "invalidate",
            |lua, this_ud: mlua::AnyUserData| -> LuaResult<mlua::AnyUserData> {
                let this = *this_ud.borrow::<LuaWin>()?;
                current_shared(lua)?.invalidate_win_renderer(this.id.0);
                Ok(this_ud)
            },
        );
    }
}

/// Materialize an overscanned slice without holding a host borrow across the
/// renderer. The buffer uses local rows; scrolling and selection stay absolute.
fn project_rows(id: crate::smelt_edit::WinId, total: u64, draw: mlua::Function) -> LuaResult<()> {
    use crate::smelt_edit::{clamp_scroll, materialized_row_range, MaterializedRows};
    if total == 0 || is_builtin_win(id) {
        return Err(LuaError::external(
            "project_rows requires a custom window and a positive row count",
        ));
    }
    let Some((buf_id, height, scroll, cursor)) = crate::lua::with_app(|app| {
        let ui = &mut app.ui;
        let win = ui.win(id)?;
        if win.row_source().is_some() || win.buf == crate::app::PROMPT_EDIT_BUF {
            return None;
        }
        let height = ui.paint_rect(id.into()).map_or(1, |r| r.height.max(1));
        let cursor = win.cursor_abs_row().min(total - 1);
        // Moving the cursor reveals it; projecting keeps the view where
        // the user scrolled it.
        let scroll = clamp_scroll(win.scroll_top(), total, height);
        Some((win.buf, height, scroll, cursor))
    })?
    else {
        return Err(LuaError::external(
            "project_rows requires a live buffer window",
        ));
    };
    // Keep short menus whole so wrapping the selection never redraws them.
    // Longer lists overscan half a viewport on either side.
    let range = if total <= 32 {
        0..total
    } else {
        materialized_row_range(scroll, total, height, height.div_ceil(2).min(32).into())
    };
    draw.call::<()>((range.start + 1, range.end))?;
    crate::lua::with_app(|app| {
        let (Some(win), Some(buf)) = app.ui.win_and_buf_mut(id, buf_id) else {
            return Ok(());
        };
        if win.buf != buf_id || win.row_source().is_some() {
            return Ok(());
        }
        if buf.line_count() as u64 != range.end - range.start {
            return Err(LuaError::external(
                "project_rows: draw must write one buffer line per requested row",
            ));
        }
        win.pin_scroll(scroll);
        win.apply_materialized_rows_at_tick(
            MaterializedRows {
                row_base: range.start,
                materialized_rows: range.end - range.start,
                clamped_scroll: scroll,
                total_rows: total,
            },
            buf.lines_tick(),
        );
        win.jump_to_row(buf, cursor, height);
        Ok(())
    })?
}

/// A `Win:set_scroll` target: a 1-based top row, or `"tail"` to follow the tail.
pub(crate) struct ScrollTop(crate::app::transcript_scroll::WindowScrollCommand);

impl LuaType for ScrollTop {
    fn lua_type() -> String {
        "integer|\"tail\"".into()
    }
}

impl FromLua for ScrollTop {
    fn from_lua(value: LuaValue, _: &Lua) -> LuaResult<Self> {
        use crate::app::transcript_scroll::WindowScrollCommand;
        match value {
            LuaValue::Integer(n) => Ok(Self(WindowScrollCommand::Pin(n.max(1) as u64 - 1))),
            LuaValue::String(s) if s.to_str()?.as_ref() == "tail" => {
                Ok(Self(WindowScrollCommand::Tail))
            }
            other => Err(LuaError::RuntimeError(format!(
                "win:set_scroll: expected integer or \"tail\"; got {}",
                other.type_name()
            ))),
        }
    }
}

/// A `placeholder` option: its text, or `None` to clear.
type Placeholder = Option<String>;

/// Parse a `placeholder` option: `text` or `false`. Empty text clears, like
/// `false`.
fn parse_placeholder(value: mlua::Value) -> LuaResult<Option<Placeholder>> {
    let text = match value {
        mlua::Value::Nil => return Ok(None),
        mlua::Value::Boolean(false) => return Ok(Some(None)),
        mlua::Value::String(text) => text.to_str()?.to_string(),
        _ => {
            return Err(LuaError::external(
                "win.placeholder: expected string or false",
            ))
        }
    };
    if text.contains('\n') {
        return Err(LuaError::external(
            "win.placeholder: text must be a single line; split before passing it \
             (e.g. `text:match(\"[^\\n]+\")`)",
        ));
    }
    if text.is_empty() {
        return Ok(Some(None));
    }
    Ok(Some(Some(text)))
}

/// When a row highlight paints.
#[derive(Clone, Copy, LuaAlias)]
#[lua(name = "smelt.win.RowHighlightMode")]
enum HighlightMode {
    Always,
    Focused,
}

/// Cells that a row highlight paints. `full` includes the gutter and padding.
#[derive(Clone, Copy, LuaAlias)]
#[lua(name = "smelt.win.RowHighlightWidth")]
enum HighlightWidth {
    Full,
    Content,
}

/// Window-owned row background highlight: a range of rows, or the cursor row.
#[derive(LuaOpts)]
#[lua(name = "smelt.win.RowHighlight")]
struct RowHighlightSpec {
    /// First 1-based row to highlight. Required unless `cursor = true`.
    first: Option<u64>,
    /// Last 1-based row to highlight, inclusive. Defaults to `first`.
    last: Option<u64>,
    /// Highlight the current cursor row instead of a fixed range.
    cursor: Option<bool>,
    /// Style painted over the rows. Defaults to `CursorLine`.
    style: Option<LuaStyle>,
    /// Defaults to `always`.
    mode: Option<HighlightMode>,
    /// Defaults to `full`.
    width: Option<HighlightWidth>,
}

fn parse_row_highlights(
    specs: Vec<RowHighlightSpec>,
) -> LuaResult<Vec<crate::smelt_edit::RowHighlight>> {
    use crate::smelt_edit::{RowHighlight, RowHighlightMode, RowHighlightWidth, RowIndex};
    let mut highlights = Vec::new();
    for spec in specs {
        let style = spec.style.map_or_else(
            || smelt_buffer::theme::intern("CursorLine"),
            |style| style.group(),
        );
        let mode = match spec.mode {
            None | Some(HighlightMode::Always) => RowHighlightMode::Always,
            Some(HighlightMode::Focused) => RowHighlightMode::WhenFocused,
        };
        let width = match spec.width {
            None | Some(HighlightWidth::Full) => RowHighlightWidth::FullWindow,
            Some(HighlightWidth::Content) => RowHighlightWidth::Content,
        };
        if spec.cursor.unwrap_or(false) {
            highlights.push(RowHighlight::cursor(style, mode, width));
            continue;
        }
        let first = spec
            .first
            .ok_or_else(|| LuaError::external("smelt.win.RowHighlight: a range needs `first`"))?;
        let last = spec.last.unwrap_or(first);
        if first >= 1 && first <= last {
            highlights.push(RowHighlight::range(
                (first - 1) as RowIndex..last as RowIndex,
                style,
                mode,
                width,
            ));
        }
    }
    Ok(highlights)
}

pub(super) fn register_key(
    lua: &Lua,
    window: crate::smelt_edit::WinId,
    key: crate::smelt_edit::KeyBind,
    func: mlua::Function,
) -> LuaResult<LuaReg> {
    crate::lua::with_app(|app| {
        let shared = current_shared(lua)?;
        let id = crate::lua::register_callback_handle(&shared, lua, func)?;
        ui_ops::set_window_keymap(
            app,
            window,
            key,
            crate::smelt_edit::Callback::Lua(crate::smelt_edit::LuaHandle(id)),
        );
        Ok(LuaReg::new(move || {
            crate::lua::app_ref::defer_registered_lua_operation(
                &shared,
                id,
                crate::lua::app_ref::DeferredLuaOperation::WindowKeymap {
                    window,
                    key,
                    callback_id: id,
                },
            )
        }))
    })?
}

pub(super) fn register_event(
    lua: &Lua,
    window: crate::smelt_edit::WinId,
    event: crate::smelt_edit::WinEvent,
    func: mlua::Function,
) -> LuaResult<LuaReg> {
    crate::lua::try_with_app(|app| {
        let shared = current_shared(lua)?;
        let id = crate::lua::register_callback_handle(&shared, lua, func)?;
        app.ui.win_on_event(
            window,
            event,
            crate::smelt_edit::Callback::Lua(crate::smelt_edit::LuaHandle(id)),
        );
        Ok(LuaReg::new(move || {
            crate::lua::app_ref::defer_registered_lua_operation(
                &shared,
                id,
                crate::lua::app_ref::DeferredLuaOperation::WindowEvent {
                    window,
                    event,
                    callback_id: id,
                },
            )
        }))
    })
    .unwrap_or_else(|| Ok(LuaReg::new(|| false)))
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "win",
        "Window handle constructor. `smelt.win.new(buf, opts?)` opens a split window over `buf` and returns a `Win` userdata. \
`opts.name` opts the window into hot-reload survival. UiHost-only - windows are layout leaves that render a buffer onto the screen.",
        Tier::UiHost,
    )?;

    m.fn_(
        "current",
        "Return the window with keyboard focus, or nil if no window is focused.",
        &[],
        |_, ()| crate::lua::with_app(|app| app.ui.focus().map(|id| LuaWin { id })),
    )?;
    m.live_only_fn(
        "move_focus",
        "Move focus within the active modal or floating window. `next` and `prev` cycle in layout order; `up`, `down`, `left` and `right` pick the nearest focusable window on that side. Returns false if no target exists.",
        &["direction"],
        |_, direction: String| {
            use crate::smelt_edit::FocusMove;
            let step = match direction.as_str() {
                "next" => FocusMove::Next,
                "prev" => FocusMove::Prev,
                "up" => FocusMove::Up,
                "down" => FocusMove::Down,
                "left" => FocusMove::Left,
                "right" => FocusMove::Right,
                _ => return Err(LuaError::external("win.move_focus: invalid direction")),
            };
            crate::lua::with_app(|app| app.ui.focus_move(step))
        },
    )?;

    record_class(LuaClassDecl {
        name: "smelt.win.Win",
        visibility: smelt_core::lua::doc::visibility_for_type("smelt.win.Win"),
        doc: "Window handle returned by `smelt.win.new(buf, opts?)`. Handles to the same window compare equal with `==`. Most setters return the same handle for chaining; resize operations report whether a resizable owner exists.",
        fields: smelt_core::class_methods! {
            "smelt.win.Win";
            "close" => fn() -> (), "Close the overlay leaf. No-op if the window is already closed.",
            "focus" => fn() -> (), "Move keyboard focus to this window. No-op if the window is not focusable.",
            "focused" => fn() -> bool, "Whether this window holds keyboard focus.",
            "resize" => fn(axis: String, delta: i32) -> bool, "Grow this window along width or height by signed terminal cells; negative shrinks. Resizes the nearest split on that axis, or the containing overlay/docked dialog when no split applies. Shares mouse bounds and preserves focus and document state. Returns false if no resizable owner exists.",
            "equalize" => fn() -> bool, "Balance all enclosing split panes, respecting their minimum sizes. Does not change focus or document state. Returns false if the window is not in a resizable split.",
            "buf" => fn() -> Option<super::buf::LuaBuf>, "Return the original backing Buf handle, including while a native document is attached, or `nil` if the window is gone.",
            "document" => fn(source: Option<smelt_core::lua::api::document::LuaDocument>) -> LuaWin, "Attach a native indexed row source to a plugin window, or detach with nil. Each window owns private viewport-sized scratch storage and an independent highlighting subscription; the original backing buffer is retained unchanged and may be shared. Attachment resets view position, disables wrapping and makes text windows read-only, preserving list interaction. Detachment restores the original buffer, input state, surface, wrapping and scroll position. Navigation, selection and copy resolve against the entire source in bounded row batches; copying does not request highlighting. Built-in windows reject this call.",
            "pan" => fn(delta: i32) -> LuaWin, "Pan an unwrapped window horizontally by delta terminal cells, as Vim `zl` and `zh` do. Negative pans left. The left column stays between 0 and the point where the widest row in view ends at the right edge. Does nothing before the window's first layout. Returns the handle.",
            "rect" => fn() -> mlua::Value, "Return the window's current viewport rect as `{ x, y, width, height }`, or `nil` until the first render lays it out.",
            "content_width" => fn() -> mlua::Value, "Return the inner-content width in cells (gutter and pad_left/pad_right already subtracted), or `nil` until the first render lays it out. Use this instead of `rect().width` when fitting text into the window's actual content budget.",
            "decorate" => fn(opts: LuaDecorationOpts) -> LuaDecoration, "Attach a decoration to this window. Decorations are clipped to and painted with their owner pane, below later layout leaves and below global overlays.",
            "cursor" => fn() -> Option<u64>, "Return the 1-based cursor row, or `nil` if the window is gone.",
            "submit_row" => fn() -> (), "Fire the `submit` event with the 1-based cursor row as `index`. Only for custom windows.",
            "project_rows" => fn(total: u64, draw: LuaCallback<(u64, u64), ()>) -> (), "Display a positive number of logical rows in a custom buffer window. `draw(first, last)` must replace the buffer with one line per requested row (1-based, inclusive). The range covers the viewport plus overscan. Cursor and scroll positions stay absolute. Call from `set_renderer` to refresh when scrolling leaves the materialized rows.",
            "set_cursor" => fn(row: u64) -> LuaWin, "Move the cursor to 1-based `row`, clamped to the content. Returns the handle for chaining. Raises on the prompt window; use `smelt.prompt.set_cursor(byte_offset)` there.",
            "selection" => fn() -> Option<mlua::Table>, "Return the rows of the active Vim Visual or VisualLine selection as `{ first, last }` (1-based, inclusive, `first <= last`), or `nil` when the window is not in a Visual mode. Rows are document rows for windows showing a native document.",
            "move_cursor" => fn(delta: i64) -> LuaWin, "Move the cursor by `delta` rows (clamped to the buffer's line count). Returns the handle for chaining. Raises on the prompt window; use `smelt.prompt.set_cursor(byte_offset)` there.",
            "reveal" => fn(row: u64, opts: Option<RevealOpts>) -> LuaWin, "Scroll 1-based row `row` into view and return the handle for chaining. By default this also moves the row cursor there. Raises on the prompt window; use `smelt.prompt.set_cursor(byte_offset)` there. To reveal a transcript message, use `smelt.transcript.reveal`.",
            "jump" => fn(opts: JumpOpts) -> bool, "Walk the window's jump list, the positions its Vim jumps (`G`, `}`, `]u`, searches) left from; Vim's `Ctrl-O`, `Ctrl-I` and `''`. Returns whether the cursor moved. Raises on the prompt window, which has no jump list.",
            "scope" => fn(name: String, actions: Option<mlua::Table>) -> (), "Put the window in keymap scope `name`, with `actions` mapping the scope's action names to functions. The window's scope comes before its dialog's or overlay's. Replaces its previous scope.",
            "key" => fn(chord: String, func: LuaCallback<mlua::Table, ()>) -> LuaReg, "Bind `func` to `chord` on this window, before any keymap scope. Users cannot rebind it: prefer a scope action for keys a user may want to change. Returns a Reg handle whose `:remove()` undoes the binding. Raises on unknown chords.",
            "on" => fn(event: LuaWinEvent, func: LuaCallback<mlua::Table, Option<bool>>) -> LuaReg, "Subscribe to a window event. Return `true` from `dismiss` to handle Esc or Ctrl-C without closing the overlay. Call `:remove()` to unsubscribe.",
            "configure" => fn(opts: LuaWinOpts) -> LuaWin, "Atomically change live options, including on built-in windows. An unknown key, wrong type or invalid value raises before any change. Absent keys stay unchanged. Changes last for the Lua generation that made them: a reload starts built-in windows from their own options again, so a change a config stops making is undone. Returns the handle for chaining.",
            "set_row_highlights" => fn(specs: Vec<RowHighlightSpec>) -> LuaWin, "Replace window-owned row background highlights and return the handle. `{}` clears them. Use this for selection/cursor backgrounds that belong to a window view rather than buffer text. Highlights last for the Lua generation that set them.",
            "link_scroll" => fn(others: mlua::Variadic<LuaWin>) -> LuaWin, "Link `scroll_top` between this window and the variadic `others`. Closing any member auto-removes it, and links last for the Lua generation that made them. Returns the handle for chaining.",
            "scroll" => fn() -> Option<mlua::Table>, "Return the window's scroll state `{ top, left, follow, total, viewport, max, overflow, at_top, at_bottom, needs_tail_repin }`, or `nil` if the window is gone. `top` is the 1-based first visible row and `max` the largest valid `top`; `left` is the 0-based horizontal cell offset; `total` is the line count; `viewport` is the leaf's height; `needs_tail_repin` means content overflows and the viewport is not already at bottom.",
            "scroll_by" => fn(rows: i32, opts: Option<ScrollOpts>) -> LuaWin, "Scroll visual rows (+ down, - up). Ignores wheel settings. Returns the handle for chaining.",
            "set_scroll" => fn(top: ScrollTop) -> LuaWin, "Scroll so 1-based row `top` is the first visible row, keeping the cursor on the same screen row, and clear the pin-to-tail flag. The literal string `\"tail\"` instead jumps the viewport to the buffer's tail the same way, then enables tail-follow. Returns the handle for chaining.",
            "set_renderer" => fn(renderer: Option<LuaCallback<(LuaWin,), ()>>) -> LuaWin, "Register a retained renderer for this window, or clear it with nil. Closing the window releases the renderer. While mounted, it runs before paint after registration, `invalidate`, a change in resolved content width or window bounds, or a scroll outside the range written by `project_rows`. Its backing buffer remains authoritative between runs. An unmounted window stays dirty and runs when a layout mounts it.",
            "invalidate" => fn() -> LuaWin, "Mark this window's retained renderer dirty. It repaints during the next compositor frame in which the window is mounted. Returns the handle for chaining.",
            "invalidate_after" => fn(ms: u64) -> LuaReg, "Invalidate this window after ms milliseconds. Returns a cancellable one-shot registration; timers are allocated only when requested.",
        },
    });

    record_class(LuaClassDecl {
        name: "smelt.win.Decoration",
        visibility: smelt_core::lua::doc::visibility_for_type("smelt.win.Decoration"),
        doc: "Handle returned by `Win:decorate(opts)` for a window-owned decoration.",
        fields: smelt_core::class_methods! {
            "smelt.win.Decoration";
            "close" => fn() -> (), "Remove the decoration and any window leaves it owns.",
        },
    });

    m.declaration_fn(
        "new",
        "Open a split window over `buf`, or return nil without a UI. A Lua reload retires every window the new config does not declare again; an unnamed window is never redeclared, so each generation builds its own. Use `smelt.input.new` for text inputs.",
        &["buf", "opts"],
        |lua,
         (buf, opts): (super::buf::LuaBuf, Option<LuaWinOpts>)|
         -> LuaResult<Option<LuaWin>> {
            let mut reader = LuaOptions::new(
                opts.map_or_else(|| lua.create_table(), |opts| Ok(opts.0))?,
                "win",
            );
            let opts = parse_window_opts(lua, &mut reader)?;
            reader.finish()?;
            let Some(id) = opts.open(buf.id, opts.kind()) else {
                return Ok(None);
            };
            Ok(Some(LuaWin { id }))
        },
    )?;

    Ok(())
}

/// Declare a table argument that a layered reader checks key by key.
macro_rules! option_table {
    ($(#[$doc:meta])* $name:ident, $decl:expr) => {
        $(#[$doc])*
        pub(super) struct $name(pub(super) mlua::Table);

        impl LuaType for $name {
            fn lua_type() -> String {
                let decl = $decl;
                let name = decl.name.to_string();
                record_class(decl);
                name
            }
        }

        impl FromLua for $name {
            fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
                mlua::Table::from_lua(value, lua).map(Self)
            }
        }
    };
}
pub(super) use option_table;

/// Documentation of the options [`parse_window_opts`] reads.
pub(super) fn window_option_fields() -> Vec<LuaClassField> {
    vec![
        LuaClassField { name: "name", ty: "string".into(), optional: true, doc: "Reuse the window across `/reload`. Only for a new window. While a window of that name is open, `smelt.win.new` returns it, declared by these options alone, and keeps its view when it already shows the buffer." },
        LuaClassField { name: "kind", ty: "\"list\"".into(), optional: true, doc: "Make the window a navigable list in keymap scope `list`, whose actions move the selection and fire `submit`; `win:scope(\"list\", actions)` replaces them. Only for a new window." },
        LuaClassField { name: "cursor", ty: "integer".into(), optional: true, doc: "1-based row a new list starts on. Defaults to 1." },
        LuaClassField { name: "surface", ty: "\"editable_text\"|\"readonly_text\"|\"selectable_text\"|\"inert\"|\"list\"|\"list_inert\"".into(), optional: true, doc: "Interaction role. An `editable_text` window edits multi-line text as the prompt does, with the keys of keymap scope `editor` and undo up to the buffer's `undo` limit. Each edit fires `text_changed` with the text, and Enter outside Vim Insert mode fires `submit`." },
        LuaClassField { name: "wrap", ty: "boolean".into(), optional: true, doc: "Soft-wrap long rows." },
        LuaClassField { name: "scrollbar", ty: "boolean".into(), optional: true, doc: "Reserve the rightmost column for an overflow scrollbar. Defaults to true. The column counts toward `pad_right` even when the content fits: set `scrollbar = false` and `pad_right = 0` to use the last cell for text." },
        LuaClassField { name: "scroll_past_end", ty: "boolean".into(), optional: true, doc: "Let overflowing content scroll until its last row is at the top. Tail-follow still keeps the last row at the bottom." },
        LuaClassField { name: "gutter", ty: "\"line_numbers\"|\"none\"".into(), optional: true, doc: "`line_numbers` numbers every line of an `editable_text` window, and the rows a document stamps with line numbers elsewhere." },
        LuaClassField { name: "pad_left", ty: "integer".into(), optional: true, doc: "Left inset of the content in cells." },
        LuaClassField { name: "pad_right", ty: "integer".into(), optional: true, doc: "Right inset of the content in cells." },
        LuaClassField { name: "style", ty: "string|smelt.Style|false".into(), optional: true, doc: "Base style of every row, padding included, layered over `Normal`. False clears it." },
        LuaClassField { name: "prefix", ty: "string|{ first?: string, rest?: string, style?: string|smelt.Style }|false".into(), optional: true, doc: "Text painted into the left padding and clipped to it. False clears it." },
        LuaClassField { name: "placeholder", ty: "string|false".into(), optional: true, doc: "Dim text shown while the buffer is empty. An undo back to an empty buffer shows it again. The prompt renders it as wrapped ghost text, other windows as one row. False or an empty string clears it." },
        LuaClassField { name: "cursor_line", ty: "boolean".into(), optional: true, doc: "Highlight the cursor row." },
        LuaClassField { name: "selection_highlight", ty: "boolean".into(), optional: true, doc: "Highlight the selection." },
        LuaClassField { name: "hide_cursor", ty: "boolean".into(), optional: true, doc: "Hide the block caret but keep the window focusable." },
        LuaClassField { name: "vim_enabled", ty: "boolean".into(), optional: true, doc: "Use Vim keys." },
        LuaClassField { name: "focus_on_click", ty: "smelt.win.Win|false".into(), optional: true, doc: "Window that takes the focus on a click." },
    ]
}

option_table!(
    LuaWinOpts,
    LuaClassDecl {
        name: "smelt.win.Opts",
        visibility: smelt_core::lua::doc::visibility_for_type("smelt.win.Opts"),
        doc: "Options of `smelt.win.new` and `win:configure`.",
        fields: window_option_fields(),
    }
);

option_table!(
    LuaDecorationOpts,
    LuaClassDecl {
            name: "smelt.win.DecorationOpts",
            visibility: smelt_core::lua::doc::visibility_for_type("smelt.win.DecorationOpts"),
            doc: "Options accepted by `Win:decorate(opts)`. The required `layout` is a `smelt.ui.Node`. Width/height constraints use the same vocabulary as overlays but resolve against the owner window rect.",
            fields: vec![
                LuaClassField { name: "layout", ty: "smelt.ui.Node".into(), optional: false, doc: "Decoration layout tree." },
                LuaClassField { name: "align", ty: "\"nw\"|\"n\"|\"ne\"|\"w\"|\"center\"|\"e\"|\"sw\"|\"s\"|\"se\"".into(), optional: true, doc: "Owner-relative alignment point; default `center`." },
                LuaClassField { name: "row_offset", ty: "integer".into(), optional: true, doc: "Rows to offset after alignment." },
                LuaClassField { name: "col_offset", ty: "integer".into(), optional: true, doc: "Columns to offset after alignment." },
                LuaClassField { name: "z", ty: "integer".into(), optional: true, doc: "Owner-local stacking order." },
                LuaClassField { name: "transparent", ty: "boolean".into(), optional: true, doc: "Leave the decoration's rect uncleared, so the owner window shows through every cell its leaves do not draw." },
                LuaClassField { name: "width", ty: LuaConstraint::lua_type(), optional: true, doc: "Width constraint; defaults to `fit`." },
                LuaClassField { name: "height", ty: LuaConstraint::lua_type(), optional: true, doc: "Height constraint; defaults to `fit`." },
                LuaClassField { name: "max_width", ty: LuaConstraint::lua_type(), optional: true, doc: "Optional width cap." },
                LuaClassField { name: "max_height", ty: LuaConstraint::lua_type(), optional: true, doc: "Optional height cap." },
                LuaClassField { name: "min_width", ty: LuaConstraint::lua_type(), optional: true, doc: "Optional width floor." },
                LuaClassField { name: "min_height", ty: LuaConstraint::lua_type(), optional: true, doc: "Optional height floor." },
            ],
    }
);

/// Options of `win:reveal`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.win.RevealOpts")]
struct RevealOpts {
    /// Rows to keep above the target. Defaults to 0.
    top_padding: Option<u64>,
    /// Rows to keep below the target. Defaults to 0.
    bottom_padding: Option<u64>,
    /// Move the cursor to the row. Defaults to true.
    cursor: Option<bool>,
    /// First leave the current cursor in the window's jump list. Defaults to false.
    jump: Option<bool>,
}

/// Options of `win:jump`. Set exactly one.
#[derive(LuaOpts)]
#[lua(name = "smelt.win.JumpOpts")]
struct JumpOpts {
    /// Go back this many jumps.
    older: Option<usize>,
    /// Go forward again this many jumps.
    newer: Option<usize>,
    /// Toggle between the last two positions.
    previous: Option<bool>,
}

/// Options of `win:scroll_by`.
#[derive(LuaOpts)]
#[lua(name = "smelt.win.ScrollOpts")]
struct ScrollOpts {
    /// Animate over this many milliseconds. Defaults to 0.
    duration_ms: Option<u16>,
}

/// Parsed before any host mutation; applying options cannot call back into Lua.
#[derive(Default)]
pub(super) struct WindowOptions {
    pub(super) name: Option<String>,
    list: bool,
    cursor: Option<u64>,
    pub(super) placeholder: Option<Placeholder>,
    pub(super) wrap: Option<bool>,
    scroll_past_end: Option<bool>,
    pub(super) surface: Option<crate::smelt_edit::WindowSurface>,
    cursor_line: Option<bool>,
    selection_highlight: Option<bool>,
    hide_cursor: Option<bool>,
    vim_enabled: Option<bool>,
    line_numbers: Option<bool>,
    pad_left: Option<u16>,
    pad_right: Option<u16>,
    pub(super) scrollbar: Option<bool>,
    style: Option<Option<smelt_core::theme::HlGroup>>,
    prefix: Option<Option<crate::smelt_edit::PadPrefix>>,
    focus: Option<Option<crate::smelt_edit::WinId>>,
}

impl WindowOptions {
    /// A window for the output of a program, as wide as its terminal.
    pub(super) fn program(name: Option<String>) -> Self {
        Self {
            name,
            surface: Some(crate::smelt_edit::WindowSurface::readonly_text()),
            wrap: Some(false),
            line_numbers: Some(false),
            scrollbar: Some(false),
            vim_enabled: Some(true),
            ..Self::default()
        }
    }

    fn check_configuration(&self) -> LuaResult<()> {
        for (key, present) in [
            ("name", self.name.is_some()),
            ("kind", self.list),
            ("cursor", self.cursor.is_some()),
        ] {
            if present {
                return Err(LuaError::external(format!(
                    "win.{key}: constructor-only option"
                )));
            }
        }
        Ok(())
    }

    /// Reject the `win.new` list options an input cannot take.
    pub(super) fn check_input(&self) -> LuaResult<()> {
        for (key, present) in [("kind", self.list), ("cursor", self.cursor.is_some())] {
            if present {
                return Err(LuaError::external(format!(
                    "input.{key}: not an input option"
                )));
            }
        }
        Ok(())
    }

    /// The built-in kind `win.new` declares: a list when `kind = "list"`.
    fn kind(&self) -> Option<ui_ops::LeafKind> {
        self.list.then(|| ui_ops::LeafKind::List {
            cursor: self.cursor.unwrap_or(1).saturating_sub(1),
        })
    }

    /// Open the declared window, or redeclare the open window of the same
    /// name: it then shows `buf` and takes this declaration in full, with
    /// options left out back at their defaults, while keeping its view.
    /// `kind` is the built-in window kind it is declared as, if any.
    pub(super) fn open(
        &self,
        buf: crate::smelt_edit::BufId,
        kind: Option<ui_ops::LeafKind>,
    ) -> Option<crate::smelt_edit::WinId> {
        let name = smelt_core::lua::reg::RegistrationScope::name(self.name.clone());
        let mut declared = crate::smelt_edit::WindowConfig::lua_default();
        self.patch(&mut declared);
        let placeholder = self.placeholder.clone().flatten();
        // Bootstrap chunks may run before the frontend host is in scope.
        crate::lua::try_with_app(|app| {
            if let Some(name) = &name {
                if let Some(existing) = app.ui.reopen_named_win(name) {
                    app.ui.win_set_buf(existing, buf);
                    app.ui
                        .configure_win_for_lua(existing, |config| *config = declared);
                    ui_ops::declare_leaf_kind(app, existing, kind, false);
                    app.set_placeholder(existing, placeholder.unwrap_or_default());
                    return Some(existing);
                }
            }
            let window = app
                .ui
                .win_open_split_owned(buf, declared, crate::smelt_edit::Owner::Lua);
            if let Some(id) = window {
                if let Some(name) = name {
                    app.ui.name_win(name, id);
                }
                smelt_core::lua::reg::RegistrationScope::resource("window", id.0, move || {
                    crate::lua::try_with_app(|app| {
                        app.close_overlay_leaf(id);
                        true
                    })
                    .unwrap_or(false)
                });
                ui_ops::declare_leaf_kind(app, id, kind, true);
                if let Some(placeholder) = placeholder {
                    app.set_placeholder(id, placeholder);
                }
            }
            window
        })
        .flatten()
    }
}

pub(super) fn parse_window_opts(lua: &Lua, opts: &mut LuaOptions) -> LuaResult<WindowOptions> {
    let mut out = WindowOptions::default();
    for (key, slot) in [
        ("wrap", &mut out.wrap),
        ("scroll_past_end", &mut out.scroll_past_end),
        ("cursor_line", &mut out.cursor_line),
        ("selection_highlight", &mut out.selection_highlight),
        ("hide_cursor", &mut out.hide_cursor),
        ("vim_enabled", &mut out.vim_enabled),
        ("scrollbar", &mut out.scrollbar),
    ] {
        *slot = match opts.get::<mlua::Value>(key)? {
            mlua::Value::Nil => None,
            mlua::Value::Boolean(value) => Some(value),
            _ => return Err(LuaError::external(format!("win.{key}: expected boolean"))),
        };
    }
    for (key, slot) in [
        ("pad_left", &mut out.pad_left),
        ("pad_right", &mut out.pad_right),
    ] {
        *slot = match opts.get::<mlua::Value>(key)? {
            mlua::Value::Nil => None,
            mlua::Value::Integer(n) if (0..=u16::MAX as i64).contains(&n) => Some(n as u16),
            _ => {
                return Err(LuaError::external(format!(
                    "win.{key}: expected integer in 0..65535"
                )))
            }
        };
    }
    out.cursor = match opts.get::<mlua::Value>("cursor")? {
        mlua::Value::Nil => None,
        mlua::Value::Integer(n) if n >= 1 => Some(n as u64),
        _ => return Err(LuaError::external("win.cursor: expected positive integer")),
    };
    out.name = opts.string("name")?;
    out.placeholder = parse_placeholder(opts.get::<mlua::Value>("placeholder")?)?;
    out.surface = match opts.string("surface")?.as_deref() {
        None => None,
        Some("editable_text") => Some(crate::smelt_edit::WindowSurface::editable_text()),
        Some("readonly_text") => Some(crate::smelt_edit::WindowSurface::readonly_text()),
        Some("selectable_text") => Some(crate::smelt_edit::WindowSurface::selectable_text()),
        Some("inert") => Some(crate::smelt_edit::WindowSurface::inert()),
        Some("list") => Some(crate::smelt_edit::WindowSurface::list(true)),
        Some("list_inert") => Some(crate::smelt_edit::WindowSurface::list(false)),
        Some(value) => {
            return Err(LuaError::external(format!(
                "win.surface: unknown value '{value}'"
            )))
        }
    };
    out.line_numbers = match opts.string("gutter")?.as_deref() {
        None => None,
        Some("line_numbers") => Some(true),
        Some("none") => Some(false),
        Some(value) => {
            return Err(LuaError::external(format!(
                "win.gutter: unknown value '{value}'"
            )))
        }
    };
    out.list = match opts.string("kind")?.as_deref() {
        None => false,
        Some("list") => true,
        Some(value) => {
            return Err(LuaError::external(format!(
                "win.kind: unknown value '{value}'"
            )))
        }
    };
    out.style = match opts.get::<mlua::Value>("style")? {
        mlua::Value::Nil => None,
        mlua::Value::Boolean(false) => Some(None),
        value => Some(Some(LuaStyle::from_lua(value, lua)?.group())),
    };
    out.prefix = match opts.get::<mlua::Value>("prefix")? {
        mlua::Value::Nil => None,
        mlua::Value::Boolean(false) => Some(None),
        mlua::Value::String(first) => Some(Some(crate::smelt_edit::PadPrefix {
            first: first.to_str()?.to_string(),
            ..Default::default()
        })),
        mlua::Value::Table(spec) => {
            let mut spec = LuaOptions::new(spec, "win.prefix");
            let prefix = crate::smelt_edit::PadPrefix {
                first: spec.string("first")?.unwrap_or_default(),
                rest: spec.string("rest")?.unwrap_or_default(),
                style: spec
                    .get::<Option<LuaStyle>>("style")?
                    .map(|style| style.group()),
            };
            spec.finish()?;
            Some(Some(prefix))
        }
        _ => {
            return Err(LuaError::external(
                "win.prefix: expected string, prefix table or false",
            ))
        }
    };
    out.focus = match opts.get::<mlua::Value>("focus_on_click")? {
        mlua::Value::Nil => None,
        mlua::Value::Boolean(false) => Some(None),
        value => Some(Some(LuaWin::from_lua(value, lua)?.id)),
    };
    Ok(out)
}

impl WindowOptions {
    /// Set the options present here on `config`, leaving the rest.
    fn patch(&self, config: &mut crate::smelt_edit::WindowConfig) {
        if let Some(wrap) = self.wrap {
            config.wrap = wrap;
        }
        if let Some(scroll_past_end) = self.scroll_past_end {
            config.scroll_past_end = scroll_past_end;
        }
        if let Some(surface) = self.surface {
            config.surface = surface;
        }
        if let Some(cursor_line) = self.cursor_line {
            config.set_cursor_line_highlight(cursor_line);
        }
        if let Some(selection_highlight) = self.selection_highlight {
            config.set_list_selection_highlight(selection_highlight);
        }
        if let Some(hide_cursor) = self.hide_cursor {
            config.hide_cursor = hide_cursor;
        }
        if let Some(vim_enabled) = self.vim_enabled {
            config.vim_enabled = vim_enabled;
        }
        if let Some(line_numbers) = self.line_numbers {
            use crate::smelt_edit::gutter::LineNumberGutter;
            config.gutter = if line_numbers {
                Some(std::sync::Arc::new(if config.surface.is_editable_text() {
                    LineNumberGutter::every_line()
                } else {
                    LineNumberGutter::new()
                }))
            } else {
                None
            };
        }
        if let Some(pad_left) = self.pad_left {
            config.gutters.pad_left = pad_left;
        }
        if let Some(pad_right) = self.pad_right {
            config.gutters.pad_right = pad_right;
        }
        if let Some(scrollbar) = self.scrollbar {
            config.gutters.scrollbar = scrollbar;
        }
        if let Some(style) = self.style {
            config.style = style;
        }
        if let Some(prefix) = &self.prefix {
            config.prefix = prefix.clone();
        }
        if let Some(focus) = self.focus {
            config.click_focus = focus;
        }
    }
}
