//! Buffer-backed list overlay for selectable items.
//!
//! Each item occupies one buffer line: `{indent}{prefix}{label}{check}{padding}{description}`.
//! `prefix_style` and `label_style` paint their cell, and the description column
//! always renders dim. Rendering goes through `LineBuilder` so styled spans
//! compose the same way as everywhere else in the TUI.
//!
//! Reversed mode (prompt-docked completer) writes items in reverse order so
//! the best match sits at the bottom; logical → visual mapping is `n - 1 - logical`.
//! Closing the leaf cascades through `overlay_close` to remove the overlay.

use crate::app::TuiApp;
use crate::smelt_edit::Anchor;
use crate::smelt_edit::BufCreateOpts;
use crate::smelt_edit::{
    BufId, Constraint, Corner, Gutters, LayoutTree, Overlay, OverlayId, RowIndex, WinId,
    WindowConfig,
};
use smelt_core::style::Style;
use smelt_transcript::content::builder::render_into;
use smelt_transcript::content::selection::truncate_str;

/// One row in a picker. Description (if any) is column-aligned after the
/// longest label across the set.
#[derive(Clone, Default, Debug)]
pub(crate) struct PickerItem {
    pub(crate) prefix: String,
    pub(crate) prefix_style: Style,
    pub(crate) label: String,
    pub(crate) label_style: Style,
    pub(crate) current: bool,
    pub(crate) description: Option<String>,
}

impl PickerItem {
    pub(crate) fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            ..Default::default()
        }
    }

    fn label_width(&self) -> usize {
        smelt_buffer::cell_width::joined_text_width([self.prefix.as_str(), self.label.as_str()])
    }

    pub(crate) fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    pub(crate) fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = prefix.into();
        self
    }

    pub(crate) fn with_prefix_style(mut self, style: Style) -> Self {
        self.prefix_style = style;
        self
    }

    pub(crate) fn with_label_style(mut self, style: Style) -> Self {
        self.label_style = style;
        self
    }
}

/// Where the picker overlay anchors on screen.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PickerPlacement {
    /// Centered on screen.
    ScreenCenter,
    /// Docked above the prompt; reversed so the best match is closest to the input.
    PromptDocked { max_rows: u16 },
    /// Anchored to the cursor.
    Cursor,
    /// Bottom of screen, full width, one row above the status bar.
    ScreenBottom,
    /// Docked directly above the `:` cmdline; best match first, like nvim's wildmenu.
    CmdlineDocked { max_rows: u16 },
}

/// Per-leaf picker state, keyed by `WinId`. The picker owns the full logical
/// item set, but its backing buffer materializes only the visible slice.
#[derive(Clone, Debug)]
pub(crate) struct PickerState {
    pub(crate) overlay: OverlayId,
    layout: PickerLayout,
    list_height: u16,
    pub(crate) placement: PickerPlacement,
    pub(crate) reversed: bool,
    pub(crate) items: Vec<PickerItem>,
    pub(crate) selected: usize,
    pub(crate) materialized: std::ops::Range<RowIndex>,
    pub(crate) max_label: usize,
}

const INDENT: usize = 1;
const DESC_GAP: usize = 2;
const PICKER_OVERSCAN_ROWS: RowIndex = 32;

/// Lua owns the composition. The native row renderer only needs the list's
/// identity inside it to size the viewport and materialize the visible range.
#[derive(Clone, Debug)]
pub(crate) struct PickerLayout {
    pub(crate) leaf: WinId,
    pub(crate) tree: LayoutTree,
}

/// How an opened picker behaves, and who owns it.
pub(crate) struct PickerOptions {
    pub(crate) layout: Option<PickerLayout>,
    pub(crate) focusable: bool,
    pub(crate) blocks_agent: bool,
    pub(crate) owned_by: crate::smelt_edit::Owner,
}

