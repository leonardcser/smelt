//! Text editing for every editable window: the prompt, plugin editor windows
//! and single-line inputs. Edits go through the window's buffer, so undo, Vim, the kill
//! ring and selections behave the same in each. Hosts add their own actions
//! on top, such as the prompt's submit, history and stash.

pub(crate) mod ops;

use crate::keymap::TextAction;
use crate::smelt_edit::{Buffer, Clipboard, UndoGroup, VimMode, Window};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

/// The buffer and window an edit works on.
pub(crate) struct EditCtx<'a> {
    pub(crate) buf: &'a mut Buffer,
    pub(crate) win: &'a mut Window,
}

impl EditCtx<'_> {
    pub(crate) fn as_ref(&self) -> EditCtxRef<'_> {
        EditCtxRef {
            buf: self.buf,
            win: self.win,
        }
    }
}

/// Read-only sibling of [`EditCtx`].
#[derive(Clone, Copy)]
pub(crate) struct EditCtxRef<'a> {
    pub(crate) buf: &'a Buffer,
    pub(crate) win: &'a Window,
}

/// What an edit did, and what it asks of the window's host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The text, cursor or selection may have changed.
    Changed,
    /// Nothing changed.
    Unchanged,
    /// The key or action is not an editing one.
    Ignored,
    /// Vim's Enter outside Insert mode.
    Submit,
    /// Vim moved up past the first line.
    HistoryPrev,
    /// Vim moved down past the last line.
    HistoryNext,
    /// Vim's `gf`.
    Open,
    /// Vim's `zz`.
    CenterScroll,
    /// Vim's `zh` and `zl`.
    PanColumns(isize),
}

fn changed(moved: bool) -> Outcome {
    if moved {
        Outcome::Changed
    } else {
        Outcome::Unchanged
    }
}

/// The selection, `(start, end)` in bytes: Vim Visual or a shift+key one.
pub(crate) fn selection_range(ctx: EditCtxRef<'_>) -> Option<(usize, usize)> {
    ctx.win.selection_range_in(ctx.buf, ctx.buf.source())
}

/// The text a yank just copied, highlighted briefly as Neovim's
/// `vim.highlight.on_yank` does.
pub(crate) fn yank_flash_range(
    ctx: EditCtxRef<'_>,
    now: std::time::Instant,
) -> Option<(usize, usize)> {
    let src = ctx.buf.source();
    ctx.win
        .byte_yank_flash_range(now)
        .map(|range| {
            (
                smelt_buffer::text::snap_grapheme(src, range.start),
                smelt_buffer::text::snap_grapheme(src, range.end),
            )
        })
        .filter(|&(s, e)| s < e)
}

/// Paint the selection and the yank flash of `win` into its buffer, for a
/// buffer whose parser projects the text onto other rows.
pub(crate) fn sync_overlays(buf: &mut Buffer, win: &Window, now: std::time::Instant) {
    use crate::smelt_edit::RangeLayer;
    let layers = [
        (
            RangeLayer::Selection,
            selection_range(EditCtxRef { buf, win }),
        ),
        (
            RangeLayer::YankFlash,
            yank_flash_range(EditCtxRef { buf, win }, now),
        ),
    ];
    for (layer, range) in layers {
        match range {
            Some((start, end)) => {
                let ranges = smelt_buffer::coords::byte_range_to_row_ranges(buf, start, end);
                buf.set_range_layer(layer, ranges);
            }
            None => buf.clear_range_layer(layer),
        }
    }
}

/// Group the next edit in the undo history as `group`. In Vim Insert mode
/// every edit joins the session's step.
pub(crate) fn begin_undo(ctx: &mut EditCtx<'_>, group: UndoGroup) {
    let group = if ctx.win.vim_enabled() && ctx.win.vim_mode() == VimMode::Insert {
        UndoGroup::Session
    } else {
        group
    };
    ctx.buf.history.begin(group, ctx.win.cpos());
}

/// Start an undo step of its own for the next edits, even inside a Vim
/// Insert session, so a large edit can be undone without losing the rest of
/// the session.
pub(crate) fn begin_undo_step(ctx: &mut EditCtx<'_>) {
    ctx.buf.history.begin(UndoGroup::Own, ctx.win.cpos());
}

/// Sync the window's cursor row and column from its byte cursor, then keep
/// the cursor in view, or center it after Vim's `zz`.
pub(crate) fn sync_display_coords(ctx: &mut EditCtx<'_>, viewport_rows: u16) {
    ctx.win.resync_display_coords(ctx.buf);
    let cursor_line = ctx.win.cursor_row();
    let total_rows = ctx.win.layout().visual_count() as crate::smelt_edit::RowIndex;
    if ctx.win.pending_recenter {
        let rows = viewport_rows.max(1) as crate::smelt_edit::RowIndex;
        let max_scroll = total_rows.saturating_sub(rows);
        let s = cursor_line.saturating_sub(rows / 2);
        ctx.win.pin_scroll(s.min(max_scroll));
    } else {
        let viewport_cols = ctx.win.viewport.map(|v| v.content_width).unwrap_or(0);
        ctx.win
            .keep_cursor_visible(ctx.buf, total_rows, viewport_rows, viewport_cols);
    }
}

