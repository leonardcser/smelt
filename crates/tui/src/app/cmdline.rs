//! Nvim-style status input: a Buffer-backed modal overlay with history and Tab completion.

use crate::app::{
    cmdline_history::{command_history_kind, CommandHistory},
    search::SearchDirection,
    CommandAction, TuiApp,
};

use crate::smelt_edit::Anchor;
use crate::smelt_edit::BufCreateOpts;
use crate::smelt_edit::UiHost;
use crate::smelt_edit::{Constraint, LayoutTree, Overlay, WinId, WindowConfig};
use crossterm::event::{Event, KeyCode, KeyEvent};

/// Prefix glyph; cursor and editing clamp past the one-cell prefix so it cannot be deleted.
const PREFIX_LEN: u16 = 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CmdlineMode {
    #[default]
    Command,
    Search {
        target: crate::smelt_edit::WinId,
        direction: SearchDirection,
    },
}

impl CmdlineMode {
    fn prefix(self) -> &'static str {
        match self {
            Self::Command => ":",
            Self::Search {
                direction: SearchDirection::Forward,
                ..
            } => "/",
            Self::Search {
                direction: SearchDirection::Backward,
                ..
            } => "?",
        }
    }
}

/// Cmdline state persisted across open/close cycles.
#[derive(Default)]
pub(crate) struct CmdlineState {
    pub(crate) mode: CmdlineMode,
    pub(crate) history: CommandHistory,
    /// Index into filtered history while browsing with Up/Down; `None` otherwise.
    pub(crate) history_browse: Option<usize>,
    /// Live input snapshot saved when history browsing begins; restored on Down past the newest entry.
    pub(crate) history_stash: String,
    /// Visible command-name completion opened explicitly by Tab. Dropped on close
    /// or text mutation so the next Tab re-ranks against the new query.
    pub(crate) completer: Option<CmdlineCompleter>,
}

/// Visible completer for the `:` cmdline. Holds ranked command candidates,
/// the text typed before completion, the current selection, and the picker
/// leaf that renders the list.
///
/// Like nvim's wildmenu, the selection previews in the cmdline and cycles
/// through every candidate and then back to the typed text (`selected: None`).
pub(crate) struct CmdlineCompleter {
    pub(crate) items: Vec<CmdlineCompletionItem>,
    pub(crate) typed: String,
    pub(crate) selected: Option<usize>,
    pub(crate) picker: WinId,
}

impl CmdlineCompleter {
    /// Move the selection by `delta` through the candidates plus the typed
    /// text, wrapping at both ends.
    pub(crate) fn step(&mut self, delta: isize) {
        let states = self.items.len() + 1;
        let current = self.selected.unwrap_or(self.items.len());
        let next = (current as isize + delta).rem_euclid(states as isize) as usize;
        self.selected = (next < self.items.len()).then_some(next);
    }

    /// Cmdline text for the current selection.
    pub(crate) fn shown_text(&self) -> &str {
        self.selected
            .and_then(|i| self.items.get(i))
            .map_or(self.typed.as_str(), |item| item.label.as_str())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CmdlineCompletionItem {
    pub(crate) label: String,
    pub(crate) description: Option<String>,
}

enum CmdlineInputAction {
    Cancel,
    Submit,
    CloseIfEmpty,
    HistoryPrevious,
    HistoryNext,
    CompleteOpenOrNext,
    /// Completion keys that fall back to their line-editing meaning while the
    /// completer is closed.
    WhileCompleting(CompletionKey),
    Edit(crate::line_input::EditCommand),
}

#[derive(Clone, Copy)]
enum CompletionKey {
    Next,
    Previous,
    Accept,
    Revert,
}

impl CmdlineInputAction {
    fn from_key(key: KeyEvent) -> Option<Self> {
        use crossterm::event::KeyModifiers as M;
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) | (KeyCode::Char('c'), M::CONTROL) => Some(Self::Cancel),
            (KeyCode::Enter, _) => Some(Self::Submit),
            (KeyCode::Backspace, _) | (KeyCode::Char('w'), M::CONTROL) => Some(Self::CloseIfEmpty),
            (KeyCode::Up, _) => Some(Self::HistoryPrevious),
            (KeyCode::Down, _) => Some(Self::HistoryNext),
            (KeyCode::Tab, _) => Some(Self::CompleteOpenOrNext),
            (KeyCode::Char('j' | 'n'), M::CONTROL) => {
                Some(Self::WhileCompleting(CompletionKey::Next))
            }
            (KeyCode::BackTab, _) | (KeyCode::Char('k' | 'p'), M::CONTROL) => {
                Some(Self::WhileCompleting(CompletionKey::Previous))
            }
            (KeyCode::Char('y'), M::CONTROL) => Some(Self::WhileCompleting(CompletionKey::Accept)),
            (KeyCode::Char('e'), M::CONTROL) => Some(Self::WhileCompleting(CompletionKey::Revert)),
            _ => crate::line_input::command_for_key(key).map(Self::Edit),
        }
    }
}