/// Open a picker overlay. `selected` is a logical 0-based index into `items`.
/// Returns the leaf `WinId` for subsequent `set_items` / `set_selected` calls.
pub(crate) fn open(
    app: &mut TuiApp,
    items: Vec<PickerItem>,
    selected: usize,
    placement: PickerPlacement,
    options: PickerOptions,
) -> Option<WinId> {
    let PickerOptions {
        layout: template,
        focusable,
        blocks_agent,
        owned_by,
    } = options;
    let reversed = matches!(placement, PickerPlacement::PromptDocked { .. });
    let total = items.len();
    let selected = clamp_selected(selected, total);

    let layout = if let Some(layout) = template {
        layout
    } else {
        let buf = app.ui.buf_create(BufCreateOpts::default());
        let mut config = WindowConfig {
            gutters: Gutters {
                scrollbar: false,
                ..Gutters::default()
            },
            surface: crate::smelt_edit::WindowSurface::list(focusable),
            ..Default::default()
        };
        config.set_list_selection_highlight(true);
        let leaf = app.ui.win_open_split_owned(buf, config, owned_by)?;
        PickerLayout {
            leaf,
            tree: LayoutTree::leaf(leaf),
        }
    };
    let leaf = layout.leaf;
    let (height, list_height) = layout.measure(&app.ui, total, placement);
    let overlay = Overlay::new(layout.tree.clone(), anchor_for(&app.ui, placement, height))
        .with_height(Constraint::Length(height))
        .with_width(overlay_width(placement))
        .with_anchor_width(matches!(placement, PickerPlacement::PromptDocked { .. }))
        .with_z(overlay_z(placement))
        .with_owner(owned_by)
        .blocks_agent(blocks_agent);
    let overlay_id = app.ui.overlay_open(overlay);

    app.overlays.install_picker(
        leaf,
        PickerState {
            overlay: overlay_id,
            layout,
            list_height,
            placement,
            reversed,
            max_label: max_label_width(&items),
            items,
            selected,
            materialized: 0..0,
        },
    );

    sync_selected(app, leaf, selected);
    if focusable {
        app.ui.set_focus(leaf);
    }
    Some(leaf)
}

/// Replace picker items, resizing the overlay. No-op if `leaf` is not a known picker.
pub(crate) fn set_items(app: &mut TuiApp, leaf: WinId, items: Vec<PickerItem>, selected: usize) {
    let Some(mut state) = app.overlays.take_picker(leaf) else {
        return;
    };
    state.max_label = max_label_width(&items);
    state.items = items;
    state.selected = clamp_selected(selected, state.items.len());
    state.materialized = 0..0;
    relayout(app, leaf, state);
}

fn relayout(app: &mut TuiApp, leaf: WinId, mut state: PickerState) {
    let (height, list_height) = state
        .layout
        .measure(&app.ui, state.items.len(), state.placement);
    state.list_height = list_height;
    let anchor = anchor_for(&app.ui, state.placement, height);
    if let Some(ov) = app.ui.overlay_mut(state.overlay) {
        ov.height = Constraint::Length(height);
        ov.anchor = anchor;
    }
    let selected = state.selected;
    app.overlays.install_picker(leaf, state);
    sync_selected(app, leaf, selected);
}

/// Update the picker's logical selection (clamped to `n - 1`).
pub(crate) fn set_selected(app: &mut TuiApp, leaf: WinId, selected: usize) {
    sync_selected(app, leaf, selected);
}

/// Select a logical row, or `None` to highlight no row and scroll to the top.
pub(crate) fn set_selection(app: &mut TuiApp, leaf: WinId, selected: Option<usize>) {
    sync_selected(app, leaf, selected.unwrap_or(0));
    if let Some(w) = app.ui.win_mut(leaf) {
        w.configure(|c| c.set_list_selection_highlight(selected.is_some()));
    }
}

/// Move the picker's logical selection by `delta`, clamped to the item set.
pub(crate) fn move_selected(app: &mut TuiApp, leaf: WinId, delta: isize) {
    let Some(state) = app.overlays.picker(leaf) else {
        return;
    };
    let total = state.items.len();
    if total == 0 {
        return;
    }
    let selected = if delta.is_negative() {
        state.selected.saturating_sub(delta.unsigned_abs())
    } else {
        state
            .selected
            .saturating_add(delta as usize)
            .min(total.saturating_sub(1))
    };
    sync_selected(app, leaf, selected);
}