/// What runs before every action: a yank chain ends, a non-vertical motion
/// drops the preferred column, and anything but a selection, an edit or a
/// copy clears the shift+key selection.
pub(crate) fn begin_action(ctx: &mut EditCtx<'_>, action: TextAction, clipboard: &mut Clipboard) {
    use TextAction as A;
    if !matches!(action, A::Yank | A::YankPop) {
        clipboard.kill_ring.clear_yank();
    }
    if !matches!(
        action,
        A::MoveUp | A::MoveDown | A::SelectUp | A::SelectDown
    ) {
        ctx.win.set_curswant(None);
    }
    let keeps_selection = matches!(
        action,
        A::SelectLeft
            | A::SelectRight
            | A::SelectUp
            | A::SelectDown
            | A::SelectWordForward
            | A::SelectWordBackward
            | A::SelectStartOfLine
            | A::SelectEndOfLine
            | A::SelectAll
            | A::Backspace
            | A::DeleteCharForward
            | A::DeleteWordBackward
            | A::DeleteWordForward
            | A::DeleteToStartOfLine
            | A::DeleteToEndOfLine
            | A::KillToEndOfLine
            | A::KillToStartOfLine
            | A::InsertNewline
            | A::IndentedNewline
            | A::InsertTab
            | A::Yank
            | A::CutSelection
            | A::CopySelection
            | A::Submit
            | A::SubmitToRequestQueue
    );
    if !keeps_selection {
        ctx.win.clear_selection_anchor();
    }
}

/// Run editing action `action`, as its key binding does.
pub(crate) fn run_action(
    ctx: &mut EditCtx<'_>,
    action: TextAction,
    clipboard: &mut Clipboard,
    now: std::time::Instant,
) -> Outcome {
    begin_action(ctx, action, clipboard);
    apply_action(ctx, action, clipboard, now)
}

