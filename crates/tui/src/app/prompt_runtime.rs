use crate::input::History;
use crossterm::event::Event;

use super::queue::{QueueStage, QueuedInput, QueuedRow};
use super::{PlaceholderState, PromptHeightState, PromptResizeDrag};
use crate::input::{Action, PromptCut, PromptState};
use crate::smelt_edit::{AttachedText, BufId, Buffer, Clipboard, VimMode, WinId, Window};
use crate::text_edit::{EditCtx, EditCtxRef};
use smelt_harness::queue::{InputQueue, InterruptedQueue, QueueFront};
use tokio_util::sync::CancellationToken;

/// Owns prompt editing sidecars, history, queues, placeholders, and height state.
///
/// The canonical prompt buffer and window remain in `Ui`; every operation that can
/// mutate them receives the relevant prompt context explicitly.
pub(crate) struct PromptRuntime {
    history: History,
    input: PromptState,
    queues: InputQueue<QueuedInput>,
    queue_revision: u64,
    last_published_text: std::sync::Arc<String>,
    last_published_source: Option<(BufId, u64)>,
    height: PromptHeightState,
    placeholders: PlaceholderState,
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
}

struct RemovedPromptRange {
    start: usize,
    text: AttachedText,
    buffer_id: BufId,
    source_tick: u64,
}

impl PendingPromptRecovery {
    pub(super) fn for_queued_request(replay: crate::input::PromptReplay) -> Self {
        Self {
            from_queue: true,
            replay,
            // Accepted model input must not become a shell command on retry.
            skip_shell_escape: true,
            removed: None,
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
            queues: InputQueue::default(),
            queue_revision: 0,
            last_published_text: std::sync::Arc::default(),
            last_published_source: None,
            height: PromptHeightState::default(),
            placeholders,
        }
    }

