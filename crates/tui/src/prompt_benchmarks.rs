//! Latency of editing a large prompt, one keystroke and frame at a time.
//!
//! Run with `cargo xtask bench-edit`. `SMELT_PROMPT_BENCH_SIZES`
//! sets the prompt sizes in bytes, `SMELT_PROMPT_BENCH_SAMPLES` the
//! keystrokes per case and `SMELT_PROMPT_BENCH_CASE` keeps the cases whose
//! name contains it. `SMELT_PROMPT_BENCH_PROFILE=1` also prints the slowest
//! `smelt_perf` spans of each case.

use crate::app::test_harness::*;
use crossterm::event::{Event, KeyCode, KeyModifiers};
use smelt_test_support::bench::Stats;

const LINE: &str = "The quick brown fox jumps over the lazy dog, again and again and again.\n";

#[derive(Clone, Copy)]
enum At {
    Start,
    Middle,
    End,
}

#[derive(Clone, Copy)]
enum Key {
    Char,
    Backspace,
    DeleteWord,
    DeleteLine,
    Undo,
    Redo,
    Down,
    Vim(&'static str),
}

struct Case {
    name: &'static str,
    vim: bool,
    at: At,
    key: Key,
}

const CASES: &[Case] = &[
    case("type start", false, At::Start, Key::Char),
    case("type middle", false, At::Middle, Key::Char),
    case("type end", false, At::End, Key::Char),
    case("backspace middle", false, At::Middle, Key::Backspace),
    case("delete word middle", false, At::Middle, Key::DeleteWord),
    case("delete line middle", false, At::Middle, Key::DeleteLine),
    case("undo middle", false, At::Middle, Key::Undo),
    case("redo middle", false, At::Middle, Key::Redo),
    case("cursor down middle", false, At::Middle, Key::Down),
    case("vim insert middle", true, At::Middle, Key::Char),
    case("vim x middle", true, At::Middle, Key::Vim("x")),
    case("vim dd middle", true, At::Middle, Key::Vim("dd")),
    case("vim u middle", true, At::Middle, Key::Vim("u")),
];

const fn case(name: &'static str, vim: bool, at: At, key: Key) -> Case {
    Case { name, vim, at, key }
}

#[test]
#[ignore = "benchmark; see the module docs"]
fn prompt_edit_benchmark() {
    let sizes = std::env::var("SMELT_PROMPT_BENCH_SIZES")
        .ok()
        .map(|s| s.split(',').filter_map(|n| n.trim().parse().ok()).collect())
        .unwrap_or_else(|| vec![100_000, 1_000_000, 5_000_000]);
    let samples = std::env::var("SMELT_PROMPT_BENCH_SAMPLES")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(30);
    let filter = std::env::var("SMELT_PROMPT_BENCH_CASE").unwrap_or_default();
    println!("size_bytes,case,p50_ms,p95_ms,max_ms,alloc_kb_per_key,undo_history_mb");
    for &size in &sizes {
        let text = LINE.repeat(size / LINE.len());
        for case in CASES.iter().filter(|case| case.name.contains(&filter)) {
            run_case(&text, case, samples);
        }
    }
}

fn run_case(text: &str, case: &Case, samples: usize) {
    let mut app = TestApp::builder()
        .with_ephemeral(true)
        .with_vim(case.vim)
        .build();
    app.set_terminal_size(120, 40);
    app.feed_one(SourceEvent::Term(Event::Paste(text.to_string())));
    if case.vim {
        app.press(KeyCode::Esc);
    }
    let cpos = match case.at {
        At::Start => 0,
        At::Middle => text.len() / 2 / LINE.len() * LINE.len() + 4,
        At::End => text.len(),
    };
    prepare(&mut app, case, cpos, samples);
    app.render_silent();

    let profile = std::env::var_os("SMELT_PROMPT_BENCH_PROFILE").is_some();
    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(profile);
    smelt_perf::alloc::set_enabled(true);
    let mut timings = Vec::with_capacity(samples);
    let mut bytes = 0;
    for i in 0..samples {
        if matches!(case.key, Key::DeleteLine) {
            // Each sample deletes text from a line of its own.
            set_cpos(&mut app, cpos + i * LINE.len());
        }
        let before = smelt_perf::alloc::thread_snapshot();
        let start = std::time::Instant::now();
        press(&mut app, case.key, i);
        app.render_silent();
        timings.push(start.elapsed().as_secs_f64() * 1_000.0);
        bytes += smelt_perf::alloc::thread_snapshot().1 - before.1;
    }
    smelt_perf::alloc::set_enabled(false);
    smelt_perf::perf::set_enabled(false);
    if profile {
        print_profile(samples);
    }

    let stats = Stats::from(&timings);
    println!(
        "{},{},{:.3},{:.3},{:.3},{:.0},{:.1}",
        text.len(),
        case.name,
        stats.p50,
        stats.p95,
        stats.max,
        bytes as f64 / samples as f64 / 1024.0,
        undo_history_bytes(&app) as f64 / 1e6,
    );
}

/// The spans that took the most time per key, with their allocations.
fn print_profile(samples: usize) {
    let snapshot = smelt_perf::perf::snapshot();
    let mut rows = snapshot.durations;
    rows.sort_by_key(|row| std::cmp::Reverse(row.total_us));
    for row in rows.iter().take(12) {
        let bytes = snapshot
            .allocs
            .iter()
            .find(|alloc| alloc.label == row.label)
            .map_or(0, |alloc| alloc.bytes_total);
        println!(
            "  {:<48} {:>8.3} ms/key {:>10.0} KB/key",
            row.label,
            row.total_us as f64 / 1_000.0 / samples as f64,
            bytes as f64 / 1024.0 / samples as f64,
        );
    }
}

/// Put the cursor at `cpos` and build the undo history the case walks.
fn prepare(app: &mut TestApp, case: &Case, cpos: usize, samples: usize) {
    set_cpos(app, cpos);
    match case.key {
        Key::Undo | Key::Redo => {
            for _ in 0..samples {
                app.press_mod(KeyCode::Backspace, KeyModifiers::SUPER);
                app.type_text("x");
            }
            if matches!(case.key, Key::Redo) {
                for _ in 0..samples {
                    press(app, Key::Undo, 0);
                }
            }
        }
        Key::Vim("u") => {
            for _ in 0..samples {
                app.type_char('x');
            }
        }
        Key::Char if case.vim => app.type_char('i'),
        _ => {}
    }
}

fn press(app: &mut TestApp, key: Key, i: usize) {
    match key {
        // Words of four letters, so typing crosses word boundaries.
        Key::Char if i % 5 == 4 => app.type_char(' '),
        Key::Char => app.type_char('a'),
        Key::Backspace => app.press(KeyCode::Backspace),
        Key::DeleteWord => app.press_mod(KeyCode::Backspace, KeyModifiers::ALT),
        Key::DeleteLine => app.press_mod(KeyCode::Backspace, KeyModifiers::SUPER),
        Key::Undo => app.press_mod(KeyCode::Char('z'), KeyModifiers::SUPER),
        Key::Redo => app.press_mod(
            KeyCode::Char('z'),
            KeyModifiers::SUPER | KeyModifiers::SHIFT,
        ),
        Key::Down => app.press(KeyCode::Down),
        Key::Vim(keys) => app.type_text(keys),
    }
}

fn set_cpos(app: &mut TestApp, cpos: usize) {
    app.tui
        .ui
        .win_mut(crate::app::PROMPT_WIN)
        .expect("prompt window")
        .set_cpos(cpos);
}

fn undo_history_bytes(app: &TestApp) -> usize {
    let buf = app
        .tui
        .ui
        .buf(crate::app::PROMPT_EDIT_BUF)
        .expect("prompt buffer");
    buf.history
        .iter_undo()
        .chain(buf.history.iter_redo())
        .map(|entry| entry.buf.len())
        .sum()
}
