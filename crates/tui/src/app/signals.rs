//! The state that the UI tells Lua about, on top of what the session sends.

use super::Viewer;
use super::{TuiApp, PROMPT_WIN};
use smelt_control::Work;

impl TuiApp {
    pub(crate) fn publish_diff_signals(&mut self) {
        let vim_mode = self.vim_mode_label();
        let vim_pending = self.vim_pending_input();
        let keymap_pending = self.pending_keymap_chord();
        let stashed = self.prompt.input.has_stash();
        let empty = self.transcript.is_empty();
        let waits = self.overlays.deferred_dialogs().iter().next();
        let pending_interaction = waits.map(super::dialog::DeferredDialog::reason);
        let resizing = self.prompt_resizing();
        let signals = &mut self.core.signals;
        signals.publish_if_changed("vim_mode", vim_mode);
        signals.publish_if_changed("vim_pending_input", vim_pending);
        signals.publish_if_changed("keymap_pending", keymap_pending);
        signals.publish_if_changed("prompt_stashed", stashed);
        signals.publish_if_changed("transcript_empty", empty);
        signals.publish_if_changed("pending_interaction", pending_interaction);
        signals.publish_if_changed("prompt_resize_active", resizing);
        self.publish_work_signals();
    }

    /// Publishes what the UI makes of the work of the session.
    fn publish_work_signals(&mut self) {
        let now = self.core.clock.instant_now();
        let busy = self.core.busy.entries_snapshot();
        let Some(viewer) = self.viewer() else {
            self.core.signals.publish_if_changed("work_busy", busy);
            return;
        };
        let queue_revision = viewer.queue_revision();
        let mut work = viewer.work(now);
        // What the session does comes first.
        if let Some(label) = self.core.busy.top_label().filter(|_| !work.running) {
            let elapsed = self.core.busy.elapsed().unwrap_or_default();
            work = Work {
                state: "busy".into(),
                label,
                elapsed_ms: elapsed.as_millis() as u64,
                ..Work::default()
            };
        }
        let signals = &mut self.core.signals;
        signals.publish_if_changed("work_busy", busy);
        signals.publish_if_changed("prompt_queue_revision", queue_revision);
        signals.publish_if_changed("tps", work.tokens_per_second.unwrap_or(0.0));
        signals.publish_if_changed("work_state", work.state);
        signals.publish_if_changed("work_label", work.label);
        signals.publish_if_changed("work_elapsed_ms", work.elapsed_ms);
        signals.publish_if_changed("work_outcome", work.outcome.unwrap_or_default());
        let foreground = work.foreground;
        let (count, waited_ms) = foreground.map_or((0, 0), |it| (it.count, it.waited_ms));
        signals.publish_if_changed("work_foreground_count", count);
        signals.publish_if_changed("work_foreground_elapsed_ms", waited_ms);
        let retry = work.retry;
        let (attempt, remaining_ms) = retry.map_or((0, 0), |it| (it.attempt, it.remaining_ms));
        signals.publish_if_changed("work_retry_attempt", attempt);
        signals.publish_if_changed("work_retry_remaining_ms", remaining_ms);
    }

    /// Publishes what the session is like.
    pub(super) fn publish_status_signals(&mut self) {
        let status = self.session_status();
        let snapshot = self.viewer().and_then(Viewer::status).cloned();
        let signals = &mut self.core.signals;
        let model = status.active_model.map(|model| model.key);
        signals.publish_if_changed("model", model);
        signals.publish_if_changed("mode", status.mode);
        signals.publish_if_changed("reasoning", status.reasoning);
        signals.publish_if_changed("mode_pending", status.mode_pending);
        signals.publish_if_changed("reasoning_pending", status.reasoning_pending);
        signals.publish_if_changed("fast_mode", status.fast_mode);
        let Some(snapshot) = snapshot else {
            return;
        };
        let session = snapshot.report.session;
        let slug = session.slug.unwrap_or_default();
        // The label is the slug to show: empty when there is nothing to see.
        let task_label = match slug.trim() {
            "" => String::new(),
            _ => slug.clone(),
        };
        signals.publish_if_changed("cwd", snapshot.report.workspace.cwd);
        signals.publish_if_changed("session_title", session.title.unwrap_or_default());
        signals.publish_if_changed("session_slug", slug);
        signals.publish_if_changed("task_label", task_label);
    }