/// Refresh materialized picker buffers after viewport-led scrolling.
pub(crate) fn sync_scrolled(app: &mut TuiApp) {
    let leaves: Vec<WinId> = app.overlays.picker_leaves();
    for leaf in leaves {
        let Some(state) = app.overlays.picker(leaf) else {
            continue;
        };
        let total = state.items.len();
        if total == 0 {
            continue;
        }
        let Some(abs_cursor) = app.ui.win(leaf).map(|w| w.cursor_abs_row()) else {
            continue;
        };
        let selected = logical_from_visual(abs_cursor, total, state.reversed);
        sync_to_view(app, leaf, selected, SyncAnchor::ScrollTop);
    }
}

/// Recompute prompt-docked picker sizes after the main layout changes.
/// Called from `refresh_main_layout` so pickers shrink or grow as the
/// available headroom above the prompt and the prompt's width change.
pub(crate) fn sync_layouts(app: &mut TuiApp) {
    let leaves: Vec<WinId> = app.overlays.picker_leaves();
    for leaf in leaves {
        if let Some(state) = app.overlays.take_picker(leaf) {
            relayout(app, leaf, state);
        }
    }
}

/// Remove picker state when its leaf closes. The overlay itself is removed
/// by `Ui::win_close → overlay_close`.
pub(crate) fn forget(app: &mut TuiApp, leaf: WinId) {
    app.overlays.forget_picker(leaf);
}

/// Current logical selection index (0-based) for `leaf`.
pub(crate) fn selected_index(app: &TuiApp, leaf: WinId) -> Option<usize> {
    let state = app.overlays.picker(leaf)?;
    (!state.items.is_empty()).then_some(state.selected)
}

#[derive(Clone, Copy)]
enum SyncAnchor {
    Selected,
    ScrollTop,
}

fn sync_selected(app: &mut TuiApp, leaf: WinId, selected: usize) {
    sync_to_view(app, leaf, selected, SyncAnchor::Selected);
}

fn sync_to_view(app: &mut TuiApp, leaf: WinId, selected: usize, anchor: SyncAnchor) {
    let Some(mut state) = app.overlays.take_picker(leaf) else {
        return;
    };
    let total = state.items.len();
    state.selected = clamp_selected(selected, total);
    let height = state.list_height;
    let selected_visual = visual_cursor(state.selected, total, state.reversed);
    let prev_scroll = app.ui.win(leaf).map(|w| w.scroll_top()).unwrap_or(0);
    let scroll = match anchor {
        SyncAnchor::Selected => {
            crate::smelt_edit::scroll_to_show(prev_scroll, selected_visual, height)
        }
        SyncAnchor::ScrollTop => {
            crate::smelt_edit::clamp_scroll(prev_scroll, total as RowIndex, height)
        }
    };
    let range_anchor = match anchor {
        SyncAnchor::Selected => selected_visual,
        SyncAnchor::ScrollTop => scroll,
    };
    let range = crate::smelt_edit::materialized_row_range(
        range_anchor,
        total as RowIndex,
        height,
        PICKER_OVERSCAN_ROWS,
    );
    let buf_id = app.ui.win(leaf).map(|w| w.buf);
    let width = picker_width(state.placement, &app.ui).map(usize::from);
    if let Some(buf_id) = buf_id {
        write_buffer_range(
            app,
            buf_id,
            &state.items,
            range.clone(),
            state.reversed,
            state.max_label,
            width,
        );
        let (w, buf_ref) = app.ui.win_and_buf_mut(leaf, buf_id);
        if let (Some(w), Some(buf_ref)) = (w, buf_ref) {
            w.pin_scroll(scroll);
            w.apply_materialized_rows_at_tick(
                crate::smelt_edit::MaterializedRows {
                    clamped_scroll: scroll,
                    row_base: range.start,
                    total_rows: total as RowIndex,
                    materialized_rows: range.end.saturating_sub(range.start),
                },
                buf_ref.lines_tick(),
            );
            let local_cursor = selected_visual
                .saturating_sub(range.start)
                .min(buf_ref.line_count().saturating_sub(1) as RowIndex);
            w.jump_to_row(buf_ref, local_cursor, height);
        }
    }
    state.materialized = range;
    app.overlays.install_picker(leaf, state);
}

