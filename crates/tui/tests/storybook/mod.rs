//! Shared storybook harness. `story!` emits one `#[test]` per story; body receives `&mut StoryCtx`.

use insta::{assert_snapshot, with_settings};
use smelt_buffer::Clipboard;
use smelt_core::buffer::{BufCreateOpts, ExtmarkOpts, SpanMeta};
use smelt_core::style::Color;
use smelt_core::style::Style;
use smelt_edit::layout::Rect;
use smelt_edit::{
    BufId, Buffer, Event, EventCtx, LayoutTree, RowIndex, SnapshotFrame, Theme, Ui, VimMode, WinId,
    WindowConfig, WindowViewport,
};

pub struct StoryCtx {
    pub ui: Ui,
    pub vim_mode: VimMode,
    pub clipboard: Clipboard,
    name: String,
    snapshot_index: u32,
}

impl StoryCtx {
    pub fn new(name: &str) -> Self {
        let mut ui = Ui::new();
        ui.set_terminal_size(80, 24);
        // Register a `Visual` style so `Window::selection_ranges` paints the
        // visual selection with a recognisable bg in snapshots.
        let mut theme = ui.theme().as_ref().clone();
        theme.set(
            "Visual",
            Style {
                bg: Some(Color::DarkGrey),
                ..Style::default()
            },
        );
        ui.set_theme(theme);
        Self {
            ui,
            vim_mode: VimMode::Normal,
            clipboard: Clipboard::internal(),
            name: name.to_string(),
            snapshot_index: 0,
        }
    }

    pub fn set_viewport(&mut self, w: u16, h: u16) {
        self.ui.set_terminal_size(w, h);
    }

    pub fn buf(&mut self) -> BufId {
        self.ui.buf_create(BufCreateOpts::default())
    }

    pub fn buf_with_lines<I, S>(&mut self, lines: I) -> BufId
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let id = self.buf();
        let lines: Vec<String> = lines.into_iter().map(Into::into).collect();
        if let Some(b) = self.ui.buf_mut(id) {
            b.set_all_lines(lines);
        }
        id
    }

    #[allow(dead_code)]
    pub fn buf_mut(&mut self, id: BufId) -> &mut Buffer {
        self.ui.buf_mut(id).expect("buffer exists")
    }

    pub fn open_split(&mut self, buf: BufId, config: WindowConfig) -> WinId {
        self.ui.win_open_split(buf, config).expect("buf exists")
    }

    pub fn set_layout(&mut self, tree: LayoutTree) {
        self.ui.set_layout(tree);
    }

    pub fn update_theme(&mut self, change: impl FnOnce(&mut Theme)) {
        let mut theme = self.ui.theme().as_ref().clone();
        change(&mut theme);
        self.ui.set_theme(theme);
    }

    pub fn frame(&mut self) -> SnapshotFrame {
        self.ui.snapshot()
    }

    pub fn press_vim(&mut self, ev: Event) {
        let Some(focus) = self.ui.focus() else {
            return;
        };
        let Some(buf_id) = self.ui.win(focus).map(|w| w.buf) else {
            return;
        };
        let rows: Vec<String> = self
            .ui
            .buf(buf_id)
            .map(|b| {
                (0..b.line_count())
                    .filter_map(|i| b.get_line(i).map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let (term_w, term_h) = self.ui.terminal_size();
        let viewport = WindowViewport::new(
            Rect::new(0, 0, term_w, term_h),
            smelt_edit::WindowColumns::plain(term_w),
            rows.len() as RowIndex,
            0,
            None,
        );
        let (win, buf) = self.ui.win_and_buf_mut(focus, buf_id);
        if let (Some(win), Some(buf)) = (win, buf) {
            win.configure(|c| c.vim_enabled = true);
            // `set_vim_mode` drops a pending sequence (mid-`dd`, `df<x>`).
            if win.vim_mode() != self.vim_mode {
                win.set_vim_mode(self.vim_mode);
            }
            win.viewport = Some(viewport);
            let ctx = EventCtx {
                soft_breaks: &[],
                hard_breaks: &[],
                viewport,
                click_count: 0,
                clipboard: &mut self.clipboard,
                now: std::time::Instant::now(),
            };
            win.handle(buf, ev, ctx);
            self.vim_mode = win.vim_mode();
        }
        self.repaint_visual_selection(focus);
    }

    fn repaint_visual_selection(&mut self, win: WinId) {
        let buf_id = match self.ui.win(win) {
            Some(w) => w.buf,
            None => return,
        };
        let range = self
            .ui
            .buf(buf_id)
            .and_then(|buf| self.ui.win(win).and_then(|w| w.selection_range(buf)));
        let style = Style {
            bg: Some(Color::DarkGrey),
            ..Style::default()
        };
        if let Some(b) = self.ui.buf_mut(buf_id) {
            let line_count = b.line_count();
            let ns = b.create_namespace("visual_selection");
            b.clear_namespace(ns, 0, line_count);
            let Some((start, end)) = range else {
                return;
            };
            let mut byte = 0usize;
            for row in 0..line_count {
                let line = b.get_line(row).unwrap_or("");
                let row_start = byte;
                let row_end = row_start + line.len();
                let lo = start.max(row_start).min(row_end);
                let hi = end.max(row_start).min(row_end);
                if lo < hi {
                    let cs = (lo - row_start) as u16;
                    let ce = (hi - row_start) as u16;
                    let highlight =
                        ExtmarkOpts::highlight(usize::from(ce), style, SpanMeta::default());
                    b.set_extmark(ns, row, usize::from(cs), highlight);
                }
                byte = row_end + 1;
            }
        }
    }

    pub fn assert_snapshot(&mut self) {
        let frame = self.frame();
        let suffix = if self.snapshot_index == 0 {
            String::new()
        } else {
            format!(".step-{}", self.snapshot_index)
        };
        self.snapshot_index += 1;
        let text_name = format!("{}{}", self.name, suffix);
        let style_name = format!("{}{}.styles", self.name, suffix);
        with_settings!({
            prepend_module_to_snapshot => false,
            snapshot_path => "snapshots",
        }, {
            assert_snapshot!(text_name, frame.text());
            assert_snapshot!(style_name, frame.styles_text());
        });
    }
}

#[macro_export]
macro_rules! story {
    ($name:ident, |$ctx:ident| $body:block) => {
        #[test]
        fn $name() {
            let snapshot_id = format!(
                "{}__{}",
                module_path!().rsplit("::").next().unwrap_or("story"),
                stringify!($name),
            );
            let mut __sb_storyctx = $crate::storybook::StoryCtx::new(&snapshot_id);
            let $ctx: &mut $crate::storybook::StoryCtx = &mut __sb_storyctx;
            $body
        }
    };
}

pub mod app_ctx;
pub mod stories;

/// Build a tool-args `HashMap` from a small list of `(&'static str, V)`
/// pairs. Convenience for dialog stories whose tool dispatch needs a
/// HashMap-typed `args` field; bridges the gap from the natural array
/// literal callers want to write.
#[allow(dead_code)]
pub fn args<I, V>(entries: I) -> std::collections::HashMap<String, serde_json::Value>
where
    I: IntoIterator<Item = (&'static str, V)>,
    V: Into<serde_json::Value>,
{
    entries
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.into()))
        .collect()
}
