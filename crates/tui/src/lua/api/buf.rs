//! `smelt.buf` - Buf handle. UiHost-only.
//!
//! `smelt.buf.new(opts?)` returns a `Buf` userdata with chainable
//! methods. `opts.name` opts the buffer into hot-reload survival:
//! a repeat call with the same name returns the existing buf with
//! its mutable opts re-applied.

use crate::lua::parse::LuaStyle;
use crate::lua::LuaShared;
use lua_doc_derive::{LuaAlias, LuaOpts};
use mlua::prelude::*;
use smelt_core::lua::doc::{record_class, Tier};
use smelt_core::lua::lua_type::{LuaClassDecl, LuaClassField, LuaType};
use smelt_core::lua::module::LuaMod;
use std::sync::Arc;

/// Where a virtual-text chunk is rendered relative to the line.
#[derive(Clone, Copy, Debug, LuaAlias)]
#[lua(name = "smelt.buf.VirtTextPos")]
pub enum LuaVirtTextPos {
    /// Painted on top of existing text at `(row, col)`.
    Overlay,
    /// Right-aligned at the end of the screen line.
    RightAlign,
    /// Appended after the last column (default).
    Eol,
}

impl From<LuaVirtTextPos> for smelt_core::buffer::VirtTextPos {
    fn from(p: LuaVirtTextPos) -> Self {
        use smelt_core::buffer::VirtTextPos;
        match p {
            LuaVirtTextPos::Overlay => VirtTextPos::Overlay,
            LuaVirtTextPos::RightAlign => VirtTextPos::RightAlign,
            LuaVirtTextPos::Eol => VirtTextPos::Eol,
        }
    }
}

/// Options accepted by `buf:mark(ns, row, col, opts)`. Mirrors a useful
/// subset of `nvim_buf_set_extmark`'s keyset; pick highlight or
/// virt-text fields, not both.
#[derive(Default, Debug, LuaOpts)]
#[lua(name = "smelt.buf.MarkOpts")]
pub struct LuaMarkOpts {
    /// Retarget an existing mark by id instead of allocating a new one.
    pub id: Option<u32>,
    /// 1-based end row (inclusive). `nil` keeps the mark single-line.
    pub end_row: Option<u64>,
    /// End byte offset for highlight ranges (exclusive). Same unit as
    /// `col` - bytes into the line, matching `#s` and `string.find`.
    pub end_col: Option<u64>,
    /// Higher-priority marks paint over lower-priority ones.
    #[lua(default)]
    pub priority: u32,
    /// If true, the mark sticks with text inserted to its right.
    pub right_gravity: Option<bool>,
    /// Right-gravity flag for the end-of-range cursor.
    pub end_right_gravity: Option<bool>,

    /// Shared style applied to the highlight or virtual text.
    pub style: Option<LuaStyle>,
    /// Extend the highlight past the last column to fill the EOL.
    pub hl_eol: Option<bool>,
    /// Paint only on the window's cursor row. Decorates the
    /// selected list item without re-rendering on every move.
    pub on_cursor_row: Option<bool>,

    /// Virtual-text chunk to render alongside the line.
    pub virt_text: Option<String>,
    /// Where the virt-text appears relative to the line.
    pub virt_text_pos: Option<LuaVirtTextPos>,

    /// If false, the range is skipped by mouse selection.
    pub selectable: Option<bool>,
    /// Override the yanked string when the user copies this range.
    pub yank_as: Option<String>,
}

/// Options accepted by `smelt.buf.new(opts?)`.
struct LuaBufNewOpts(mlua::Table);