fn clamp_selected(selected: usize, total: usize) -> usize {
    selected.min(total.saturating_sub(1))
}

/// Effective row cap for docked pickers, limited by available headroom so
/// overlays never cover their input chrome. Non-docked placements use the
/// default picker cap.
fn effective_max_rows(placement: PickerPlacement, ui: &crate::smelt_edit::Ui) -> u16 {
    let desired = match placement {
        PickerPlacement::PromptDocked { max_rows }
        | PickerPlacement::CmdlineDocked { max_rows } => max_rows,
        _ => 32,
    };
    match placement {
        PickerPlacement::PromptDocked { .. } => {
            let headroom = crate::content::layout::available_rows_above_prompt_chrome(ui);
            // Always keep at least one row so the picker remains usable even when
            // the prompt block fills the entire terminal.
            desired.max(1).min(headroom.max(1))
        }
        PickerPlacement::CmdlineDocked { .. } => {
            let (_, term_h) = ui.terminal_size();
            let headroom = term_h.saturating_sub(1);
            desired.max(1).min(headroom.max(1))
        }
        _ => desired.max(1),
    }
}

fn picker_height(item_count: usize, placement: PickerPlacement, ui: &crate::smelt_edit::Ui) -> u16 {
    let n = item_count.max(1) as u16;
    n.min(effective_max_rows(placement, ui))
}

fn logical_from_visual(visual: RowIndex, n: usize, reversed: bool) -> usize {
    if n == 0 {
        return 0;
    }
    let visual = visual.min((n - 1) as RowIndex) as usize;
    if reversed {
        n - 1 - visual
    } else {
        visual
    }
}

fn visual_cursor(logical: usize, n: usize, reversed: bool) -> RowIndex {
    if n == 0 {
        return 0;
    }
    let clamped = logical.min(n - 1);
    if reversed {
        (n - 1 - clamped) as RowIndex
    } else {
        clamped as RowIndex
    }
}

/// Columns a prompt-docked picker spans: the width of the prompt chrome it
/// floats over. Other placements size to their content.
fn picker_width(placement: PickerPlacement, ui: &crate::smelt_edit::Ui) -> Option<u16> {
    match placement {
        PickerPlacement::PromptDocked { .. } => {
            Some(crate::content::layout::prompt_chrome_width(ui))
        }
        _ => None,
    }
}

/// A prompt-docked picker fills the prompt chrome it is anchored to, so a
/// layout that narrows the prompt (a sidebar beside it) narrows the picker
/// with it. Other placements size to their content.
fn overlay_width(placement: PickerPlacement) -> Constraint {
    match placement {
        PickerPlacement::PromptDocked { .. } => Constraint::Percentage(100),
        _ => Constraint::Fit,
    }
}

/// A prompt-docked picker is the prompt's own chrome, so it stays under
/// floating windows such as a game; every other picker is a floating window
/// of its own, over notifications.
fn overlay_z(placement: PickerPlacement) -> u16 {
    match placement {
        PickerPlacement::PromptDocked { .. } => crate::content::layout::z::PROMPT_PICKER,
        _ => crate::content::layout::z::FLOATING,
    }
}

impl PickerLayout {
    fn measure(
        &self,
        ui: &crate::smelt_edit::Ui,
        total: usize,
        placement: PickerPlacement,
    ) -> (u16, u16) {
        let rows = picker_height(total, placement, ui);
        let (width, height) = ui.terminal_size();
        let available = match placement {
            PickerPlacement::PromptDocked { .. } => {
                crate::content::layout::available_rows_above_prompt_chrome(ui)
            }
            _ => height,
        }
        .max(1);
        let cap = (picker_width(placement, ui).unwrap_or(width), available);
        let (height, rect) = ui.measure_list_layout(&self.tree, cap, self.leaf, rows);
        (height.max(1), rect.height.max(1))
    }
}

