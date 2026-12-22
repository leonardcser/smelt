//! The original bytes and revision belong to the human editor, never to the
//! agent's file observation cache. Only the buffer owns the working text.
use super::{buf::LuaBuf, win::LuaWin};
use crate::lua::{with_ui_host, LuaShared};
use mlua::prelude::*;
use smelt_core::lua::{doc::Tier, lua_type::LuaType, module::LuaMod};
use smelt_tools::workspace::{EntryKind, Workspace, WriteCondition};
use std::{borrow::Cow, path::PathBuf, sync::Arc};

const MAX_EDIT_BYTES: usize = 2 << 20;

struct File {
    workspace: Arc<dyn Workspace>,
    path: PathBuf,
    saved: String,
    crlf: bool,
    bom: bool,
    revision: Option<u64>,
}

impl File {
    fn load(workspace: Arc<dyn Workspace>, path: PathBuf, create: bool) -> Result<Self, String> {
        let mut file = Self {
            workspace,
            path,
            saved: String::new(),
            crlf: false,
            bom: false,
            revision: None,
        };
        match file.workspace.metadata(&file.path) {
            Err(err) if create && err.kind() == std::io::ErrorKind::NotFound => return Ok(file),
            Err(err) => return Err(err.to_string()),
            Ok(meta) if meta.kind != EntryKind::File => return Err("not a regular file".into()),
            Ok(_) => (),
        }
        let read = file
            .workspace
            .read(&file.path, Some(MAX_EDIT_BYTES + 1))
            .map_err(|e| e.to_string())?;
        if read.bytes.len() > MAX_EDIT_BYTES || read.bytes.len() as u64 != read.len {
            return Err("file exceeds the 2 MiB editing limit or changed while loading".into());
        }
        let text = String::from_utf8(read.bytes).map_err(|_| "not UTF-8 text")?;
        if text.contains('\0') {
            return Err("binary file".into());
        }
        file.bom = text.starts_with('\u{feff}');
        file.crlf = text.contains("\r\n");
        if file.crlf && text.split("\r\n").any(|part| part.contains('\n')) {
            return Err("mixed line endings: use the external editor".into());
        }
        file.saved = if file.crlf || file.bom {
            text.strip_prefix('\u{feff}')
                .unwrap_or(&text)
                .replace("\r\n", "\n")
        } else {
            text
        };
        if file.saved.contains('\r') {
            return Err("unsupported line endings".into());
        }
        file.revision = Some(read.revision);
        Ok(file)
    }

    fn current(&self) -> bool {
        match self.workspace.metadata(&self.path) {
            Ok(meta) => self.revision == Some(meta.revision),
            Err(err) => self.revision.is_none() && err.kind() == std::io::ErrorKind::NotFound,
        }
    }

    fn save(&mut self, source: &str) -> Result<(), String> {
        let mut bytes = if self.crlf {
            Cow::Owned(source.replace('\n', "\r\n"))
        } else {
            Cow::Borrowed(source)
        };
        if self.bom {
            smelt_buffer::text::insert(bytes.to_mut(), 0, '\u{feff}');
        }
        if bytes.len() > MAX_EDIT_BYTES || source.contains(['\0', '\r']) {
            return Err("cannot save as UTF-8 text within the 2 MiB editing limit".into());
        }
        let condition = self
            .revision
            .map_or(WriteCondition::Create, WriteCondition::Unchanged);
        let revision = self
            .workspace
            .write(&self.path, bytes.as_bytes(), condition)
            .map_err(|err| err.to_string())?;
        self.revision = Some(revision);
        source.clone_into(&mut self.saved);
        Ok(())
    }
}

impl LuaType for File {
    fn lua_type() -> String {
        "userdata".into()
    }
}

impl mlua::UserData for File {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("install", |_, file, buf: LuaBuf| {
            with_ui_host(|host| {
                host.with_ui(|ui| {
                    let buffer = ui
                        .buf_mut(buf.id)
                        .ok_or_else(|| LuaError::runtime("buffer closed"))?;
                    buffer.set_text(file.saved.clone());
                    Ok::<_, LuaError>(())
                })
            })?
        });
        methods.add_method("current", |_, file, ()| Ok(file.current()));
        methods.add_method("dirty", |_, file, buf: LuaBuf| {
            with_ui_host(|host| {
                host.with_ui(|ui| ui.buf(buf.id).is_some_and(|b| b.source() != file.saved))
            })
        });
        methods.add_method_mut("save", |_, file, buf: LuaBuf| {
            with_ui_host(|host| {
                host.with_ui(|ui| {
                    let buffer = ui
                        .buf(buf.id)
                        .ok_or_else(|| LuaError::runtime("buffer closed"))?;
                    Ok::<_, LuaError>(file.save(buffer.source()).err())
                })
            })?
        });
    }
}

