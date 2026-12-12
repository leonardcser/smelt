use crate::smelt_edit::{Buffer, ExtmarkOpts};

/// Extmark namespace for `Win:placeholder` text rendered as a dim
/// suggestion when the buffer is empty.
pub(crate) const PLACEHOLDER_NS: &str = "placeholder";

/// Show `text` as the placeholder of `buf`, or none. A buffer with text
/// shows none, whichever path filled it.
pub(crate) fn set_placeholder_extmark(buf: &mut Buffer, text: Option<String>) {
    let ns = buf.create_namespace(PLACEHOLDER_NS);
    buf.clear_namespace(ns, 0, usize::MAX);
    let empty = buf.line_count() <= 1 && buf.get_line(0).is_none_or(str::is_empty);
    if let Some(text) = text.filter(|s| empty && !s.is_empty()) {
        buf.set_extmark(
            ns,
            0,
            0,
            ExtmarkOpts::virt_text(text, Some("GhostText".into())),
        );
    }
}

#[cfg(any(test, feature = "harness"))]
pub(crate) fn placeholder_text(buf: &mut Buffer) -> Option<String> {
    let ns = buf.create_namespace(PLACEHOLDER_NS);
    buf.extmarks(ns).into_iter().find_map(|(_, mark)| {
        if let crate::smelt_edit::ExtmarkPayload::VirtText { text, .. } = &mark.payload {
            Some(text.clone())
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_render_honors_prompt_gutters() {
        use crate::app::PROMPT_WIN;
        use crate::smelt_edit::{
            grid::Grid, BufCreateOpts, CursorShape, DrawContext, Gutters, Theme, Window,
            WindowConfig,
        };

        let theme: std::sync::Arc<Theme> = crate::theme::default_baked().clone();

        let mut buf = Buffer::new(crate::app::PROMPT_EDIT_BUF, BufCreateOpts::default());
        buf.set_all_lines(vec!["hello".into()]);

        let win = Window::new(
            PROMPT_WIN,
            buf.id(),
            WindowConfig {
                gutters: Gutters {
                    pad_left: 1,
                    pad_right: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
        );

        let mut grid = Grid::new(10, 1);
        let mut slice = grid.slice_mut(crate::smelt_edit::Rect::new(0, 0, 10, 1));
        let ctx = DrawContext {
            terminal_width: 10,
            terminal_height: 1,
            focused: true,
            cursor_shape: CursorShape::Block {
                glyph: '█',
                style: crate::smelt_edit::grid::Style::default(),
            },
            theme,
            vim_mode: crate::smelt_edit::VimMode::Insert,
            now: std::time::Instant::now(),
        };
        win.render(&buf, &mut slice, &ctx);

        let cells: Vec<&str> = (0..10).map(|c| grid.cell(c, 0).symbol.as_str()).collect();
        assert_eq!(cells[0], " ", "left gutter blank");
        assert_eq!(cells[9], " ", "right gutter blank");
        // Block cursor inverts the underlying glyph rather than stamping its own,
        // so the buffer grapheme at the cursor stays visible and only its style flips.
        assert_eq!(cells[1], "h", "block cursor preserves underlying glyph");
        assert_eq!(
            &cells[2..6],
            ["e", "l", "l", "o"],
            "content paints inside inner zone"
        );
    }
}
