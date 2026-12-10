//! Prompt-only edits: attachments and `"@path"` tokens.

use super::{PromptState, ATTACHMENT_MARKER};
use crate::text_edit::{EditCtx, EditCtxRef};
use smelt_buffer::text::slice;
use smelt_core::attachment::Attachment;

impl PromptState {
    /// Byte offset of the opening `"` when the cursor is just after the
    /// closing `"` of a `"@path"` token.
    pub(super) fn quoted_at_ref_start(ctx: EditCtxRef<'_>) -> Option<usize> {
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

    pub(super) fn insert_attachment(&mut self, ctx: &mut EditCtx<'_>, attachment: Attachment) {
        let p = ctx.buf.text_mut().insert_marker(ctx.win.cpos(), attachment);
        let cursor =
            smelt_buffer::text::ceil_grapheme(ctx.buf.source(), p + ATTACHMENT_MARKER.len_utf8());
        ctx.win.set_cpos(cursor);
        ctx.win.clamp_anchors_to_source(ctx.buf.source());
    }
}