impl LuaType for LuaBufNewOpts {
    fn lua_type() -> String {
        record_class(LuaClassDecl {
            name: "smelt.buf.NewOpts",
            visibility: smelt_core::lua::doc::visibility_for_type("smelt.buf.NewOpts"),
            doc: "Options for `smelt.buf.new(opts?)`. Named buffers survive `/reload`; anonymous buffers retire with their generation.",
            fields: vec![
                LuaClassField {
                    name: "name",
                    ty: "string".into(),
                    optional: true,
                                        doc: "Stable name used to reuse this buffer across `/reload`.",
                },
                LuaClassField {
                    name: "readonly",
                    ty: "boolean".into(),
                    optional: true,
                                        doc: "When true, UI editing operations cannot mutate the buffer.",
                },
                LuaClassField {
                    name: "undo",
                    ty: "integer".into(),
                    optional: true,
                                        doc: "Most undo steps kept for edits made in the buffer (defaults to 100; 0 turns undo off).",
                },
                LuaClassField {
                    name: "mode",
                    ty: "\"plain\"|\"ansi\"|\"markdown\"|\"md\"|\"code\"".into(),
                    optional: true,
                                        doc: "Attach a parser-backed renderer to the buffer. `ansi` renders terminal output, turning its ANSI color and style escapes into styles.",
                },
                LuaClassField {
                    name: "lang",
                    ty: "string".into(),
                    optional: true,
                                        doc: "Syntax language token required by `mode = \"code\"`.",
                },
                LuaClassField {
                    name: "diff_base",
                    ty: "string".into(),
                    optional: true,
                                        doc: "When `mode = \"code\"`, render the buffer source as an inline diff against this base text.",
                },
            ],
        });
        "smelt.buf.NewOpts".into()
    }
}

impl FromLua for LuaBufNewOpts {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        Ok(Self(mlua::Table::from_lua(value, lua)?))
    }
}

/// Lua-side handle for a `BufId`. Methods on this userdata are the
/// only public mutators; the constructor `smelt.buf.new(opts?)` returns
/// one of these.
#[derive(Clone, Copy, Debug)]
pub struct LuaBuf {
    pub(crate) id: crate::smelt_edit::BufId,
}

impl LuaType for LuaBuf {
    fn lua_type() -> String {
        "smelt.buf.Buf".into()
    }
}

impl FromLua for LuaBuf {
    fn from_lua(value: mlua::Value, _: &Lua) -> LuaResult<Self> {
        match value {
            mlua::Value::UserData(ud) => Ok(*ud.borrow::<LuaBuf>()?),
            other => Err(mlua::Error::FromLuaConversionError {
                from: other.type_name(),
                to: "smelt.buf.Buf".into(),
                message: Some("expected a Buf userdata (built via `smelt.buf.new(...)`)".into()),
            }),
        }
    }
}

