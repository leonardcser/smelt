//! Transcript selection and copy probes, and the oracles the selection fuzz
//! ops check: a selection stays on its text while nothing moves it, `y`
//! copies what is highlighted, `gv` brings back the text it yanked, a
//! double or triple click keeps its unit while the pointer jitters inside
//! it, and an operator and its Visual counterpart take the same range.

use super::TestApp;
use crate::smelt_edit::{DocPosition, DocRange, VimMode};
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

/// Keys the selection ops type, each one token of Vim's transcript grammar.
/// Text objects come after `v`, `V` or `y`, so sequences such as `viw`,
/// `y2ap` or `vee` come up often.
const VIM_TOKENS: &[&str] = &[
    "v", "V", "<C-v>", "<Esc>", "y", "gv", "o", "w", "b", "e", "W", "B", "E", "ge", "0", "$", "^",
    "h", "j", "k", "l", "gg", "G", "{", "}", "fe", "fo", "t ", "F ", "2", "3", "iw", "aw", "iW",
    "aW", "ip", "ap", "is", "i\"", "a\"", "i(", "a(", "i`", "a`", "ic", "ac", "il", "al", "yy",
    "<C-d>", "<C-u>", "<C-e>", "<C-y>", "zz", "H", "L",
];

/// Operator and Visual pairs that take the same range in Vim: text
/// objects, inclusive motions, and linewise motions against `V`.
const AGREEMENT_PAIRS: &[(&str, &str)] = &[
    ("iw", "viw"),
    ("aw", "vaw"),
    ("iW", "viW"),
    ("aW", "vaW"),
    ("ip", "vip"),
    ("ap", "vap"),
    ("i\"", "vi\""),
    ("a\"", "va\""),
    ("i(", "vi("),
    ("a(", "va("),
    ("i`", "vi`"),
    ("a`", "va`"),
    ("ic", "vic"),
    ("ac", "vac"),
    ("il", "vil"),
    ("al", "val"),
    ("e", "ve"),
    ("E", "vE"),
    ("fe", "vfe"),
    ("te", "vte"),
    ("j", "Vj"),
    ("k", "Vk"),
    ("G", "VG"),
    ("gg", "Vgg"),
];

/// What `gv` must bring back: the text a Visual `y` copied.
#[derive(Debug, Clone)]
struct YankedVisual {
    text: String,
    mode: VimMode,
    /// A resize since the yank: a linewise selection takes whole rows, so
    /// its text changes with the width.
    resized: bool,
}

/// A press in progress and the unit a double or triple click selected.
#[derive(Debug, Clone, Default)]
struct PointerState {
    /// The screen cell of the press and every drag after it, while the
    /// button is down.
    cell: Option<(u16, u16)>,
    /// The text of the word or line a multi-click selected.
    unit_text: Option<String>,
}

#[derive(Debug, Default)]
pub(super) struct TranscriptSelectionProbeState {
    pointer: PointerState,
    yanked: Option<YankedVisual>,
}

impl TestApp {
    /// The text the transcript selection copies now, as `y` would, without
    /// copying it. `None` without a selection.
    pub(crate) fn transcript_selection_copy(&mut self) -> Option<String> {
        let range = self.transcript_highlighted_range()?;
        self.transcript_copy_of(range)
    }

    /// The range the transcript highlights as selected.
    fn transcript_highlighted_range(&self) -> Option<DocRange> {
        let win = self.tui.transcript_win();
        let buf = self.tui.ui.buf(win.buf)?;
        win.row_selection_anchor_range(buf)
    }

    fn transcript_copy_of(&mut self, range: DocRange) -> Option<String> {
        self.transcript_copy_with(range, crate::smelt_edit::BlockMarkdown::default())
    }

    fn transcript_copy_with(
        &mut self,
        range: DocRange,
        markdown: crate::smelt_edit::BlockMarkdown,
    ) -> Option<String> {
        self.tui
            .with_display_document_for_win(crate::app::TRANSCRIPT_WIN, |document| {
                document.copy_range(range, markdown)
            })
            .flatten()
            .map(|copy| copy.clipboard)
    }

    /// The text the last copy wrote to the clipboard.
    pub(crate) fn transcript_last_copy(&self) -> Option<String> {
        self.tui
            .core
            .clipboard
            .kill_ring
            .last_clipboard_write()
            .map(str::to_owned)
    }

    fn transcript_selection_state(&self) -> crate::smelt_edit::DocumentViewState {
        self.tui.transcript_win().document_view_state()
    }

