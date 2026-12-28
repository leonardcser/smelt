//! `smelt.program` - programs that run in a window. UiHost-only.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::lua::LuaShared;
use lua_doc_derive::{LuaAlias, LuaOpts};
use mlua::prelude::*;
use smelt_core::lua::doc::{record_class, Home, Tier};
use smelt_core::lua::lua_type::{LuaCallback, LuaClassDecl, LuaClassField, LuaType};
use smelt_core::lua::module::LuaMod;
use smelt_core::lua::reg::{LuaReg, RegistrationScope};
use smelt_edit::WinEvent;

/// Options accepted by `smelt.program.new(argv, opts?)`.
#[derive(Debug, Default, LuaOpts)]
#[lua(name = "smelt.program.NewOpts")]
pub(crate) struct LuaProgramOpts {
    /// Keep the window and its program across `/reload`: the reloaded config calls `new` with the same name while it loads, and gets them back.
    pub name: Option<String>,
    /// Directory to run in, relative to the session cwd. Defaults to it.
    pub cwd: Option<String>,
    /// Environment variables to add.
    pub env: Option<BTreeMap<String, String>>,
}

/// Lua-side handle for a program and its window. It tells how the program
/// ended even once the window is closed.
#[derive(Clone)]
pub(crate) struct LuaProgram {
    win: smelt_edit::WinId,
    terminal: Arc<smelt_pty::Terminal>,
}

impl LuaType for LuaProgram {
    fn lua_type() -> String {
        "smelt.program.Program".into()
    }
}

#[derive(Clone, Copy, Debug, LuaAlias)]
#[lua(name = "smelt.program.Event")]
pub(crate) enum LuaProgramEvent {
    /// The program ended; see `program:status()`. Its window shows the output.
    Exit,
    /// The program changed its title; see `program:title()`.
    Title,
    /// The window switched between typing into the program and browsing its output; see `program:browsing()`.
    Mode,
}

impl From<LuaProgramEvent> for WinEvent {
    fn from(event: LuaProgramEvent) -> Self {
        match event {
            LuaProgramEvent::Exit => WinEvent::ProgramExited,
            LuaProgramEvent::Title => WinEvent::ProgramTitle,
            LuaProgramEvent::Mode => WinEvent::ProgramMode,
        }
    }
}

/// How a program ended.
struct LuaStatus(smelt_pty::Exit);

impl LuaType for LuaStatus {
    fn lua_type() -> String {
        record_class(LuaClassDecl {
            name: "smelt.program.Status",
            visibility: smelt_core::lua::doc::visibility_for_type("smelt.program.Status"),
            doc: "How a program ended. One field is set.",
            fields: vec![
                LuaClassField {
                    name: "code",
                    ty: "integer".into(),
                    optional: true,
                    doc: "Exit code.",
                },
                LuaClassField {
                    name: "signal",
                    ty: "integer".into(),
                    optional: true,
                    doc: "Signal that ended the program.",
                },
                LuaClassField {
                    name: "error",
                    ty: "string".into(),
                    optional: true,
                    doc: "Why the program did not run at all.",
                },
            ],
        });
        "smelt.program.Status".into()
    }
}

impl IntoLua for LuaStatus {
    fn into_lua(self, lua: &Lua) -> LuaResult<mlua::Value> {
        let out = lua.create_table()?;
        match self.0 {
            smelt_pty::Exit::Code(code) => out.set("code", code)?,
            smelt_pty::Exit::Signal(signal) => out.set("signal", signal)?,
            smelt_pty::Exit::Failed(error) => out.set("error", error)?,
            smelt_pty::Exit::Lost => out.set("error", "the connection to it ended")?,
        }
        Ok(mlua::Value::Table(out))
    }
}

