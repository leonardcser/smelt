//! `smelt.input` - first-class single-line input handle. UiHost-only.

use crate::lua::{parse_keybind, LuaShared};
use lua_doc_derive::LuaAlias;
use mlua::prelude::*;
use smelt_core::lua::doc::{record_class, Tier};
use smelt_core::lua::lua_type::{LuaCallback, LuaClassDecl, LuaClassField, LuaType};
use smelt_core::lua::module::LuaMod;
use smelt_core::lua::reg::LuaReg;
use std::sync::Arc;

#[derive(Clone, Copy, Debug)]
pub struct LuaInput {
    pub(crate) win: crate::smelt_edit::WinId,
}

impl LuaType for LuaInput {
    fn lua_type() -> String {
        "smelt.input.Input".into()
    }
}

#[derive(Clone, Copy, Debug, LuaAlias)]
#[lua(name = "smelt.input.Event")]
pub enum LuaInputEvent {
    /// Text changed; callback payload carries `text`.
    #[lua(rename = "change")]
    Change,
    /// Enter submitted the input; callback payload carries `text`.
    Submit,
    /// Esc/Ctrl-C cancelled the input; callback payload carries `text`.
    Cancel,
}

impl LuaInputEvent {
    fn win_event(self) -> crate::smelt_edit::WinEvent {
        match self {
            LuaInputEvent::Change => crate::smelt_edit::WinEvent::TextChanged,
            LuaInputEvent::Submit => crate::smelt_edit::WinEvent::Submit,
            LuaInputEvent::Cancel => crate::smelt_edit::WinEvent::Dismiss,
        }
    }
}

impl mlua::UserData for LuaInput {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, ()| {
            Ok(format!("Input#{}", this.win.0))
        });

        methods.add_method("win", |_, this, ()| Ok(super::win::LuaWin { id: this.win }));

        methods.add_method(
            "buf",
            |_, this, ()| -> LuaResult<Option<super::buf::LuaBuf>> {
                let bid =
                    crate::lua::try_with_app(|app| app.ui.win(this.win).map(|window| window.buf))
                        .flatten();
                Ok(bid.map(|id| super::buf::LuaBuf { id }))
            },
        );

        methods.add_method("text", |_, this, ()| -> LuaResult<String> {
            Ok(input_text(this.win).unwrap_or_default())
        });

        methods.add_method("set_text", |_, this, text: String| -> LuaResult<()> {
            crate::lua::with_app(|app| crate::lua::ui_ops::set_input_text(app, this.win, &text))
        });

        methods.add_function(
            "on",
            |lua,
             (this_ud, event, func): (
                mlua::AnyUserData,
                LuaInputEvent,
                LuaCallback<mlua::Table, ()>,
            )|
             -> LuaResult<LuaReg> {
                let this = *this_ud.borrow::<LuaInput>()?;
                super::win::register_event(lua, this.win, event.win_event(), func.into_inner())
            },
        );

        methods.add_function(
            "key",
            |lua,
             (this_ud, chord, func): (mlua::AnyUserData, String, LuaCallback<mlua::Table, ()>)|
             -> LuaResult<LuaReg> {
                let this = *this_ud.borrow::<LuaInput>()?;
                let Some(key) = parse_keybind(&chord) else {
                    return Err(mlua::Error::RuntimeError(format!(
                        "input:key: unknown chord `{chord}`"
                    )));
                };
                super::win::register_key(lua, this.win, key, func.into_inner())
            },
        );
    }
}

super::win::option_table!(
    LuaInputOpts,
    LuaClassDecl {
        name: "smelt.input.Opts",
        visibility: smelt_core::lua::doc::visibility_for_type("smelt.input.Opts"),
        doc: "Options of `smelt.input.new`: the initial text and the window options.",
        fields: std::iter::once(LuaClassField {
            name: "text",
            ty: "string".into(),
            optional: true,
            doc: "Initial text.",
        })
        .chain(super::win::window_option_fields())
        .collect(),
    }
);

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "input",
        "Single-line input handle constructor. `smelt.input.new(opts)` returns an `Input` userdata that owns a buffer/window pair wired to shared line-input editing semantics.",
        Tier::UiHost,
    )?;

    record_class(LuaClassDecl {
        name: "smelt.input.Input",
        visibility: smelt_core::lua::doc::visibility_for_type("smelt.input.Input"),
        doc: "Single-line input handle returned by `smelt.input.new(opts)`.",
        fields: smelt_core::class_methods! {
            "smelt.input.Input";
            "win" => fn() -> super::win::LuaWin, "Return the underlying Win handle for layout, focus, and advanced event bindings.",
            "buf" => fn() -> Option<super::buf::LuaBuf>, "Return the backing buffer, or `nil` if the input window is gone.",
            "text" => fn() -> String, "Return the current input text.",
            "set_text" => fn(text: String) -> (), "Replace the current input text. Newlines are collapsed to spaces and the cursor moves to the end.",
            "on" => fn(event: LuaInputEvent, func: LuaCallback<mlua::Table, ()>) -> LuaReg, "Subscribe to `change`, `submit`, or `cancel`. Callback payload carries `ctx.text`.",
            "key" => fn(chord: String, func: LuaCallback<mlua::Table, ()>) -> LuaReg, "Bind `func` to `chord` on the underlying input window. Returns a Reg handle.",
        },
    });

    let shared = shared.clone();
    m.declaration_fn(
        "new",
        "Create a single-line input and return an `Input` handle. Inputs default to `surface = \"editable_text\"`, `wrap = false` and `scrollbar = false`.",
        &["opts"],
        move |lua, opts: Option<LuaInputOpts>| -> LuaResult<Option<LuaInput>> {
            let mut opts = smelt_core::lua::options::LuaOptions::new(opts.map_or_else(|| lua.create_table(), |opts| Ok(opts.0))?, "input");
            let text = opts.string("text")?.unwrap_or_default();
            let mut window_opts = super::win::parse_window_opts(lua, &mut opts)?;
            window_opts.check_input()?;
            window_opts
                .surface
                .get_or_insert_with(crate::smelt_edit::WindowSurface::editable_text);
            window_opts.wrap.get_or_insert(false);
            window_opts.scrollbar.get_or_insert(false);
            opts.finish()?;
            let buf = super::buf::create_or_open(
                &shared,
                super::buf::BufOpts {
                    name: window_opts.name.as_ref().map(|name| format!("{name}.buf")),
                    ..Default::default()
                },
            )?;
            crate::lua::try_with_app(|app| {
                if let Some(buffer) = app.ui.buf_mut(buf) {
                        buffer.set_lines(
                            0,
                            buffer.line_count(),
                            vec![crate::text_edit::normalize_single_line(&text)],
                        );
                    }

            });
            let win = window_opts.open(buf, Some(crate::lua::ui_ops::LeafKind::Input));
            Ok(win.map(|win| LuaInput { win }))
        },
    )?;

    Ok(())
}

fn input_text(win: crate::smelt_edit::WinId) -> Option<String> {
    crate::lua::try_with_app(|app| {
        let ui = &mut app.ui;
        let buffer = ui.win(win)?.buf;
        ui.buf(buffer)?.get_line(0).map(str::to_string)
    })
    .flatten()
}