    pub(crate) fn set_cwd(&mut self, cwd: std::path::PathBuf) {
        self.input.set_cwd(cwd);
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

    pub(crate) fn submit_action(
        &mut self,
        ctx: &mut EditCtx<'_>,
        stage: crate::app::QueueStage,
    ) -> Action {
        self.input.submit_action(ctx, stage)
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

    pub(crate) fn apply_cut(&mut self, ctx: &mut EditCtx<'_>, cut: PromptCut) {
        self.input.apply_cut(ctx, cut);
    }

    pub(crate) fn restore_attached(
        &mut self,
        ctx: &mut EditCtx<'_>,
        text: AttachedText,
        cpos: usize,
    ) {
        self.input.restore_attached(ctx, text, cpos);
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
        }
    }

    pub(super) fn restore_failed_submission(
        &mut self,
        ctx: &mut EditCtx<'_>,
        recovery: PendingPromptRecovery,
    ) {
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

    pub(crate) fn labelled_text(&self, ctx: EditCtxRef<'_>) -> String {
        self.input.labelled_text(ctx)
    }

    pub(crate) fn replace_labelled_text(&mut self, ctx: &mut EditCtx<'_>, text: &str) {
        self.input.replace_labelled_text(ctx, text);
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

    pub(crate) fn replace_text(&mut self, ctx: &mut EditCtx<'_>, text: String) {
        self.input.replace_text(ctx, text);
    }

    pub(crate) fn clear(&mut self, ctx: &mut EditCtx<'_>) {
        self.input.clear(ctx);
    }

    pub(crate) fn restore_from_rewind(
        &mut self,
        ctx: &mut EditCtx<'_>,
        text: String,
        images: Vec<(String, String)>,
        placement: Option<protocol::history::ImagePlacement>,
    ) {
        self.input.restore_from_rewind(ctx, text, images, placement);
    }

    pub(crate) fn stash(&mut self, ctx: &mut EditCtx<'_>) -> bool {
        self.input.stash_scope(ctx)
    }

    pub(crate) fn unstash(&mut self, ctx: &mut EditCtx<'_>) -> bool {
        self.input.restore_stash(ctx)
    }

    pub(crate) fn has_stash(&self) -> bool {
        self.input.has_stash()
    }

    pub(crate) fn skip_shell_escape(&self) -> bool {
        self.input.skip_shell_escape()
    }

    pub(crate) fn vim_enabled(&self, win: &Window) -> bool {
        self.input.vim_enabled(win)
    }

    pub(crate) fn vim_mode(&self, win: &Window) -> VimMode {
        self.input.vim_mode(win)
    }

    pub(crate) fn set_vim_mode(&mut self, win: &mut Window, mode: VimMode) {
        self.input.set_vim_mode(win, mode);
    }

    pub(crate) fn sync_display_coords(&mut self, ctx: &mut EditCtx<'_>, viewport_rows: u16) {
        crate::text_edit::sync_display_coords(ctx, viewport_rows);
    }

    #[cfg(test)]
    pub(crate) fn render_input(&self) -> &PromptState {
        &self.input
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn insert_image_for_harness(
        &mut self,
        ctx: &mut EditCtx<'_>,
        label: String,
        data_url: String,
    ) {
        self.input.insert_image(ctx, label, data_url);
    }

    pub(crate) fn push_history(&mut self, entry: String) -> Option<&str> {
        self.history.push(entry)
    }

    pub(crate) fn history(&self) -> &History {
        &self.history
    }

    pub(crate) fn try_queue_turn(&mut self, queued: QueuedInput) -> bool {
        self.try_queue(QueueStage::Turn, queued)
    }

    pub(crate) fn try_queue_request(&mut self, queued: QueuedInput) -> bool {
        self.try_queue(QueueStage::Request, queued)
    }

    fn try_queue(&mut self, stage: QueueStage, queued: QueuedInput) -> bool {
        let queued = self.queues.try_push(stage, queued);
        if queued {
            self.bump_queue_revision();
        }
        queued
    }

    pub(super) fn next_input(&self) -> QueueFront {
        self.queues.front()
    }

    pub(crate) fn finish_command_preparation(
        &mut self,
        preparation: &CancellationToken,
        mut command: Option<super::custom_commands::CustomCommand>,
    ) -> bool {
        let mut found = false;
        self.queues.update_preparing(|queued| {
            let QueuedInput::PreparingCommand {
                preparation: slot,
                sent_at_ms,
                ..
            } = queued
            else {
                return true;
            };
            if slot != preparation {
                return true;
            }
            found = true;
            let Some(command) = command.take() else {
                return false;
            };
            *queued = QueuedInput::custom_command_request(command, *sent_at_ms);
            true
        });
        if found {
            self.bump_queue_revision();
        }
        found
    }

    pub(crate) fn cancel_command_preparations(&mut self) {
        let before = self.queues.len();
        self.queues.update_preparing(|_| false);
        if self.queues.len() != before {
            self.bump_queue_revision();
        }
    }

    pub(crate) fn queue_front(&mut self, stage: QueueStage, queued: QueuedInput) {
        self.queues.push_front(stage, queued);
        self.bump_queue_revision();
    }

    pub(crate) fn pop_next_for_turn(&mut self) -> Option<(QueueStage, QueuedInput)> {
        let queued = self.queues.pop_next_for_turn();
        if queued.is_some() {
            self.bump_queue_revision();
        }
        queued
    }

    /// Moves the next turn into the active turn's next request.
    pub(crate) fn promote_turn_to_request(&mut self) -> bool {
        let promoted = self.queues.promote_turn_to_request();
        if promoted {
            self.bump_queue_revision();
        }
        promoted
    }

    /// The steers to send the active turn: every request it does not have.
    pub(crate) fn steer_requests(&mut self) -> Vec<(protocol::SteerId, protocol::StartTurnInput)> {
        self.queues.steer_requests()
    }

    pub(super) fn suspend_for_interrupt(&mut self) -> InterruptedQueue<QueuedInput> {
        if !self.queues.is_empty() {
            self.bump_queue_revision();
        }
        self.queues.take_for_interrupt()
    }

    pub(super) fn restore_after_interrupt(
        &mut self,
        interrupted: InterruptedQueue<QueuedInput>,
    ) -> bool {
        let restored = self.queues.restore_interrupted(interrupted);
        if restored {
            self.bump_queue_revision();
        }
        restored
    }

    /// Sends every queued input back toward the prompt. Returns the steers to
    /// withdraw from the engine.
    pub(crate) fn return_to_prompt(&mut self) -> Vec<protocol::SteerId> {
        for (_, queued) in self.queues.pending() {
            if let QueuedInput::PreparingCommand { preparation, .. } = queued {
                preparation.cancel();
            }
        }
        let withdraw = self.queues.withdraw_all();
        self.bump_queue_revision();
        withdraw
    }

    /// The input that returned to the prompt, once the engine answered for it.
    pub(crate) fn take_returned(&mut self) -> Vec<QueuedInput> {
        let returned = self.queues.take_returned();
        if !returned.is_empty() {
            self.bump_queue_revision();
        }
        returned
    }

    pub(crate) fn steered(&mut self, ids: &[protocol::SteerId]) -> Vec<QueuedInput> {
        let committed = self.queues.steered(ids);
        if !committed.is_empty() {
            self.bump_queue_revision();
        }
        committed
    }

    pub(crate) fn withdrawn(&mut self, ids: &[protocol::SteerId]) {
        self.queues.withdrawn(ids);
    }

    /// The active turn ended, so its steers wait for the next turn again.
    pub(crate) fn settle_turn(&mut self) {
        self.queues.settle_turn();
    }

    pub(crate) fn clear_queue(&mut self) {
        if self.queues.clear() {
            self.bump_queue_revision();
        }
    }

    pub(crate) fn queue_revision(&self) -> u64 {
        self.queue_revision
    }

    fn bump_queue_revision(&mut self) {
        self.queue_revision = self.queue_revision.wrapping_add(1);
    }

    pub(crate) fn queue_is_empty(&self) -> bool {
        self.queues.is_empty()
    }

    pub(crate) fn has_queued_request(&self) -> bool {
        self.queues.has_request()
    }

    pub(super) fn front_request_id(&self) -> Option<protocol::SteerId> {
        self.queues.request_ids().next()
    }

    pub(crate) fn front_turn_can_be_request(&self) -> bool {
        self.queues.front_turn_is_request()
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn queued_len(&self) -> usize {
        self.queues.len()
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn queued_request_len(&self) -> usize {
        self.queues.request_ids().len()
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn queued_steer_ids(&self) -> Vec<protocol::SteerId> {
        self.queues.request_ids().collect()
    }

    pub(crate) fn queued_rows(&self) -> Vec<QueuedRow> {
        self.queues
            .pending()
            .map(|(stage, input)| QueuedRow {
                stage,
                text: input.display(),
            })
            .collect()
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn queued_texts(&self) -> Vec<String> {
        self.queues
            .pending()
            .map(|(_, input)| input.display())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn queued_kinds(&self) -> Vec<String> {
        self.queues
            .pending()
            .map(|(stage, _)| stage.as_str().to_owned())
            .collect()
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

    pub(crate) fn resolve_height(&mut self, wrapped_rows: u16, terminal_height: u16) -> u16 {
        self.height.resolve_rows(wrapped_rows, terminal_height)
    }

    pub(crate) fn resize_drag(&self) -> Option<PromptResizeDrag> {
        self.height.drag()
    }

    pub(crate) fn resize_drag_to(&mut self, row: u16, terminal_height: u16) {
        self.height.resize_drag_to(row, terminal_height);
    }

    pub(crate) fn finish_resize_drag(&mut self) {
        self.height.finish_drag();
    }

    pub(crate) fn register_resize_click(
        &mut self,
        x: u16,
        y: u16,
        now: std::time::Instant,
    ) -> bool {
        self.height.register_click(x, y, now)
    }

    pub(crate) fn start_resize_drag(&mut self, row: u16, visible_rows: u16) {
        self.height.start_drag(row, visible_rows);
    }

    #[cfg(test)]
    pub(crate) fn prompt_rows_for_harness(&self) -> u16 {
        self.height.rows()
    }

    #[cfg(test)]
    pub(crate) fn manual_prompt_rows_for_harness(&self) -> Option<u16> {
        self.height.manual_rows()
    }

    #[cfg(test)]
    pub(crate) fn set_manual_prompt_rows_for_harness(&mut self, rows: Option<u16>) {
        self.height.set_manual_rows(rows);
    }

    pub(crate) fn sync_prompt_placeholder_display(&mut self) -> bool {
        self.placeholders.sync_prompt_display()
    }

    pub(crate) fn placeholder_text(&self, win: WinId) -> Option<&str> {
        self.placeholders.text(win)
    }

    pub(crate) fn set_placeholder_text(&mut self, win: WinId, text: String) {
        self.placeholders.set_text(win, text);
    }

    pub(crate) fn clear_placeholder(&mut self, win: WinId) {
        self.placeholders.clear(win);
    }

    pub(crate) fn begin_lua_placeholders(
        &self,
        ui: &mut crate::smelt_edit::Ui,
    ) -> PlaceholderState {
        self.placeholders.begin_lua_generation(ui)
    }

    pub(crate) fn swap_lua_placeholders(
        &mut self,
        placeholders: PlaceholderState,
    ) -> PlaceholderState {
        std::mem::replace(&mut self.placeholders, placeholders)
    }
}
