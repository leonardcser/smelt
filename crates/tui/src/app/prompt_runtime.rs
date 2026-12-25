use crate::input::History;
use crossterm::event::Event;

use super::handoff::Draft;
use super::{remote_input, PlaceholderState};
use crate::input::{Action, PromptCut, PromptState};
use crate::smelt_edit::{AttachedText, BufId, Buffer, Clipboard};
use crate::text_edit::{EditCtx, EditCtxRef};

/// Owns prompt editing sidecars, history, placeholders, and height state.
///
/// The canonical prompt buffer and window remain in `Ui`; every operation that can
/// mutate them receives the relevant prompt context explicitly.
pub(crate) struct PromptRuntime {
    pub(crate) history: History,
    pub(crate) input: PromptState,
    /// The steer the agent reads next, since everything the turn waited for
    /// moved to the background.
    pub(super) cleared_steer: Option<protocol::SteerId>,
    /// The steer the user asked to send now, which interrupts the turn once
    /// that loses nothing.
    pub(super) interrupting_steer: Option<protocol::SteerId>,
    last_published_text: std::sync::Arc<String>,
    last_published_source: Option<(BufId, u64)>,
    pub(crate) placeholders: PlaceholderState,
    /// The user elsewhere whose request runs now, until something keeps it to
    /// give back input later.
    pub(super) sender: Option<remote_input::Sender>,
    /// Takes the queued input that comes back.
    pub(super) unqueued_by: Option<remote_input::Sender>,
}

/// A temporary prompt editor can roll back without making its filter text
/// an undo step or losing embedded attachment positions.
pub(crate) struct PromptDraft {
    source_tick: u64,
    text: AttachedText,
    cursor: usize,
    from_paste: bool,
    history: crate::smelt_edit::UndoHistory,
}

pub(super) struct PendingPromptRecovery {
    pub(super) from_queue: bool,
    replay: crate::input::PromptReplay,
    skip_shell_escape: bool,
    removed: Option<RemovedPromptRange>,
    /// Who sent it from elsewhere.
    pub(super) sender: Option<remote_input::Sender>,
}

struct RemovedPromptRange {
    start: usize,
    text: AttachedText,
    buffer_id: BufId,
    source_tick: u64,
}

impl PendingPromptRecovery {
    pub(super) fn for_request(replay: crate::input::PromptReplay, from_queue: bool) -> Self {
        Self {
            from_queue,
            replay,
            // Accepted model input must not become a shell command on retry.
            skip_shell_escape: true,
            removed: None,
            sender: None,
        }
    }

    pub(super) fn record_applied_edit(&mut self, buf: &Buffer) {
        if let Some(removed) = self.removed.as_mut() {
            removed.buffer_id = buf.id();
            removed.source_tick = buf.source_tick();
        }
    }
}

impl PromptRuntime {
    pub(crate) fn new(
        history: History,
        input: PromptState,
        placeholders: PlaceholderState,
    ) -> Self {
        Self {
            history,
            input,
            cleared_steer: None,
            interrupting_steer: None,
            last_published_text: std::sync::Arc::default(),
            last_published_source: None,
            placeholders,
            sender: None,
            unqueued_by: None,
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

    pub(super) fn prepare_submission_recovery(
        &self,
        ctx: EditCtxRef<'_>,
        cut: &PromptCut,
        replay: crate::input::PromptReplay,
    ) -> PendingPromptRecovery {
        let removed = match cut {
            PromptCut::Clear => None,
            PromptCut::Range(range) => Some(RemovedPromptRange {
                start: smelt_buffer::text::snap(ctx.buf.source(), range.start),
                text: AttachedText::slice_of(ctx.buf.source(), &ctx.buf.attachments, range.clone()),
                buffer_id: ctx.buf.id(),
                source_tick: ctx.buf.source_tick(),
            }),
        };
        PendingPromptRecovery {
            from_queue: false,
            replay,
            skip_shell_escape: self.input.skip_shell_escape(),
            removed,
            sender: None,
        }
    }

    pub(super) fn restore_failed_submission(
        &mut self,
        ctx: &mut EditCtx<'_>,
        recovery: PendingPromptRecovery,
    ) {
        if let Some(sender) = recovery.sender {
            sender.give_back(&recovery.replay.into_attached());
            return;
        }
        let skip_shell_escape = self.input.skip_shell_escape() || recovery.skip_shell_escape;
        if let Some(removed) = recovery.removed.filter(|removed| {
            removed.buffer_id == ctx.buf.id() && removed.source_tick == ctx.buf.source_tick()
        }) {
            self.input
                .restore_removed_range(ctx, removed.start, removed.text);
        } else {
            let text = recovery.replay.into_attached();
            let cpos = text.text().len();
            self.input.restore_attached(ctx, text, cpos);
        }
        self.input.from_paste = skip_shell_escape;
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
