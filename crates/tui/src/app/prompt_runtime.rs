use crate::input::History;
use crossterm::event::Event;

use super::handoff::Draft;
use super::placeholders::Placeholders;
use crate::input::{Action, PromptState};
use crate::text_edit::{EditCtx, EditCtxRef};
use smelt_edit::{AttachedText, BufId, Buffer, Clipboard};

/// Owns prompt editing sidecars, history, placeholders, and height state.
///
/// The canonical prompt buffer and window remain in `Ui`; every operation that can
/// mutate them receives the relevant prompt context explicitly.
pub(crate) struct PromptRuntime {
    pub(crate) history: History,
    pub(crate) input: PromptState,
    last_published_text: std::sync::Arc<String>,
    last_published_source: Option<(BufId, u64)>,
    pub(crate) placeholders: Placeholders,
}

/// A temporary prompt editor can roll back without making its filter text
/// an undo step or losing embedded attachment positions.
pub(crate) struct PromptDraft {
    source_tick: u64,
    text: AttachedText,
    cursor: usize,
    from_paste: bool,
    history: smelt_edit::UndoHistory,
}

impl PromptRuntime {
    pub(crate) fn new(history: History, input: PromptState, placeholders: Placeholders) -> Self {
        Self {
            history,
            input,
            last_published_text: std::sync::Arc::default(),
            last_published_source: None,
            placeholders,
        }
    }

    pub(crate) fn handle_event(
        &mut self,
        ctx: &mut EditCtx<'_>,
        event: Event,
        use_history: bool,
        clipboard: &mut Clipboard,
        now: std::time::Instant,
    ) -> Action {
        let history = use_history.then_some(&mut self.history);
        self.input.handle_event(ctx, event, history, clipboard, now)
    }

    /// Run text action `action`, with input history.
    pub(crate) fn run_text_action(
        &mut self,
        ctx: &mut EditCtx<'_>,
        action: crate::keymap::TextAction,
        clipboard: &mut Clipboard,
        now: std::time::Instant,
    ) -> Action {
        ctx.win.commit_pending_caret_click(ctx.buf);
        self.input
            .run_text_action(ctx, action, Some(&mut self.history), clipboard, now)
    }

    pub(crate) fn draft(&self, ctx: EditCtxRef<'_>) -> PromptDraft {
        PromptDraft {
            source_tick: ctx.buf.source_tick(),
            text: ctx.buf.attached_text(),
            cursor: ctx.win.cpos(),
            from_paste: self.input.from_paste,
            history: ctx.buf.history.clone(),
        }
    }

    pub(crate) fn restore_draft(&mut self, ctx: &mut EditCtx<'_>, draft: PromptDraft) -> bool {
        self.input.from_paste = draft.from_paste;
        if ctx.buf.source_tick() == draft.source_tick && ctx.win.cpos() == draft.cursor {
            return false;
        }
        let (text, attachments) = draft.text.into_parts();
        self.input
            .install_source(ctx, text, draft.cursor, attachments);
        ctx.buf.history = draft.history;
        true
    }

    /// The prompt's text, unless it is empty, for a process that takes over.
    pub(super) fn unsent(&self, ctx: EditCtxRef<'_>) -> Option<Draft> {
        let text = ctx.buf.attached_text();
        (!text.is_empty()).then(|| Draft::new(&text, ctx.win.cpos(), self.input.from_paste))
    }

    /// The stash, for a process that takes over.
    pub(super) fn stashed(&self) -> Option<Draft> {
        let (text, cursor, from_paste) = self.input.stashed()?;
        Some(Draft::new(text, cursor, from_paste))
    }

    /// Puts back the prompt and the stash the previous process had.
    pub(super) fn take_over(
        &mut self,
        ctx: &mut EditCtx<'_>,
        unsent: Option<Draft>,
        stashed: Option<Draft>,
    ) {
        if let Some(draft) = unsent {
            let (cursor, from_paste) = (draft.cursor, draft.from_paste);
            self.input.restore_attached(ctx, draft.into_text(), cursor);
            self.input.from_paste = from_paste;
        }
        if let Some(draft) = stashed {
            let (cursor, from_paste) = (draft.cursor, draft.from_paste);
            self.input.set_stash(draft.into_text(), cursor, from_paste);
        }
    }

    pub(crate) fn publish_text_if_changed(
        &mut self,
        buf: &Buffer,
    ) -> Option<std::sync::Arc<String>> {
        let source = (buf.id(), buf.source_tick());
        if self.last_published_source == Some(source) {
            return None;
        }
        let previous = self.last_published_source.replace(source);
        if self.last_published_text.as_ref() == buf.source() {
            return None;
        }
        // Once callbacks drain we own the snapshot again. Reuse its storage,
        // but never mutate a queued event or keep a large paste after clearing.
        match (
            previous,
            std::sync::Arc::get_mut(&mut self.last_published_text),
        ) {
            (Some((id, tick)), Some(text))
                if id == buf.id() && text.capacity() / 4 <= buf.source().len() =>
            {
                buf.update_source_copy(tick, text);
            }
            _ => self.last_published_text = std::sync::Arc::new(buf.source().to_owned()),
        }
        Some(std::sync::Arc::clone(&self.last_published_text))
    }
}