impl mlua::UserData for LuaBuf {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, ()| {
            Ok(format!("Buf#{}", this.id.0))
        });
        methods.add_meta_method(mlua::MetaMethod::Eq, |_, this, other: mlua::AnyUserData| {
            Ok(other
                .borrow::<LuaBuf>()
                .is_ok_and(|other| other.id == this.id))
        });

        // ── source() / set_source(text) ────────────────────────────
        methods.add_method("source", |_, this, ()| -> LuaResult<Option<String>> {
            Ok(crate::lua::try_with_ui_host(|host| {
                host.with_ui(|ui| ui.buf(this.id).map(|buf| buf.full_text().into_owned()))
            })
            .flatten())
        });

        methods.add_function(
            "set_source",
            |_, (this_ud, text): (mlua::AnyUserData, String)| -> LuaResult<mlua::AnyUserData> {
                let this = *this_ud.borrow::<LuaBuf>()?;
                if this.id == crate::app::PROMPT_EDIT_BUF {
                    crate::lua::with_conversation_host(|host| host.replace_prompt_text(text))?;
                } else {
                    crate::lua::with_ui_host(|host| {
                        host.with_ui(|ui| {
                            if let Some(buf) = ui.buf_mut(this.id) {
                                buf.set_text(text);
                            }
                        });
                    })?;
                }
                Ok(this_ud)
            },
        );

        // ── lines() / set_lines(lines) ─────────────────────────────
        methods.add_method("lines", |_, this, ()| -> LuaResult<Option<Vec<String>>> {
            Ok(crate::lua::try_with_ui_host(|host| {
                host.with_ui(|ui| {
                    ui.buf(this.id)
                        .map(|buf| buf.lines().iter().map(|line| line.to_string()).collect())
                })
            })
            .flatten())
        });

        methods.add_function(
            "set_lines",
            |lua,
             (this_ud, lines): (mlua::AnyUserData, mlua::Table)|
             -> LuaResult<mlua::AnyUserData> {
                let this = *this_ud.borrow::<LuaBuf>()?;
                match decode_lines(lua, lines)? {
                    Lines::Plain(lines) if this.id == crate::app::PROMPT_EDIT_BUF => {
                        crate::lua::with_conversation_host(|host| {
                            host.replace_prompt_text(lines.join("\n"));
                        })?;
                    }
                    Lines::Plain(lines) => crate::lua::with_ui_host(|host| {
                        host.with_ui(|ui| {
                            if let Some(buf) = ui.buf_mut(this.id) {
                                buf.set_all_lines(lines);
                            }
                        });
                    })?,
                    Lines::Styled(_) if this.id == crate::app::PROMPT_EDIT_BUF => {
                        return Err(LuaError::external(
                            "buf:set_lines: the prompt buffer takes plain string lines",
                        ));
                    }
                    Lines::Styled(lines) => set_styled_lines(this.id, &lines)?,
                }
                Ok(this_ud)
            },
        );

        methods.add_method(
            "append_lines",
            |_, this, (lines, limit): (Vec<String>, Option<usize>)| {
                if this.id == crate::app::PROMPT_EDIT_BUF || limit == Some(0) {
                    return Err(LuaError::external(
                        "append_lines requires a non-prompt buffer and a positive limit",
                    ));
                }
                crate::lua::with_ui_host(|host| {
                    host.with_ui(|ui| {
                        let Some(buf) = ui.buf_mut(this.id) else {
                            return;
                        };
                        let count = buf.line_count();
                        let empty = count == 1 && buf.get_line(0) == Some("");
                        buf.set_lines(if empty { 0 } else { count }, count, lines);
                        if let Some(limit) = limit {
                            let overflow = buf.line_count().saturating_sub(limit);
                            if overflow != 0 {
                                buf.set_lines(0, overflow, Vec::new());
                            }
                        }
                    })
                })
            },
        );

        // ── line(idx) - single line read, 1-based ──────────────────
        methods.add_method("line", |_, this, idx: u64| -> LuaResult<Option<String>> {
            let line0 = match idx.checked_sub(1) {
                Some(n) => n as usize,
                None => return Ok(None),
            };
            Ok(crate::lua::try_with_ui_host(|host| {
                host.with_ui(|ui| {
                    ui.buf(this.id)
                        .and_then(|buf| buf.get_line(line0).map(|line| line.to_string()))
                })
            })
            .flatten())
        });

        // ── readonly() / set_readonly(flag) ────────────────────────
        methods.add_method("readonly", |_, this, ()| -> LuaResult<bool> {
            Ok(crate::lua::try_with_ui_host(|host| {
                host.with_ui(|ui| ui.buf(this.id).map(|buf| buf.readonly))
            })
            .flatten()
            .unwrap_or(false))
        });

        methods.add_function(
            "set_readonly",
            |_, (this_ud, readonly): (mlua::AnyUserData, bool)| -> LuaResult<mlua::AnyUserData> {
                let this = *this_ud.borrow::<LuaBuf>()?;
                crate::lua::with_ui_host(|host| {
                    host.with_ui(|ui| {
                        if let Some(buf) = ui.buf_mut(this.id) {
                            buf.readonly = readonly;
                        }
                    });
                })?;
                Ok(this_ud)
            },
        );

        // ── mark(ns, row, col, opts?) → extmark id ─────────────────
        methods.add_method(
            "mark",
            |_,
             this,
             (ns, row, col, opts): (u32, u64, u64, Option<LuaMarkOpts>)|
             -> LuaResult<u64> { set_extmark(this.id, ns, row, col, opts) },
        );

        // ── clear_ns(ns, first?, last?) - chainable ────────────────
        methods.add_function(
            "clear_ns",
            |_,
             (this_ud, ns, first, last): (mlua::AnyUserData, u32, Option<u64>, Option<u64>)|
             -> LuaResult<mlua::AnyUserData> {
                let this = *this_ud.borrow::<LuaBuf>()?;
                let start = first.unwrap_or(1).saturating_sub(1) as usize;
                let end = last.map_or(usize::MAX, |last| last as usize);
                crate::lua::with_ui_host(|host| {
                    host.with_ui(|ui| {
                        if let Some(buf) = ui.buf_mut(this.id) {
                            buf.clear_namespace(smelt_core::buffer::NsId(ns), start, end);
                        }
                    });
                })?;
                Ok(this_ud)
            },
        );
    }
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "buf",
        "Buffer handle constructor. `smelt.buf.new(opts?)` returns a `Buf` userdata. \
`opts.name` opts the buffer into hot-reload survival - repeat calls with the same name \
return the same handle, redeclared by the new opts. Anonymous buffers are freed when the last window showing them closes, \
and on `/reload`. \
UiHost-only - buffers are terminal-screen backing stores that windows render into.",
        Tier::UiHost,
    )?;

    record_class(LuaClassDecl {
        name: "smelt.buf.Buf",
        visibility: smelt_core::lua::doc::visibility_for_type("smelt.buf.Buf"),
        doc: "Buffer handle returned by `smelt.buf.new(opts?)`. Handles to the same buffer compare equal with `==`. Setter methods return the same handle for chaining.",
        fields: smelt_core::class_methods! {
            "source" => fn() -> Option<String>, "Return the buffer's full source, or `nil` if the buffer is gone.",
            "set_source" => fn(text: String) -> LuaBuf, "Replace the buffer's full source and return the handle for chaining. A plain buffer shows the new text right away; a buffer with a mode such as `markdown` renders it on its next layout. On the built-in prompt buffer, this routes through `smelt.prompt.set_text` semantics so cursor, undo, attachments, and completer state stay coherent.",
            "lines" => fn() -> Option<Vec<String>>, "Return the buffer's lines as strings, or `nil` if the buffer is gone.",
            "set_lines" => fn(lines: mlua::Table) -> LuaBuf, "Replace every line and return the handle for chaining. Each line is a string or a `smelt.Span` list (`{ { text, style?, syntax? }, ... }`). The built-in prompt buffer takes string lines only; they are joined with `\\n` and installed through `smelt.prompt.set_text` semantics.",
            "append_lines" => fn(lines: Vec<String>, limit: Option<usize>) -> (), "Append plain rows without reading the buffer back into Lua. A single empty row is treated as empty. With a positive limit, retain only the last `limit` rows. Not available on the prompt.",
            "line" => fn(idx: u64) -> Option<String>, "Read a single line by 1-based index. `nil` if out of range or the buffer is gone.",
            "readonly" => fn() -> bool, "Whether UI editing operations are blocked on this buffer.",
            "set_readonly" => fn(readonly: bool) -> LuaBuf, "Set the readonly flag and return the handle for chaining.",
            "mark" => fn(ns: u32, row: u64, col: u64, opts: Option<LuaMarkOpts>) -> u64, "Place a highlight or virt-text extmark at `(row, col)`. Row is 1-based; `col` and `opts.end_col` are byte offsets into the line, the same unit as `#s`, `string.find`, and `string.sub`. Off-boundary bytes snap to the nearest UTF-8 char boundary; out-of-range bytes clamp to the line end. Returns the new extmark id. Allocate `ns` via `smelt.ns(name)`.",
            "clear_ns" => fn(ns: u32, first: Option<u64>, last: Option<u64>) -> LuaBuf, "Drop every extmark owned by `ns` on 1-based rows `first` to `last`, inclusive. `first` defaults to 1 and `last` to the end of the buffer. Returns the handle for chaining.",
        },
    });

    // ── smelt.buf.new(opts?) ───────────────────────────────────────
    {
        let s = shared.clone();
        m.declaration_fn(
            "new",
            "Create a buffer and return a `Buf` userdata. `opts.name` opts the buffer into hot-reload survival: while a buffer of that name exists, the call returns it, declared by these options alone (left-out options back at their defaults), and keeps its text. A Lua reload retires every buffer the new config does not declare again; an unnamed buffer is never redeclared, so each generation builds its own.",
            &["opts"],
            move |_, opts: Option<LuaBufNewOpts>| -> LuaResult<LuaBuf> {
                let id = create_or_open(&s, opts.as_ref().map(|opts| &opts.0))?;
                Ok(LuaBuf { id })
            },
        )?;
    }

    Ok(())
}