    fn transcript_vim_mode(&self) -> VimMode {
        self.tui.transcript_win().vim_mode()
    }

    fn transcript_visual(&self) -> bool {
        matches!(
            self.transcript_vim_mode(),
            VimMode::Visual | VimMode::VisualLine
        )
    }

    /// Runs `op`, which must leave a Visual selection where it is, then
    /// renders and checks the selection still copies the same text.
    pub fn transcript_selection_neutral(&mut self, resize: bool, op: impl FnOnce(&mut Self)) {
        if resize {
            if let Some(yanked) = self.transcript_scroll_probe.selection.yanked.as_mut() {
                yanked.resized = true;
            }
        }
        let held = self
            .transcript_scroll_probe
            .selection
            .pointer
            .cell
            .is_some();
        let mode = self.transcript_vim_mode();
        let checked = !held
            && match mode {
                VimMode::Visual => true,
                VimMode::VisualLine => !resize,
                _ => false,
            };
        let before = checked.then(|| self.transcript_selection_copy()).flatten();
        op(self);
        self.transcript_scroll_probe_render();
        if let Some(before) = before {
            assert_eq!(
                self.transcript_vim_mode(),
                mode,
                "a selection-neutral op left Visual mode"
            );
            let after = self.transcript_selection_copy();
            assert_eq!(
                after.as_deref(),
                Some(before.as_str()),
                "a selection-neutral op changed the text of the {mode:?} selection"
            );
        }
        self.assert_transcript_pointer_unit();
    }

    /// Records that `op` may move or end the selection, so `gv` no longer
    /// has a known text to bring back.
    fn transcript_selection_forget_yank(&mut self) {
        self.transcript_scroll_probe.selection.yanked = None;
    }

    /// Another pointer gesture or a key ends what the selection ops hold:
    /// the press, its unit, and the text `gv` brings back.
    pub fn transcript_selection_interrupt(&mut self) {
        self.transcript_scroll_probe.selection = Default::default();
    }

    /// Checks after every op: marks lie on their rows, and a held
    /// multi-click keeps its unit.
    pub fn transcript_selection_check(&mut self) {
        self.assert_transcript_selection_marks("the op");
        self.assert_transcript_pointer_unit();
    }

    /// Appends a block of markdown that selection finds hard: quotes, inline
    /// code, emphasis, punctuation around words, links and wide text.
    pub fn transcript_selection_append_rich(&mut self, variant: u8) {
        const RICH: &[&str] = &[
            "> Hi Sam,\n>\n> Thanks, **see** you.\n>\n> Leo",
            "Open `\"/tmp/a.rs\";` then (the parenthesized words), end. Done: yes!",
            "naïve café, 日本語のテキスト and 👍🏽 emoji; wide 中文 mixed with ascii words",
            "```rust\nfn main() {\n    println!(\"hi\");\n}\n```\ntext after the fence",
            "# Heading\n\n- item one\n- item **two** with `code`\n\n| a | b |\n|---|---|\n| cell 1 | cell 2 |",
            "See https://example.com/path?q=1, mail user@example.com or [a link](https://x.y).",
        ];
        let content = RICH[usize::from(variant) % RICH.len()];
        self.tui
            .push_block(smelt_transcript::transcript_model::Block::Text {
                content: format!("rich-{variant:03} {content}").into(),
            });
    }

    /// The screen cell of content cell `(rel_row, rel_col)`, folded onto the
    /// viewport and two cells around it, so ops land on and just past its
    /// edges.
    fn transcript_selection_screen_cell(&self, rel_row: i16, rel_col: i16) -> Option<(u16, u16)> {
        let vp = self.tui.transcript_win().viewport?;
        let (term_w, term_h) = self.tui.ui.terminal_size();
        let rel_row = i32::from(rel_row).rem_euclid(i32::from(vp.rect.height) + 4) - 2;
        let rel_col = i32::from(rel_col).rem_euclid(i32::from(vp.content_width) + 4) - 2;
        let row = i32::from(vp.rect.y) + rel_row;
        let col = i32::from(vp.rect.x) + i32::from(vp.gutter_width) + rel_col;
        Some((
            row.clamp(0, i32::from(term_h.max(1)) - 1) as u16,
            col.clamp(0, i32::from(term_w.max(1)) - 1) as u16,
        ))
    }