fn anchor_for(ui: &crate::smelt_edit::Ui, placement: PickerPlacement, height: u16) -> Anchor {
    match placement {
        // Float above the prompt's chrome stack. Anchoring at the top
        // bar's window (rather than offset-from-prompt-input) keeps the
        // picker correctly placed when queued messages or a stash row
        // grow the top bar past one row.
        PickerPlacement::PromptDocked { .. } => {
            crate::content::layout::anchor_above_prompt_chrome(ui, height)
        }
        PickerPlacement::ScreenCenter => Anchor::ScreenCenter,
        PickerPlacement::Cursor => Anchor::Cursor {
            corner: Corner::NW,
            row_offset: 1,
            col_offset: 0,
        },
        // Anchor at the very bottom of the screen. The host has no
        // opinion about the Lua-allocated statusline; callers that want
        // the picker to clear it pass an explicit `Anchor::Win` against
        // `smelt.statusline.win` from the Lua side instead
        // of relying on a Rust-side reservation.
        PickerPlacement::ScreenBottom => Anchor::ScreenBottom { above_rows: 0 },
        PickerPlacement::CmdlineDocked { .. } => Anchor::ScreenBottom { above_rows: 1 },
    }
}

/// The current check sits between the two spaces of the description gap.
fn max_label_width(items: &[PickerItem]) -> usize {
    items
        .iter()
        .map(|item| item.label_width() + usize::from(item.current))
        .max()
        .unwrap_or(0)
}

