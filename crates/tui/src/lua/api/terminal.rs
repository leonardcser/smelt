//! `smelt.terminal` bindings - side-effectful terminal integration.

use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use smelt_core::lua::doc::{record_class, Tier};
use smelt_core::lua::lua_type::{LuaClassDecl, LuaClassField, LuaType};
use smelt_core::lua::module::LuaMod;
use std::sync::Arc;

use crate::lua::LuaShared;

const ESC: char = '\u{1b}';
const BEL: char = '\u{7}';

fn sanitize_control_payload(text: &str) -> String {
    text.chars()
        .filter(|ch| match *ch {
            ESC | BEL => false,
            ch if ch.is_control() => false,
            _ => true,
        })
        .collect()
}

fn sanitize_title(title: &str) -> String {
    sanitize_control_payload(title)
}

fn title_sequence(title: Option<&str>) -> String {
    let clean = title.map(sanitize_title).unwrap_or_default();
    format!("{ESC}]0;{clean}{BEL}")
}

fn osc9_notification_sequence(message: &str, dcs_passthrough: bool) -> String {
    let clean = sanitize_control_payload(message);
    if dcs_passthrough {
        let escaped = clean.replace(ESC, "\u{1b}\u{1b}");
        format!("{ESC}Ptmux;{ESC}{ESC}]9;{escaped}{BEL}{ESC}\\")
    } else {
        format!("{ESC}]9;{clean}{BEL}")
    }
}

fn write_terminal_control(bytes: &[u8]) -> LuaResult<bool> {
    crate::lua::try_with_app(|app| app.write_terminal_control(bytes))
        .unwrap_or(Ok(false))
        .map_err(mlua::Error::external)
}

fn set_terminal_title(bytes: &[u8]) -> LuaResult<bool> {
    crate::lua::try_with_app(|app| app.set_terminal_title(bytes))
        .unwrap_or(Ok(false))
        .map_err(mlua::Error::external)
}

fn clear_terminal_title(bytes: &[u8]) -> LuaResult<bool> {
    crate::lua::try_with_app(|app| app.clear_terminal_title(bytes))
        .unwrap_or(Ok(false))
        .map_err(mlua::Error::external)
}

/// Terminal size returned by `smelt.terminal.size()`.
struct LuaTerminalSize(mlua::Table);

impl LuaType for LuaTerminalSize {
    fn lua_type() -> String {
        record_class(LuaClassDecl {
            name: "smelt.terminal.Size",
            visibility: smelt_core::lua::doc::visibility_for_type("smelt.terminal.Size"),
            doc: "Terminal size in cells.",
            fields: vec![
                LuaClassField {
                    name: "width",
                    ty: "integer".into(),
                    optional: false,
                    doc: "Terminal width in cells.",
                },
                LuaClassField {
                    name: "height",
                    ty: "integer".into(),
                    optional: false,
                    doc: "Terminal height in cells.",
                },
            ],
        });
        "smelt.terminal.Size".into()
    }
}

impl IntoLua for LuaTerminalSize {
    fn into_lua(self, _: &Lua) -> LuaResult<mlua::Value> {
        Ok(mlua::Value::Table(self.0))
    }
}

fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn set_or_stage_title(shared: &Arc<LuaShared>, title: Option<String>) -> LuaResult<bool> {
    if !shared.core.is_live() {
        *shared
            .staged_terminal_title
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(title);
        return Ok(true);
    }

    let sequence = title_sequence(title.as_deref());
    if title.is_some() {
        set_terminal_title(sequence.as_bytes())
    } else {
        clear_terminal_title(sequence.as_bytes())
    }
}

pub(crate) fn commit_staged_title(shared: &Arc<LuaShared>) -> LuaResult<()> {
    let title = shared
        .staged_terminal_title
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    if let Some(title) = title {
        let sequence = title_sequence(title.as_deref());
        if title.is_some() {
            set_terminal_title(sequence.as_bytes())?;
        } else {
            clear_terminal_title(sequence.as_bytes())?;
        }
    }
    Ok(())
}

/// Milliseconds since `since`, by the app clock.
fn idle_ms(app: &crate::app::TuiApp, since: std::time::Instant) -> u64 {
    let idle = app
        .core
        .clock
        .instant_now()
        .saturating_duration_since(since);
    u64::try_from(idle.as_millis()).unwrap_or(u64::MAX)
}

/// Options of `smelt.terminal.open_editor`.
#[derive(LuaOpts)]
#[lua(name = "smelt.terminal.EditorOpts")]
struct EditorOpts {
    /// 1-based line to open at, passed as `+line path`, or `path:line` for Helix, VS Code, Sublime and Zed.
    line: Option<u32>,
}

/// Options of `smelt.terminal.run`.
#[derive(LuaOpts)]
#[lua(name = "smelt.terminal.RunOpts")]
struct RunOpts {
    /// Working directory, relative to the session cwd. Defaults to it.
    cwd: Option<String>,
}