/// Run `action` after [`begin_action`]. The prompt's own actions, such as
/// submit and history, are [`Outcome::Ignored`].
pub(crate) fn apply_action(
    ctx: &mut EditCtx<'_>,
    action: TextAction,
    clipboard: &mut Clipboard,
    now: std::time::Instant,
) -> Outcome {
    use crate::smelt_edit::text::{self as motion, CharClass};
    use smelt_buffer::text::{next_grapheme_boundary, prev_grapheme_boundary};
    use TextAction as A;

    let cpos = ctx.win.cpos();
    if matches!(
        action,
        A::SelectLeft
            | A::SelectRight
            | A::SelectUp
            | A::SelectDown
            | A::SelectWordForward
            | A::SelectWordBackward
            | A::SelectStartOfLine
            | A::SelectEndOfLine
    ) {
        ctx.win.extend_selection(cpos);
    }
    let target = {
        let source = ctx.buf.source();
        match action {
            A::MoveLeft | A::SelectLeft => Some(prev_grapheme_boundary(source, cpos)),
            A::MoveRight | A::SelectRight => Some(next_grapheme_boundary(source, cpos)),
            A::MoveWordForward | A::SelectWordForward => {
                Some(motion::word_end_after(source, cpos, CharClass::Word))
            }
            A::MoveWordBackward | A::SelectWordBackward => {
                Some(motion::word_backward_pos(source, cpos, CharClass::Word))
            }
            A::MoveStartOfLine | A::SelectStartOfLine => Some(motion::line_start(source, cpos)),
            A::MoveEndOfLine | A::SelectEndOfLine => Some(motion::line_end(source, cpos)),
            A::MoveStartOfBuffer => Some(0),
            A::MoveEndOfBuffer => Some(source.len()),
            _ => None,
        }
    };
    if let Some(target) = target {
        return changed(ops::move_to(ctx, target));
    }

    let has_selection = selection_range(ctx.as_ref()).is_some();
    match action {
        A::Submit | A::SubmitToRequestQueue | A::HistoryPrev | A::HistoryNext => Outcome::Ignored,
        A::InsertNewline | A::InsertTab => {
            ops::insert_whitespace(ctx, if action == A::InsertTab { "\t" } else { "\n" });
            Outcome::Changed
        }
        A::IndentedNewline => {
            let start = selection_range(ctx.as_ref()).map_or(cpos, |(first, _)| first);
            let before = smelt_buffer::text::slice(ctx.buf.source(), 0..start);
            let mut newline = String::from("\n");
            let line = before.rsplit('\n').next().unwrap_or_default();
            newline.extend(line.chars().take_while(|c| matches!(c, ' ' | '\t')));
            ops::insert_whitespace(ctx, &newline);
            Outcome::Changed
        }
        A::SelectAll => {
            let end = ctx.buf.source().len();
            ctx.win.set_selection_anchor((end > 0).then_some(0));
            ctx.win.set_cpos(end);
            Outcome::Changed
        }
        A::MoveUp | A::SelectUp => changed(ops::move_vertical(ctx, -1)),
        A::MoveDown | A::SelectDown => changed(ops::move_vertical(ctx, 1)),
        A::MoveLeft
        | A::SelectLeft
        | A::MoveRight
        | A::SelectRight
        | A::MoveWordForward
        | A::SelectWordForward
        | A::MoveWordBackward
        | A::SelectWordBackward
        | A::MoveStartOfLine
        | A::SelectStartOfLine
        | A::MoveEndOfLine
        | A::SelectEndOfLine
        | A::MoveStartOfBuffer
        | A::MoveEndOfBuffer => Outcome::Unchanged,

        A::Backspace => {
            ops::backspace(ctx);
            Outcome::Changed
        }
        A::DeleteCharForward => {
            if has_selection {
                begin_undo(ctx, UndoGroup::Own);
                ops::delete_selection(ctx);
            } else {
                ops::delete_char_forward(ctx);
            }
            Outcome::Changed
        }
        A::DeleteWordBackward
        | A::DeleteWordForward
        | A::DeleteToStartOfLine
        | A::DeleteToEndOfLine
        | A::KillToEndOfLine
        | A::KillToStartOfLine => {
            begin_undo_step(ctx);
            if has_selection {
                let deleted = ops::delete_selection(ctx);
                if let (A::KillToEndOfLine | A::KillToStartOfLine, Some(text)) = (action, deleted) {
                    ops::kill_and_copy(text, clipboard);
                }
                return Outcome::Changed;
            }
            match action {
                A::DeleteWordBackward => ops::delete_word_backward(ctx),
                A::DeleteWordForward => ops::delete_word_forward(ctx),
                A::DeleteToStartOfLine => ops::delete_to_start_of_line(ctx),
                A::DeleteToEndOfLine => ops::delete_to_end_of_line(ctx),
                A::KillToEndOfLine => ops::kill_to_end_of_line(ctx, clipboard),
                _ => ops::kill_to_start_of_line(ctx, clipboard),
            }
            Outcome::Changed
        }
        A::Yank => {
            begin_undo(ctx, UndoGroup::Own);
            if has_selection {
                ops::delete_selection(ctx);
            }
            ops::sync_kill_ring_from_clipboard(clipboard);
            let cpos = ctx.win.cpos();
            if let Some(new_cpos) = clipboard.kill_ring.yank(&mut ctx.buf.text_mut(), cpos) {
                ctx.win.set_cpos(new_cpos);
                ctx.win.clamp_anchors_to_source(ctx.buf.source());
            }
            Outcome::Changed
        }
        A::YankPop => {
            if let Some(new_cpos) = clipboard.kill_ring.yank_pop(&mut ctx.buf.text_mut()) {
                ctx.win.set_cpos(new_cpos);
                ctx.win.clamp_anchors_to_source(ctx.buf.source());
            }
            Outcome::Changed
        }
        A::UppercaseWord | A::LowercaseWord | A::CapitalizeWord => {
            begin_undo(ctx, UndoGroup::Own);
            match action {
                A::UppercaseWord => ops::change_word(ctx, str::to_uppercase),
                A::LowercaseWord => ops::change_word(ctx, str::to_lowercase),
                _ => ops::change_word(ctx, ops::capitalize),
            }
            Outcome::Changed
        }
        A::Undo => {
            ops::undo(ctx);
            Outcome::Changed
        }
        A::Redo => {
            ops::redo(ctx);
            Outcome::Changed
        }

        A::PageUp | A::PageDown | A::HalfPageUp | A::HalfPageDown => {
            let page = ctx
                .win
                .viewport
                .map_or(smelt_view::term_height(), |v| v.rect.height.into())
                .max(1) as isize;
            let delta = match action {
                A::PageUp => -page,
                A::PageDown => page,
                A::HalfPageUp => -(page / 2).max(1),
                _ => (page / 2).max(1),
            };
            ops::scroll_lines(ctx, delta);
            Outcome::Changed
        }
        A::ScrollLineUp => {
            ops::scroll_lines(ctx, -1);
            Outcome::Changed
        }
        A::ScrollLineDown => {
            ops::scroll_lines(ctx, 1);
            Outcome::Changed
        }

        A::CopySelection => {
            if let Some((start, end)) = selection_range(ctx.as_ref()) {
                let out = ctx.buf.copy_range(start..end);
                if clipboard.write(&out.clipboard).is_ok() {
                    clipboard
                        .kill_ring
                        .record_clipboard_write(out.clipboard.clone());
                }
                clipboard.kill_ring.set(out.kill_ring);
                ctx.win.set_byte_yank_flash(start..end, now);
            }
            Outcome::Unchanged
        }
        A::CutSelection => {
            if !has_selection {
                return Outcome::Unchanged;
            }
            begin_undo(ctx, UndoGroup::Own);
            if let Some(out) = ops::delete_selection(ctx) {
                if clipboard.write(&out.clipboard).is_ok() {
                    clipboard
                        .kill_ring
                        .record_clipboard_write(out.clipboard.clone());
                }
                clipboard.kill_ring.set(out.kill_ring);
            }
            Outcome::Changed
        }
        A::Paste => match clipboard.read().filter(|text| !text.is_empty()) {
            Some(text) => {
                paste(ctx, &text);
                Outcome::Changed
            }
            None => Outcome::Unchanged,
        },
    }
}