/// Write a materialized visual-row range into the backing buffer. Rows wider
/// than `width` end in an ellipsis: the description first, then the label.
fn write_buffer_range(
    app: &mut TuiApp,
    buf: BufId,
    items: &[PickerItem],
    range: std::ops::Range<RowIndex>,
    reversed: bool,
    max_label: usize,
    width: Option<usize>,
) {
    let room = width.map_or(usize::MAX, |w| w.saturating_sub(INDENT));
    // Clone the theme Arc so the buffer can be borrowed mutably alongside it.
    let theme = app.ui.theme().clone();
    let Some(b) = app.ui.buf_mut(buf) else {
        return;
    };
    // Reset to a single blank seed line; `LineBuilder` will replace it on the
    // first emitted row and append the rest.
    b.set_all_lines(vec![]);

    render_into(b, u16::MAX, &theme, |out| {
        if items.is_empty() {
            out.push(None, Style::new().dim());
            out.print(" (no matches)");
            out.pop_style();
            out.newline();
            return;
        }
        let total = items.len() as RowIndex;
        for visual_row in range.start..range.end.min(total) {
            let src_idx = if reversed {
                (total - 1 - visual_row) as usize
            } else {
                visual_row as usize
            };
            let item = &items[src_idx];
            let prefix_width = smelt_buffer::cell_width::text_width(&item.prefix);
            let label_width = item.label_width();
            // Leave at least one cell for the label, even on narrow screens.
            let check = item.current && room > prefix_width + 2;
            let check_width = if check { 2 } else { 0 };
            let label_room = room - check_width;
            let label_fits = label_width <= label_room;

            out.print(&" ".repeat(INDENT));

            if !item.prefix.is_empty() {
                out.push(None, item.prefix_style);
                out.print(&item.prefix);
                out.pop_style();
            }
            if !item.label.is_empty() {
                out.push(None, item.label_style);
                if label_fits {
                    out.print(&item.label);
                } else {
                    out.print(&truncate_str(
                        &item.label,
                        label_room.saturating_sub(prefix_width),
                    ));
                }
                out.pop_style();
            }
            if check {
                out.push(None, theme.get("SmeltSuccess"));
                out.print(" ✓");
                out.pop_style();
            }
            let desc_room = room.saturating_sub(max_label + DESC_GAP);
            if let Some(desc) = item
                .description
                .as_deref()
                .filter(|_| label_fits && desc_room > 0)
            {
                let pad = (max_label + DESC_GAP).saturating_sub(label_width + check_width);
                out.print(&" ".repeat(pad));
                out.push(None, Style::new().dim());
                out.print(&truncate_str(desc, desc_room));
                out.pop_style();
            }
            out.newline();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── picker_height ────────────────────────────────────────────────────

    #[test]
    fn picker_height_clamps_to_item_count_and_caps() {
        let ui = fresh_ui();
        let center = PickerPlacement::ScreenCenter;
        assert_eq!(picker_height(3, center, &ui), 3);
        assert_eq!(picker_height(50, center, &ui), 32);
        // An empty picker still needs a row to show "(no matches)".
        assert_eq!(picker_height(0, center, &ui), 1);
        // `max_rows = 0` is meaningless; fall back to a one-row picker.
        assert_eq!(
            picker_height(5, PickerPlacement::PromptDocked { max_rows: 0 }, &ui),
            1
        );
    }

    #[test]
    fn picker_height_prompt_docked_clamps_to_headroom() {
        let mut ui = ui_with_prompt_layout(80, 24);
        // With an 80x24 terminal and a one-row prompt at the bottom, the
        // transcript occupies rows 0..21 and headroom above the prompt is 22.
        let placement = PickerPlacement::PromptDocked { max_rows: 8 };
        assert_eq!(picker_height(50, placement, &ui), 8);

        // Shrink terminal so only three rows sit above the one-row prompt
        // (seed layout: transcript + gap + prompt).
        ui.set_terminal_size(80, 4);
        ui.set_layout(crate::content::layout::seed_layout_tree(1));
        assert_eq!(picker_height(50, placement, &ui), 3);
    }

    fn ui_with_prompt_layout(term_w: u16, term_h: u16) -> crate::smelt_edit::Ui {
        let mut ui = crate::smelt_edit::Ui::new();
        ui.set_terminal_size(term_w, term_h);
        let tbuf = ui.buf_create(crate::smelt_edit::BufCreateOpts::default());
        assert!(ui.win_open_split_at(
            crate::app::TRANSCRIPT_WIN,
            tbuf,
            crate::smelt_edit::WindowConfig::default(),
        ));
        let pbuf = ui.buf_create(crate::smelt_edit::BufCreateOpts::default());
        assert!(ui.win_open_split_at(
            crate::app::PROMPT_WIN,
            pbuf,
            crate::smelt_edit::WindowConfig {
                gutters: crate::smelt_edit::Gutters {
                    pad_left: 1,
                    pad_right: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
        ));
        ui.set_layout(crate::content::layout::seed_layout_tree(1));
        ui
    }

    // ── visual_cursor ────────────────────────────────────────────────────

    #[test]
    fn visual_cursor_mirrors_index_when_reversed() {
        assert_eq!(visual_cursor(3, 5, false), 3);
        assert_eq!(visual_cursor(0, 5, true), 4);
        assert_eq!(visual_cursor(4, 5, true), 0);
        assert_eq!(visual_cursor(2, 5, true), 2);
        // Overflow clamps to the last item; empty lists yield zero.
        assert_eq!(visual_cursor(99, 5, false), 4);
        assert_eq!(visual_cursor(99, 5, true), 0);
        assert_eq!(visual_cursor(0, 0, true), 0);
    }

    fn cursor_and_scroll(
        selected: usize,
        item_count: usize,
        height: u16,
        reversed: bool,
        prev_scroll: RowIndex,
    ) -> (RowIndex, RowIndex) {
        let cursor = visual_cursor(selected, item_count, reversed);
        let max_scroll = (item_count as RowIndex).saturating_sub(height as RowIndex);
        let scroll = crate::smelt_edit::scroll_to_show(prev_scroll, cursor, height).min(max_scroll);
        (cursor, scroll)
    }

    // ── cursor_and_scroll ────────────────────────────────────────────────

    #[test]
    fn cursor_and_scroll_follows_selection_within_bounds() {
        // (selected, items, height, reversed, prev_scroll) -> (cursor, scroll)
        let cases = [
            // already visible
            ((2, 10, 5, false, 0), (2, 0)),
            // below the viewport: cursor lands on the bottom row
            ((7, 10, 5, false, 0), (7, 3)),
            // above the viewport: cursor lands on the top row
            ((1, 10, 5, false, 4), (1, 1)),
            // scroll clamps to max_scroll at the end
            ((9, 10, 5, false, 0), (9, 5)),
            // reversed: logical 0 is the bottom buffer row
            ((0, 5, 3, true, 0), (4, 2)),
        ];
        for ((sel, n, h, rev, prev), want) in cases {
            assert_eq!(cursor_and_scroll(sel, n, h, rev, prev), want);
        }
    }

    // ── max_label_width ──────────────────────────────────────────────────

    #[test]
    fn max_label_width_sums_prefix_and_label_widths() {
        let items = vec![
            PickerItem::new("abc").with_prefix("# "),
            PickerItem::new("xy").with_prefix(">> "),
        ];
        // "# abc" = 5 chars, ">> xy" = 5 chars. Max = 5.
        assert_eq!(max_label_width(&items), 5);
        assert_eq!(max_label_width(&[]), 0);
    }

    #[test]
    fn max_label_width_uses_terminal_cells_for_unicode() {
        let items = vec![
            PickerItem::new("日本語"),
            PickerItem::new("e\u{301}e\u{301}e\u{301}e\u{301}"),
            PickerItem::new("👩\u{200d}💻x"),
        ];

        assert_eq!(max_label_width(&items), 6);
        assert_eq!(
            max_label_width(&[PickerItem::new("\u{fe0f}").with_prefix("9")]),
            2
        );
        assert_eq!(
            max_label_width(&[PickerItem::new("\u{fe0e}").with_prefix("⌚")]),
            1
        );
    }

    // ── anchor_for ───────────────────────────────────────────────────────

    fn fresh_ui() -> crate::smelt_edit::Ui {
        crate::smelt_edit::Ui::new()
    }

    #[test]
    fn anchor_for_prompt_docked_falls_back_to_prompt_win_when_top_bar_missing() {
        // Without the Lua-allocated prompt chrome (no `smelt.prompt.top`
        // named window), the anchor falls back to anchoring against the
        // prompt input itself with `-height` offset. That matches the
        // cold-start case where the Lua composer hasn't run yet.
        let ui = fresh_ui();
        let a = anchor_for(&ui, PickerPlacement::PromptDocked { max_rows: 8 }, 5);
        match a {
            Anchor::Win { row_offset, .. } => assert_eq!(row_offset, -5),
            other => panic!("expected Anchor::Win, got {other:?}"),
        }
    }

    #[test]
    fn anchor_for_cursor_places_overlay_one_row_below_cursor() {
        let ui = fresh_ui();
        match anchor_for(&ui, PickerPlacement::Cursor, 3) {
            Anchor::Cursor {
                row_offset,
                col_offset,
                corner,
            } => {
                assert_eq!(row_offset, 1);
                assert_eq!(col_offset, 0);
                assert!(matches!(corner, Corner::NW));
            }
            other => panic!("expected Anchor::Cursor, got {other:?}"),
        }
    }

    #[test]
    fn anchor_for_screen_bottom_does_not_reserve_statusline_rows() {
        // `ScreenBottom` resolves to the literal screen bottom; overlays
        // that need to clear chrome anchor explicitly against its window.
        let ui = fresh_ui();
        match anchor_for(&ui, PickerPlacement::ScreenBottom, 4) {
            Anchor::ScreenBottom { above_rows } => assert_eq!(above_rows, 0),
            other => panic!("expected Anchor::ScreenBottom, got {other:?}"),
        }
    }

    #[test]
    fn anchor_for_cmdline_docked_reserves_cmdline_row() {
        let ui = fresh_ui();
        match anchor_for(&ui, PickerPlacement::CmdlineDocked { max_rows: 8 }, 4) {
            Anchor::ScreenBottom { above_rows } => assert_eq!(above_rows, 1),
            other => panic!("expected Anchor::ScreenBottom, got {other:?}"),
        }
    }

    #[test]
    fn picker_height_cmdline_docked_clamps_above_cmdline() {
        let mut ui = fresh_ui();
        ui.set_terminal_size(80, 5);
        assert_eq!(
            picker_height(50, PickerPlacement::CmdlineDocked { max_rows: 8 }, &ui),
            4
        );
    }
}