fn cmdline_picker_item(item: &CmdlineCompletionItem) -> crate::picker::PickerItem {
    let mut row = crate::picker::PickerItem::new(item.label.clone());
    if let Some(desc) = item.description.as_deref() {
        row = row.with_description(desc.to_string());
    }
    row
}

impl TuiApp {
    pub(crate) fn cmdline_is_focused(&self) -> bool {
        self.well_known
            .cmdline
            .is_some_and(|win| self.ui.focus() == Some(win))
    }

    pub(crate) fn open_cmdline(&mut self) {
        self.open_status_input(CmdlineMode::Command);
    }

    pub(crate) fn open_search_cmdline(
        &mut self,
        target: crate::smelt_edit::WinId,
        direction: SearchDirection,
    ) {
        if self.well_known.cmdline.is_some() {
            return;
        }
        self.begin_live_search(target, direction);
        self.open_status_input(CmdlineMode::Search { target, direction });
    }

    fn open_status_input(&mut self, mode: CmdlineMode) {
        if self.well_known.cmdline.is_some() {
            return;
        }
        self.overlays.begin_cmdline(mode);
        let prefix = mode.prefix();

        let buf = self.buf_create(BufCreateOpts::default());
        if let Some(b) = self.buf_mut(buf) {
            b.set_all_lines(vec![prefix.to_string()]);
        }

        let Some(win) = self.win_open_split(buf, WindowConfig::default()) else {
            return;
        };
        if let Some(w) = self.win_mut(win) {
            w.set_cursor_col_single_line(PREFIX_LEN);
            w.pin_scroll(0);
        }

        let layout = LayoutTree::vbox(vec![(
            Constraint::Length(1),
            LayoutTree::hbox(vec![(Constraint::Percentage(100), LayoutTree::leaf(win))]),
        )]);
        let _ = self
            .overlay_open(Overlay::new(layout, Anchor::ScreenBottom { above_rows: 0 }).modal(true));

        self.set_focus(win);
        self.well_known.cmdline = Some(win);
        self.cmdline_apply_status_bg();
    }

    /// Re-applied after every payload mutation: `Buffer::set_lines` wipes decorations in the replaced range.
    fn cmdline_apply_status_bg(&mut self) {
        let Some(win) = self.well_known.cmdline else {
            return;
        };
        let Some(buf_id) = self.ui.win(win).map(|w| w.buf) else {
            return;
        };
        let bg = self.ui.theme().get("SmeltStatusBg").bg;
        let Some(bg) = bg else { return };
        if let Some(b) = self.ui.buf_mut(buf_id) {
            b.set_decoration(
                0,
                smelt_buffer::buffer::LineDecoration {
                    fill_bg: Some(bg),
                    ..Default::default()
                },
            );
        }
    }

    pub(crate) fn close_cmdline(&mut self) {
        self.cmdline_close_completer();
        if let Some(win) = self.well_known.cmdline.take() {
            self.close_overlay_leaf(win);
        }
        let _ = self.overlays.reset_cmdline();
    }