/// Implementation of `smelt.buf.new(opts?)`. If `opts.name` resolves to an
/// existing buffer, returns its id redeclared by `opts` (the hot-reload
/// survival path); otherwise allocates a fresh one.
pub(super) fn create_or_open(
    shared: &Arc<LuaShared>,
    opts: Option<&mlua::Table>,
) -> LuaResult<crate::smelt_edit::BufId> {
    let format = match opts {
        Some(t) => match t.get::<Option<String>>("mode")? {
            Some(mode) => Some(
                crate::format::BufFormat::from_lua_spec(&mode, t)
                    .map_err(|e| LuaError::RuntimeError(format!("buf: {e}")))?,
            ),
            None => None,
        },
        None => None,
    };
    let readonly: bool = opts
        .and_then(|t| t.get::<bool>("readonly").ok())
        .unwrap_or(false);
    let undo_limit = opts
        .and_then(|t| t.get::<Option<u64>>("undo").ok())
        .flatten()
        .map_or(crate::smelt_edit::UndoHistory::DEFAULT_LIMIT, |n| {
            n as usize
        });
    let declare = move |buffer: &mut crate::smelt_edit::Buffer| {
        buffer.readonly = readonly;
        match &format {
            Some(format) => buffer.set_parser(format.clone().into_parser()),
            None => buffer.clear_parser(),
        }
        if buffer.history.limit() != undo_limit {
            buffer.history = crate::smelt_edit::UndoHistory::new(undo_limit);
        }
    };
    let name: Option<String> = opts
        .and_then(|t| t.get::<Option<String>>("name").ok())
        .flatten();

    let name = smelt_core::lua::reg::RegistrationScope::name(name);

    // Optional access lets bootstrap chunks call `smelt.buf.new` before the
    // frontend host is in scope. The buffer is created on the launch reload.
    let (buffer_id, clash) = crate::lua::try_with_ui_host(|host| {
        host.with_ui(|ui| {
            // A named buffer that already exists takes the new declaration.
            if let Some(ref name) = name {
                if let Some((buffer_id, buffer)) = ui.reopen_named_buf(name) {
                    declare(buffer);
                    return (buffer_id, None);
                }
            }
            let id = shared
                .session
                .next_buf_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            match ui.buf_create_with_id(
                crate::smelt_edit::BufId(id),
                crate::smelt_edit::BufCreateOpts::default(),
            ) {
                Ok(buffer_id) => {
                    if let Some(buffer) = ui.buf_mut(buffer_id) {
                        declare(buffer);
                    }
                    if let Some(ref name) = name {
                        ui.name_buf(name.clone(), buffer_id);
                    }
                    smelt_core::lua::reg::RegistrationScope::resource(
                        "buffer",
                        buffer_id.0,
                        move || {
                            crate::lua::try_with_ui_host(|host| {
                                host.with_ui(|ui| ui.buf_destroy(buffer_id).is_some())
                            })
                            .unwrap_or(false)
                        },
                    );
                    (buffer_id, None)
                }
                Err(clash) => (crate::smelt_edit::BufId(0), Some(clash)),
            }
        })
    })
    .unwrap_or((crate::smelt_edit::BufId(0), None));
    if let Some(clash) = clash {
        crate::lua::with_runtime_host(|host| {
            host.notify_error(format!("buf: id {} already in use", clash.0));
        })?;
    }

    Ok(buffer_id)
}

