//! Native row-source handles shared by Lua data providers and UI windows.

use crate::lua::doc::{record_class, Tier};
use crate::lua::lua_type::{LuaClassDecl, LuaClassField, LuaType};
use crate::lua::module::LuaMod;
use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use smelt_buffer::document::{RowSource, RowView, TextDocument};
use smelt_transcript::file_preview::{FilePreview, Marks, OpenError, RecentFiles};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct LuaDocument(pub Arc<dyn RowSource>);

impl LuaType for LuaDocument {
    fn lua_type() -> String {
        "smelt.document.Document".into()
    }
}

impl FromLua for LuaDocument {
    fn from_lua(value: LuaValue, _: &Lua) -> LuaResult<Self> {
        match value {
            LuaValue::UserData(value) => Ok(value.borrow::<Self>()?.clone()),
            _ => Err(LuaError::external("expected a smelt.document.Document")),
        }
    }
}

impl mlua::UserData for LuaDocument {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("row_count", |_, this, ()| Ok(this.0.snapshot().total_rows));
        methods.add_method("warm", |_, this, opts: WarmOpts| {
            let top = opts.top.unwrap_or(1).max(1) - 1;
            let view = RowView::new(Arc::clone(&this.0));
            view.warm(top..top.saturating_add(opts.height));
            Ok(LuaWarm(Mutex::new(Some(view))))
        });
    }
}

/// Highlighting demand on a document that no window shows yet.
struct LuaWarm(Mutex<Option<RowView>>);

impl LuaType for LuaWarm {
    fn lua_type() -> String {
        "smelt.document.Warm".into()
    }
}

impl mlua::UserData for LuaWarm {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("release", |_, this, ()| {
            this.0.lock().unwrap().take();
            Ok(())
        });
    }
}

/// Options of `smelt.document.Document:warm`.
#[derive(LuaOpts)]
#[lua(name = "smelt.document.WarmOpts")]
struct WarmOpts {
    /// First 1-based row. Defaults to 1.
    top: Option<u64>,
    /// Rows to highlight.
    height: u64,
}

/// Options of `smelt.document.File:mark`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.document.MarkOpts")]
struct MarkOpts {
    /// Highlight lines that match, by the rules of `smelt.files.grep`.
    query: Option<String>,
    /// Read `query` as a regular expression. Defaults to false.
    regex: Option<bool>,
    /// 1-based line that gets the cursor-line background.
    line: Option<u32>,
}

/// Options of `smelt.document.file`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.document.FileOpts")]
struct FileOpts {
    /// Read at most this many bytes; a longer file ends with a `[preview truncated]` row. Defaults to 16 MiB.
    max_bytes: Option<usize>,
    /// The file is one of many shown briefly, as in a picker: only rows near the screen are highlighted, and recent files open again without a new parse. Defaults to false.
    browse: Option<bool>,
}

/// A file preview whose marks can move without parsing the file again.
struct LuaFile(Arc<FilePreview>);

impl LuaType for LuaFile {
    fn lua_type() -> String {
        "smelt.document.File".into()
    }
}

impl mlua::UserData for LuaFile {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("document", |_, this, ()| {
            Ok(LuaDocument(this.0.clone() as Arc<dyn RowSource>))
        });
        methods.add_method("lines", |_, this, (first, last): (usize, usize)| {
            Ok(this
                .0
                .lines(first.saturating_sub(1)..last)
                .map(str::to_owned)
                .collect::<Vec<_>>())
        });
        methods.add_method("mark", |_, this, opts: Option<MarkOpts>| {
            let opts = opts.unwrap_or_default();
            let pattern = match opts.query {
                Some(query) if !query.is_empty() => {
                    smelt_transcript::code_search::Pattern::new(&query, opts.regex.unwrap_or(false))
                        .ok()
                }
                _ => None,
            };
            let focus = opts.line.filter(|&n| n > 0);
            this.0.set_marks(Marks { pattern, focus });
            Ok(())
        });
    }
}

/// `{ value }` or `{ err }`, as `bootstrap/document.lua` reads it.
fn file_result(
    lua: &Lua,
    file: Result<FilePreview, String>,
    wake: smelt_transcript::Wake,
) -> LuaResult<mlua::Table> {
    let result = lua.create_table()?;
    match file {
        Ok(file) => {
            file.set_wake(wake);
            result.set("value", LuaFile(Arc::new(file)))?;
        }
        Err(err) => result.set("err", err)?,
    }
    Ok(result)
}

