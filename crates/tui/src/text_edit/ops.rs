//! Single edits of an editable window: inserts, deletes, kills, case changes
//! and undo. Each keeps the window's cursor and selection anchors on the new
//! text.

use super::{begin_undo, selection_range, EditCtx};
use crate::smelt_edit::{Clipboard, CopyOutput, UndoGroup, VimMode};
use smelt_buffer::text::{
    ceil_grapheme, next_grapheme_boundary, prev_grapheme_boundary, slice, snap_grapheme,
};
use smelt_buffer::ATTACHMENT_MARKER;

/// Remove `range` and keep every byte-offset anchor on the new text.
fn shrink(ctx: &mut EditCtx<'_>, range: std::ops::Range<usize>) {
    ctx.buf.text_mut().replace_range(range, "");
    ctx.win.clamp_anchors_to_source(ctx.buf.source());
}

/// Remove `range` and put the cursor at its start.
pub(crate) fn delete_back_to(ctx: &mut EditCtx<'_>, start: usize) {
    let cpos = ctx.win.cpos();
    shrink(ctx, start..cpos);
    let cursor = snap_grapheme(ctx.buf.source(), start);
    ctx.win.set_cpos(cursor);
}

/// Delete the selection, returning what it held.
pub(crate) fn delete_selection(ctx: &mut EditCtx<'_>) -> Option<CopyOutput> {
    let (start, end) = selection_range(ctx.as_ref())?;
    let deleted = ctx.buf.copy_range(start..end);
    ctx.buf.text_mut().replace_range(start..end, "");
    ctx.win.set_cpos(start);
    ctx.win.clear_selection_anchor();
    ctx.win.clamp_anchors_to_source(ctx.buf.source());
    Some(deleted)
}

/// Delete the selection that inserted text replaces, leaving Vim Visual mode.
pub(crate) fn replace_selection_for_insert(ctx: &mut EditCtx<'_>) {
    let was_vim_visual = ctx.win.vim_enabled()
        && matches!(ctx.win.vim_mode(), VimMode::Visual | VimMode::VisualLine);
    if delete_selection(ctx).is_some() && was_vim_visual {
        ctx.win.set_vim_mode(VimMode::Normal);
    }
}

/// Type `c` at the cursor, over the selection if there is one. Returns
/// whether it went in: control characters and the attachment marker never
/// do, since they have no glyph of their own.
pub(crate) fn insert_char(ctx: &mut EditCtx<'_>, c: char) -> bool {
    if c.is_control() || c == ATTACHMENT_MARKER {
        return false;
    }
    // Typing over a selection undoes together with what is typed next.
    if selection_range(ctx.as_ref()).is_some() {
        begin_undo(ctx, UndoGroup::Typing);
        replace_selection_for_insert(ctx);
    }
    begin_undo(ctx, UndoGroup::Typing);
    let p = ctx.buf.text_mut().insert(ctx.win.cpos(), c);
    let cursor = ceil_grapheme(ctx.buf.source(), p + c.len_utf8());
    ctx.win.set_cpos(cursor);
    ctx.win.clamp_anchors_to_source(ctx.buf.source());
    true
}

pub(crate) fn insert_whitespace(ctx: &mut EditCtx<'_>, whitespace: &str) {
    begin_undo(ctx, UndoGroup::Typing);
    replace_selection_for_insert(ctx);
    let p = ctx.buf.text_mut().insert_str(ctx.win.cpos(), whitespace);
    ctx.win.set_cpos(p + whitespace.len());
    ctx.win.clamp_anchors_to_source(ctx.buf.source());
}