/// One styled span of a `buf:set_lines` line.
struct Span {
    text: String,
    style: smelt_core::style::Style,
    syntax: Option<String>,
}

/// The lines of a `buf:set_lines` call: all strings, or with styled spans.
enum Lines {
    Plain(Vec<String>),
    Styled(Vec<Vec<Span>>),
}

/// Decode `buf:set_lines` lines. A string line is one unstyled span.
fn decode_lines(lua: &Lua, lines: mlua::Table) -> LuaResult<Lines> {
    let values = lines
        .sequence_values::<mlua::Value>()
        .collect::<LuaResult<Vec<_>>>()?;
    if values.iter().all(mlua::Value::is_string) {
        return values
            .into_iter()
            .map(|value| String::from_lua(value, lua))
            .collect::<LuaResult<_>>()
            .map(Lines::Plain);
    }
    let mut decoded = Vec::with_capacity(values.len());
    for value in values {
        let spans = match value {
            mlua::Value::String(text) => vec![Span {
                text: text.to_str()?.to_string(),
                style: Default::default(),
                syntax: None,
            }],
            mlua::Value::Table(line) => line
                .sequence_values::<mlua::Table>()
                .map(|span| decode_span(span?))
                .collect::<LuaResult<_>>()?,
            other => {
                return Err(LuaError::external(format!(
                    "buf:set_lines: expected each line to be a string or a span list, got {}",
                    other.type_name()
                )));
            }
        };
        decoded.push(spans);
    }
    Ok(Lines::Styled(decoded))
}

fn decode_span(span: mlua::Table) -> LuaResult<Span> {
    let mut span = smelt_core::lua::options::LuaOptions::new(span, "buf.span");
    let decoded = Span {
        text: span.string("text")?.unwrap_or_default(),
        style: span
            .get::<Option<LuaStyle>>("style")?
            .as_ref()
            .map(LuaStyle::resolve)
            .unwrap_or_default(),
        syntax: span.string("syntax")?,
    };
    span.finish()?;
    Ok(decoded)
}

