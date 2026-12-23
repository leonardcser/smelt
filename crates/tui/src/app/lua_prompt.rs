//! The prompt as Lua sees it: without its attachment markers. Offsets are into
//! that text, and an offset where markers sit names the place after them.

use super::TuiApp;
use smelt_buffer::attachment;

/// The prompt text Lua last read, and the edit it is from.
struct PromptText {
    edit: (crate::smelt_edit::BufId, u64),
    text: mlua::RegistryKey,
}

impl TuiApp {
    /// The prompt text without attachment markers, as a Lua string. It is
    /// made once per edit, so every caller until the next edit shares it.
    pub(crate) fn prompt_text(&self, lua: &mlua::Lua) -> mlua::Result<mlua::LuaString> {
        let buf = self.prompt_buf();
        let edit = (buf.id(), buf.source_tick());
        if let Some(cached) = lua.app_data_ref::<PromptText>() {
            if cached.edit == edit {
                return lua.registry_value(&cached.text);
            }
        }
        let text = if buf.attachments.is_empty() {
            lua.create_string(buf.source())?
        } else {
            lua.create_string(attachment::visible_text(buf.source()))?
        };
        lua.set_app_data(PromptText {
            edit,
            text: lua.create_registry_value(&text)?,
        });
        Ok(text)
    }

    /// Token prefix plus the character under the cursor, for completion detection.
    /// Offsets in the returned string are relative to its visible byte offset.
    pub(crate) fn prompt_token(&self, lua: &mlua::Lua) -> mlua::Result<(mlua::LuaString, usize)> {
        use smelt_buffer::text;
        let buf = self.prompt_buf();
        let source = buf.source();
        let cursor = self.prompt_win().cpos();
        // Match Lua's %s, which includes vertical tab.
        let start = text::slice(source, 0..cursor)
            .rfind(|c: char| c.is_ascii_whitespace() || c == '\u{b}')
            .map_or(0, |i| i + 1);
        let after = text::slice(source, cursor..source.len())
            .trim_start_matches(attachment::ATTACHMENT_MARKER);
        let end = text::next_char_boundary(source, source.len() - after.len());
        let token = text::slice(source, start..end);
        if buf.attachments.is_empty() {
            return Ok((lua.create_string(token)?, start));
        }
        Ok((
            lua.create_string(attachment::visible_text(token))?,
            attachment::visible_offset(source, start),
        ))
    }

    pub(crate) fn prompt_first_char(&self) -> Option<char> {
        self.prompt_buf()
            .source()
            .chars()
            .find(|&c| c != attachment::ATTACHMENT_MARKER)
    }

    pub(crate) fn prompt_cursor(&self) -> i64 {
        let buf = self.prompt_buf();
        let cursor = self.prompt_win().cpos();
        if buf.attachments.is_empty() {
            cursor as i64
        } else {
            attachment::visible_offset(buf.source(), cursor) as i64
        }
    }

    pub(crate) fn set_prompt_cursor(&mut self, position: i64) -> i64 {
        let context = crate::input::prompt_ctx_mut(&mut self.ui);
        let source = context.buf.source();
        let mut requested = position.max(0) as usize;
        if !context.buf.attachments.is_empty() {
            requested = attachment::source_offset(source, requested, true);
        }
        context
            .win
            .set_cpos(smelt_buffer::text::snap_grapheme(source, requested));
        context.win.clear_selection_anchor();
        context.win.clamp_anchors_to_source(source);
        self.prompt_cursor()
    }

    /// Replace each `[start, end)` of `changes`, ranges of the prompt as it
    /// is now, as one undo step, and put the cursor after the text of the
    /// last. A replacement keeps attachments inside it in order, just
    /// before the inserted text. Errors when ranges overlap.
    pub(crate) fn replace_prompt_ranges(
        &mut self,
        changes: Vec<(i64, i64, String)>,
    ) -> Result<i64, String> {
        if changes.is_empty() {
            return Ok(self.prompt_cursor());
        }
        let context = crate::input::prompt_ctx_mut(&mut self.ui);
        let ranges = changes
            .into_iter()
            .map(|(start, end, text)| (start.max(0) as usize, end.max(0) as usize, text))
            .collect();
        let cursor = context
            .buf
            .text_mut()
            .replace_visible_ranges(context.win.cpos(), ranges)?;
        context.win.set_cpos(cursor);
        context.win.clear_selection_anchor();
        context.win.clamp_anchors_to_source(context.buf.source());
        let _ = self.queue_prompt_text_changed_if_dirty();
        Ok(self.prompt_cursor())
    }

    /// Show `mark`, whose offsets are into the text Lua sees, over the prompt.
    pub(crate) fn add_prompt_mark(
        &mut self,
        ns: smelt_buffer::buffer::NsId,
        mark: smelt_buffer::source_marks::SourceMark,
    ) {
        let context = crate::input::prompt_ctx_mut(&mut self.ui);
        let mark = if context.buf.attachments.is_empty() {
            mark
        } else {
            let source = context.buf.source();
            mark.map_bytes(
                |offset| attachment::source_offset(source, offset, true),
                |offset| attachment::source_offset(source, offset, false),
            )
        };
        context.buf.add_source_mark(ns, mark);
    }

    pub(crate) fn clear_prompt_marks(&mut self, ns: smelt_buffer::buffer::NsId) {
        crate::input::prompt_ctx_mut(&mut self.ui)
            .buf
            .clear_source_marks(ns);
    }

    pub(crate) fn replace_prompt_text(&mut self, text: String) {
        {
            let mut context = crate::input::prompt_ctx_mut(&mut self.ui);
            self.prompt.input.replace_text(&mut context, text);
        }
        let _ = self.queue_prompt_text_changed_if_dirty();
    }

    pub(crate) fn save_prompt_draft(&mut self, original: &str, text: &str) -> bool {
        let prompt = &mut self.prompt.input;
        if prompt.labelled_text(crate::input::prompt_ctx_ref(&self.ui)) != original {
            return false;
        }
        prompt.replace_labelled_text(&mut crate::input::prompt_ctx_mut(&mut self.ui), text);
        let _ = self.queue_prompt_text_changed_if_dirty();
        true
    }

    pub(crate) fn edit_prompt(
        &mut self,
        edit: impl FnOnce(
            &mut crate::app::prompt_runtime::PromptRuntime,
            &mut crate::text_edit::EditCtx<'_>,
        ) -> bool,
    ) -> bool {
        let mut ctx = crate::input::prompt_ctx_mut(&mut self.ui);
        ctx.win.commit_pending_caret_click(ctx.buf);
        if !edit(&mut self.prompt, &mut ctx) {
            return false;
        }
        ctx.win.set_curswant(None);
        self.core.clipboard.kill_ring.clear_yank();
        let _ = self.queue_prompt_text_changed_if_dirty();
        true
    }
}