    fn transcript_selection_mouse(&mut self, kind: MouseEventKind, (row, column): (u16, u16)) {
        self.feed_one(crate::app::test_harness::SourceEvent::Term(
            crossterm::event::Event::Mouse(MouseEvent {
                kind,
                row,
                column,
                modifiers: KeyModifiers::NONE,
            }),
        ));
    }

    /// Clicks `clicks - 1` times at a content cell, then presses there and
    /// holds the button. A cell row off the viewport is clamped to the
    /// screen.
    pub fn transcript_selection_press(&mut self, rel_row: i16, rel_col: i16, clicks: u8) {
        self.transcript_selection_forget_yank();
        let Some(cell) = self.transcript_selection_screen_cell(rel_row, rel_col) else {
            return;
        };
        if self
            .transcript_scroll_probe
            .selection
            .pointer
            .cell
            .is_some()
        {
            self.transcript_selection_release();
        }
        // Each Press describes a complete click sequence. The harness clock
        // does not advance on its own between consecutive sequences.
        self.clock.advance(std::time::Duration::from_secs(1));
        let down = MouseEventKind::Down(MouseButton::Left);
        let up = MouseEventKind::Up(MouseButton::Left);
        for _ in 1..clicks.clamp(1, 3) {
            self.transcript_selection_mouse(down, cell);
            self.transcript_selection_mouse(up, cell);
        }
        self.transcript_selection_mouse(down, cell);
        self.transcript_scroll_probe_render();
        let state = self.transcript_selection_state();
        let pressed = state.pointer_drag_active();
        let unit_text = state
            .marks()
            .unit_range
            .and_then(|range| self.transcript_copy_of(range));
        self.transcript_scroll_probe.selection.pointer = PointerState {
            cell: pressed.then_some(cell),
            unit_text,
        };
        self.assert_transcript_pointer_unit();
    }

    /// Drags the held button to a content cell, which may lie off the
    /// viewport.
    pub fn transcript_selection_drag_to(&mut self, rel_row: i16, rel_col: i16) {
        let Some(cell) = self.transcript_selection_screen_cell(rel_row, rel_col) else {
            return;
        };
        self.transcript_selection_drag_cell(cell);
    }

    /// Moves the held button a cell or two from where it is.
    pub fn transcript_selection_jitter(&mut self, rows: i8, cols: i8) {
        let Some((row, col)) = self.transcript_scroll_probe.selection.pointer.cell else {
            return;
        };
        let (term_w, term_h) = self.tui.ui.terminal_size();
        let row = (i32::from(row) + i32::from(rows.clamp(-2, 2)))
            .clamp(0, i32::from(term_h.max(1)) - 1) as u16;
        let col = (i32::from(col) + i32::from(cols.clamp(-2, 2)))
            .clamp(0, i32::from(term_w.max(1)) - 1) as u16;
        self.transcript_selection_drag_cell((row, col));
    }

    fn transcript_selection_drag_cell(&mut self, cell: (u16, u16)) {
        if self
            .transcript_scroll_probe
            .selection
            .pointer
            .cell
            .is_none()
        {
            return;
        }
        self.transcript_selection_mouse(MouseEventKind::Drag(MouseButton::Left), cell);
        self.transcript_scroll_probe.selection.pointer.cell = Some(cell);
        self.transcript_scroll_probe_render();
        self.assert_transcript_pointer_unit();
    }

    /// Releases the held button where it is. The copy it makes is the text
    /// the selection highlighted.
    pub fn transcript_selection_release(&mut self) {
        let Some(cell) = self.transcript_scroll_probe.selection.pointer.cell.take() else {
            return;
        };
        self.transcript_scroll_probe.selection.pointer.unit_text = None;
        let pressed = self.transcript_selection_state().pointer_drag_active();
        let highlighted = pressed.then(|| self.transcript_selection_copy()).flatten();
        self.transcript_selection_mouse(MouseEventKind::Up(MouseButton::Left), cell);
        self.transcript_scroll_probe_render();
        if let Some(highlighted) = highlighted {
            assert_eq!(
                self.transcript_last_copy().as_deref(),
                Some(highlighted.as_str()),
                "releasing a drag copied other text than it highlighted"
            );
        }
    }

