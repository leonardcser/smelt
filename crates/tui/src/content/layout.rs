pub(crate) use crate::smelt_edit::Rect;

#[derive(Clone, Debug, Default)]
pub(crate) struct LayoutState {
    pub(crate) transcript: Rect,
    pub(crate) prompt: Rect,
}

/// Minimal splits tree used before the Lua composer runs. The Lua layer
/// (`runtime/lua/smelt/ui/screen.lua`) replaces it on the first composed frame and
/// retains that result until dimensions or semantic layout state change. Keeping
/// a seed tree means anchored overlays resolve correctly during the brief window
/// between `Ui::new` and the first Lua-driven render.
pub(crate) fn seed_layout_tree(prompt_input_rows: u16) -> crate::smelt_edit::LayoutTree {
    let rows = prompt_input_rows.max(1);
    crate::smelt_edit::LayoutTree::vbox(vec![
        (
            crate::smelt_edit::Constraint::Fill,
            crate::smelt_edit::LayoutTree::leaf(crate::app::TRANSCRIPT_WIN),
        ),
        (
            crate::smelt_edit::Constraint::Length(rows),
            crate::smelt_edit::LayoutTree::leaf(crate::app::PROMPT_WIN),
        ),
    ])
    .with_gap(1)
}

impl LayoutState {
    pub(crate) fn from_ui(ui: &crate::smelt_edit::Ui) -> Self {
        Self {
            transcript: ui
                .split_rect(crate::app::TRANSCRIPT_WIN)
                .unwrap_or_default(),
            prompt: ui.split_rect(crate::app::PROMPT_WIN).unwrap_or_default(),
        }
    }

    pub(crate) fn viewport_rows(&self) -> u16 {
        self.transcript.height
    }

    pub(crate) fn hit_test(&self, x: u16, y: u16) -> HitRegion {
        if self.prompt.contains(x, y) {
            return HitRegion::Prompt;
        }
        if self.transcript.contains(x, y) {
            return HitRegion::Transcript;
        }
        HitRegion::Outside
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HitRegion {
    Transcript,
    Prompt,
    Outside,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smelt_edit::{Gutters, WinId};

    fn open_split(ui: &mut crate::smelt_edit::Ui, win: WinId, gutters: Gutters) {
        let buf = ui.buf_create(crate::smelt_edit::BufCreateOpts::default());
        assert!(ui.win_open_split_at(
            win,
            buf,
            crate::smelt_edit::WindowConfig {
                gutters,
                ..Default::default()
            },
        ));
    }

    fn set_up_layout(
        prompt_input_rows: u16,
        term_width: u16,
        term_height: u16,
    ) -> crate::smelt_edit::Ui {
        let mut ui = crate::smelt_edit::Ui::new();
        ui.set_terminal_size(term_width, term_height);
        open_split(&mut ui, crate::app::TRANSCRIPT_WIN, Gutters::default());
        open_split(
            &mut ui,
            crate::app::PROMPT_WIN,
            Gutters {
                pad_left: 1,
                pad_right: 1,
                ..Default::default()
            },
        );
        ui.set_layout(seed_layout_tree(prompt_input_rows));
        ui
    }

    #[test]
    fn prompt_rect_width_equals_terminal_width() {
        let ui = set_up_layout(1, 80, 40);
        let layout = LayoutState::from_ui(&ui);
        assert_eq!(layout.prompt.width, 80);
    }

    #[test]
    fn seed_layout_splits_term() {
        let ui = set_up_layout(1, 80, 40);
        let layout = LayoutState::from_ui(&ui);
        assert_eq!(layout.transcript.y, 0);
        assert_eq!(layout.transcript.height, 38);
        assert_eq!(layout.prompt.y, 39);
        assert_eq!(layout.prompt.height, 1);
    }

    #[test]
    fn hit_test_routes_correctly() {
        let ui = set_up_layout(1, 80, 40);
        let layout = LayoutState::from_ui(&ui);
        assert_eq!(layout.hit_test(0, 0), HitRegion::Transcript);
        assert_eq!(layout.hit_test(0, 37), HitRegion::Transcript);
        assert_eq!(layout.hit_test(0, 38), HitRegion::Outside);
        assert_eq!(layout.hit_test(0, 39), HitRegion::Prompt);
    }

    #[test]
    fn seed_layout_lists_leaves_in_order() {
        use crate::smelt_edit::PaintId;
        let tree = seed_layout_tree(1);
        let leaves: Vec<PaintId> = tree.leaves_in_order();
        assert_eq!(
            leaves,
            vec![
                PaintId::from(crate::app::TRANSCRIPT_WIN),
                PaintId::from(crate::app::PROMPT_WIN),
            ]
        );
    }
}
