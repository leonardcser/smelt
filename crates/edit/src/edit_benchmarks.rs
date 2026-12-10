//! Cost of the editing building blocks on a large text, below any app.
//!
//! Run with `cargo xtask bench-edit`. `SMELT_EDIT_BENCH_SIZES` sets the text
//! sizes in bytes.

use crate::vim::{self, VimContext, VimMode, VimWindowState};
use crate::{text, BufCreateOpts, BufId, Buffer, Clipboard, UndoEntry, UndoHistory, WinId};
use crate::{Window, WindowConfig};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use smelt_buffer::attached::AttachedTextMut;

const LINE: &str = "The quick brown fox jumps over the lazy dog, again and again and again.\n";
const WIDTH: u16 = 100;

#[test]
#[ignore = "benchmark; see the module docs"]
fn edit_layer_benchmark() {
    let sizes: Vec<usize> = std::env::var("SMELT_EDIT_BENCH_SIZES")
        .ok()
        .map(|s| s.split(',').filter_map(|n| n.trim().parse().ok()).collect())
        .unwrap_or_else(|| vec![100_000, 1_000_000, 5_000_000]);
    println!("size_bytes,case,median_ms");
    for size in sizes {
        let text = LINE.repeat(size / LINE.len());
        let mid = text.len() / 2 / LINE.len() * LINE.len() + 4;
        let report = |case: &str, ms: f64| println!("{},{case},{ms:.4}", text.len());

        report(
            "string insert",
            time(|| {
                let mut s = text.clone();
                let start = std::time::Instant::now();
                s.insert(mid, 'a');
                start.elapsed()
            }),
        );
        report(
            "prev grapheme boundary",
            time_fn(|| text::prev_grapheme_boundary(&text, mid)),
        );
        report(
            "next grapheme boundary",
            time_fn(|| text::next_grapheme_boundary(&text, mid)),
        );
        report(
            "ceil grapheme",
            time_fn(|| text::ceil_grapheme(&text, mid + 1)),
        );
        report("snap grapheme", time_fn(|| text::snap_grapheme(&text, mid)));
        report(
            "word forward",
            time_fn(|| text::word_forward_pos(&text, mid, text::CharClass::Word)),
        );
        report(
            "vertical move",
            time_fn(|| text::vertical_move(&text, mid, 1, None)),
        );
        report(
            "undo snapshot",
            time_fn(|| UndoEntry::snapshot(&text, mid, &[])),
        );

        let mut buf = buffer(&text);
        report(
            "buffer insert + sync",
            time(|| {
                let start = std::time::Instant::now();
                buf.text_mut().insert(mid, 'a');
                buf.sync_after_edit(WIDTH);
                start.elapsed()
            }),
        );

        let mut win = Window::new(WinId(1), buf.id(), WindowConfig::default());
        win.ensure_layout(&buf, WIDTH);
        report(
            "window layout after insert",
            time(|| {
                buf.text_mut().insert(mid, 'a');
                buf.sync_after_edit(WIDTH);
                let start = std::time::Instant::now();
                win.ensure_layout(&buf, WIDTH);
                start.elapsed()
            }),
        );

        for keys in ["x", "dd", "w", "j", "l", "u"] {
            let mut vim = VimBench::new(&text, mid);
            if keys == "u" {
                for _ in 0..SAMPLES * 2 {
                    vim.keys("x");
                }
            }
            report(
                &format!("vim {keys}"),
                time(|| {
                    let start = std::time::Instant::now();
                    vim.keys(keys);
                    start.elapsed()
                }),
            );
        }
    }
}

const SAMPLES: usize = 15;

/// Median of `SAMPLES` runs of `f`, which returns the time it measured.
fn time(mut f: impl FnMut() -> std::time::Duration) -> f64 {
    let mut ms: Vec<f64> = (0..SAMPLES).map(|_| f().as_secs_f64() * 1_000.0).collect();
    ms.sort_by(f64::total_cmp);
    ms[SAMPLES / 2]
}

fn time_fn<T>(mut f: impl FnMut() -> T) -> f64 {
    time(|| {
        let start = std::time::Instant::now();
        std::hint::black_box(f());
        start.elapsed()
    })
}

fn buffer(text: &str) -> Buffer {
    let mut buf = Buffer::new(BufId(1), BufCreateOpts::default());
    buf.text_mut().insert_str(0, text);
    buf.sync_after_edit(WIDTH);
    buf
}

struct VimBench {
    text: String,
    attachments: Vec<smelt_buffer::attachment::Attachment>,
    cpos: usize,
    history: UndoHistory,
    clipboard: Clipboard,
    mode: VimMode,
    curswant: Option<usize>,
    state: VimWindowState,
}

impl VimBench {
    fn new(text: &str, cpos: usize) -> Self {
        Self {
            text: text.to_string(),
            attachments: Vec::new(),
            cpos,
            history: UndoHistory::new(Some(100)),
            clipboard: Clipboard::null(),
            mode: VimMode::Normal,
            curswant: None,
            state: VimWindowState::default(),
        }
    }

    fn keys(&mut self, keys: &str) {
        for c in keys.chars() {
            let mut ctx = VimContext {
                buf: AttachedTextMut::new(&mut self.text, &mut self.attachments),
                cpos: &mut self.cpos,
                history: &mut self.history,
                clipboard: &mut self.clipboard,
                mode: &mut self.mode,
                curswant: &mut self.curswant,
                vim_state: &mut self.state,
                now: std::time::Instant::now(),
            };
            let key = KeyEvent {
                code: KeyCode::Char(c),
                modifiers: KeyModifiers::NONE,
                kind: KeyEventKind::Press,
                state: KeyEventState::empty(),
            };
            vim::handle_key(key, &mut ctx);
        }
    }
}