pub(super) fn register(lua: &Lua, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let api = LuaMod::internal(lua, "editor", "File buffer operations.", Tier::UiHost)?;
    api.private_live_only_fn(
        "save_prompt",
        &["original", "text"],
        |_, (original, text): (String, String)| {
            crate::lua::with_conversation_host(|host| host.save_prompt_draft(&original, &text))
        },
    )?;
    let wake = shared.core.waker().as_wake();
    let shared = Arc::clone(&shared.core);
    let files = Arc::clone(&shared);
    // Never yields, so keys typed after `/open` reach the file.
    api.private_live_only_fn("is_file", &["path"], move |_, path: String| {
        Ok(files
            .workspace()
            .metadata(&files.resolve_project_path(path))
            .is_ok_and(|meta| meta.kind == EntryKind::File))
    })?;
    api.private_live_only_fn(
        "load",
        &["path", "create"],
        move |_, (path, create): (String, bool)| {
            Ok(
                match File::load(
                    shared.workspace(),
                    shared.resolve_project_path(path),
                    create,
                ) {
                    Ok(file) => (Some(file), None),
                    Err(err) => (None, Some(err)),
                },
            )
        },
    )?;
    api.private_live_only_fn(
        "locate",
        &["win", "row", "text", "column"],
        |_, (win, row, text, column): (LuaWin, u64, String, usize)| {
            with_ui_host(|host| {
                host.with_ui(|ui| {
                    let Some(id) = ui.win(win.id).map(|w| w.buf) else {
                        return;
                    };
                    let (Some(w), Some(buf)) = ui.win_and_buf_mut(win.id, id) else {
                        return;
                    };
                    let mut byte_col =
                        smelt_buffer::text::byte_of_char(&text, column.saturating_sub(1));
                    if w.row_source().is_some() {
                        byte_col =
                            smelt_buffer::text::DisplayOffsets::default().display(&text, byte_col);
                    }
                    let pos = crate::smelt_edit::DocPosition {
                        row: row.saturating_sub(1),
                        byte_col,
                    };
                    w.jump_to_position(buf, pos, w.viewport.map_or(0, |v| v.rect.height));
                })
            })
        },
    )?;
    api.private_live_only_fn(
        "column",
        &["win", "source"],
        |_, (win, source): (LuaWin, Option<String>)| {
            with_ui_host(|host| {
                host.with_ui(|ui| {
                    let w = ui.win(win.id)?;
                    let buf = ui.buf(w.buf)?;
                    if let Some(source) = source {
                        let col = w.viewer_doc_cursor(buf)?.byte_col;
                        let mut offsets = smelt_buffer::text::DisplayOffsets::default();
                        return Some(
                            source
                                .char_indices()
                                .take_while(|(i, _)| offsets.display(&source, *i) < col)
                                .count()
                                + 1,
                        );
                    }
                    let (row, col) = buf.display_byte_pos(w.cpos());
                    Some(smelt_buffer::text::char_pos(buf.get_line(row)?, col) + 1)
                })
            })
        },
    )?;
    api.private_live_only_fn(
        "syntax",
        &["win", "path"],
        move |_, (win, path): (LuaWin, String)| {
            with_ui_host(|host| {
                host.with_ui(|ui| {
                    if let Some(w) = ui.win_mut(win.id) {
                        w.syntax =
                            smelt_transcript::file_preview::editable_syntax(&path, wake.clone());
                    }
                })
            })
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_tools::workspace::LocalWorkspace;

    #[test]
    fn editable_files_require_lossless_complete_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let workspace = Arc::new(LocalWorkspace::new());
        for content in [
            vec![0xff],
            b"a\0b".to_vec(),
            b"a\r\nb\n".to_vec(),
            vec![b'x'; MAX_EDIT_BYTES + 1],
        ] {
            std::fs::write(&path, &content).unwrap();
            assert!(File::load(workspace.clone(), path.clone(), true).is_err());
        }
        let mut file = File::load(workspace, dir.path().join("new"), true).unwrap();
        std::fs::write(&file.path, "created externally").unwrap();
        assert!(file.save("mine").is_err());
        assert_eq!(
            std::fs::read_to_string(&file.path).unwrap(),
            "created externally"
        );
    }
}