pub(super) fn register(
    lua: &Lua,
    smelt: &mlua::Table,
    shared: &Arc<crate::lua::LuaShared>,
) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "document",
        "Indexed read-only documents shared by native data providers and Lua-created windows.",
        Tier::Host,
    )?;
    record_class(LuaClassDecl {
        name: "smelt.document.Document",
        visibility: crate::lua::doc::visibility_for_type("smelt.document.Document"),
        doc: "Native random-access row source. Attach with `win:document(source)`; each window owns its viewport, scratch storage and highlighting subscription. Sharing a document shares its row projection, including folds; use `diff:view()` for independent diff folds. Only requested rows are materialized. Copy/search access does not request background highlighting.",
        fields: vec![
            LuaClassField { name: "row_count", ty: "fun(self: smelt.document.Document): integer".into(), optional: false, doc: "Current visible row count, including fold markers." },
            LuaClassField { name: "warm", ty: "fun(self: smelt.document.Document, opts: smelt.document.WarmOpts): smelt.document.Warm".into(), optional: false, doc: "Highlight rows in the background, as a window showing them would, so a window that shows them later paints them coloured at once. Lasts until the returned handle is released or collected." },
        ],
    });
    record_class(LuaClassDecl {
        name: "smelt.document.Warm",
        visibility: crate::lua::doc::visibility_for_type("smelt.document.Warm"),
        doc: "Background highlighting demand from `document:warm`. Highlighting already done stays cached after release.",
        fields: vec![LuaClassField { name: "release", ty: "fun(self: smelt.document.Warm)".into(), optional: false, doc: "Stop asking for the rows." }],
    });
    record_class(LuaClassDecl {
        name: "smelt.document.File",
        visibility: crate::lua::doc::visibility_for_type("smelt.document.File"),
        doc: "A file read for previewing by `smelt.document.file`. Its document keeps parsed syntax while its marks change.",
        fields: vec![
            LuaClassField { name: "document", ty: "fun(self: smelt.document.File): smelt.document.Document".into(), optional: false, doc: "Row source for `win:document`: numbered source lines. Native storage is shared, not copied." },
            LuaClassField { name: "lines", ty: "fun(self: smelt.document.File, first: integer, last: integer): string[]".into(), optional: false, doc: "Preview text for inclusive 1-based rows, before tab expansion and without the truncation notice. Not a lossless file read." },
            LuaClassField { name: "mark", ty: "fun(self: smelt.document.File, opts?: smelt.document.MarkOpts)".into(), optional: false, doc: "Replace the marks. No options clears them." },
        ],
    });
    m.fn_("text", "Index plain text once without creating a Lua table or buffer line per row. Attach the result with `win:document(source)` for viewport-only rendering and Vim navigation.", &["text"],
        |_, text: String| -> LuaResult<LuaDocument> { Ok(LuaDocument(Arc::new(TextDocument::new(text)))) })?;
    const DEFAULT_LIMIT: usize = 16 << 20;
    let recent = Arc::new(RecentFiles::default());
    let open = move |path: &std::path::Path, opts: FileOpts| {
        let limit = opts.max_bytes.filter(|&n| n > 0).unwrap_or(DEFAULT_LIMIT);
        let browse = opts.browse.unwrap_or(false);
        recent.open(path, limit, browse).map_err(|err| match err {
            OpenError::Binary => "binary".to_owned(),
            OpenError::NotFile => "not a file".to_owned(),
            OpenError::Io(err) => err,
        })
    };
    let context = Arc::clone(shared);
    let open_inline = open.clone();
    m.private_fn(
        "__file",
        &["path", "opts"],
        move |lua, (path, opts): (String, Option<FileOpts>)| {
            let path = context.resolve_project_path(path);
            let file = open_inline(&path, opts.unwrap_or_default());
            file_result(lua, file, context.waker().as_wake())
        },
    )?;
    let context = Arc::clone(shared);
    m.private_fn(
        "__start_file",
        &["task_id", "path", "opts"],
        move |_, (id, path, opts): (u64, String, Option<FileOpts>)| {
            let path = context.resolve_project_path(path);
            let wake = context.waker().as_wake();
            let open = open.clone();
            let cancel = crate::lua::current_task_cancel();
            context.resume_sink().spawn_blocking_with(id, move || {
                let file = if cancel.is_some_and(|token| token.is_cancelled()) {
                    Err("cancelled".to_owned())
                } else {
                    open(&path, opts.unwrap_or_default())
                };
                move |lua: &Lua| file_result(lua, file, wake)?.into_lua(lua)
            });
            Ok(())
        },
    )?;
    Ok(())
}
