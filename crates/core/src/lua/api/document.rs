//! Native row-source handles shared by Lua data providers and UI windows.

use crate::lua::doc::{record_class, Tier};
use crate::lua::lua_type::{LuaClassDecl, LuaClassField, LuaType};
use crate::lua::module::LuaMod;
use mlua::prelude::*;
use smelt_buffer::document::{DocumentViewport, RowSource, RowView, TextDocument};
use smelt_transcript::file_preview::{FilePreview, Marks, OpenError};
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
        methods.add_method("warm", |_, this, opts: mlua::Table| {
            let top = opts.get::<Option<u64>>("top")?.unwrap_or(1).max(1) - 1;
            let height: u64 = opts.get("height")?;
            let view = RowView::new(Arc::clone(&this.0));
            view.prepare(&DocumentViewport {
                rows: top..top.saturating_add(height),
                width: 0,
                cursor: Some(top),
            });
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
        methods.add_method("mark", |_, this, opts: Option<mlua::Table>| {
            use super::files::field;
            let pattern = match field::<String>(&opts, "query")? {
                Some(query) if !query.is_empty() => smelt_transcript::code_search::Pattern::new(
                    &query,
                    field::<bool>(&opts, "regex")?.unwrap_or(false),
                )
                .ok(),
                _ => None,
            };
            let focus = field::<u32>(&opts, "line")?.filter(|&n| n > 0);
            this.0.set_marks(Marks { pattern, focus });
            Ok(())
        });
    }
}

pub(super) fn register(
    lua: &Lua,
    smelt: &mlua::Table,
    shared: &Arc<crate::lua::LuaShared>,
) -> LuaResult<()> {
    let m = LuaMod::advanced(
        lua,
        smelt,
        "document",
        "Indexed read-only documents shared by native data providers and Lua-created windows.",
        Tier::Host,
    )?;
    record_class(LuaClassDecl {
        name: "smelt.document.Document",
        classification: crate::lua::doc::classification_for_type("smelt.document.Document"),
        doc: "Native random-access row source. Attach with `win:document(source)`; each window owns its viewport, scratch storage and highlighting subscription. Sharing a document shares its row projection, including folds; use `diff:view()` for independent diff folds. Only requested rows are materialized. Copy/search access does not request background highlighting.",
        fields: vec![
            LuaClassField { name: "row_count", ty: "fun(self: smelt.document.Document): integer".into(), optional: false, doc: "Current visible row count, including fold markers." },
            LuaClassField { name: "warm", ty: "fun(self: smelt.document.Document, opts: { top?: integer, height: integer }): smelt.document.Warm".into(), optional: false, doc: "Highlight `height` rows from the 1-based row `top` (default 1) in the background, as a window showing them would, so a window that shows them later paints them coloured at once. Lasts until the returned handle is released or collected." },
        ],
    });
    record_class(LuaClassDecl {
        name: "smelt.document.Warm",
        classification: crate::lua::doc::classification_for_type("smelt.document.Warm"),
        doc: "Background highlighting demand from `document:warm`. Highlighting already done stays cached after release.",
        fields: vec![LuaClassField { name: "release", ty: "fun(self: smelt.document.Warm)".into(), optional: false, doc: "Stop asking for the rows." }],
    });
    record_class(LuaClassDecl {
        name: "smelt.document.File",
        classification: crate::lua::doc::classification_for_type("smelt.document.File"),
        doc: "A file read for previewing by `smelt.document.file`. Its document keeps parsed syntax while its marks change.",
        fields: vec![
            LuaClassField { name: "document", ty: "fun(self: smelt.document.File): smelt.document.Document".into(), optional: false, doc: "Row source for `win:document`: numbered source lines. Native storage is shared, not copied." },
            LuaClassField { name: "mark", ty: "fun(self: smelt.document.File, opts?: { query?: string, regex?: boolean, line?: integer })".into(), optional: false, doc: "Replace the marks: lines matching `query` (same rules as `smelt.files.grep`) are highlighted, and the 1-based `line` gets the cursor-line background. No options clears them." },
        ],
    });
    m.fn_("text", "Index plain text once without creating a Lua table or buffer line per row. Attach the result with `win:document(source)` for viewport-only rendering and Vim navigation.", &["text"],
        |_, text: String| -> LuaResult<LuaDocument> { Ok(LuaDocument(Arc::new(TextDocument::new(text)))) })?;
    let file_shared = Arc::clone(shared);
    m.fn_("file", "Read a file for previewing, up to `opts.max_bytes` (default 16 MiB; longer files end with a `[preview truncated]` row). Returns a file handle, or `(nil, err)` where `err` is `\"binary\"` for binary files and `\"not a file\"` for directories and other special files. Only rows a window shows are built; their syntax colours are parsed on a background thread from a nearby point, so a deep line costs the same as the first.", &["path", "opts"],
        move |_, (path, opts): (String, Option<mlua::Table>)| -> LuaResult<(Option<LuaFile>, Option<String>)> {
            let max_bytes = super::files::field::<usize>(&opts, "max_bytes")?.filter(|&n| n > 0).unwrap_or(16 << 20);
            let path = file_shared.resolve_project_path(std::path::PathBuf::from(path));
            match FilePreview::open(&path, max_bytes) {
                Ok(preview) => {
                    preview.set_wake(file_shared.waker().as_wake());
                    Ok((Some(LuaFile(Arc::new(preview))), None))
                }
                Err(OpenError::Binary) => Ok((None, Some("binary".into()))),
                Err(OpenError::NotFile) => Ok((None, Some("not a file".into()))),
                Err(OpenError::Io(err)) => Ok((None, Some(err))),
            }
        })?;
    Ok(())
}