impl mlua::UserData for LuaProgram {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, ()| {
            Ok(format!("Program#{}", this.win.0))
        });
        methods.add_method("win", |_, this, ()| Ok(super::win::LuaWin { id: this.win }));
        methods.add_method("status", |_, this, ()| {
            Ok(this.terminal.exit().map(LuaStatus))
        });
        methods.add_method("title", |_, this, ()| Ok(this.terminal.title()));
        methods.add_method("text", |_, this, ()| Ok(this.terminal.snapshot().text()));
        methods.add_method("write", |_, this, text: mlua::LuaString| {
            this.terminal.write(text.as_bytes().to_vec());
            Ok(())
        });
        methods.add_method("stop", |_, this, ()| {
            this.terminal.stop();
            Ok(())
        });
        methods.add_method("browse", |_, this, ()| {
            crate::lua::with_app(|app| app.browse_program(this.win))
        });
        methods.add_method("resume", |_, this, ()| {
            crate::lua::with_app(|app| app.resume_program(this.win))
        });
        methods.add_method("browsing", |_, this, ()| {
            Ok(crate::lua::try_with_app(|app| {
                app.program(this.win).is_some()
                    && app.ui.win(this.win).is_some_and(|win| !win.shows_screen())
            })
            .unwrap_or(false))
        });
        methods.add_function(
            "on",
            |lua,
             (this, event, func): (
                mlua::AnyUserData,
                LuaProgramEvent,
                LuaCallback<mlua::Table, ()>,
            )|
             -> LuaResult<LuaReg> {
                let win = this.borrow::<LuaProgram>()?.win;
                super::win::register_event(lua, win, event.into(), func.into_inner())
            },
        );
    }
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "program",
        "Programs that run in a window, such as an editor, a shell or `lazygit`.",
        Tier::UiHost,
    )?;
    record_class(LuaClassDecl {
        name: "smelt.program.Program",
        visibility: smelt_core::lua::doc::visibility_for_type("smelt.program.Program"),
        doc: "A program and its window, returned by `smelt.program.new`. The window either types into the program or, to scroll, search and copy, browses its output.",
        fields: smelt_core::class_methods! {
            "smelt.program.Program";
            "win" => fn() -> super::win::LuaWin, "Return the window, to put in a layout, focus or close. Closing it ends the program. While keys go to the program, only bindings in Terminal mode (`\"t\"`) apply, such as those of a `win:scope`.",
            "status" => fn() -> Option<LuaStatus>, "How the program ended, or `nil` while it runs.",
            "title" => fn() -> String, "The title the program set, or an empty string.",
            "text" => fn() -> String, "The output so far without styles, scrollback included. Lines the terminal wrapped are joined. A full-screen program has only its screen.",
            "write" => fn(text: String) -> (), "Send `text` to the program as if typed. Enter is `\"\\r\"`.",
            "stop" => fn() -> (), "Hang up the terminal, which ends most programs, and kill the program if it still runs after two seconds. The window stays open.",
            "browse" => fn() -> bool, "Browse the output instead of typing into the program. Returns false when the window already does.",
            "resume" => fn() -> bool, "Type into the program again. Returns false when the window already does, or the program ended.",
            "browsing" => fn() -> bool, "Whether the window shows the output of the program rather than the program.",
            "on" => fn(event: LuaProgramEvent, func: LuaCallback<mlua::Table, ()>) -> LuaReg, "Subscribe to `exit`, `title` or `mode`. Returns a Reg handle.",
        },
    });

    {
        let shared = Arc::clone(shared);
        m.at(Home::Program).declaration_fn(
            "new",
            "Run `argv`, such as `{ \"nvim\", \"notes.md\" }`, in a new window, and return its `Program` handle. Use `smelt.program.open` for a ready-made view.\n\
             \n\
             - Mount `program:win()` in a layout. The program starts at the size it is first shown at.\n\
             - It gets every key that is not bound in Terminal mode (`\"t\"`), as in keymap scope `program`.\n\
             - While the program of the window `opts.name` runs, `new` returns it and ignores `argv`.\n\
             - No program can start while the config loads. There, `new` returns the window that `opts.name` kept across a reload, and raises without one.",
            &["argv", "opts"],
            move |_, (argv, opts): (Vec<String>, Option<LuaProgramOpts>)| {
                open(&shared, argv, opts.unwrap_or_default())
            },
        )?;
    }

    m.fn_(
        "list",
        "Return the programs that still run, oldest window first.",
        &[],
        |_, ()| -> LuaResult<Vec<LuaProgram>> {
            crate::lua::with_app(|app| {
                app.running_programs()
                    .into_iter()
                    .map(|(win, terminal)| LuaProgram { win, terminal })
                    .collect()
            })
        },
    )
}

fn open(shared: &Arc<LuaShared>, argv: Vec<String>, opts: LuaProgramOpts) -> LuaResult<LuaProgram> {
    let mut argv = argv.into_iter();
    let program = argv
        .next()
        .filter(|program| !program.is_empty())
        .ok_or_else(|| LuaError::external("program.new: expected a program to run"))?;

    let live = shared.core.is_live();
    let name = RegistrationScope::name(opts.name.clone());
    let kept = crate::lua::with_app(|app| {
        let win = app.ui.named_win(name.as_deref()?)?;
        let running = app.program(win)?.is_running();
        Some(running || !live)
    })?
    .unwrap_or(false);
    if !kept && !live {
        return Err(LuaError::external(
            "program.new: a program cannot start while the config loads",
        ));
    }

    let buffer = super::buf::create_or_open(
        shared,
        super::buf::BufOpts {
            name: opts.name.as_ref().map(|name| format!("{name}.output")),
            readonly: Some(true),
            ..Default::default()
        },
    )?;
    let win = super::win::WindowOptions::program(opts.name)
        .open(buffer, None)
        .ok_or_else(|| LuaError::external("program.new: cannot open a window"))?;
    let terminal = crate::lua::with_app(|app| match app.program(win) {
        Some(program) if kept => Ok(Arc::clone(program)),
        _ => app.run_program(
            win,
            smelt_pty::Command {
                program,
                args: argv.collect(),
                cwd: opts.cwd.map(Into::into),
                env: opts.env.unwrap_or_default().into_iter().collect(),
            },
        ),
    })?
    .map_err(|error| LuaError::external(format!("program.new: {error}")))?;
    Ok(LuaProgram { win, terminal })
}