    fn cmdline_close_completer(&mut self) {
        if let Some(win) = self.overlays.dismiss_cmdline_completer() {
            self.close_overlay_leaf(win);
        }
    }

    fn cmdline_completer_open(&self) -> bool {
        self.overlays.cmdline_completer_is_open()
    }

    fn cmdline_text(&self) -> String {
        let Some(win) = self.well_known.cmdline else {
            return String::new();
        };
        let buf_id = self.ui.win(win).map(|w| w.buf);
        let line = buf_id
            .and_then(|b| self.ui.buf(b))
            .and_then(|b| b.get_line(0).map(|s| s.to_string()))
            .unwrap_or_default();
        let prefix = self.overlays.cmdline_mode().prefix();
        line.strip_prefix(prefix).unwrap_or(&line).to_string()
    }

    fn cmdline_set_payload(&mut self, payload: &str, cursor_in_payload: usize) {
        let Some(win) = self.well_known.cmdline else {
            return;
        };
        let prefix = self.overlays.cmdline_mode().prefix();
        let new_line = format!("{prefix}{payload}");
        if let Some(buf_id) = self.ui.win(win).map(|w| w.buf) {
            if let Some(b) = self.ui.buf_mut(buf_id) {
                b.set_lines(0, 1, vec![new_line.clone()]);
            }
        }
        if let Some(w) = self.ui.win_mut(win) {
            w.set_cursor_byte_single_line(&new_line, prefix.len() + cursor_in_payload);
        }
        self.cmdline_apply_status_bg();
    }

    fn cmdline_edit(&self) -> crate::line_input::LineEdit {
        let payload = self.cmdline_text();
        let prefix_len = self.overlays.cmdline_mode().prefix().len();
        let (cursor, anchor) = self
            .well_known
            .cmdline
            .and_then(|win| self.ui.win(win))
            .map(|w| {
                (
                    w.cpos().saturating_sub(prefix_len),
                    w.selection_anchor().map(|a| a.saturating_sub(prefix_len)),
                )
            })
            .unwrap_or((0, None));
        crate::line_input::LineEdit::with_selection(payload, cursor, anchor)
    }

    /// Handles an event for a focused cmdline; `Some(true)` → quit, `Some(false)` → handled, `None` → unrecognised.
    pub(crate) fn cmdline_handle_event(&mut self, ev: Event) -> Option<bool> {
        match ev {
            Event::Paste(data) => {
                self.cmdline_apply_edit(crate::line_input::EditCommand::InsertText(data));
                Some(false)
            }
            Event::Key(k) => self.cmdline_handle_key(k),
            _ => None,
        }
    }

    /// Handles a keystroke for a focused cmdline; `Some(true)` → quit, `Some(false)` → handled, `None` → unrecognised.
    pub(crate) fn cmdline_handle_key(&mut self, k: KeyEvent) -> Option<bool> {
        match CmdlineInputAction::from_key(k)? {
            CmdlineInputAction::Cancel => {
                if self.cmdline_completer_open() {
                    self.cmdline_revert_completion();
                    return Some(false);
                }
                if matches!(self.overlays.cmdline_mode(), CmdlineMode::Search { .. }) {
                    self.cancel_live_search(true);
                }
                self.close_cmdline();
                Some(false)
            }
            CmdlineInputAction::Submit => Some(self.cmdline_submit()),
            CmdlineInputAction::CloseIfEmpty if self.cmdline_text().is_empty() => {
                if matches!(self.overlays.cmdline_mode(), CmdlineMode::Search { .. }) {
                    self.cancel_live_search(true);
                }
                self.close_cmdline();
                Some(false)
            }
            CmdlineInputAction::CloseIfEmpty => {
                let command = crate::line_input::command_for_key(k)?;
                self.cmdline_apply_edit(command);
                Some(false)
            }
            CmdlineInputAction::HistoryPrevious => {
                if self.cmdline_completer_open() {
                    self.cmdline_complete_step(-1);
                } else {
                    self.cmdline_history_up();
                }
                Some(false)
            }
            CmdlineInputAction::HistoryNext => {
                if self.cmdline_completer_open() {
                    self.cmdline_complete_step(1);
                } else {
                    self.cmdline_history_down();
                }
                Some(false)
            }
            CmdlineInputAction::CompleteOpenOrNext => {
                if self.cmdline_completer_open() {
                    self.cmdline_complete_step(1);
                } else {
                    self.cmdline_open_completer();
                }
                Some(false)
            }
            CmdlineInputAction::WhileCompleting(key) if self.cmdline_completer_open() => {
                match key {
                    CompletionKey::Next => self.cmdline_complete_step(1),
                    CompletionKey::Previous => self.cmdline_complete_step(-1),
                    CompletionKey::Accept => self.cmdline_close_completer(),
                    CompletionKey::Revert => self.cmdline_revert_completion(),
                }
                Some(false)
            }
            CmdlineInputAction::WhileCompleting(_) => {
                if let Some(command) = crate::line_input::command_for_key(k) {
                    self.cmdline_apply_edit(command);
                }
                Some(false)
            }
            CmdlineInputAction::Edit(command) => {
                self.cmdline_apply_edit(command);
                Some(false)
            }
        }
    }