    fn pending_keymap_chord(&self) -> String {
        self.timers
            .pending_chord
            .as_ref()
            .map(|pending| crate::keymap::display_chord_sequence(&pending.tokens().concat()))
            .unwrap_or_default()
    }

    /// Publish where the focused window's cursor and viewport are. Their rows
    /// and columns follow edits only once the window is laid out for the
    /// frame, so the render loop calls this after syncing the views.
    pub(crate) fn publish_view_signals(&mut self, has_prompt_cursor: bool) {
        let attachment = has_prompt_cursor
            .then(|| self.prompt_attachment_position())
            .flatten();
        self.core
            .signals
            .publish_if_changed("prompt_attachment", attachment);
        let cursor = self.focused_cursor_pos();
        let viewport = self.focused_viewport_pos();
        self.core.signals.publish_if_changed("cursor_pos", cursor);
        self.core
            .signals
            .publish_if_changed("viewport_pos", viewport);
    }

    fn prompt_attachment_position(&self) -> Option<smelt_core::signals::AttachmentPosition> {
        let win = self.prompt_win();
        let buf = self.prompt_buf();
        let attachment = self.prompt_attachment_at_cursor()?;
        let rect = self.ui.split_rect(PROMPT_WIN)?;
        let (row, col) = win.caret_position(buf, rect.width, rect.height)?;
        Some(smelt_core::signals::AttachmentPosition {
            key: attachment.content_key(),
            row: rect.y + row,
            col: rect.x + col,
            screen: self.ui.terminal_size(),
        })
    }

    /// User-facing vim mode label for the focused surface - or empty
    /// when no vim-enabled surface owns input. The Lua statusline reads
    /// it from the `vim_mode` signal.
    fn vim_mode_label(&self) -> String {
        let Some(mode) = self.focused_vim_mode() else {
            return String::new();
        };
        match mode {
            smelt_edit::VimMode::Insert => "INSERT",
            smelt_edit::VimMode::Visual => "VISUAL",
            smelt_edit::VimMode::VisualLine => "V-LINE",
            smelt_edit::VimMode::Normal => "NORMAL",
        }
        .into()
    }

    fn vim_pending_input(&self) -> String {
        self.ui
            .focused_window()
            .and_then(|w| w.vim_pending_input())
            .unwrap_or_default()
    }

    /// Cursor position of the focused window, published as `cursor_pos`.
    /// Returns the default `(0, 0, 0)` when no focused window has lines.
    fn focused_cursor_pos(&self) -> smelt_core::signals::CursorPos {
        let Some(w) = self.ui.focused_window() else {
            return smelt_core::signals::CursorPos::default();
        };
        let Some(buf) = self.ui.buf(w.buf) else {
            return smelt_core::signals::CursorPos::default();
        };
        let total = buf.line_count();
        if total == 0 {
            return smelt_core::signals::CursorPos::default();
        }
        let line_idx = w.cursor_abs_row();
        let scroll_pct = if total <= 1 {
            100u8
        } else {
            ((line_idx * 100) / (total.saturating_sub(1) as u64)).min(100) as u8
        };
        let scrollbar = w.viewport.and_then(|viewport| viewport.scrollbar);
        let above = scrollbar.map_or(0, |scrollbar| scrollbar.rows_above());
        smelt_core::signals::CursorPos {
            line: (above.saturating_add(line_idx) as u32) + 1,
            col: (w.cursor_col() as u32) + 1,
            scroll_pct,
        }
    }

    /// Viewport position of the focused window, published as `viewport_pos`.
    /// Row-backed transcript views report progress through their full logical extent.
    fn focused_viewport_pos(&self) -> smelt_core::signals::ViewportPos {
        let Some(w) = self.ui.focused_window() else {
            return smelt_core::signals::ViewportPos::default();
        };
        let Some(buf) = self.ui.buf(w.buf) else {
            return smelt_core::signals::ViewportPos::default();
        };
        let metrics = match w.viewport.and_then(|viewport| viewport.scrollbar) {
            Some(bar) => bar.metrics(w.scroll_top()),
            None => smelt_edit::ViewportMetrics::new(
                w.scroll_top(),
                w.scroll_row_total(buf),
                w.viewport.map_or(1, |viewport| viewport.rect.height),
            ),
        };
        smelt_core::signals::ViewportPos {
            scroll_pct: metrics.scroll_pct,
        }
    }
}
