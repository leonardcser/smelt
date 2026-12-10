//! Low-level buffer editing primitives for `PromptState`.

use super::{PromptCtx, PromptCtxRef, PromptState, ATTACHMENT_MARKER};
use crate::smelt_edit::{EditRun, UndoEntry, VimMode};
use smelt_buffer::text::{next_grapheme_boundary, prev_grapheme_boundary, slice};
use smelt_core::attachment::Attachment;

impl PromptState {
    /// Shrink prompt source over `range` and keep every byte-offset
    /// anchor valid: drop attachments whose markers lived in the range,
    /// remove the source bytes, then clamp cpos / selection_anchor /
    /// visual_anchor onto the new source. Use this whenever the range is
    /// computed from offsets that might also live in other anchors.
    pub(super) fn safe_shrink(&mut self, ctx: &mut PromptCtx<'_>, range: std::ops::Range<usize>) {
        ctx.buf.text_mut().replace_range(range, "");
        ctx.win.clamp_anchors_to_source(ctx.buf.source());
    }

    /// Save undo state before an edit. In vim Insert the edit joins the
    /// session's undo step; otherwise it gets a step of its own.
    pub(crate) fn save_undo(&mut self, ctx: &mut PromptCtx<'_>) {
        if in_vim_insert(ctx) {
            self.save_undo_in_run(ctx, EditRun::Insert);
        } else {
            self.save_undo_force(ctx);
        }
    }

    /// Save undo state as a step of its own, even inside a vim Insert
    /// session, so a large delete can be undone without losing the rest of
    /// the session.
    pub(crate) fn save_undo_force(&mut self, ctx: &mut PromptCtx<'_>) {
        ctx.buf.history.save(UndoEntry::snapshot(
            ctx.buf.source(),
            ctx.win.cpos(),
            &ctx.buf.attachments,
        ));
    }

    /// Save undo state before a small edit that joins the run of edits like
    /// it, so a burst of typing or deleting undoes in one step. In vim Insert
    /// every edit belongs to the session's run.
    pub(super) fn save_undo_in_run(&mut self, ctx: &mut PromptCtx<'_>, run: EditRun) {
        let run = if in_vim_insert(ctx) {
            EditRun::Insert
        } else {
            run
        };
        let cpos = ctx.win.cpos();
        if ctx
            .buf
            .history
            .continues_run(run, cpos, ctx.buf.source().len())
        {
            ctx.buf.history.continue_run(run);
        } else {
            let entry = UndoEntry::snapshot(ctx.buf.source(), cpos, &ctx.buf.attachments);
            ctx.buf.history.save_in_run(run, entry);
        }
    }

    /// Save undo state before replacing the selection with typed text, so the
    /// replacement and what is typed next undo together.
    pub(super) fn save_undo_for_typed_replacement(&mut self, ctx: &mut PromptCtx<'_>) {
        self.save_undo(ctx);
        let run = if in_vim_insert(ctx) {
            EditRun::Insert
        } else {
            EditRun::Typing
        };
        ctx.buf.history.continue_run(run);
    }

    /// Note where this input event's edits left the text, so the next edit
    /// continues their undo run only from there.
    pub(super) fn settle_undo_run(ctx: &mut PromptCtx<'_>) {
        let cpos = ctx.win.cpos();
        let len = ctx.buf.source().len();
        ctx.buf.history.settle_run(cpos, len);
    }