    fn cmdline_apply_edit(&mut self, command: crate::line_input::EditCommand) {
        let mut edit = self.cmdline_edit();
        let old_text = edit.text().to_string();
        let Some(buf) = self
            .well_known
            .cmdline
            .and_then(|win| self.ui.win(win))
            .map(|w| w.buf)
            .and_then(|buf| self.ui.buf_mut(buf))
        else {
            return;
        };
        edit.apply(command, &mut buf.history);
        let text = edit.text().to_string();
        let cursor = edit.cursor();
        let selection_anchor = edit.selection_anchor();
        self.cmdline_set_payload(&text, cursor);
        if let Some(win) = self.well_known.cmdline {
            if let Some(w) = self.ui.win_mut(win) {
                let prefix_len = self.overlays.cmdline_mode().prefix().len();
                w.set_selection_anchor(selection_anchor.map(|a| prefix_len + a));
            }
        }
        if text != old_text {
            self.cmdline_close_completer();
            self.overlays.reset_cmdline_history_browse();
            self.cmdline_search_text_changed(text);
        }
    }

    fn cmdline_search_text_changed(&mut self, text: String) {
        if let CmdlineMode::Search { target, direction } = self.overlays.cmdline_mode() {
            self.update_live_search(target, direction, text);
        }
    }

    fn active_history(&self) -> Vec<String> {
        let payload = self.cmdline_text();
        self.overlays
            .matching_cmdline_history(command_history_kind(self.overlays.cmdline_mode(), &payload))
    }

    fn cmdline_history_up(&mut self) {
        let current = self.cmdline_text();
        let history = self.active_history();
        let owned =
            super::cmdline_edit::history_up(&history, self.overlays.cmdline_history_browse())
                .into_owned();
        self.apply_history_step(owned, current);
    }

    fn cmdline_history_down(&mut self) {
        let stash = self.overlays.cmdline_history_stash().to_string();
        let history = self.active_history();
        let owned = super::cmdline_edit::history_down(
            &history,
            self.overlays.cmdline_history_browse(),
            &stash,
        )
        .into_owned();
        self.apply_history_step(owned, String::new());
    }

    /// Apply the result of a history-navigation step (Up/Down) back to live
    /// cmdline state. `current_for_stash` is the live payload that should
    /// be saved when `stash_current` is true (Up from a fresh state).
    fn apply_history_step(
        &mut self,
        step: super::cmdline_edit::HistoryStepOwned,
        current_for_stash: String,
    ) {
        use super::cmdline_edit::HistoryStepOwned;
        match step {
            HistoryStepOwned::NoHistory | HistoryStepOwned::Boundary => {}
            HistoryStepOwned::Browse {
                idx,
                entry,
                stash_current,
            } => {
                self.overlays
                    .apply_cmdline_history_browse(idx, stash_current.then_some(current_for_stash));
                let cursor = entry.len();
                self.cmdline_set_payload(&entry, cursor);
                self.cmdline_close_completer();
                self.cmdline_search_text_changed(entry);
            }
            HistoryStepOwned::Restore { stash } => {
                self.overlays.restore_cmdline_history_stash();
                let cursor = stash.len();
                self.cmdline_set_payload(&stash, cursor);
                self.cmdline_close_completer();
                self.cmdline_search_text_changed(stash);
            }
        }
    }