/// Insert pasted `data` at the cursor, with line endings normalized.
/// Returns whether anything went in. The caller begins the undo step and
/// replaces the selection.
pub(crate) fn insert_paste(ctx: &mut EditCtx<'_>, data: &str) -> bool {
    // Terminals in bracketed-paste mode send `\r`. The attachment marker
    // only enters through attachments, which keep markers and ids in step.
    let data = data
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace(ATTACHMENT_MARKER, "");
    if data.is_empty() {
        return false;
    }
    let p = ctx.buf.text_mut().insert_str(ctx.win.cpos(), &data);
    let cursor = ceil_grapheme(ctx.buf.source(), p + data.len());
    ctx.win.set_cpos(cursor);
    ctx.win.clamp_anchors_to_source(ctx.buf.source());
    true
}

pub(crate) fn backspace(ctx: &mut EditCtx<'_>) {
    if selection_range(ctx.as_ref()).is_some() {
        begin_undo(ctx, UndoGroup::Own);
        delete_selection(ctx);
        return;
    }
    // A shift-key whose motion went nowhere (Shift+End at the end of a line)
    // leaves an empty selection whose anchor the delete would orphan.
    ctx.win.clear_selection_anchor();
    let cpos = ctx.win.cpos();
    if cpos == 0 {
        return;
    }
    begin_undo(ctx, UndoGroup::Deleting);
    let prev = prev_grapheme_boundary(ctx.buf.source(), cpos);
    delete_back_to(ctx, prev);
}

pub(crate) fn delete_char_forward(ctx: &mut EditCtx<'_>) {
    let cpos = ctx.win.cpos();
    if cpos >= ctx.buf.source().len() {
        return;
    }
    begin_undo(ctx, UndoGroup::Deleting);
    let next = next_grapheme_boundary(ctx.buf.source(), cpos);
    shrink(ctx, cpos..next);
}

pub(crate) fn delete_word_backward(ctx: &mut EditCtx<'_>) {
    let cpos = ctx.win.cpos();
    if cpos == 0 {
        return;
    }
    let target = crate::smelt_edit::text::word_backward_pos(
        ctx.buf.source(),
        cpos,
        crate::smelt_edit::text::CharClass::Word,
    );
    delete_back_to(ctx, target);
}

pub(crate) fn delete_word_forward(ctx: &mut EditCtx<'_>) {
    let cpos = ctx.win.cpos();
    if cpos >= ctx.buf.source().len() {
        return;
    }
    let target = crate::smelt_edit::text::word_end_after(
        ctx.buf.source(),
        cpos,
        crate::smelt_edit::text::CharClass::Word,
    );
    shrink(ctx, cpos..target);
}

pub(crate) fn delete_to_start_of_line(ctx: &mut EditCtx<'_>) {
    let start = crate::smelt_edit::text::line_start(ctx.buf.source(), ctx.win.cpos());
    delete_back_to(ctx, start);
}

pub(crate) fn delete_to_end_of_line(ctx: &mut EditCtx<'_>) {
    let cpos = ctx.win.cpos();
    let end = crate::smelt_edit::text::line_end(ctx.buf.source(), cpos);
    shrink(ctx, cpos..end);
}

pub(crate) fn kill_to_end_of_line(ctx: &mut EditCtx<'_>, clipboard: &mut Clipboard) {
    let cpos = ctx.win.cpos();
    let end = crate::smelt_edit::text::line_end(ctx.buf.source(), cpos);
    let killed = ctx.buf.copy_range(cpos..end);
    shrink(ctx, cpos..end);
    kill_and_copy(killed, clipboard);
}

pub(crate) fn kill_to_start_of_line(ctx: &mut EditCtx<'_>, clipboard: &mut Clipboard) {
    let cpos = ctx.win.cpos();
    let start = crate::smelt_edit::text::line_start(ctx.buf.source(), cpos);
    let killed = ctx.buf.copy_range(start..cpos);
    delete_back_to(ctx, start);
    kill_and_copy(killed, clipboard);
}

/// Put killed text in the kill ring, and its readable form on the system
/// clipboard. `out.kill_ring` keeps attachment markers so a yank brings
/// the attachments back.
pub(crate) fn kill_and_copy(out: CopyOutput, clipboard: &mut Clipboard) {
    if !out.clipboard.is_empty() && clipboard.write(&out.clipboard).is_ok() {
        clipboard
            .kill_ring
            .record_clipboard_write(out.clipboard.clone());
    }
    clipboard.kill_ring.kill(out.kill_ring);
}