    pub(super) fn insert_char(&mut self, ctx: &mut PromptCtx<'_>, c: char) {
        // ATTACHMENT_MARKER is a private sentinel that must only enter the
        // buffer through `insert_attachment`, which keeps source markers
        // and `attachments` in 1:1 sync. A raw keystroke or paste of the
        // sentinel char would desync the two and break every downstream
        // attachment indexing path.
        // Control characters do not have a stable prompt glyph model when
        // delivered as raw `KeyCode::Char` values; printable editing and
        // newline insertion come through normal keymap actions instead.
        if c.is_control() || c == ATTACHMENT_MARKER {
            return;
        }
        self.from_paste = false;
        if self.selection_range(ctx.as_ref()).is_some() {
            self.save_undo_for_typed_replacement(ctx);
            self.replace_selection_for_insert(ctx);
        } else {
            // Each typed word undoes on its own.
            let cpos = ctx.win.cpos();
            let after_space = slice(ctx.buf.source(), 0..cpos)
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace);
            if after_space && !c.is_whitespace() && !in_vim_insert(ctx) {
                ctx.buf.history.end_run();
            }
            self.save_undo_in_run(ctx, EditRun::Typing);
        }
        let p = ctx.buf.text_mut().insert(ctx.win.cpos(), c);
        let cursor = smelt_buffer::text::ceil_grapheme(ctx.buf.source(), p + c.len_utf8());
        ctx.win.set_cpos(cursor);
        ctx.win.clamp_anchors_to_source(ctx.buf.source());
    }

    pub(super) fn backspace(&mut self, ctx: &mut PromptCtx<'_>) {
        if self.selection_range(ctx.as_ref()).is_some() {
            self.save_undo(ctx);
            self.delete_selection(ctx);
            return;
        }
        // A degenerate `selection_anchor` (set by a shift-key whose motion
        // resolved to no movement, e.g. Shift+End at EOL) lingers as a
        // byte position that the source mutation below would orphan.
        ctx.win.clear_selection_anchor();
        if ctx.win.cpos() == 0 {
            return;
        }
        self.save_undo_in_run(ctx, EditRun::Deleting);
        // Deleting the closing `"` of a `"@path"` token removes the whole token.
        if let Some(start) = self.quoted_at_ref_start(ctx.as_ref()) {
            if start == 0 {
                self.from_paste = false;
            }
            let cpos = ctx.win.cpos();
            self.safe_shrink(ctx, start..cpos);
            let cursor = smelt_buffer::text::snap_grapheme(ctx.buf.source(), start);
            ctx.win.set_cpos(cursor);
            return;
        }
        let prev = prev_grapheme_boundary(ctx.buf.source(), ctx.win.cpos());
        if prev == 0 {
            self.from_paste = false;
        }
        let cpos = ctx.win.cpos();
        self.safe_shrink(ctx, prev..cpos);
        let cursor = smelt_buffer::text::snap_grapheme(ctx.buf.source(), prev);
        ctx.win.set_cpos(cursor);
    }

    /// Byte offset of the opening `"` when the cursor is just after the closing `"` of a `"@path"` token.
    pub(super) fn quoted_at_ref_start(&self, ctx: PromptCtxRef<'_>) -> Option<usize> {
        let src = ctx.buf.source();
        let before = slice(src, 0..ctx.win.cpos());
        if !before.ends_with('"') {
            return None;
        }
        let inner = &before[..before.len() - 1];
        let at_pos = inner.rfind("@\"")?;
        if at_pos > 0
            && !smelt_buffer::cell_width::graphemes(slice(src, 0..at_pos))
                .next_back()
                .is_some_and(|grapheme| grapheme.chars().all(char::is_whitespace))
        {
            return None;
        }
        if inner[at_pos + 2..].contains('"') {
            return None;
        }
        Some(at_pos)
    }

    pub(super) fn delete_word_backward(&mut self, ctx: &mut PromptCtx<'_>) {
        if ctx.win.cpos() == 0 {
            return;
        }
        let target = crate::smelt_edit::text::word_backward_pos(
            ctx.buf.source(),
            ctx.win.cpos(),
            crate::smelt_edit::text::CharClass::Word,
        );
        if target == 0 {
            self.from_paste = false;
        }
        let cpos = ctx.win.cpos();
        self.safe_shrink(ctx, target..cpos);
        let cursor = smelt_buffer::text::snap_grapheme(ctx.buf.source(), target);
        ctx.win.set_cpos(cursor);
    }

    pub(super) fn delete_char_forward(&mut self, ctx: &mut PromptCtx<'_>) {
        if ctx.win.cpos() >= ctx.buf.source().len() {
            return;
        }
        self.save_undo_in_run(ctx, EditRun::Deleting);
        let cpos = ctx.win.cpos();
        let next = next_grapheme_boundary(ctx.buf.source(), cpos);
        self.safe_shrink(ctx, cpos..next);
    }

    pub(super) fn delete_word_forward(&mut self, ctx: &mut PromptCtx<'_>) {
        if ctx.win.cpos() >= ctx.buf.source().len() {
            return;
        }
        let target = crate::smelt_edit::text::word_forward_pos(
            ctx.buf.source(),
            ctx.win.cpos(),
            crate::smelt_edit::text::CharClass::Word,
        );
        let cpos = ctx.win.cpos();
        self.safe_shrink(ctx, cpos..target);
    }

    pub(super) fn kill_to_end_of_line(
        &mut self,
        ctx: &mut PromptCtx<'_>,
        clipboard: &mut crate::smelt_edit::Clipboard,
    ) {
        let cpos = ctx.win.cpos();
        let end = slice(ctx.buf.source(), cpos..ctx.buf.source().len())
            .find('\n')
            .map(|i| cpos + i)
            .unwrap_or(ctx.buf.source().len());
        let killed = ctx.buf.copy_range(cpos..end);
        self.safe_shrink(ctx, cpos..end);
        self.kill_and_copy(killed, clipboard);
    }

    pub(super) fn kill_to_start_of_line(
        &mut self,
        ctx: &mut PromptCtx<'_>,
        clipboard: &mut crate::smelt_edit::Clipboard,
    ) {
        let start = slice(ctx.buf.source(), 0..ctx.win.cpos())
            .rfind('\n')
            .map(|i| i + 1)
            .unwrap_or(0);
        let cpos = ctx.win.cpos();
        let killed = ctx.buf.copy_range(start..cpos);
        self.safe_shrink(ctx, start..cpos);
        let cursor = smelt_buffer::text::snap_grapheme(ctx.buf.source(), start);
        ctx.win.set_cpos(cursor);
        self.kill_and_copy(killed, clipboard);
    }

    pub(super) fn delete_to_start_of_line(&mut self, ctx: &mut PromptCtx<'_>) {
        let start = slice(ctx.buf.source(), 0..ctx.win.cpos())
            .rfind('\n')
            .map(|i| i + 1)
            .unwrap_or(0);
        let cpos = ctx.win.cpos();
        self.safe_shrink(ctx, start..cpos);
        let cursor = smelt_buffer::text::snap_grapheme(ctx.buf.source(), start);
        ctx.win.set_cpos(cursor);
    }

    pub(super) fn uppercase_word(&mut self, ctx: &mut PromptCtx<'_>) {
        let end = crate::smelt_edit::text::word_forward_pos(
            ctx.buf.source(),
            ctx.win.cpos(),
            crate::smelt_edit::text::CharClass::Word,
        );
        if end == ctx.win.cpos() {
            return;
        }
        let cpos = ctx.win.cpos();
        let upper: String = slice(ctx.buf.source(), cpos..end).to_uppercase();
        let new_len = upper.len();
        // Case mapping leaves ATTACHMENT_MARKER unchanged; `AttachedTextMut`'s
        // marker-preserving `replace_range` keeps the matching ids. Anchors
        // still need a clamp because case mapping can change byte length
        // (e.g. ß → SS).
        ctx.buf.text_mut().replace_range(cpos..end, &upper);
        let cursor = smelt_buffer::text::ceil_grapheme(ctx.buf.source(), cpos + new_len);
        ctx.win.set_cpos(cursor);
        ctx.win.clamp_anchors_to_source(ctx.buf.source());
    }

    pub(super) fn lowercase_word(&mut self, ctx: &mut PromptCtx<'_>) {
        let end = crate::smelt_edit::text::word_forward_pos(
            ctx.buf.source(),
            ctx.win.cpos(),
            crate::smelt_edit::text::CharClass::Word,
        );
        if end == ctx.win.cpos() {
            return;
        }
        let cpos = ctx.win.cpos();
        let lower: String = slice(ctx.buf.source(), cpos..end).to_lowercase();
        let new_len = lower.len();
        ctx.buf.text_mut().replace_range(cpos..end, &lower);
        let cursor = smelt_buffer::text::ceil_grapheme(ctx.buf.source(), cpos + new_len);
        ctx.win.set_cpos(cursor);
        ctx.win.clamp_anchors_to_source(ctx.buf.source());
    }

    pub(super) fn capitalize_word(&mut self, ctx: &mut PromptCtx<'_>) {
        let end = crate::smelt_edit::text::word_forward_pos(
            ctx.buf.source(),
            ctx.win.cpos(),
            crate::smelt_edit::text::CharClass::Word,
        );
        if end == ctx.win.cpos() {
            return;
        }
        let word = slice(ctx.buf.source(), ctx.win.cpos()..end);
        let mut cap = String::with_capacity(word.len());
        let mut first = true;
        for c in word.chars() {
            if first && c.is_alphabetic() {
                cap.extend(c.to_uppercase());
                first = false;
            } else {
                cap.push(c);
            }
        }
        let cpos = ctx.win.cpos();
        let cap_len = cap.len();
        ctx.buf.text_mut().replace_range(cpos..end, &cap);
        let cursor = smelt_buffer::text::ceil_grapheme(ctx.buf.source(), cpos + cap_len);
        ctx.win.set_cpos(cursor);
        ctx.win.clamp_anchors_to_source(ctx.buf.source());
    }

    pub(super) fn undo(&mut self, ctx: &mut PromptCtx<'_>) {
        let current = crate::smelt_edit::UndoEntry::snapshot(
            ctx.buf.source(),
            ctx.win.cpos(),
            &ctx.buf.attachments,
        );
        if let Some(entry) = ctx.buf.history.undo(current) {
            self.install_source(ctx, entry.buf, entry.cpos, entry.attachments);
        }
    }

    pub(super) fn redo(&mut self, ctx: &mut PromptCtx<'_>) {
        let current = crate::smelt_edit::UndoEntry::snapshot(
            ctx.buf.source(),
            ctx.win.cpos(),
            &ctx.buf.attachments,
        );
        if let Some(entry) = ctx.buf.history.redo(current) {
            self.install_source(ctx, entry.buf, entry.cpos, entry.attachments);
        }
    }

    pub(super) fn move_word_forward(&mut self, ctx: &mut PromptCtx<'_>) -> bool {
        if ctx.win.cpos() >= ctx.buf.source().len() {
            return false;
        }
        let target = crate::smelt_edit::text::word_forward_pos(
            ctx.buf.source(),
            ctx.win.cpos(),
            crate::smelt_edit::text::CharClass::Word,
        );
        if target != ctx.win.cpos() {
            ctx.win.set_cpos(target);
            true
        } else {
            false
        }
    }

    pub(super) fn move_word_backward(&mut self, ctx: &mut PromptCtx<'_>) -> bool {
        if ctx.win.cpos() == 0 {
            return false;
        }
        let target = crate::smelt_edit::text::word_backward_pos(
            ctx.buf.source(),
            ctx.win.cpos(),
            crate::smelt_edit::text::CharClass::Word,
        );
        if target != ctx.win.cpos() {
            ctx.win.set_cpos(target);
            true
        } else {
            false
        }
    }

    pub(super) fn insert_paste(&mut self, ctx: &mut PromptCtx<'_>, data: String) {
        // Normalize `\r\n` and lone `\r` to `\n` (terminals in bracketed-paste mode send `\r`).
        // Also strip ATTACHMENT_MARKER - that sentinel must only enter the
        // buffer through `insert_attachment` so source markers and
        // `attachments` stay in 1:1 sync.
        let data = data
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace(ATTACHMENT_MARKER, "");

        if data.is_empty() {
            return;
        }

        // Mark from_paste when inserting at the beginning of the current line
        // so pasted content starting with `!` isn't treated as a shell escape.
        let line_start = slice(ctx.buf.source(), 0..ctx.win.cpos())
            .rfind('\n')
            .map(|i| i + 1)
            .unwrap_or(0);
        if ctx.win.cpos() == line_start {
            self.from_paste = true;
        }
        let p = ctx.buf.text_mut().insert_str(ctx.win.cpos(), &data);
        let cursor = smelt_buffer::text::ceil_grapheme(ctx.buf.source(), p + data.len());
        ctx.win.set_cpos(cursor);
        ctx.win.clamp_anchors_to_source(ctx.buf.source());
    }

    pub(super) fn insert_attachment(&mut self, ctx: &mut PromptCtx<'_>, attachment: Attachment) {
        let p = ctx.buf.text_mut().insert_marker(ctx.win.cpos(), attachment);
        let cursor =
            smelt_buffer::text::ceil_grapheme(ctx.buf.source(), p + ATTACHMENT_MARKER.len_utf8());
        ctx.win.set_cpos(cursor);
        ctx.win.clamp_anchors_to_source(ctx.buf.source());
    }

    /// Move the cursor by `delta` source lines, clamped to the buffer bounds.
    pub(super) fn scroll_lines(&mut self, ctx: &mut PromptCtx<'_>, delta: isize) {
        let source = ctx.buf.source();
        let line = super::current_line(source, ctx.win.cpos());
        let total_lines = source.chars().filter(|&c| c == '\n').count() + 1;
        let target = if delta < 0 {
            line.saturating_sub((-delta) as usize)
        } else {
            (line + delta as usize).min(total_lines.saturating_sub(1))
        };
        self.move_to_line(ctx, target);
    }

    pub(super) fn move_to_line(&mut self, ctx: &mut PromptCtx<'_>, target_line: usize) {
        let mut line = 0;
        let mut pos = 0;
        for (i, c) in ctx.buf.source().char_indices() {
            if line == target_line {
                pos = i;
                break;
            }
            if c == '\n' {
                line += 1;
                if line == target_line {
                    pos = i + 1;
                    break;
                }
            }
        }
        if line < target_line {
            // target beyond end, go to last line start
            pos = ctx.buf.source().rfind('\n').map(|i| i + 1).unwrap_or(0);
        }
        ctx.win.set_cpos(pos);
    }

    /// Kill text into the kill ring and copy to clipboard. `out.kill_ring`
    /// is paste-back text (raw, e.g. attachment markers survive); `out.clipboard`
    /// is the human-readable form pushed to the system clipboard.
    pub(super) fn kill_and_copy(
        &mut self,
        out: crate::smelt_edit::CopyOutput,
        clipboard: &mut crate::smelt_edit::Clipboard,
    ) {
        if !out.clipboard.is_empty() && clipboard.write(&out.clipboard).is_ok() {
            clipboard
                .kill_ring
                .record_clipboard_write(out.clipboard.clone());
        }
        clipboard.kill_ring.kill(out.kill_ring);
    }
}

fn in_vim_insert(ctx: &PromptCtx<'_>) -> bool {
    ctx.win.vim_enabled() && ctx.win.vim_mode() == VimMode::Insert
}