/// Paste `data` over the selection, as one undo step. Returns whether
/// anything went in.
pub(crate) fn paste(ctx: &mut EditCtx<'_>, data: &str) -> bool {
    begin_undo(ctx, UndoGroup::Own);
    ops::replace_selection_for_insert(ctx);
    ops::insert_paste(ctx, data)
}

/// `text` on one line: each line break becomes a space.
pub(crate) fn normalize_single_line(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pending_space = false;
    for c in input.chars() {
        if matches!(c, '\n' | '\r') {
            pending_space = true;
            continue;
        }
        if pending_space
            && !out.is_empty()
            && !out.chars().next_back().is_some_and(char::is_whitespace)
            && !c.is_whitespace()
        {
            out.push(' ');
        }
        pending_space = false;
        out.push(c);
    }
    out
}

/// Run `key` through Vim. `None` when Vim is off or passes the key on.
pub(crate) fn dispatch_vim(
    ctx: &mut EditCtx<'_>,
    key: KeyEvent,
    clipboard: &mut Clipboard,
    now: std::time::Instant,
) -> Option<Outcome> {
    use crate::smelt_edit::vim::Action;
    if !ctx.win.vim_enabled() {
        return None;
    }
    let yank_tick_before = clipboard.kill_ring.yank_tick();
    let flash_before = clipboard.kill_ring.yank_flash_until();
    let result = ctx.win.handle_vim_key(ctx.buf, clipboard, key, now);
    if clipboard.kill_ring.yank_tick() != yank_tick_before {
        ctx.buf.sync_clipboard_from_kill_ring(clipboard);
    }
    // A yank flashes in the window that made it.
    if clipboard.kill_ring.yank_flash_until() != flash_before {
        if let Some((start, end)) = clipboard.kill_ring.yank_flash_range(now) {
            ctx.win.set_byte_yank_flash(start..end, now);
        }
    }
    let outcome = match result {
        // The window resolves screen motions before returning.
        Action::Consumed | Action::Screen(_) => {
            // A key Vim takes, such as Esc, ends a shift+key selection.
            ctx.win.clear_selection_anchor();
            Outcome::Changed
        }
        Action::Submit => Outcome::Submit,
        Action::HistoryPrev => Outcome::HistoryPrev,
        Action::HistoryNext => Outcome::HistoryNext,
        Action::Open => Outcome::Open,
        Action::CenterScroll => Outcome::CenterScroll,
        Action::PanColumns(d) => Outcome::PanColumns(d),
        Action::Passthrough => return None,
    };
    Some(outcome)
}

/// Handle a key or paste no binding claimed: Vim first, then pasted text,
/// then a typed character.
pub(crate) fn handle_event(
    ctx: &mut EditCtx<'_>,
    ev: &Event,
    clipboard: &mut Clipboard,
    now: std::time::Instant,
) -> Outcome {
    if matches!(ev, Event::Key(_) | Event::Paste(_)) {
        ctx.win.commit_pending_caret_click(ctx.buf);
    }
    if let Event::Key(key) = ev {
        if let Some(outcome) = dispatch_vim(ctx, *key, clipboard, now) {
            return outcome;
        }
    }
    match ev {
        Event::Paste(data) => changed(paste(ctx, data)),
        Event::Key(key) => match typed_char(key) {
            Some(c) => changed(ops::insert_char(ctx, c)),
            None => Outcome::Ignored,
        },
        _ => Outcome::Ignored,
    }
}

/// The character a key types, if it types one.
pub(crate) fn typed_char(key: &KeyEvent) -> Option<char> {
    match key.code {
        KeyCode::Char(c) if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT => {
            Some(c)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn single_line_text_joins_lines_with_a_space() {
        assert_eq!(
            super::normalize_single_line("hello\nworld \r\nagain\n"),
            "hello world again"
        );
    }
}
