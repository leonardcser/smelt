//! Plugin editor windows: windows a plugin opens with
//! `surface = "editable_text"`. They edit multi-line text with the prompt's
//! editing (`crate::text_edit`), Vim and undo included, and report edits
//! through their `text_changed` and `submit` events.

use crate::app::TuiApp;
use crate::keymap::TextAction;
use crate::smelt_edit::{Clipboard, Payload, Status, VimMode, WinEvent, WinId};
use crate::text_edit::{self, EditCtx, Outcome};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

impl TuiApp {
    /// Whether `win` is a plugin editor: editable text that no built-in
    /// surface, such as the prompt or an input, owns.
    pub(crate) fn is_editor(&self, win: WinId) -> bool {
        win != crate::app::PROMPT_WIN
            && self.ui.base_scope(win).is_none()
            && self
                .ui
                .win(win)
                .is_some_and(|w| w.surface().is_editable_text())
            && self
                .ui
                .win(win)
                .and_then(|w| self.ui.buf(w.buf))
                .is_some_and(|b| !b.readonly)
    }

    /// The focused window, when it is a plugin editor.
    pub(crate) fn focused_editor(&self) -> Option<WinId> {
        self.ui.focus().filter(|&win| self.is_editor(win))
    }

    /// Whether the focused editor's Vim has a count or operator pending,
    /// which takes the next plain key before any binding.
    pub(crate) fn editor_vim_owns_key(&self, key: KeyEvent) -> bool {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return false;
        }
        self.focused_editor()
            .and_then(|win| self.ui.win(win))
            .is_some_and(|w| w.vim_has_pending_input())
    }

    /// Run editing action `action` in editor `win`.
    pub(crate) fn run_editor_action(&mut self, win: WinId, action: TextAction) {
        let now = self.core.clock.instant_now();
        self.edit_in(win, |ctx, clipboard| {
            text_edit::run_action(ctx, action, clipboard, now)
        });
    }

    /// Give the focused editor a key or paste that no binding took: Vim,
    /// then pasted text, then a typed character. Esc in idle Vim Normal mode
    /// passes on, so it can close the editor's dialog.
    pub(crate) fn dispatch_editor_event(&mut self, ev: &Event) -> Status {
        let Some(win) = self.focused_editor() else {
            return Status::Ignored;
        };
        if let Event::Key(KeyEvent {
            code: KeyCode::Esc, ..
        }) = ev
        {
            let idle_normal = self.ui.win(win).is_some_and(|w| {
                !w.vim_enabled() || (w.vim_mode() == VimMode::Normal && w.vim_state().is_idle())
            });
            if idle_normal {
                return Status::Ignored;
            }
        }
        let now = self.core.clock.instant_now();
        match self.edit_in(win, |ctx, clipboard| {
            text_edit::handle_event(ctx, ev, clipboard, now)
        }) {
            Outcome::Ignored => Status::Ignored,
            _ => Status::Consumed,
        }
    }

    /// Run `edit` on editor `win`, then keep its cursor in view and fire
    /// `text_changed` when the text changed, or `submit` when Vim asked.
    fn edit_in(
        &mut self,
        win: WinId,
        edit: impl FnOnce(&mut EditCtx<'_>, &mut Clipboard) -> Outcome,
    ) -> Outcome {
        let Some(buf_id) = self.ui.win(win).map(|w| w.buf) else {
            return Outcome::Ignored;
        };
        let (w, b) = self.ui.win_and_buf_mut(win, buf_id);
        let (Some(w), Some(b)) = (w, b) else {
            return Outcome::Ignored;
        };
        let mut ctx = EditCtx { buf: b, win: w };
        let tick = ctx.buf.source_tick();
        let outcome = edit(&mut ctx, &mut self.core.clipboard);
        match outcome {
            Outcome::CenterScroll => ctx.win.pending_recenter = true,
            Outcome::PanColumns(delta) => {
                let cols = ctx.win.viewport.map(|v| v.content_width).unwrap_or(0);
                ctx.win.pan_by_columns(delta, cols);
            }
            _ => {}
        }
        let width = ctx.win.viewport.map_or(80, |v| v.content_width);
        let rows = ctx.win.viewport.map_or(0, |v| v.rect.height);
        ctx.buf.sync_after_edit(width);
        ctx.win.ensure_layout(ctx.buf, width);
        ctx.win.resync(ctx.buf, rows);
        let edited = ctx.buf.source_tick() != tick;
        if edited {
            self.fire_editor_event(win, WinEvent::TextChanged);
        }
        if outcome == Outcome::Submit {
            self.fire_editor_event(win, WinEvent::Submit);
        }
        outcome
    }

    /// Fire `event` on editor `win`, with its text when a listener reads it.
    fn fire_editor_event(&mut self, win: WinId, event: WinEvent) {
        let listeners = self.ui.win_event_callbacks(win, event);
        if listeners.is_empty() {
            return;
        }
        let payload = if listeners
            .iter()
            .any(|listener| self.lua.reads_payload(listener))
        {
            let Some(text) = self
                .ui
                .win(win)
                .and_then(|w| self.ui.buf(w.buf))
                .map(|b| std::sync::Arc::new(b.full_text().into_owned()))
            else {
                return;
            };
            Payload::Text { content: text }
        } else {
            Payload::None
        };
        self.ui
            .fire_win_event(win, event, payload, &mut self.lua.ui_callback());
    }
}