    fn cmdline_submit(&mut self) -> bool {
        let line = self.cmdline_text();
        let mode = self.overlays.cmdline_mode();
        match mode {
            CmdlineMode::Command => {
                let kind = command_history_kind(mode, &line);
                self.overlays.push_cmdline_history(kind, line.clone());
                self.close_cmdline();
                if line.is_empty() {
                    return false;
                }
                let action = crate::commands::run_command_with_context(
                    self,
                    &format!(":{line}"),
                    crate::commands::CommandContext::cmdline(),
                );
                match action {
                    CommandAction::Exec(handle) => {
                        self.overlays.install_execution(handle);
                        false
                    }
                    CommandAction::Continue => self.pending_quit,
                }
            }
            CmdlineMode::Search { target, direction } => {
                let kind = command_history_kind(mode, &line);
                self.overlays.push_cmdline_history(kind, line.clone());
                self.close_cmdline();
                self.confirm_live_search(target, direction, line);
                false
            }
        }
    }

    /// Step the completion selection and preview it in the cmdline.
    fn cmdline_complete_step(&mut self, delta: isize) {
        let Some((picker, selected, text)) = self.overlays.step_cmdline_completion(delta) else {
            return;
        };
        crate::picker::set_selection(self, picker, selected);
        let cursor = text.len();
        self.cmdline_set_payload(&text, cursor);
    }

    /// Close the completer and restore the text typed before completion.
    fn cmdline_revert_completion(&mut self) {
        let typed = self.overlays.cmdline_completion_typed();
        self.cmdline_close_completer();
        if let Some(typed) = typed {
            let cursor = typed.len();
            self.cmdline_set_payload(&typed, cursor);
        }
    }

    fn cmdline_open_completer(&mut self) {
        if !matches!(self.overlays.cmdline_mode(), CmdlineMode::Command) {
            return;
        }
        let typed = self.cmdline_text();
        let items = self.lua.command_completion_items();
        let ranked: Vec<CmdlineCompletionItem> = if typed.is_empty() {
            items
                .into_iter()
                .map(|item| CmdlineCompletionItem {
                    label: item.name,
                    description: item.description,
                })
                .collect()
        } else {
            let labels: Vec<&str> = items.iter().map(|item| item.name.as_str()).collect();
            smelt_core::fuzzy::fuzzy_rank(&typed, &labels, smelt_core::fuzzy::CaseMatching::Smart)
                .into_iter()
                .map(|i| CmdlineCompletionItem {
                    label: items[i].name.clone(),
                    description: items[i].description.clone(),
                })
                .collect()
        };
        if let [only] = ranked.as_slice() {
            let cursor = only.label.len();
            self.cmdline_set_payload(&only.label, cursor);
            return;
        }
        let Some(best) = ranked.first().map(|item| item.label.clone()) else {
            return;
        };

        let picker_items = ranked.iter().map(cmdline_picker_item).collect();
        let Some(picker) = crate::picker::open(
            self,
            picker_items,
            0,
            crate::picker::PickerPlacement::CmdlineDocked { max_rows: 8 },
            crate::picker::PickerOptions {
                header: None,
                focusable: false,
                blocks_agent: false,
                owned_by: crate::smelt_edit::Owner::Host,
            },
        ) else {
            return;
        };
        self.overlays
            .install_cmdline_completer(ranked, typed, picker);
        let cursor = best.len();
        self.cmdline_set_payload(&best, cursor);
    }
}