    /// While a multi-click press is held, its unit keeps its text, and a
    /// pointer inside the unit selects exactly the unit.
    fn assert_transcript_pointer_unit(&mut self) {
        let Some(cell) = self.transcript_scroll_probe.selection.pointer.cell else {
            return;
        };
        let Some(unit_text) = self
            .transcript_scroll_probe
            .selection
            .pointer
            .unit_text
            .clone()
        else {
            return;
        };
        let state = self.transcript_selection_state();
        if !state.pointer_drag_active() {
            // A focus change or keyboard input ended the press.
            self.transcript_scroll_probe.selection.pointer = PointerState::default();
            return;
        }
        let Some(unit) = state.marks().unit_range else {
            return;
        };
        assert_eq!(
            self.transcript_copy_of(unit).as_deref(),
            Some(unit_text.as_str()),
            "the unit a multi-click selected lost its text while the button was held"
        );
        let event = MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            row: cell.0,
            column: cell.1,
            modifiers: KeyModifiers::NONE,
        };
        let Some(pointer) =
            self.document_view_position_at_mouse_for_win(crate::app::TRANSCRIPT_WIN, event)
        else {
            return;
        };
        let at = |p: DocPosition| (p.row, p.byte_col);
        if at(unit.start) <= at(pointer) && at(pointer) < at(unit.end) {
            assert_eq!(
                self.transcript_selection_copy().as_deref(),
                Some(unit_text.as_str()),
                "a pointer inside the multi-clicked unit selected other text"
            );
        }
    }

    /// The cursor, the selection anchor and the clicked unit lie on a char
    /// boundary of their row, at most at its end.
    fn assert_transcript_selection_marks(&self, after: &str) {
        let win = self.tui.transcript_win();
        let (Some(buf), Some(materialized)) = (self.tui.ui.buf(win.buf), win.materialized_rows())
        else {
            return;
        };
        let marks = win.document_view_state().marks();
        let unit = marks.unit_range.map(|range| [range.start, range.end]);
        let positions = [Some(marks.cursor), marks.selection_anchor, marks.press]
            .into_iter()
            .chain(unit.into_iter().flatten().map(Some))
            .flatten();
        for position in positions {
            if !materialized.contains_abs_row(position.row) {
                continue;
            }
            let local = crate::smelt_edit::row_to_usize(materialized.local_row(position.row));
            let Some(line) = buf.get_line(local) else {
                continue;
            };
            assert!(
                position.byte_col <= line.len() && line.is_char_boundary(position.byte_col),
                "after {after}, a transcript mark {position:?} lies off its row {line:?}: {marks:?}"
            );
        }
    }

    fn transcript_selection_focus(&mut self) {
        self.tui.app_focus = crate::app::AppFocus::Content;
        self.tui.ui.set_focus(crate::app::TRANSCRIPT_WIN);
    }

    fn transcript_selection_type(&mut self, keys: &str) {
        let mut rest = keys;
        while !rest.is_empty() {
            let (code, mods, len) = if let Some(tail) = rest.strip_prefix("<Esc>") {
                (KeyCode::Esc, KeyModifiers::NONE, rest.len() - tail.len())
            } else if rest.starts_with("<C-") && rest.len() >= 5 {
                let ch = rest[3..].chars().next().unwrap_or('v');
                (KeyCode::Char(ch), KeyModifiers::CONTROL, 5)
            } else {
                let ch = rest.chars().next().unwrap_or(' ');
                (KeyCode::Char(ch), KeyModifiers::NONE, ch.len_utf8())
            };
            self.press_mod(code, mods);
            rest = &rest[len..];
        }
    }

    /// Types Vim tokens into the focused transcript.
    pub fn transcript_selection_keys(&mut self, tokens: &[u8]) {
        self.transcript_selection_forget_yank();
        self.transcript_selection_focus();
        for &token in tokens.iter().take(16) {
            let token = VIM_TOKENS[usize::from(token) % VIM_TOKENS.len()];
            self.transcript_selection_type(token);
            self.render_silent();
            self.assert_transcript_selection_marks(token);
        }
        self.transcript_scroll_probe.selection.pointer = PointerState::default();
        self.transcript_scroll_probe_render();
    }

    /// `y` on a Visual selection copies the text it highlights, and `gv`
    /// brings that text back later.
    pub fn transcript_selection_yank_visual(&mut self) {
        self.transcript_selection_forget_yank();
        if !self.transcript_visual()
            || self.tui.transcript_win().vim_has_pending_input()
            || self
                .transcript_scroll_probe
                .selection
                .pointer
                .cell
                .is_some()
        {
            return;
        }
        self.transcript_selection_focus();
        let mode = self.transcript_vim_mode();
        let Some(highlighted) = self.transcript_highlighted_range() else {
            return;
        };
        let text = self.transcript_copy_of(highlighted);
        self.type_char('y');
        self.transcript_scroll_probe_render();
        let flash = self
            .transcript_selection_state()
            .yank_flash
            .map(|flash| flash.range);
        assert_eq!(
            flash,
            Some(highlighted),
            "`y` copied another range than the {mode:?} selection highlighted"
        );
        let Some(text) = text else {
            return;
        };
        assert_eq!(
            self.transcript_last_copy().as_deref(),
            Some(text.as_str()),
            "`y` copied other text than the {mode:?} selection highlighted"
        );
        self.transcript_scroll_probe.selection.yanked = Some(YankedVisual {
            text,
            mode,
            resized: false,
        });
    }

    fn ready_for_transcript_motion(&self) -> bool {
        self.transcript_vim_mode() == VimMode::Normal
            && !self.tui.transcript_win().vim_has_pending_input()
            && self
                .transcript_scroll_probe
                .selection
                .pointer
                .cell
                .is_none()
    }

    /// Return whether `gv` restored a selection. If the previous Visual `y`
    /// copied text, verify that selecting it again copies the same text.
    pub fn transcript_selection_reselect_yank(&mut self) -> bool {
        if !self.ready_for_transcript_motion() {
            return false;
        }
        let yanked = self.transcript_scroll_probe.selection.yanked.take();
        self.transcript_selection_focus();
        self.transcript_selection_type("gv");
        self.transcript_scroll_probe_render();
        let restored = self.transcript_visual();
        let Some(yanked) = yanked else {
            return restored;
        };
        if yanked.resized && yanked.mode == VimMode::VisualLine {
            return restored;
        }
        assert_eq!(
            self.transcript_vim_mode(),
            yanked.mode,
            "`gv` did not restore the mode of the last Visual selection"
        );
        assert_eq!(
            self.transcript_selection_copy().as_deref(),
            Some(yanked.text.as_str()),
            "`gv` reselected other text than the last Visual `y` copied"
        );
        self.transcript_selection_yank_visual();
        restored
    }

    /// Return the operator only when its copy matched the Visual selection.
    pub fn transcript_selection_agreement(&mut self, pair: u8, count: u8) -> Option<&'static str> {
        self.transcript_selection_forget_yank();
        if !self.ready_for_transcript_motion() {
            return None;
        }
        self.transcript_selection_focus();
        let (operator, visual) = AGREEMENT_PAIRS[usize::from(pair) % AGREEMENT_PAIRS.len()];
        let count = match count % 4 {
            0 | 1 => String::new(),
            n => n.to_string(),
        };
        let markdown = if operator == "ac" {
            crate::smelt_edit::BlockMarkdown::Always
        } else {
            crate::smelt_edit::BlockMarkdown::default()
        };
        let state = self.transcript_selection_state();
        let cursor = self.transcript_mark(state.cursor);
        let (mode, keys) = visual.split_at(1);
        self.transcript_selection_type(&format!("{mode}{count}{keys}"));
        self.render_silent();
        self.assert_transcript_selection_marks(visual);
        let selected = self
            .transcript_highlighted_range()
            .and_then(|range| self.transcript_copy_with(range, markdown));
        self.transcript_selection_type("<Esc>");
        self.render_silent();

        let mut state = self.transcript_selection_state();
        state.cursor = self.transcript_position_of(cursor);
        state.yank_flash = None;
        state.selection_anchor = None;
        self.tui.transcript_win_mut().set_document_view_state(state);
        self.transcript_selection_type(&format!("y{count}{operator}"));
        let yanked = self
            .transcript_selection_state()
            .yank_flash
            .and_then(|_| self.transcript_last_copy());
        self.transcript_scroll_probe_render();
        let yanked = yanked?;
        assert_eq!(
            selected.as_deref(),
            Some(yanked.as_str()),
            "`y{count}{operator}` took other text than `{mode}{count}{keys}`"
        );
        Some(operator)
    }

    fn transcript_mark(&mut self, position: DocPosition) -> crate::app::transcript::PositionMark {
        let width = self.tui.transcript_width() as u16;
        self.tui
            .conversation
            .transcript_mut()
            .mark_position(&self.tui.lua, width, position)
    }

    fn transcript_position_of(
        &mut self,
        mark: crate::app::transcript::PositionMark,
    ) -> DocPosition {
        let width = self.tui.transcript_width() as u16;
        self.tui
            .conversation
            .transcript_mut()
            .position_of_mark(&self.tui.lua, width, mark)
    }
}