/// Take clipboard text copied outside smelt into the kill ring before a
/// yank, so `C-y` pastes what the user copied last.
pub(crate) fn sync_kill_ring_from_clipboard(clipboard: &mut Clipboard) {
    let Some(text) = clipboard.read() else {
        return;
    };
    if clipboard.kill_ring.last_clipboard_write() == Some(text.as_str()) {
        return;
    }
    clipboard
        .kill_ring
        .set(crate::smelt_edit::AttachedText::plain(text.clone()));
    clipboard.kill_ring.record_clipboard_write(text);
}

/// Replace the word from the cursor to its end with `change` of it, and
/// put the cursor after it.
pub(crate) fn change_word(ctx: &mut EditCtx<'_>, change: impl FnOnce(&str) -> String) {
    let cpos = ctx.win.cpos();
    let end = crate::smelt_edit::text::word_end_after(
        ctx.buf.source(),
        cpos,
        crate::smelt_edit::text::CharClass::Word,
    );
    if end == cpos {
        return;
    }
    let changed = change(slice(ctx.buf.source(), cpos..end));
    // Case mapping keeps attachment markers, so their ids stay matched. It
    // can change the byte length (ß to SS), so the anchors still clamp.
    ctx.buf.text_mut().replace_range(cpos..end, &changed);
    let cursor = ceil_grapheme(ctx.buf.source(), cpos + changed.len());
    ctx.win.set_cpos(cursor);
    ctx.win.clamp_anchors_to_source(ctx.buf.source());
}

pub(crate) fn capitalize(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    let mut first = true;
    for c in word.chars() {
        if first && c.is_alphabetic() {
            out.extend(c.to_uppercase());
            first = false;
        } else {
            out.push(c);
        }
    }
    out
}

pub(crate) fn undo(ctx: &mut EditCtx<'_>) {
    if let Some(cpos) = ctx.buf.text_mut().undo() {
        place_cursor_after_history(ctx, cpos);
    }
}

pub(crate) fn redo(ctx: &mut EditCtx<'_>) {
    if let Some(cpos) = ctx.buf.text_mut().redo() {
        place_cursor_after_history(ctx, cpos);
    }
}

fn place_cursor_after_history(ctx: &mut EditCtx<'_>, cpos: usize) {
    let cpos = snap_grapheme(ctx.buf.source(), cpos);
    ctx.win.set_cpos(cpos);
    ctx.win.clear_selection_anchor();
    ctx.win.clear_vim_visual_anchor();
}

/// Move the cursor to `target`. Returns whether it moved.
pub(crate) fn move_to(ctx: &mut EditCtx<'_>, target: usize) -> bool {
    if target == ctx.win.cpos() {
        return false;
    }
    ctx.win.set_cpos(target);
    true
}

/// Move the cursor `delta` lines up or down, keeping the preferred column.
/// Returns whether it moved.
pub(crate) fn move_vertical(ctx: &mut EditCtx<'_>, delta: isize) -> bool {
    let (target, want) = crate::smelt_edit::text::vertical_move(
        ctx.buf.source(),
        ctx.win.cpos(),
        delta,
        ctx.win.curswant(),
    );
    ctx.win.set_curswant(Some(want));
    move_to(ctx, target)
}

/// Move the cursor to the start of the line `delta` lines away, clamped to
/// the text.
pub(crate) fn scroll_lines(ctx: &mut EditCtx<'_>, delta: isize) {
    let source = ctx.buf.source();
    let sol = crate::smelt_edit::text::line_start(source, ctx.win.cpos());
    let (pos, _) = crate::smelt_edit::text::vertical_move(source, sol, delta, Some(0));
    ctx.win.set_cpos(pos);
}