/// Replace buffer `id` with styled `lines`.
fn set_styled_lines(id: crate::smelt_edit::BufId, lines: &[Vec<Span>]) -> LuaResult<()> {
    use smelt_transcript::content::builder::LineBuilder;
    use smelt_transcript::content::highlight::print_inline_syntax;
    crate::lua::with_ui_host(|host| {
        host.with_ui(|ui| {
            let theme_snap = ui.theme().clone();
            let Some(buf) = ui.buf_mut(id) else {
                return;
            };
            // Windows wrap logical lines at paint time, independently of terminal size.
            let mut sink = LineBuilder::replacing(buf, &theme_snap, 0).logical_rows();
            for spans in lines {
                for span in spans {
                    sink.push(None, span.style);
                    if let Some(lang) = &span.syntax {
                        print_inline_syntax(&mut sink, lang, &span.text, 0..span.text.len());
                    } else {
                        sink.print(&span.text);
                    }
                    sink.pop_style();
                }
                sink.newline();
            }
            sink.finish();
        })
    })
}

/// `buf:mark(ns, row, col, opts?) → extmark id`. Row is 1-based;
/// `col`/`end_col` are byte offsets into the line.
fn set_extmark(
    id: crate::smelt_edit::BufId,
    ns: u32,
    row: u64,
    col: u64,
    opts: Option<LuaMarkOpts>,
) -> LuaResult<u64> {
    use smelt_core::buffer::{ExtmarkId, ExtmarkOpts, NsId};

    let Some(row0) = row.checked_sub(1) else {
        return Ok(0);
    };
    let row0 = row0 as usize;
    let byte_col = col as usize;

    let opts = opts.unwrap_or_default();

    let end_row: Option<usize> = opts
        .end_row
        .and_then(|n| n.checked_sub(1).map(|x| x as usize));
    let end_byte_col: Option<usize> = opts.end_col.map(|n| n as usize);
    let mark_id: Option<ExtmarkId> = opts.id.map(ExtmarkId);

    // Underlying extmarks store display-cell columns. Convert byte
    // offsets → cells using the current line content. Snaps off-boundary
    // bytes and clamps overshoot to the end of the line.
    let (col0, end_col) = crate::lua::with_ui_host(|host| {
        host.with_ui(|ui| {
            let line = ui
                .buf(id)
                .and_then(|b| b.get_line(row0).map(String::from))
                .unwrap_or_default();
            let s = smelt_buffer::text::byte_to_cell(&line, byte_col);
            let e = end_byte_col.map(|b| smelt_buffer::text::byte_to_cell(&line, b));
            (s, e)
        })
    })?;

    let mut payload_opts = if let Some(text) = opts.virt_text.clone() {
        let hl = opts
            .style
            .as_ref()
            .and_then(|style| smelt_core::theme::name_of(style.group()));
        let mut o = ExtmarkOpts::virt_text(text, hl);
        if let Some(pos) = opts.virt_text_pos {
            o = o.with_virt_pos(pos.into());
        }
        o
    } else {
        let style = opts
            .style
            .as_ref()
            .map(LuaStyle::resolve)
            .unwrap_or_default();
        let meta = smelt_core::buffer::SpanMeta {
            selectable: opts.selectable.unwrap_or(true),
            copy_as: opts.yank_as.clone(),
            ..Default::default()
        };
        let mut o = ExtmarkOpts::highlight(end_col.unwrap_or(col0), style, meta);
        if opts.hl_eol == Some(true) {
            o = o.with_hl_eol(true);
        }
        if opts.on_cursor_row == Some(true) {
            o = o.with_on_cursor_row(true);
        }
        o
    };

    payload_opts.end_row = end_row;
    if !matches!(
        payload_opts.payload,
        smelt_core::buffer::ExtmarkPayload::Highlight { .. }
    ) {
        payload_opts.end_col = end_col;
    }
    payload_opts.priority = opts.priority;
    payload_opts.right_gravity = opts.right_gravity.unwrap_or(true);
    payload_opts.end_right_gravity = opts.end_right_gravity.unwrap_or(false);
    payload_opts.id = mark_id;

    crate::lua::with_ui_host(|host| {
        host.with_ui(|ui| {
            ui.buf_mut(id)
                .map(|buf| buf.set_extmark(NsId(ns), row0, col0, payload_opts))
        })
    })?
    .map_or(Ok(0), |eid: ExtmarkId| Ok(eid.0 as u64))
}