/// Options of `smelt.terminal.osc9_notify`.
#[derive(LuaOpts)]
#[lua(name = "smelt.terminal.NotifyOpts")]
struct NotifyOpts {
    /// Wrap the notification for tmux passthrough. Defaults to false.
    dcs_passthrough: Option<bool>,
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "terminal",
        "Terminal integration helpers. UiHost-only.",
        Tier::UiHost,
    )?;

    {
        let shared = Arc::clone(shared);
        m.declaration_fn(
            "set_title",
            "Set the terminal window/tab title using OSC 0. Pass nil to clear it. Control characters are stripped from titles before writing.",
            &["title"],
            move |_, title: Option<String>| -> LuaResult<bool> {
                set_or_stage_title(&shared, title)
            },
        )?;
    }

    {
        let shared = Arc::clone(shared);
        m.declaration_fn(
            "clear_title",
            "Clear the terminal window/tab title using OSC 0 with an empty payload.",
            &[],
            move |_, ()| -> LuaResult<bool> { set_or_stage_title(&shared, None) },
        )?;
    }

    m.live_only_fn(
        "open_editor",
        "Open an existing file in $VISUAL, then $EDITOR, falling back to vi. Relative paths resolve against the session cwd. Suspends the terminal until the editor exits, then repaints smelt. Returns true, or `(nil, err)`.",
        &["path", "opts"],
        |_, (path, opts): (String, Option<EditorOpts>)| -> LuaResult<(Option<bool>, Option<String>)> {
            let line = opts.and_then(|opts| opts.line).filter(|line| *line > 0);
            match crate::lua::with_app(|app| app.open_file_in_editor(&path, line))? {
                Ok(()) => Ok((Some(true), None)),
                Err(error) => Ok((None, Some(error))),
            }
        },
    )?;

    m.live_only_fn(
        "run",
        "Run `argv`, such as `{ \"git\", \"commit\" }`, on the terminal: smelt suspends until it exits, then repaints. Use it for interactive commands such as `git commit`, which opens Git's own editor. Returns true, or `(nil, err)` with the command's error output, or its exit status when it printed none.",
        &["argv", "opts"],
        |_, (argv, opts): (Vec<String>, Option<RunOpts>)| -> LuaResult<(Option<bool>, Option<String>)> {
            let cwd = opts.and_then(|opts| opts.cwd);
            match crate::lua::with_app(|app| app.run_in_terminal(&argv, cwd.as_deref()))? {
                Ok(()) => Ok((Some(true), None)),
                Err(error) => Ok((None, Some(error))),
            }
        },
    )?;

    m.live_only_fn(
        "bell",
        "Ring the terminal bell (BEL). Returns false when no interactive terminal is attached.",
        &[],
        |_, ()| -> LuaResult<bool> { write_terminal_control(&[BEL as u8]) },
    )?;

    m.live_only_fn(
        "osc9_notify",
        "Post an OSC 9 terminal notification with `message`. Control characters are stripped from messages before writing.",
        &["message", "opts"],
        |_, (message, opts): (String, Option<NotifyOpts>)| -> LuaResult<bool> {
            let dcs_passthrough = opts
                .and_then(|opts| opts.dcs_passthrough)
                .unwrap_or(false);
            let seq = osc9_notification_sequence(&message, dcs_passthrough);
            write_terminal_control(seq.as_bytes())
        },
    )?;

    m.declaration_fn(
        "size",
        "Return the current terminal size as `{ width, height }` in cells. Useful for choosing between compact and wide overlay layouts without relying on any particular window's current rect.",
        &[],
        |lua, ()| -> LuaResult<LuaTerminalSize> {
            let (width, height) = crate::lua::try_with_app(|app| (app.last_width, app.last_height))
                .unwrap_or_else(|| crossterm::terminal::size().unwrap_or((80, 24)));
            let out = lua.create_table()?;
            out.set("width", width)?;
            out.set("height", height)?;
            Ok(LuaTerminalSize(out))
        },
    )?;

    m.fn_(
        "key_idle_ms",
        "Milliseconds since the last key or paste outside a modal or focused overlay. Nil before the first such input. Mouse activity does not reset this clock.",
        &[],
        |_, ()| crate::lua::with_app(|app| app.timers.last_keypress.map(|time| idle_ms(app, time))),
    )?;

    m.fn_(
        "idle_ms",
        "Return milliseconds since the user last pressed a key, pasted or used the mouse in this terminal, or since smelt started.",
        &[],
        |_, ()| -> LuaResult<u64> {
            crate::lua::with_app(|app| idle_ms(app, app.timers.last_input))
        },
    )?;

    m.declaration_fn(
        "info",
        "Return environment-derived terminal information: `{ term, term_program, color_term, platform, tmux, screen, ssh }`.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            let out = lua.create_table()?;
            if let Some(value) = env_var("TERM") {
                out.set("term", value)?;
            }
            if let Some(value) = env_var("TERM_PROGRAM") {
                out.set("term_program", value)?;
            }
            if let Some(value) = env_var("COLORTERM") {
                out.set("color_term", value)?;
            }
            out.set("platform", std::env::consts::OS)?;
            out.set("tmux", env_var("TMUX").is_some())?;
            out.set("screen", env_var("STY").is_some())?;
            out.set(
                "ssh",
                env_var("SSH_CONNECTION").is_some() || env_var("SSH_TTY").is_some(),
            )?;
            Ok(out)
        },
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_sequence_strips_controls() {
        assert_eq!(
            title_sequence(Some("a\u{1b}]0;x\u{7}\nb")),
            "\u{1b}]0;a]0;xb\u{7}"
        );
    }

    #[test]
    fn osc9_sequence_strips_controls() {
        assert_eq!(
            osc9_notification_sequence("done\u{1b}]9;x\u{7}\nnow", false),
            "\u{1b}]9;done]9;xnow\u{7}"
        );
    }

    #[test]
    fn osc9_sequence_supports_tmux_passthrough() {
        assert_eq!(
            osc9_notification_sequence("done", true),
            "\u{1b}Ptmux;\u{1b}\u{1b}]9;done\u{7}\u{1b}\\"
        );
    }

    #[test]
    fn clear_title_uses_empty_payload() {
        assert_eq!(title_sequence(None), "\u{1b}]0;\u{7}");
    }
}
