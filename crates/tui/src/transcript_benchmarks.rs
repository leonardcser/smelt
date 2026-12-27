use crate::app::test_harness::*;
use crate::app::AppFocus;
use crossterm::event::{KeyCode, KeyModifiers};
use protocol::TurnEvent;
use smelt_edit::VimMode;
use smelt_test_support::bench::{self, Stats};

fn transcript_row_cursor_row(app: &TestApp) -> smelt_edit::RowIndex {
    app.tui
        .transcript_win()
        .row_cursor()
        .expect("row-document transcript cursor")
        .row
}

fn transcript_total_rows(app: &TestApp) -> smelt_edit::RowIndex {
    let win = app.tui.transcript_win();
    let buf = app.tui.ui.buf(win.buf).expect("transcript buffer");
    win.scroll_row_total(buf)
}

#[derive(Default)]
struct UiFrames {
    timings: Vec<f64>,
    allocs: u64,
    bytes: u64,
}

impl UiFrames {
    fn measure(&mut self, warmup: bool, frame: impl FnOnce()) {
        let before = smelt_perf::alloc::thread_snapshot();
        let start = std::time::Instant::now();
        frame();
        let elapsed = elapsed_ms(start.elapsed());
        let after = smelt_perf::alloc::thread_snapshot();
        if !warmup {
            self.timings.push(elapsed);
            self.allocs += after.0 - before.0;
            self.bytes += after.1 - before.1;
        }
    }

    fn report(&self, case: &str) {
        let frames = self.timings.len() as f64;
        bench::record("ui", case, "frame", "ms", &self.timings);
        bench::record(
            "ui",
            case,
            "allocs",
            "count",
            &[self.allocs as f64 / frames],
        );
        bench::record(
            "ui",
            case,
            "allocated",
            "bytes",
            &[self.bytes as f64 / frames],
        );
    }
}

fn benchmark_picker_frames(count: usize, samples: usize) {
    let mut app = TestApp::builder()
        .with_ephemeral(true)
        .with_vim(false)
        .build();
    app.set_terminal_size(120, 40);
    app.render_unchecked();
    app.run_lua_result(&format!(
        r#"
        local rows = {{}}
        for i = 1, {count} do rows[i] = {{ label = 'item ' .. i, description = 'choice' }} end
        function open_picker()
            choices = smelt.picker.new({{ items = rows, placement = 'prompt_docked' }})
        end
    "#
    ))
    .unwrap();
    let [mut open, mut near, mut wrap, mut filter] = std::array::from_fn(|_| UiFrames::default());
    for i in 0..samples + 8 {
        let warmup = i < 8;
        open.measure(warmup, || {
            app.run_lua_result("open_picker()").unwrap();
            app.render_unchecked();
        });
        // The best match is at the bottom. Return to it after each move.
        for (frames, key, back, expected) in [
            (&mut near, KeyCode::Up, KeyCode::Down, 2),
            (&mut wrap, KeyCode::Down, KeyCode::Up, count),
        ] {
            frames.measure(warmup, || {
                app.press(key);
                app.render_unchecked();
            });
            assert_eq!(
                app.eval_lua::<String>("return choices:selected().label")
                    .unwrap(),
                format!("item {expected}")
            );
            app.press(back);
            app.render_unchecked();
        }
        filter.measure(warmup, || {
            app.type_char('3');
            app.render_unchecked();
        });
        app.run_lua_result("assert(choices:selected().label:find('3'))")
            .unwrap();
        app.press(KeyCode::Esc);
        app.render_unchecked();
        assert!(!app.has_pickers());
    }
    for (case, frames) in [
        ("open", open),
        ("near", near),
        ("wrap", wrap),
        ("first-filter", filter),
    ] {
        frames.report(&format!("picker-{case}-{count}"));
    }
}

#[test]
#[ignore = "run with cargo xtask bench transcript"]
fn default_ui_frame_benchmark_suite() {
    let samples = env_positive_usize("SMELT_UI_BENCH_SAMPLES", 1000);
    smelt_perf::alloc::set_enabled(true);
    for case in ["idle", "typing", "streaming", "scrolling"] {
        let mut app = TestApp::builder()
            .with_ephemeral(true)
            .with_vim(false)
            .build();
        app.set_terminal_size(120, 40);
        app.animate_with_virtual_clock();
        for i in 0..100 {
            app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
                text: format!("default UI prompt {i}"),
                image_labels: Vec::new(),
                command: false,
                sent_at_ms: None,
            });
            app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
                content: format!(
                    "default UI response {i}\n{}",
                    "alpha beta gamma delta\n".repeat(4)
                )
                .into(),
            });
        }
        app.render_unchecked();
        if case == "streaming" {
            app.start_turn(1);
        }
        if case == "scrolling" {
            app.pin_transcript_scroll(150);
        }
        let mut frames = UiFrames::default();
        for i in 0..samples + 32 {
            app.clock.advance(std::time::Duration::from_millis(16));
            app.tui
                .lua
                .lua()
                .globals()
                .set(
                    "animation_now",
                    protocol::clock::unix_time_ms(app.clock.as_ref()),
                )
                .unwrap();
            frames.measure(i < 32, || {
                app.tick_timers();
                match case {
                    "typing" if i % 2 == 0 => app.type_char('a'),
                    "typing" => app.press(KeyCode::Backspace),
                    "streaming" => app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
                        TurnEvent::TextDelta {
                            delta: "streamed text ".into(),
                        },
                    ))),
                    "scrolling" => {
                        use crossterm::event::{Event, MouseEvent, MouseEventKind};
                        let rect = app.tui.layout.transcript;
                        app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
                            kind: if i % 2 == 0 {
                                MouseEventKind::ScrollUp
                            } else {
                                MouseEventKind::ScrollDown
                            },
                            column: rect.x + 2,
                            row: rect.y + 2,
                            modifiers: KeyModifiers::NONE,
                        })));
                    }
                    "idle" => {}
                    _ => unreachable!(),
                }
                app.render_unchecked();
            });
        }
        if case == "streaming" {
            assert!(app.streaming_state().text);
        }
        if case == "scrolling" {
            let viewport = app.transcript_window();
            assert!(viewport.scroll_top > 0 && !viewport.following_tail);
        }
        frames.report(case);
    }
    for count in [30, 10_000] {
        benchmark_picker_frames(count, samples.min(100));
    }
}

#[test]
#[ignore = "run with cargo xtask bench transcript"]
fn transcript_layout_projection_benchmark_suite() {
    crate::transcript_layout_bench::run_layout_benchmark();
}

#[test]
#[ignore = "run with cargo xtask bench transcript"]
fn transcript_true_resume_benchmark_suite() {
    const BLOCK_BYTES: usize = 4 * 1024;
    const PARAGRAPH: &str =
        "Resume stays quick however long the session is, since only its end is shown first.\n";

    let target_bytes = env_positive_usize("SMELT_TRANSCRIPT_RESUME_BENCH_BYTES", 10 * 1024 * 1024);
    let body = PARAGRAPH.repeat(BLOCK_BYTES / PARAGRAPH.len());
    let mut transcript = smelt_transcript::content::transcript::Transcript::new();
    for index in 0..target_bytes.div_ceil(BLOCK_BYTES) {
        transcript.push(smelt_core::Block::Text {
            content: format!("# Resumed response {index}\n\n{body}").into(),
        });
    }
    let records = transcript.history.block_records();
    let mut app = TestApp::builder().build();
    app.tui.handle_resize(100, 40);
    let session = app.new_session();
    crate::session_fixtures::save_session(&app.session.core.sessions, &session, &records);
    let last = format!("Resumed response {}", records.len() - 1);
    drop((records, transcript));
    app.render_unchecked();

    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    let before = smelt_perf::alloc::snapshot();
    let started_at = std::time::Instant::now();
    assert!(app.resume_session(&session.id));
    let opened_ms = elapsed_ms(started_at.elapsed());
    app.render_unchecked();
    let shown_ms = elapsed_ms(started_at.elapsed());
    let after = smelt_perf::alloc::snapshot();
    let snapshot = smelt_perf::perf::snapshot();
    smelt_perf::perf::set_enabled(false);
    assert!(app.presented_frame().text().contains(PARAGRAPH.trim()));
    assert!(app.tui.transcript.history().blocks().iter().any(|id| {
        let block = app.tui.transcript.history().block(*id);
        block.is_some_and(|block| block.first_line().contains(&last))
    }));
    assert_no_full_session_reads(&snapshot);
    search_perf_snapshot("resume", &snapshot);

    let case = format!("{}mib", target_bytes >> 20);
    for (metric, unit, value) in [
        ("opened", "ms", opened_ms),
        ("shown", "ms", shown_ms),
        (
            "allocated",
            "bytes",
            smelt_perf::alloc::delta(before, after).bytes_allocated as f64,
        ),
        (
            "retained",
            "bytes",
            after.current_bytes as f64 - before.current_bytes as f64,
        ),
    ] {
        bench::record("resume", &case, metric, unit, &[value]);
    }
}

#[derive(Clone, Copy, Debug)]
struct NavSample {
    search_ms: f64,
    ctrl_d20_ms: f64,
    ctrl_u20_ms: f64,
    gg_ms: f64,
    g_ms: f64,
    previous_user_pill_ms: f64,
    bottom_pill_ms: f64,
    rows: smelt_edit::RowIndex,
}

fn elapsed_ms(elapsed: std::time::Duration) -> f64 {
    elapsed.as_secs_f64() * 1_000.0
}

fn env_positive_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

fn benchmark_runs() -> usize {
    env_positive_usize("SMELT_TRANSCRIPT_BENCH_RUNS", 3)
}

fn transcript_navigation_bench_app() -> TestApp {
    let mut app = TestApp::builder().with_vim(true).build();
    app.tui.handle_resize(100, 32);
    for i in 0..4_000 {
        app.session
            .push_block(smelt_transcript::transcript_model::Block::User {
                text: format!("navigation bench prompt {i:04}"),
                image_labels: Vec::new(),
                command: false,
                sent_at_ms: None,
            });
        let marker = if i == 3_777 { " needle-target" } else { "" };
        let content = if i == 3_999 {
            (0..60)
                .map(|line| {
                    format!(
                        "navigation bench final response {line:02}: {}",
                        "alpha beta gamma delta ".repeat(3)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            format!(
                "navigation bench response {i:04}{marker}: {}",
                "alpha beta gamma delta ".repeat(3)
            )
        };
        app.session
            .push_block(smelt_transcript::transcript_model::Block::Text {
                content: content.into(),
            });
    }
    app.render_unchecked();
    focus_transcript(&mut app);
    app
}

fn run_navigation_sample() -> NavSample {
    let mut app = transcript_navigation_bench_app();
    let rows = transcript_total_rows(&app);

    app.type_char('g');
    app.type_char('g');
    let search_start = std::time::Instant::now();
    app.type_char('/');
    app.type_text("needle-target");
    app.press(KeyCode::Enter);
    app.render_unchecked();
    let search_ms = elapsed_ms(search_start.elapsed());
    assert!(app.tui.overlays.search_session().is_some());
    assert!(transcript_row_cursor_row(&app) > rows / 2);

    app.type_char('g');
    app.type_char('g');
    app.render_unchecked();
    let ctrl_d_start = std::time::Instant::now();
    for _ in 0..20 {
        app.press_mod(KeyCode::Char('d'), KeyModifiers::CONTROL);
        app.render_unchecked();
    }
    let ctrl_d20_ms = elapsed_ms(ctrl_d_start.elapsed());
    assert!(transcript_row_cursor_row(&app) > 0);

    app.type_char('G');
    app.render_unchecked();
    let ctrl_u_start = std::time::Instant::now();
    for _ in 0..20 {
        app.press_mod(KeyCode::Char('u'), KeyModifiers::CONTROL);
        app.render_unchecked();
    }
    let ctrl_u20_ms = elapsed_ms(ctrl_u_start.elapsed());
    let rows_after_ctrl_u = transcript_total_rows(&app);
    assert!(transcript_row_cursor_row(&app) < rows_after_ctrl_u.saturating_sub(1));

    let gg_start = std::time::Instant::now();
    app.type_char('g');
    app.type_char('g');
    app.render_unchecked();
    let gg_ms = elapsed_ms(gg_start.elapsed());
    assert_eq!(transcript_row_cursor_row(&app), 0);

    let g_start = std::time::Instant::now();
    app.type_char('G');
    app.render_unchecked();
    let g_ms = elapsed_ms(g_start.elapsed());
    let rows = transcript_total_rows(&app);
    assert!(transcript_row_cursor_row(&app) >= rows.saturating_sub(2));

    let (previous_user_pill_ms, bottom_pill_ms) = measure_scroll_pills(&mut app);

    NavSample {
        search_ms,
        ctrl_d20_ms,
        ctrl_u20_ms,
        gg_ms,
        g_ms,
        previous_user_pill_ms,
        bottom_pill_ms,
        rows,
    }
}

fn search_bench_bytes() -> usize {
    env_positive_usize("SMELT_TRANSCRIPT_BENCH_SEARCH_BYTES", 50 * 1024 * 1024)
}

fn transcript_bench_warmup_enabled() -> bool {
    !matches!(
        std::env::var("SMELT_TRANSCRIPT_BENCH_NO_WARMUP").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

fn push_search_bench_transcript(app: &mut TestApp, target_bytes: usize) -> usize {
    let mut approx_bytes = 0usize;
    let mut i = 0usize;
    while approx_bytes < target_bytes {
        let rare = if approx_bytes > target_bytes * 9 / 10 && i.is_multiple_of(17) {
            " needle-target"
        } else {
            ""
        };
        let user = format!(
            "search bench prompt {i}{rare}: {}",
            "common-token transcript search cached navigation ".repeat(10)
        );
        approx_bytes += user.len();
        app.session
            .push_block(smelt_transcript::transcript_model::Block::User {
                text: user,
                image_labels: vec![],
                command: false,
                sent_at_ms: None,
            });

        let assistant = format!(
            "# Search batch {i}\n\n{}\n\n```rust\nfn search_bench_{i}() {{ println!(\"common-token {i}\"); }}\n```\n\n{}",
            "markdown rendered rows include common-token and wrapping pressure ".repeat(22),
            "tail rows remain searchable through the transcript trigram index ".repeat(18),
        );
        approx_bytes += assistant.len();
        app.session
            .push_block(smelt_transcript::transcript_model::Block::Text {
                content: assistant.into(),
            });

        if i.is_multiple_of(9) {
            let command = format!("python bench_search.py --batch {i}");
            let output = (0..60)
                .map(|j| {
                    format!(
                        "tool result {i}.{j}: {}",
                        "common-token visible materialization exact verification ".repeat(6)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            approx_bytes += command.len() + output.len();
            app.session
                .push_block(smelt_transcript::transcript_model::Block::Exec {
                    command,
                    output: output.into(),
                });
        }
        i += 1;
    }
    approx_bytes
}

fn transcript_perf_metric(label: &str) -> bool {
    ["session:", "store:", "transcript:"]
        .iter()
        .any(|prefix| label.starts_with(prefix))
}

fn search_perf_snapshot(label: &str, snapshot: &smelt_perf::perf::Snapshot) {
    let search_metric = |name: &str| {
        transcript_perf_metric(name)
            || matches!(name, "compositor:compose" | "compositor:project_transcript")
    };
    for row in snapshot
        .allocs
        .iter()
        .filter(|row| search_metric(row.label))
    {
        eprintln!(
            "TRANSCRIPT_SEARCH_PERF_ALLOC label={} metric={} count={} allocs={} bytes={}",
            label, row.label, row.count, row.allocs_total, row.bytes_total
        );
    }
    for row in snapshot
        .durations
        .iter()
        .filter(|row| search_metric(row.label))
    {
        eprintln!(
            "TRANSCRIPT_SEARCH_PERF_DURATION label={} metric={} count={} last_us={} total_us={} p95_us={} max_us={}",
            label, row.label, row.count, row.last_us, row.total_us, row.p95_us, row.max_us
        );
    }
    for row in snapshot
        .values
        .iter()
        .filter(|row| transcript_perf_metric(row.label))
    {
        eprintln!(
            "TRANSCRIPT_SEARCH_PERF_VALUE label={} metric={} count={} last={} total={} p95={} max={}",
            label, row.label, row.count, row.last, row.total, row.p95, row.max
        );
    }
}

fn click_named_window(app: &mut TestApp, name: &str) {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let win = app
        .ui_probe()
        .named_win(name)
        .unwrap_or_else(|| panic!("missing benchmark window {name}"));
    let rect = app
        .ui_probe()
        .split_rect(win)
        .or_else(|| {
            app.ui_probe()
                .win(win)
                .and_then(|win| win.viewport.map(|viewport| viewport.rect))
        })
        .unwrap_or_else(|| panic!("missing benchmark window rect {name}"));
    let row = rect.y.saturating_add(rect.height.saturating_sub(1) / 2);
    let column = rect.x.saturating_add(rect.width.saturating_sub(1) / 2);
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        app.feed_one(SourceEvent::Term(crossterm::event::Event::Mouse(
            MouseEvent {
                kind,
                row,
                column,
                modifiers: KeyModifiers::empty(),
            },
        )));
    }
}

fn assert_scroll_pill_operation_gates(snapshot: &smelt_perf::perf::Snapshot, label: &str) {
    assert_no_full_session_reads(snapshot);
    let full_layouts = snapshot.duration("transcript:rebuild_row_index").count;
    assert_eq!(
        full_layouts, 0,
        "{label} rebuilt the complete transcript height index"
    );
    let exactified_nodes = snapshot
        .value("transcript:row_index:exactify_missing")
        .total;
    assert!(
        exactified_nodes <= 128,
        "{label} exactified {exactified_nodes} nodes, expected bounded target and viewport work"
    );
    let materialized_rows = snapshot.value("transcript:collect_nodes_range:rows").total;
    assert!(
        materialized_rows <= 1_024,
        "{label} materialized {materialized_rows} rows, expected bounded viewport work"
    );
    let reused = snapshot
        .value("transcript:prepare_row_index:reused_index")
        .max;
    assert_eq!(reused, 1, "{label} did not reuse the transcript row index");
}

/// Settles Lua garbage before a single-frame timing. An incremental GC step
/// over the fixture heap costs about as much as one pill click, and where it
/// lands depends on earlier allocations, not on the operation measured.
fn collect_lua_garbage(app: &mut TestApp) {
    app.tui.lua.lua.gc_collect().expect("collect Lua garbage");
}

fn measure_scroll_pills(app: &mut TestApp) -> (f64, f64) {
    app.render_unchecked();
    let tail_scroll = app.tui.transcript_win().scroll_top();
    assert!(app
        .ui_probe()
        .named_win("smelt.scroll_pills.top.win")
        .is_some());

    collect_lua_garbage(app);
    smelt_perf::perf::clear();
    let previous_user_start = std::time::Instant::now();
    click_named_window(app, "smelt.scroll_pills.top.win");
    app.render_unchecked();
    let previous_user_pill_ms = elapsed_ms(previous_user_start.elapsed());
    let previous_user_snapshot = smelt_perf::perf::snapshot();
    assert_scroll_pill_operation_gates(&previous_user_snapshot, "previous_user_pill");
    assert!(
        app.tui.transcript_win().scroll_top() < tail_scroll,
        "previous-user pill did not move above the transcript tail"
    );
    assert!(app
        .ui_probe()
        .named_win("smelt.scroll_pills.bottom.win")
        .is_some());
    app.render_unchecked();

    collect_lua_garbage(app);
    smelt_perf::perf::clear();
    let bottom_start = std::time::Instant::now();
    click_named_window(app, "smelt.scroll_pills.bottom.win");
    app.render_unchecked();
    let bottom_pill_ms = elapsed_ms(bottom_start.elapsed());
    let bottom_snapshot = smelt_perf::perf::snapshot();
    assert_scroll_pill_operation_gates(&bottom_snapshot, "bottom_pill");
    // Total rows are estimates that measurement may lower, so the bottom is
    // where the rows end now, not the row the tail started on.
    let window = app.transcript_window();
    let viewport_rows = window.viewport.expect("transcript viewport").rect.height;
    assert!(app.tui.transcript_win().is_following_tail());
    assert_eq!(
        window.scroll_top,
        transcript_total_rows(app).saturating_sub(smelt_edit::RowIndex::from(viewport_rows)),
        "bottom pill did not scroll to the last row"
    );
    assert!(
        app.transcript_viewport_lines()
            .iter()
            .any(|line| line.contains("navigation bench final response 59")),
        "bottom pill did not show the transcript's last line"
    );

    (previous_user_pill_ms, bottom_pill_ms)
}

fn assert_search_refinement_gates(
    snapshot: &smelt_perf::perf::Snapshot,
    label: &str,
    max_rows_per_refinement: u64,
    max_total_rows: u64,
) {
    assert_no_full_session_reads(snapshot);
    for metric in [
        "transcript:display_rows_for_range:rows",
        "transcript:exactified_rows",
    ] {
        let max = snapshot.value(metric).max;
        let total = snapshot.value(metric).total;
        assert!(
            max <= max_rows_per_refinement,
            "{label} recorded {metric} max {max}, expected <= {max_rows_per_refinement}"
        );
        assert!(
            total <= max_total_rows,
            "{label} recorded {metric} total {total}, expected <= {max_total_rows}"
        );
    }
}

struct SearchBenchSample {
    bytes: usize,
    rows: smelt_edit::RowIndex,
    /// Each operation and how many milliseconds it took.
    operations: Vec<(&'static str, f64)>,
}

fn assert_view_operation_gates(snapshot: &smelt_perf::perf::Snapshot, label: &str) {
    assert_no_full_session_reads(snapshot);
    let materialized_rows = snapshot.value("transcript:collect_nodes_range:rows").total;
    assert!(
        materialized_rows <= 1024,
        "{label} materialized {materialized_rows} rows, expected bounded viewport work"
    );
    let prepared = snapshot
        .value("transcript:prepare_row_index:reused_index")
        .max;
    assert_eq!(
        prepared, 1,
        "{label} rebuilt the row index instead of reusing it"
    );
    let rebuild_us = snapshot
        .duration("transcript:prepare_row_index:rebuild_index")
        .max_us;
    assert_eq!(
        rebuild_us, 0,
        "{label} rebuilt the full row index in {rebuild_us}us"
    );
}

fn assert_copy_operation_gates(
    snapshot: &smelt_perf::perf::Snapshot,
    label: &str,
    max_requested_rows: u64,
) {
    assert_no_full_session_reads(snapshot);
    let exactified_rows = snapshot.value("transcript:exactified_rows").total;
    assert!(
        exactified_rows <= max_requested_rows,
        "{label} exactified {exactified_rows} rows, expected <= {max_requested_rows}"
    );
    let materialized_rows = snapshot.value("transcript:collect_nodes_range:rows").total;
    assert!(
        materialized_rows <= 256,
        "{label} materialized {materialized_rows} rows, expected bounded copy work"
    );
    let prepared = snapshot
        .value("transcript:prepare_row_index:reused_index")
        .max;
    assert_eq!(
        prepared, 1,
        "{label} rebuilt the row index instead of reusing it"
    );
    let rebuild_us = snapshot
        .duration("transcript:prepare_row_index:rebuild_index")
        .max_us;
    assert_eq!(
        rebuild_us, 0,
        "{label} rebuilt the full row index in {rebuild_us}us"
    );
}

fn assert_burst_operation_gates(snapshot: &smelt_perf::perf::Snapshot, label: &str) {
    assert_no_full_session_reads(snapshot);
    let materialized_rows = snapshot.value("transcript:collect_nodes_range:rows").total;
    assert!(
        materialized_rows <= 4096,
        "{label} materialized {materialized_rows} rows, expected bounded viewport work"
    );
}

#[derive(Clone, Copy, Debug)]
enum BurstBenchKey {
    CtrlD,
    CtrlU,
    Down,
    Up,
}

impl BurstBenchKey {
    fn press(self, app: &mut TestApp) {
        match self {
            Self::CtrlD => app.press_mod(KeyCode::Char('d'), KeyModifiers::CONTROL),
            Self::CtrlU => app.press_mod(KeyCode::Char('u'), KeyModifiers::CONTROL),
            Self::Down => app.press(KeyCode::Down),
            Self::Up => app.press(KeyCode::Up),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum BurstBenchPosition {
    Top,
    Middle,
    Bottom,
}

fn save_bench_fixture(app: &mut TestApp, label: &str) -> smelt_store::StoreHead {
    app.ensure_writer_ready();
    app.save_session();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        app.render_unchecked();
        app.session.save_deferred_session_batch_if_ready();
        let outcome = app.flush_persist();
        match outcome {
            smelt_session::writer::PersistenceFlushOutcome::Durable => {
                // The app takes the durable save in as the event loop would,
                // so measurements start from a settled fixture.
                app.session.drain_persist_reports();
                app.render_unchecked();
                break app
                    .session
                    .conversation
                    .open()
                    .persistence_status()
                    .and_then(|status| status.durable)
                    .expect("durable save")
                    .head;
            }
            smelt_session::writer::PersistenceFlushOutcome::Deadline
                if std::time::Instant::now() < deadline => {}
            other => panic!("{label} fixture persistence failed: {other:?}"),
        }
    }
}

/// Shows the saved session of `app` again, as a UI that knows nothing of it yet.
fn show_session_again(app: &mut TestApp) {
    let id = app.session.conversation.id().to_owned();
    assert!(app.resume_session(&id));
    app.tui.handle_resize(100, 32);
    focus_transcript(app);
    app.render_unchecked();
}

/// Puts the cursor into the transcript, in Vim's normal mode.
fn focus_transcript(app: &mut TestApp) {
    app.tui.app_focus = AppFocus::Content;
    app.tui.ui.set_focus(crate::app::TRANSCRIPT_WIN);
    let win = app.tui.transcript_win_mut();
    win.configure(|c| c.vim_enabled = true);
    win.set_vim_mode(VimMode::Normal);
}

fn prepare_burst_bench_position(app: &mut TestApp, position: BurstBenchPosition) {
    app.type_text(match position {
        BurstBenchPosition::Top => "gg",
        BurstBenchPosition::Middle => "50%",
        BurstBenchPosition::Bottom => "G",
    });
    app.render_unchecked();
}

fn measure_transcript_burst_operation(
    app: &mut TestApp,
    label: &'static str,
    report_perf: bool,
    position: BurstBenchPosition,
    key: BurstBenchKey,
) -> f64 {
    const BURST_EVENTS: usize = 80;

    prepare_burst_bench_position(app, position);
    app.tui.transcript.set_scroll_trace_enabled(false);
    smelt_perf::perf::clear();
    let start = std::time::Instant::now();
    for _ in 0..BURST_EVENTS {
        key.press(app);
    }
    app.render_unchecked();
    let ms = elapsed_ms(start.elapsed());
    let snapshot = smelt_perf::perf::snapshot();
    if report_perf {
        search_perf_snapshot(label, &snapshot);
    }
    assert_burst_operation_gates(&snapshot, label);
    ms
}

fn measure_transcript_view_operation(
    app: &mut TestApp,
    label: &'static str,
    report_perf: bool,
    operation: impl FnOnce(&mut TestApp),
) -> f64 {
    smelt_perf::perf::clear();
    let start = std::time::Instant::now();
    operation(app);
    app.render_unchecked();
    let ms = elapsed_ms(start.elapsed());
    let snapshot = smelt_perf::perf::snapshot();
    if report_perf {
        search_perf_snapshot(label, &snapshot);
    }
    assert_view_operation_gates(&snapshot, label);
    ms
}

fn measure_transcript_copy_operation(
    app: &mut TestApp,
    label: &'static str,
    report_perf: bool,
    start_row: smelt_edit::RowIndex,
    copied_rows: smelt_edit::RowIndex,
) -> f64 {
    let end_row = start_row.saturating_add(copied_rows.saturating_sub(1));
    let range = smelt_edit::DocRange {
        start: smelt_edit::DocPosition {
            row: start_row,
            byte_col: 0,
        },
        end: smelt_edit::DocPosition {
            row: end_row,
            byte_col: usize::MAX,
        },
    };
    smelt_perf::perf::clear();
    let start = std::time::Instant::now();
    let out = app
        .tui
        .read_document_rows(
            crate::app::TRANSCRIPT_WIN,
            smelt_edit::RowsCopy::selection(range),
        )
        .expect("copy transcript rows");
    let ms = elapsed_ms(start.elapsed());
    assert!(!out.clipboard.is_empty());
    assert!(!out.kill_ring.is_empty());
    let snapshot = smelt_perf::perf::snapshot();
    if report_perf {
        search_perf_snapshot(label, &snapshot);
    }
    assert_copy_operation_gates(&snapshot, label, copied_rows.saturating_add(1));
    ms
}

/// Searches in a session that was just resumed, so the first search gets the
/// entries before the latest ones.
fn measure_resumed_search(app: &mut TestApp, report_perf: bool) -> [(&'static str, f64); 3] {
    app.tui.transcript.set_scroll_trace_enabled(false);
    let rare_ms = measure_search(app, "resumed_rare", report_perf, "needle-target");
    let common_ms = measure_search(app, "resumed_common", report_perf, "common-token");
    let next100_ms = measure_next100(app, "resumed_next100", report_perf);
    [
        ("resumed_rare", rare_ms),
        ("resumed_common", common_ms),
        ("resumed_next100", next100_ms),
    ]
}

fn measure_search(app: &mut TestApp, label: &'static str, report_perf: bool, query: &str) -> f64 {
    smelt_perf::perf::clear();
    let start = std::time::Instant::now();
    app.submit_search(
        crate::app::TRANSCRIPT_WIN,
        crate::app::search::SearchDirection::Forward,
        query.into(),
    );
    app.sync();
    app.render_unchecked();
    let ms = elapsed_ms(start.elapsed());
    let snapshot = smelt_perf::perf::snapshot();
    if report_perf {
        search_perf_snapshot(label, &snapshot);
    }
    assert_search_refinement_gates(&snapshot, label, 512, 2048);
    ms
}

fn measure_next100(app: &mut TestApp, label: &'static str, report_perf: bool) -> f64 {
    smelt_perf::perf::clear();
    let start = std::time::Instant::now();
    for _ in 0..100 {
        app.type_char('n');
        app.render_unchecked();
    }
    let ms = elapsed_ms(start.elapsed());
    let snapshot = smelt_perf::perf::snapshot();
    if report_perf {
        search_perf_snapshot(label, &snapshot);
    }
    assert_search_refinement_gates(&snapshot, label, 512, 32_000);
    assert_eq!(
        snapshot
            .duration("transcript:plan_viewport_projection")
            .count,
        100,
        "{label} should lay out once per frame"
    );
    ms
}

fn resumed_wheel_bench_bytes() -> usize {
    env_positive_usize("SMELT_TRANSCRIPT_RESUMED_WHEEL_BYTES", 5 * 1024 * 1024)
}

fn resumed_wheel_bench_frames() -> usize {
    env_positive_usize("SMELT_TRANSCRIPT_RESUMED_WHEEL_FRAMES", 240)
}

fn resumed_wheel_bench_ticks_per_frame() -> usize {
    env_positive_usize("SMELT_TRANSCRIPT_RESUMED_WHEEL_TICKS", 24)
}

fn run_resumed_wheel_scroll_bench_sample(
    target_bytes: usize,
    frames: usize,
    ticks_per_frame: usize,
) {
    let mut app = TestApp::builder().with_vim(true).build();
    app.tui.handle_resize(100, 32);
    let bytes = push_search_bench_transcript(&mut app, target_bytes);
    app.render_unchecked();
    save_bench_fixture(&mut app, "resumed wheel");

    show_session_again(&mut app);
    app.type_char('G');
    app.render_unchecked();
    app.tui.transcript.set_scroll_trace_enabled(false);

    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    let frame_times: Vec<_> = (0..frames)
        .map(|_| {
            let start = std::time::Instant::now();
            for _ in 0..ticks_per_frame {
                app.transcript_scroll_probe_wheel(false, 1);
            }
            app.render_unchecked();
            start.elapsed()
        })
        .collect();
    let ms = elapsed_ms(frame_times.iter().sum());
    let snapshot = smelt_perf::perf::snapshot();
    smelt_perf::perf::set_enabled(false);
    let row_rebuilds = snapshot
        .duration("transcript:prepare_row_index:rebuild_index")
        .count;
    let row_rebuild_us = snapshot
        .duration("transcript:prepare_row_index:rebuild_index")
        .total_us;
    search_perf_snapshot("resumed_wheel_scroll", &snapshot);
    eprintln!(
        "TRANSCRIPT_RESUMED_WHEEL_SAMPLE bytes={bytes} frames={frames} ticks_per_frame={ticks_per_frame} wall_ms={ms:.3} row_rebuilds={row_rebuilds} row_rebuild_ms={:.3}",
        row_rebuild_us as f64 / 1000.0,
    );
    let case = format!("{}kib-{ticks_per_frame}-ticks", bytes >> 10);
    bench::record_durations("wheel", &case, "frame", &frame_times);
}

#[test]
#[ignore = "run with cargo xtask bench transcript"]
fn transcript_resumed_wheel_scroll_benchmark_suite() {
    run_resumed_wheel_scroll_bench_sample(
        resumed_wheel_bench_bytes(),
        resumed_wheel_bench_frames(),
        resumed_wheel_bench_ticks_per_frame(),
    );
}

fn resumed_user_jump_bench_count() -> usize {
    env_positive_usize("SMELT_TRANSCRIPT_USER_JUMP_COUNT", 200)
}

/// A copied sessions root and session to walk instead of the generated one.
fn user_jump_bench_fixture() -> Option<(std::path::PathBuf, String)> {
    let fixture =
        std::env::var_os("SMELT_TRANSCRIPT_USER_JUMP_FIXTURE").filter(|value| !value.is_empty())?;
    let session_id = std::env::var("SMELT_TRANSCRIPT_USER_JUMP_SESSION_ID")
        .expect("SMELT_TRANSCRIPT_USER_JUMP_SESSION_ID is required with a fixture");
    smelt_session::id::SessionId::parse(&session_id)
        .expect("SMELT_TRANSCRIPT_USER_JUMP_SESSION_ID must be a session ID");
    Some((fixture.into(), session_id))
}

/// How many blocks come after the one the transcript cursor is on.
fn blocks_after_cursor(app: &mut TestApp) -> Option<usize> {
    use crate::app::transcript_scroll::TranscriptViewportAnchor;

    let win = app.tui.transcript_win();
    let row = win.row_cursor()?.row;
    let width = win.viewport?.columns.text_width.max(1);
    let pane = &mut app.tui.transcript;
    let anchor = pane.viewport_anchor_at_row(&app.tui.lua, width, row);
    let TranscriptViewportAnchor::Content { block_id, .. } = anchor else {
        return None;
    };
    let history = pane.history();
    Some(history.blocks().len() - 1 - history.position(block_id)?)
}

/// The bench prompt number on the transcript cursor row.
fn cursor_bench_prompt(app: &TestApp) -> Option<usize> {
    let rows = app
        .tui
        .transcript_win()
        .viewport
        .map_or(0, |viewport| viewport.rect.height);
    let row = app.transcript_cursor_screen_row(rows)?;
    let line = app
        .transcript_viewport_lines()
        .into_iter()
        .nth(usize::from(row))?;
    let rest = line.split("search bench prompt ").nth(1)?;
    rest.split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

fn assert_resumed_user_jump_gates(snapshot: &smelt_perf::perf::Snapshot, label: &str) {
    assert_no_full_session_reads(snapshot);
    let materialized_rows = snapshot.value("transcript:collect_nodes_range:rows").total;
    assert!(
        materialized_rows <= 4096,
        "{label} materialized {materialized_rows} rows, expected bounded viewport work"
    );
}

/// Walks `[u` from the tail of a resumed session. Each sample is one press until
/// its landing settles, including any page of earlier entries it needs. Every
/// landing must be on an earlier block; the generated session also checks it is
/// the previous prompt.
fn run_resumed_user_jump_bench_sample(target_bytes: usize, jumps: usize) {
    let (mut app, bytes, generated) = match user_jump_bench_fixture() {
        Some((fixture, session_id)) => (copied_fixture_app(&fixture, &session_id), 0, false),
        None => {
            let mut app = TestApp::builder().with_vim(true).build();
            app.tui.handle_resize(100, 32);
            let bytes = push_search_bench_transcript(&mut app, target_bytes);
            app.render_unchecked();
            save_bench_fixture(&mut app, "resumed user jumps");
            show_session_again(&mut app);
            (app, bytes, true)
        }
    };
    app.tui.handle_resize(100, 32);
    focus_transcript(&mut app);
    app.type_char('G');
    app.render_unchecked();
    app.type_text("[u");
    app.render_unchecked();
    let mut prompt =
        generated.then(|| cursor_bench_prompt(&app).expect("first jump lands on a prompt"));
    let mut after = blocks_after_cursor(&mut app).expect("first jump lands on content");

    let mut samples = Vec::with_capacity(jumps);
    let mut slowest = 0.0_f64;
    let mut slowest_snapshot = None;
    for jump in 0..jumps {
        if prompt == Some(0) {
            break;
        }
        smelt_perf::perf::clear();
        smelt_perf::perf::set_enabled(true);
        let start = std::time::Instant::now();
        app.type_text("[u");
        app.render_unchecked();
        let ms = elapsed_ms(start.elapsed());
        let snapshot = smelt_perf::perf::snapshot();
        smelt_perf::perf::set_enabled(false);
        let landed = blocks_after_cursor(&mut app).expect("jump lands on content");
        if landed == after && !generated {
            // No earlier prompt: the walk reached the first user message.
            break;
        }
        assert!(
            landed > after,
            "jump {jump} moved from {after} to {landed} blocks before the end"
        );
        after = landed;
        if let Some(expected) = prompt.as_mut() {
            *expected -= 1;
            assert_eq!(
                cursor_bench_prompt(&app),
                Some(*expected),
                "jump {jump} landed off the previous prompt"
            );
        }
        let label = format!("user_jump_{jump}");
        assert_resumed_user_jump_gates(&snapshot, &label);
        if ms > slowest {
            slowest = ms;
            slowest_snapshot = Some(snapshot);
        }
        samples.push(ms);
    }
    if let Some(snapshot) = slowest_snapshot.as_ref() {
        search_perf_snapshot("resumed_user_jump_slowest", snapshot);
    }
    let case = format!("{}mib", bytes >> 20);
    bench::record("user-jumps", &case, "jump", "ms", &samples);
}

#[test]
#[ignore = "run with cargo xtask bench transcript --suite user-jumps"]
fn transcript_resumed_user_jump_benchmark_suite() {
    run_resumed_user_jump_bench_sample(
        resumed_wheel_bench_bytes(),
        resumed_user_jump_bench_count(),
    );
}

fn run_search_bench_sample(target_bytes: usize, report_perf: bool) -> SearchBenchSample {
    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    let mut app = TestApp::builder().with_vim(true).build();
    app.tui.handle_resize(100, 32);
    let bytes = push_search_bench_transcript(&mut app, target_bytes);
    app.render_unchecked();
    save_bench_fixture(&mut app, "search");
    smelt_perf::perf::clear();
    focus_transcript(&mut app);
    let rows = transcript_total_rows(&app);

    let mut operations = vec![
        (
            "width_resize",
            measure_transcript_view_operation(&mut app, "resize_width", report_perf, |app| {
                app.tui.handle_resize(140, 32)
            }),
        ),
        (
            "height_resize",
            measure_transcript_view_operation(&mut app, "resize_height", report_perf, |app| {
                app.tui.handle_resize(140, 48)
            }),
        ),
        (
            "theme_color",
            measure_transcript_view_operation(&mut app, "theme_color", report_perf, |app| {
                app.exec_lua_entry("smelt.theme.set('SmeltAccent', { fg = {190, 120, 255} })")
                    .unwrap();
            }),
        ),
    ];
    app.tui.handle_resize(100, 32);

    app.type_text(&format!("{}G", rows.saturating_mul(2) / 3 + 1));
    app.render_unchecked();
    let copy_start_row = transcript_row_cursor_row(&app);
    operations.push((
        "copy_mid",
        measure_transcript_copy_operation(
            &mut app,
            "copy_mid_rows",
            report_perf,
            copy_start_row,
            8,
        ),
    ));

    app.type_text("gg");
    app.render_unchecked();
    operations.push((
        "nav_ctrl_d20",
        measure_transcript_view_operation(&mut app, "nav_ctrl_d20", report_perf, |app| {
            for _ in 0..20 {
                app.press_mod(KeyCode::Char('d'), KeyModifiers::CONTROL);
                app.render_unchecked();
            }
        }),
    ));
    assert!(transcript_row_cursor_row(&app) > 0);

    app.type_char('G');
    app.render_unchecked();
    operations.push((
        "nav_ctrl_u20",
        measure_transcript_view_operation(&mut app, "nav_ctrl_u20", report_perf, |app| {
            for _ in 0..20 {
                app.press_mod(KeyCode::Char('u'), KeyModifiers::CONTROL);
                app.render_unchecked();
            }
        }),
    ));
    assert!(transcript_row_cursor_row(&app) < rows.saturating_sub(1));

    operations.push((
        "nav_gg",
        measure_transcript_view_operation(&mut app, "nav_gg", report_perf, |app| {
            app.type_text("gg")
        }),
    ));
    assert_eq!(transcript_row_cursor_row(&app), 0);
    operations.push((
        "nav_G",
        measure_transcript_view_operation(&mut app, "nav_G", report_perf, |app| app.type_char('G')),
    ));
    assert_eq!(
        transcript_row_cursor_row(&app),
        app.transcript_total_rows().saturating_sub(1),
        "G should land on the final transcript row"
    );

    app.type_text("gg");
    app.render_unchecked();
    let rare_ms = measure_search(&mut app, "rare", report_perf, "needle-target");
    operations.push(("rare", rare_ms));
    assert!(transcript_row_cursor_row(&app) > rows / 2);
    app.type_text("gg");
    app.render_unchecked();
    for (label, query) in [
        ("short_common", "e"),
        ("short_absent", "§"),
        ("common", "common-token"),
    ] {
        operations.push((label, measure_search(&mut app, label, report_perf, query)));
    }
    let next100_ms = measure_next100(&mut app, "next100", report_perf);
    operations.push(("next100", next100_ms));

    app.session
        .push_block(smelt_transcript::transcript_model::Block::Text {
            content: "append after search common-token appended-probe".into(),
        });
    app.sync();
    let after_append_ms = measure_search(&mut app, "after_append", report_perf, "appended-probe");
    operations.push(("after_append", after_append_ms));

    show_session_again(&mut app);
    for (label, position, key) in [
        (
            "burst_top_ctrl_d80",
            BurstBenchPosition::Top,
            BurstBenchKey::CtrlD,
        ),
        (
            "burst_top_down80",
            BurstBenchPosition::Top,
            BurstBenchKey::Down,
        ),
        (
            "burst_bottom_ctrl_u80",
            BurstBenchPosition::Bottom,
            BurstBenchKey::CtrlU,
        ),
        (
            "burst_bottom_up80",
            BurstBenchPosition::Bottom,
            BurstBenchKey::Up,
        ),
        (
            "burst_mid_ctrl_d80",
            BurstBenchPosition::Middle,
            BurstBenchKey::CtrlD,
        ),
        (
            "burst_mid_down80",
            BurstBenchPosition::Middle,
            BurstBenchKey::Down,
        ),
        (
            "burst_mid_ctrl_u80",
            BurstBenchPosition::Middle,
            BurstBenchKey::CtrlU,
        ),
        (
            "burst_mid_up80",
            BurstBenchPosition::Middle,
            BurstBenchKey::Up,
        ),
    ] {
        let ms = measure_transcript_burst_operation(&mut app, label, report_perf, position, key);
        operations.push((label, ms));
    }

    show_session_again(&mut app);
    operations.extend(measure_resumed_search(&mut app, report_perf));
    smelt_perf::perf::set_enabled(false);

    SearchBenchSample {
        bytes,
        rows,
        operations,
    }
}

#[test]
#[ignore = "run with cargo xtask bench transcript --suite history-search"]
fn history_search_benchmark_suite() {
    let count = env_positive_usize("SMELT_HISTORY_BENCH_ENTRIES", 10_000);
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(120, 32);
    app.push_history_entry("rare needle\nrestore this whole prompt".into());
    for i in 0..count {
        app.push_history_entry(format!(
            "review change {i} in crates/session/src/lib.rs\ncheck storage and rendering"
        ));
    }
    app.render_unchecked();
    let (mut opens, mut keys) = (Vec::new(), Vec::new());
    for _ in 0..benchmark_runs() {
        let start = std::time::Instant::now();
        app.press_mod(KeyCode::Char('r'), KeyModifiers::CONTROL);
        app.settle_lua();
        let frame = app.render_to_frame();
        opens.push(elapsed_ms(start.elapsed()));
        assert!(frame
            .text()
            .contains(&format!("review change {} ", count - 1)));
        for ch in "rare".chars() {
            let start = std::time::Instant::now();
            app.type_char(ch);
            app.settle_lua();
            app.render_unchecked();
            keys.push(elapsed_ms(start.elapsed()));
        }
        assert!(app.presented_frame().text().contains("rare needle"));
        app.press(KeyCode::Esc);
        app.settle_lua();
        app.render_unchecked();
    }
    let case = format!("{}-entries", count + 1);
    bench::record("history-search", &case, "open", "ms", &opens);
    bench::record("history-search", &case, "key", "ms", &keys);
}

fn resume_bench_session_count() -> usize {
    env_positive_usize("SMELT_RESUME_BENCH_SESSIONS", 1024)
}

fn resume_bench_preview_bytes() -> usize {
    env_positive_usize("SMELT_RESUME_BENCH_PREVIEW_BYTES", 5 * 1024 * 1024)
}

fn fill_resume_session(session: &mut smelt_session::Session, target_text_bytes: usize) -> usize {
    session.first_user_message = Some("resume bench prompt 0".into());
    let mut bytes = 0usize;
    let mut turn = 0usize;
    while bytes < target_text_bytes {
        let user = format!("resume bench prompt {turn}: {}", "preview seed ".repeat(8));
        bytes += user.len();
        session
            .history
            .push(protocol::HistoryItem::user(protocol::Content::text(user)));

        let assistant = format!(
            "# Resume bench reply {turn}\n\n{}\n\n```text\n{}\n```\n",
            "large preview transcript body ".repeat(80),
            "tail preview row ".repeat(80)
        );
        bytes += assistant.len();
        session.history.push(protocol::HistoryItem::Assistant(
            protocol::AssistantStep::terminal(
                Some(protocol::Content::text(assistant)),
                None,
                Vec::new(),
            ),
        ));
        turn += 1;
    }
    bytes
}

fn seed_resume_bench_sessions(
    app: &TestApp,
    count: usize,
    local: usize,
    preview_bytes: usize,
) -> (String, usize) {
    for i in 1..count {
        let cwd = if i < local {
            app.cwd_str()
        } else {
            "/resume-bench-other"
        };
        let mut session = smelt_session::Session::new(4242, cwd.into());
        session.id = format!("{i:064x}");
        session.title = Some(format!("resume bench {}", session.id));
        session.updated_at_ms = 1_700_000_000_000 + i as u64;
        session.created_at_ms = session.updated_at_ms;
        fill_resume_session(&mut session, 128);
        app.session
            .core
            .sessions
            .save(&session)
            .expect("save resume bench session");
    }
    let mut latest = app.new_session();
    latest.title = Some("long resume target".into());
    let bytes = fill_resume_session(&mut latest, preview_bytes);
    app.store_session(&latest);
    (latest.id, bytes)
}

fn run_resume_command_to_dialog(app: &mut TestApp) -> f64 {
    app.type_text("/resume");
    app.render_unchecked();
    let start = std::time::Instant::now();
    app.press(KeyCode::Enter);
    app.wait_for_lua_dialog();
    app.settle_lua();
    app.render_unchecked();
    let ms = elapsed_ms(start.elapsed());
    assert!(app.presented_frame().text().contains("long resume target"));
    ms
}

fn run_resume_preview_settle(app: &mut TestApp) -> f64 {
    let start = std::time::Instant::now();
    app.feed_one(SourceEvent::Tick(50));
    app.settle_lua();
    app.render_unchecked();
    elapsed_ms(start.elapsed())
}

fn print_resume_perf(label: &str, snapshot: &smelt_perf::perf::Snapshot) {
    for row in snapshot.durations.iter().filter(|row| {
        row.label.starts_with("session:")
            || row.label.starts_with("store:")
            || row.label == "cmd:dispatch"
            || row.label == "lua:cmd"
            || row.label == "lua:timer"
    }) {
        eprintln!(
            "RESUME_DIALOG_PERF_DURATION label={} metric={} count={} total_us={} p95_us={} max_us={}",
            label, row.label, row.count, row.total_us, row.p95_us, row.max_us
        );
    }
}

#[test]
#[ignore = "run with cargo xtask bench transcript"]
fn resume_dialog_open_benchmark_suite() {
    let guard = test_home_guard();
    let count = resume_bench_session_count();
    let preview_bytes = resume_bench_preview_bytes();
    let local = env_positive_usize("SMELT_RESUME_BENCH_LOCAL", 1).min(count);
    let (latest_id, seeded_preview_bytes) = {
        let seed = TestApp::builder().build_with_test_home_guard(&guard);
        seed_resume_bench_sessions(&seed, count, local, preview_bytes)
    };
    let mut app = TestApp::builder()
        .with_vim(true)
        .build_without_test_home_reset(&guard);
    app.tui.handle_resize(120, 32);
    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    let open_ms = run_resume_command_to_dialog(&mut app);
    let open_snapshot = smelt_perf::perf::snapshot();
    print_resume_perf("open", &open_snapshot);
    assert!(
        app.state().active_modal.is_some(),
        "resume command did not open a dialog"
    );
    assert_eq!(
        open_snapshot.duration("session:load_full").count,
        0,
        "a preview of a session must not load all of it"
    );
    assert_eq!(
        open_snapshot.duration("session:list_all").count,
        1,
        "resume should read the session list once"
    );

    smelt_perf::perf::clear();
    let preview_ms = run_resume_preview_settle(&mut app);
    let preview_snapshot = smelt_perf::perf::snapshot();
    print_resume_perf("preview", &preview_snapshot);
    smelt_perf::perf::set_enabled(false);
    assert_eq!(
        preview_snapshot.duration("session:load_full").count,
        0,
        "settling the resume preview must not full-load the selected session"
    );
    let preview_render_count = open_snapshot.duration("sessions:render_preview").count
        + preview_snapshot.duration("sessions:render_preview").count;
    assert!(
        preview_render_count > 0,
        "resume dialog did not render the selected session preview"
    );

    app.press(KeyCode::Esc);
    app.settle_lua();
    app.render_unchecked();
    let reopen_ms = run_resume_command_to_dialog(&mut app);
    let start = std::time::Instant::now();
    app.press(KeyCode::Enter);
    app.settle_lua();
    app.wait_for_session_lifecycle();
    let frame = app.render_to_frame();
    let select_ms = elapsed_ms(start.elapsed());
    assert_eq!(app.session_id(), latest_id);
    assert!(frame.text().contains("tail preview row"));

    let case = format!(
        "{count}-sessions-{local}-local-{}kib",
        seeded_preview_bytes >> 10
    );
    for (metric, ms) in [
        ("open", open_ms),
        ("preview", preview_ms),
        ("reopen", reopen_ms),
        ("select", select_ms),
    ] {
        bench::record("resume-dialog", &case, metric, "ms", &[ms]);
    }
}

#[test]
#[ignore = "run with cargo xtask bench transcript"]
fn transcript_layout_search_benchmark_suite() {
    let runs = benchmark_runs();
    let target_bytes = search_bench_bytes();
    if transcript_bench_warmup_enabled() {
        let _warmup = run_search_bench_sample(target_bytes, false);
    }
    let mut samples = Vec::with_capacity(runs);
    for run in 0..runs {
        let sample = run_search_bench_sample(target_bytes, true);
        let metric_text = sample
            .operations
            .iter()
            .map(|(label, value)| format!("{label}_ms={value:.3}"))
            .collect::<Vec<_>>()
            .join(" ");
        eprintln!(
            "TRANSCRIPT_SEARCH_BENCH_SAMPLE run={} bytes={} rows={} {}",
            run + 1,
            sample.bytes,
            sample.rows,
            metric_text,
        );
        samples.push(sample);
    }

    let case = format!("{}mib", samples[0].bytes >> 20);
    for (index, (metric, _)) in samples[0].operations.iter().enumerate() {
        let values = samples
            .iter()
            .map(|sample| sample.operations[index].1)
            .collect::<Vec<_>>();
        bench::record("search", &case, metric, "ms", &values);
    }
}

const TALL_WRITE_SCROLL_FRAMES: usize = 12;

#[derive(Clone, Copy, Debug)]
struct TallWriteSample {
    bytes: usize,
    lines: usize,
    collapsed_scroll_ms: f64,
    expand_ms: f64,
    top_scroll_ms: f64,
    middle_scroll_ms: f64,
    deep_scroll_ms: f64,
}

fn tall_write_line_count() -> usize {
    env_positive_usize("SMELT_TRANSCRIPT_TALL_WRITE_LINES", 20_000)
}

fn feed_transcript_wheel(app: &mut TestApp, kind: crossterm::event::MouseEventKind) {
    let rect = app
        .ui_probe()
        .split_rect(crate::app::TRANSCRIPT_WIN)
        .expect("transcript rect for tall write benchmark");
    app.feed_one(SourceEvent::Term(crossterm::event::Event::Mouse(
        crossterm::event::MouseEvent {
            kind,
            row: rect.y.saturating_add(rect.height / 2),
            column: rect.x.saturating_add(rect.width / 2),
            modifiers: KeyModifiers::empty(),
        },
    )));
}

fn assert_tall_write_scroll_gates(
    snapshot: &smelt_perf::perf::Snapshot,
    label: &str,
    expanded: bool,
) {
    assert_no_full_session_reads(snapshot);
    assert_eq!(
        snapshot.duration("transcript:rebuild_row_index").count,
        0,
        "{label} rebuilt the complete transcript height index"
    );
    assert_eq!(
        snapshot
            .duration("transcript:prepare_row_index:rebuild_index")
            .count,
        0,
        "{label} rebuilt the transcript row index"
    );
    let materialized_rows = snapshot.value("transcript:collect_nodes_range:rows").total;
    assert!(
        materialized_rows <= (TALL_WRITE_SCROLL_FRAMES as u64) * 256,
        "{label} materialized {materialized_rows} rows"
    );
    let source_lines = snapshot.value("render:inline_diff_cached:source_lines").max;
    if expanded {
        assert!(
            source_lines <= 256,
            "{label} highlighted {source_lines} source lines for one viewport frame"
        );
    } else {
        assert_eq!(source_lines, 0, "{label} rendered hidden source lines");
    }
}

fn measure_tall_write_scroll(
    app: &mut TestApp,
    label: &'static str,
    kind: crossterm::event::MouseEventKind,
    expanded: bool,
) -> f64 {
    let before = app.tui.transcript_win().scroll_top();
    smelt_perf::perf::clear();
    let start = std::time::Instant::now();
    for _ in 0..TALL_WRITE_SCROLL_FRAMES {
        feed_transcript_wheel(app, kind);
        app.render_unchecked();
    }
    let ms = elapsed_ms(start.elapsed());
    let after = app.tui.transcript_win().scroll_top();
    match kind {
        crossterm::event::MouseEventKind::ScrollDown => assert!(after > before),
        crossterm::event::MouseEventKind::ScrollUp => assert!(after < before),
        _ => unreachable!("tall write benchmark only sends wheel events"),
    }
    let snapshot = smelt_perf::perf::snapshot();
    assert_tall_write_scroll_gates(&snapshot, label, expanded);
    ms
}

fn jump_to_transcript_row(app: &mut TestApp, row: smelt_edit::RowIndex) {
    app.type_text(&row.saturating_add(1).to_string());
    app.type_char('G');
    app.render_unchecked();
}

fn run_tall_write_sample(line_count: usize) -> TallWriteSample {
    let mut app = TestApp::builder()
        .with_ephemeral(true)
        .with_vim(true)
        .build();
    app.tui.handle_resize(120, 40);
    for i in 0..80 {
        app.session
            .push_block(smelt_transcript::transcript_model::Block::Text {
                content: format!("collapsed transcript row before tool {i:03}").into(),
            });
    }
    let content = (0..line_count)
        .map(|i| {
            format!("pub fn generated_{i:05}() -> usize {{ {i} }} // tall write file benchmark")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let bytes = content.len();
    let tool_record = 80;
    let invocation_id = app.start_tool(
        "tall-write-file".into(),
        "write_file".into(),
        protocol::StyledLines::from_plain("write generated/large.rs"),
        std::collections::HashMap::from([
            ("file_path".into(), serde_json::json!("generated/large.rs")),
            ("content".into(), serde_json::json!(content)),
        ]),
    );
    app.finish_tool(
        invocation_id,
        smelt_transcript::transcript_model::ToolStatus::Ok,
        None,
        Some(std::time::Duration::from_millis(250)),
    );
    for i in 0..80 {
        app.session
            .push_block(smelt_transcript::transcript_model::Block::Text {
                content: format!("collapsed transcript row after tool {i:03}").into(),
            });
    }
    app.render_unchecked();
    focus_transcript(&mut app);
    assert!(app.run_lua("smelt.transcript.fold('all', 'close')"));
    app.type_char('G');
    app.render_unchecked();

    let collapsed_scroll_ms = measure_tall_write_scroll(
        &mut app,
        "tall_write_collapsed_scroll12",
        crossterm::event::MouseEventKind::ScrollUp,
        false,
    );

    assert!(app.reveal_transcript_record_block(tool_record, 0, true));
    app.render_unchecked();
    let collapsed_rows = transcript_total_rows(&app);
    smelt_perf::perf::clear();
    let expand_start = std::time::Instant::now();
    app.press(KeyCode::Enter);
    app.render_unchecked();
    let expand_ms = elapsed_ms(expand_start.elapsed());
    let expanded_rows = transcript_total_rows(&app);
    assert!(
        expanded_rows > collapsed_rows.saturating_add(line_count as u64 / 2),
        "Enter did not expand the tall write_file body: collapsed={collapsed_rows}, expanded={expanded_rows}"
    );
    let tool_top = app.tui.transcript_win().scroll_top();
    let transcript_buf = app.tui.transcript_win().buf;
    let expanded_lines = app
        .ui_probe()
        .buf(transcript_buf)
        .expect("expanded transcript buffer")
        .lines();
    assert!(
        expanded_lines
            .iter()
            .any(|line| line.contains("generated_")),
        "expanded write_file viewport did not render source rows: {expanded_lines:?}"
    );

    let top_scroll_ms = measure_tall_write_scroll(
        &mut app,
        "tall_write_top_scroll12",
        crossterm::event::MouseEventKind::ScrollDown,
        true,
    );

    jump_to_transcript_row(&mut app, tool_top.saturating_add(line_count as u64 / 2));
    let middle_scroll_ms = measure_tall_write_scroll(
        &mut app,
        "tall_write_middle_scroll12",
        crossterm::event::MouseEventKind::ScrollDown,
        true,
    );

    jump_to_transcript_row(
        &mut app,
        tool_top.saturating_add(line_count as u64 * 9 / 10),
    );
    let deep_scroll_ms = measure_tall_write_scroll(
        &mut app,
        "tall_write_deep_scroll12",
        crossterm::event::MouseEventKind::ScrollDown,
        true,
    );

    TallWriteSample {
        bytes,
        lines: line_count,
        collapsed_scroll_ms,
        expand_ms,
        top_scroll_ms,
        middle_scroll_ms,
        deep_scroll_ms,
    }
}

#[test]
#[ignore = "run with cargo xtask bench transcript"]
fn transcript_layout_tall_write_file_benchmark_suite() {
    smelt_perf::perf::set_enabled(true);
    let runs = benchmark_runs();
    let lines = tall_write_line_count();
    if transcript_bench_warmup_enabled() {
        let _ = run_tall_write_sample(lines);
    }
    let mut samples = Vec::with_capacity(runs);
    for run in 0..runs {
        let sample = run_tall_write_sample(lines);
        eprintln!(
            "TRANSCRIPT_TALL_WRITE_BENCH_SAMPLE run={} bytes={} lines={} collapsed_scroll12_ms={:.3} expand_ms={:.3} top_scroll12_ms={:.3} middle_scroll12_ms={:.3} deep_scroll12_ms={:.3}",
            run + 1,
            sample.bytes,
            sample.lines,
            sample.collapsed_scroll_ms,
            sample.expand_ms,
            sample.top_scroll_ms,
            sample.middle_scroll_ms,
            sample.deep_scroll_ms,
        );
        samples.push(sample);
    }
    bench::record_fields(
        "tall-write",
        &format!("{lines}-lines"),
        "ms",
        &samples,
        &[
            ("collapsed_scroll12", |s| s.collapsed_scroll_ms),
            ("expand", |s| s.expand_ms),
            ("top_scroll12", |s| s.top_scroll_ms),
            ("middle_scroll12", |s| s.middle_scroll_ms),
            ("deep_scroll12", |s| s.deep_scroll_ms),
        ],
    );
}

#[derive(Clone, Copy, Debug)]
struct TallDiffSample {
    source_bytes: usize,
    lines: usize,
    first_render_ms: f64,
    warm_render_ms: f64,
    first_render_allocs: u64,
    first_render_bytes: u64,
    warm_render_allocs: u64,
    warm_render_bytes: u64,
    process_alloc_bytes: u64,
    process_dealloc_bytes: u64,
    process_retained_bytes: i64,
    total_rows: smelt_edit::RowIndex,
    metadata_compiles: usize,
    warm_metadata_compiles: usize,
}

fn tall_diff_line_count() -> usize {
    env_positive_usize("SMELT_TRANSCRIPT_TALL_DIFF_LINES", 20_000)
}

fn run_tall_diff_sample(line_count: usize) -> TallDiffSample {
    let mut app = TestApp::builder()
        .with_ephemeral(true)
        .with_vim(false)
        .build();
    app.tui.handle_resize(120, 40);
    for i in 0..100 {
        app.session
            .push_block(smelt_transcript::transcript_model::Block::Text {
                content: format!("retained diff history row {i:03}").into(),
            });
    }

    let target_line = line_count / 2;
    let old_line = format!(
        "pub fn retained_target_{target_line:05}() -> usize {{ {target_line} }} // retained diff benchmark"
    );
    let new_line = format!(
        "pub fn retained_target_{target_line:05}() -> usize {{ {} }} // retained diff benchmark",
        target_line + 1
    );
    let old_content = (0..line_count)
        .map(|i| format!("pub fn retained_{i:05}() -> usize {{ {i} }} // retained diff benchmark"))
        .collect::<Vec<_>>()
        .join("\n")
        .replacen(
            &format!("pub fn retained_{target_line:05}() -> usize {{ {target_line} }} // retained diff benchmark"),
            &old_line,
            1,
        );
    let new_content = old_content.replacen(&old_line, &new_line, 1);
    let source_bytes = old_content.len().saturating_add(new_content.len());

    let invocation_id = app.start_tool(
        "tall-retained-diff".into(),
        "edit_file".into(),
        protocol::StyledLines::from_plain("edit generated/large.rs"),
        std::collections::HashMap::from([
            ("file_path".into(), serde_json::json!("generated/large.rs")),
            ("old_string".into(), serde_json::json!(old_line)),
            ("new_string".into(), serde_json::json!(new_line)),
        ]),
    );
    let output = smelt_transcript::transcript_model::ToolOutput {
        content: "edited generated/large.rs".into(),
        is_error: false,
        metadata: Some(serde_json::json!({ "path": "generated/large.rs" })),
        content_fields: vec![
            smelt_transcript::transcript_model::ToolOutputContentField {
                name: "old_content".into(),
                content: old_content.into(),
            },
            smelt_transcript::transcript_model::ToolOutputContentField {
                name: "new_content".into(),
                content: new_content.into(),
            },
        ],
    };
    app.finish_tool(
        invocation_id,
        smelt_transcript::transcript_model::ToolStatus::Ok,
        Some(Box::new(output)),
        Some(std::time::Duration::from_millis(250)),
    );

    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    smelt_perf::alloc::set_enabled(true);
    let process_before = smelt_perf::alloc::snapshot();
    let (first_allocs_before, first_bytes_before) = smelt_perf::alloc::thread_snapshot();
    let first_start = std::time::Instant::now();
    app.render_unchecked();
    let first_render_ms = elapsed_ms(first_start.elapsed());
    let (first_allocs_after, first_bytes_after) = smelt_perf::alloc::thread_snapshot();
    let process_after = smelt_perf::alloc::snapshot();
    let process_delta = smelt_perf::alloc::delta(process_before, process_after);
    let first_perf = smelt_perf::perf::snapshot();
    let metadata_compiles = first_perf
        .duration("transcript:layout_cache:block_render_metadata")
        .count;

    let transcript_buf = app.tui.transcript_win().buf;
    let visible_lines = app
        .ui_probe()
        .buf(transcript_buf)
        .expect("retained diff transcript buffer")
        .lines();
    assert!(
        visible_lines.iter().any(|line| line.contains(&format!(
            "retained_target_{target_line:05}() -> usize {{ {} }}",
            target_line + 1
        ))),
        "retained diff did not render the changed source line: {visible_lines:?}"
    );

    smelt_perf::perf::clear();
    let (warm_allocs_before, warm_bytes_before) = smelt_perf::alloc::thread_snapshot();
    let warm_start = std::time::Instant::now();
    app.render_unchecked();
    let warm_render_ms = elapsed_ms(warm_start.elapsed());
    let (warm_allocs_after, warm_bytes_after) = smelt_perf::alloc::thread_snapshot();
    let warm_perf = smelt_perf::perf::snapshot();
    let warm_metadata_compiles = warm_perf
        .duration("transcript:layout_cache:block_render_metadata")
        .count;
    assert_eq!(
        warm_metadata_compiles, 0,
        "unchanged retained diff recompiled Lua renderer metadata"
    );

    let total_rows = transcript_total_rows(&app);
    smelt_perf::alloc::set_enabled(false);
    smelt_perf::perf::set_enabled(false);

    TallDiffSample {
        source_bytes,
        lines: line_count,
        first_render_ms,
        warm_render_ms,
        first_render_allocs: first_allocs_after.saturating_sub(first_allocs_before),
        first_render_bytes: first_bytes_after.saturating_sub(first_bytes_before),
        warm_render_allocs: warm_allocs_after.saturating_sub(warm_allocs_before),
        warm_render_bytes: warm_bytes_after.saturating_sub(warm_bytes_before),
        process_alloc_bytes: process_delta.bytes_allocated,
        process_dealloc_bytes: process_delta.bytes_deallocated,
        process_retained_bytes: process_after.current_bytes as i64
            - process_before.current_bytes as i64,
        total_rows,
        metadata_compiles,
        warm_metadata_compiles,
    }
}

#[test]
#[ignore = "run with cargo xtask bench transcript"]
fn transcript_layout_tall_retained_diff_benchmark_suite() {
    let runs = benchmark_runs();
    let lines = tall_diff_line_count();
    if transcript_bench_warmup_enabled() {
        let _ = run_tall_diff_sample(lines);
    }
    let mut samples = Vec::with_capacity(runs);
    for run in 0..runs {
        let sample = run_tall_diff_sample(lines);
        eprintln!(
            "TRANSCRIPT_TALL_DIFF_BENCH_SAMPLE run={} source_bytes={} lines={} first_render_ms={:.3} warm_render_ms={:.3} first_render_allocs={} first_render_bytes={} warm_render_allocs={} warm_render_bytes={} process_alloc_bytes={} process_dealloc_bytes={} process_retained_bytes={} total_rows={} metadata_compiles={} warm_metadata_compiles={}",
            run + 1,
            sample.source_bytes,
            sample.lines,
            sample.first_render_ms,
            sample.warm_render_ms,
            sample.first_render_allocs,
            sample.first_render_bytes,
            sample.warm_render_allocs,
            sample.warm_render_bytes,
            sample.process_alloc_bytes,
            sample.process_dealloc_bytes,
            sample.process_retained_bytes,
            sample.total_rows,
            sample.metadata_compiles,
            sample.warm_metadata_compiles,
        );
        samples.push(sample);
    }

    let case = format!("{lines}-lines");
    bench::record_fields(
        "tall-diff",
        &case,
        "ms",
        &samples,
        &[
            ("first_render", |s| s.first_render_ms),
            ("warm_render", |s| s.warm_render_ms),
        ],
    );
    bench::record_fields(
        "tall-diff",
        &case,
        "bytes",
        &samples,
        &[
            ("first_render_allocated", |s| s.first_render_bytes as f64),
            ("warm_render_allocated", |s| s.warm_render_bytes as f64),
        ],
    );
}

#[test]
#[ignore = "run with cargo xtask bench transcript"]
fn transcript_layout_navigation_benchmark_suite() {
    smelt_perf::perf::set_enabled(true);
    let runs = benchmark_runs();
    let _warmup = run_navigation_sample();
    let mut samples = Vec::with_capacity(runs);
    for run in 0..runs {
        let sample = run_navigation_sample();
        eprintln!(
            "TRANSCRIPT_LAYOUT_NAV_SAMPLE run={} rows={} search_ms={:.3} ctrl_d20_ms={:.3} ctrl_u20_ms={:.3} gg_ms={:.3} G_ms={:.3} previous_user_pill_ms={:.3} bottom_pill_ms={:.3}",
            run + 1,
            sample.rows,
            sample.search_ms,
            sample.ctrl_d20_ms,
            sample.ctrl_u20_ms,
            sample.gg_ms,
            sample.g_ms,
            sample.previous_user_pill_ms,
            sample.bottom_pill_ms,
        );
        samples.push(sample);
    }

    bench::record_fields(
        "navigation",
        &format!("{}-rows", samples[0].rows),
        "ms",
        &samples,
        &[
            ("search", |s| s.search_ms),
            ("ctrl_d20", |s| s.ctrl_d20_ms),
            ("ctrl_u20", |s| s.ctrl_u20_ms),
            ("gg", |s| s.gg_ms),
            ("G", |s| s.g_ms),
            ("previous_user_pill", |s| s.previous_user_pill_ms),
            ("bottom_pill", |s| s.bottom_pill_ms),
        ],
    );
}

/// Has the session handle an event of the engine and tell the UI.
fn stream(app: &mut TestApp, event: protocol::EngineEvent) {
    app.session.dispatch_engine_event(event);
    app.sync();
}

/// Renders the scheduled frame if it is due, as the main loop does.
fn render_if_due(app: &mut TestApp) -> bool {
    let due = app.tui.scheduled_frame_is_due();
    if due {
        app.tui.render_scheduled_to(&mut std::io::sink());
    }
    due
}

/// Renders the next frame of an animation.
fn render_animation_frame(app: &mut TestApp) {
    const FRAME: std::time::Duration = std::time::Duration::from_millis(16);
    app.tui.request_animation_render(FRAME);
    app.clock.advance(FRAME);
    assert!(render_if_due(app), "every animation frame must render");
}

#[derive(Clone, Copy, Debug)]
struct HotPathCounters {
    history_rows: u64,
    history_deleted: u64,
    transcript_ops: u64,
    transcript_deleted: u64,
    history_rows_read: u64,
}

impl HotPathCounters {
    fn from(snapshot: &smelt_perf::perf::Snapshot) -> Self {
        Self {
            history_rows: snapshot.value("store:commit:history_rows").max,
            history_deleted: snapshot.value("store:commit:history_rows_deleted").max,
            transcript_ops: snapshot.value("store:commit:transcript_ops").max,
            transcript_deleted: snapshot.value("store:commit:transcript_rows_deleted").max,
            history_rows_read: snapshot.value("store:history:rows_read").max,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamResumePosition {
    Top,
    Middle,
    Tail,
}

impl StreamResumePosition {
    fn from_env() -> Self {
        match std::env::var("SMELT_TRANSCRIPT_STREAM_RESUMED_POSITION")
            .unwrap_or_else(|_| "tail".into())
            .as_str()
        {
            "top" => Self::Top,
            "middle" => Self::Middle,
            "tail" | "bottom" => Self::Tail,
            value => {
                panic!("unknown resumed stream position {value:?}; expected top, middle, or tail")
            }
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Middle => "middle",
            Self::Tail => "tail",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamWorkload {
    Text,
    Bash,
    Mixed,
    Exec,
    WriteDraft,
    ExploreGroup,
}

impl StreamWorkload {
    fn from_env() -> Self {
        match std::env::var("SMELT_TRANSCRIPT_STREAM_WORKLOAD")
            .unwrap_or_else(|_| "text".into())
            .as_str()
        {
            "text" => Self::Text,
            "bash" | "tool" => Self::Bash,
            "mixed" => Self::Mixed,
            "exec" | "shell" => Self::Exec,
            "write-draft" | "draft" => Self::WriteDraft,
            "explore-group" | "group" => Self::ExploreGroup,
            value => panic!(
                "unknown stream workload {value:?}; expected text, bash, mixed, exec, write-draft, or explore-group"
            ),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Bash => "bash",
            Self::Mixed => "mixed",
            Self::Exec => "exec",
            Self::WriteDraft => "write-draft",
            Self::ExploreGroup => "explore-group",
        }
    }

    fn uses_agent_turn(self) -> bool {
        self != Self::Exec
    }
}

#[derive(Clone, Copy, Debug)]
enum StreamEventKind {
    Text,
    Reasoning,
    ToolDraft,
    ToolOutput,
    ExecOutput,
    Lifecycle,
}

impl StreamEventKind {
    const COUNT: usize = 6;

    fn index(self) -> usize {
        match self {
            Self::Text => 0,
            Self::Reasoning => 1,
            Self::ToolDraft => 2,
            Self::ToolOutput => 3,
            Self::ExecOutput => 4,
            Self::Lifecycle => 5,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Reasoning => "reasoning",
            Self::ToolDraft => "tool_draft",
            Self::ToolOutput => "tool_output",
            Self::ExecOutput => "exec_output",
            Self::Lifecycle => "lifecycle",
        }
    }
}

enum StreamBenchmarkEvent {
    Engine {
        kind: StreamEventKind,
        event: Box<protocol::EngineEvent>,
    },
    ExecStarted {
        command: String,
    },
    ExecOutput {
        chunk: String,
    },
    ExecFinished,
}

impl StreamBenchmarkEvent {
    fn kind(&self) -> StreamEventKind {
        match self {
            Self::Engine { kind, .. } => *kind,
            Self::ExecOutput { .. } => StreamEventKind::ExecOutput,
            Self::ExecStarted { .. } | Self::ExecFinished => StreamEventKind::Lifecycle,
        }
    }
}

#[derive(Debug, Default)]
struct StreamEventAccumulator {
    dispatch_ms: Vec<f64>,
    allocs: u64,
    bytes: u64,
    max_event_bytes: u64,
}

#[derive(Clone, Copy, Debug)]
struct StreamEventSample {
    kind: StreamEventKind,
    count: usize,
    dispatch: Stats,
    allocs: u64,
    bytes: u64,
    max_event_bytes: u64,
}

#[derive(Debug)]
struct StreamSample {
    workload: StreamWorkload,
    history_blocks: usize,
    resumed_bytes: usize,
    resumed_position: StreamResumePosition,
    terminal_width: u16,
    terminal_height: u16,
    parallel_tools: usize,
    chunks: usize,
    events: usize,
    final_bytes: usize,
    active_output_bytes: usize,
    scheduled: bool,
    scroll: bool,
    idle_frames: usize,
    total_ms: f64,
    dispatch: Stats,
    render: Stats,
    frame: Stats,
    event_samples: Vec<StreamEventSample>,
    traced_frames: usize,
    request_to_flush_p99_ms: f64,
    thread_allocs: u64,
    thread_bytes: u64,
    process_alloc_bytes: u64,
    process_dealloc_bytes: u64,
    process_retained_bytes: i64,
}

fn stream_benchmark_history_blocks() -> usize {
    env_positive_usize("SMELT_TRANSCRIPT_STREAM_HISTORY", 100)
}

fn stream_benchmark_resumed_bytes() -> Option<usize> {
    std::env::var("SMELT_TRANSCRIPT_STREAM_RESUMED_BYTES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|bytes| *bytes > 0)
}

fn stream_benchmark_chunks() -> usize {
    env_positive_usize("SMELT_TRANSCRIPT_STREAM_CHUNKS", 512)
}

fn stream_benchmark_final_bytes() -> usize {
    env_positive_usize("SMELT_TRANSCRIPT_STREAM_BYTES", 16 * 1024)
}

fn stream_benchmark_terminal_width() -> u16 {
    env_positive_usize("SMELT_TRANSCRIPT_STREAM_WIDTH", 100)
        .try_into()
        .expect("stream benchmark terminal width must fit in u16")
}

fn stream_benchmark_terminal_height() -> u16 {
    env_positive_usize("SMELT_TRANSCRIPT_STREAM_HEIGHT", 32)
        .try_into()
        .expect("stream benchmark terminal height must fit in u16")
}

fn stream_benchmark_parallel_tools() -> usize {
    env_positive_usize("SMELT_TRANSCRIPT_STREAM_PARALLEL_TOOLS", 4)
}

fn stream_benchmark_scheduled() -> bool {
    matches!(
        std::env::var("SMELT_TRANSCRIPT_STREAM_SCHEDULED").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    ) || stream_benchmark_scroll()
}

fn stream_benchmark_scroll() -> bool {
    matches!(
        std::env::var("SMELT_TRANSCRIPT_STREAM_SCROLL").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

fn stream_benchmark_idle_frames() -> usize {
    std::env::var("SMELT_TRANSCRIPT_STREAM_IDLE_FRAMES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0)
}

fn stream_benchmark_app(
    history_blocks: usize,
    resumed_bytes: Option<usize>,
    resumed_position: StreamResumePosition,
    workload: StreamWorkload,
    terminal_width: u16,
    terminal_height: u16,
) -> (TestApp, usize) {
    let mut app = TestApp::builder().with_vim(true).build();
    app.tui.handle_resize(terminal_width, terminal_height);
    let resumed_bytes = if let Some(target_bytes) = resumed_bytes {
        let bytes = push_search_bench_transcript(&mut app, target_bytes);
        app.render_unchecked();
        save_bench_fixture(&mut app, "resumed stream");
        show_session_again(&mut app);
        match resumed_position {
            StreamResumePosition::Top => {
                prepare_burst_bench_position(&mut app, BurstBenchPosition::Top)
            }
            StreamResumePosition::Middle => {
                prepare_burst_bench_position(&mut app, BurstBenchPosition::Middle)
            }
            StreamResumePosition::Tail => {
                prepare_burst_bench_position(&mut app, BurstBenchPosition::Bottom)
            }
        }
        app.tui.handle_resize(terminal_width, terminal_height);
        bytes
    } else {
        for index in 0..history_blocks {
            let block = match index % 4 {
                0 => smelt_transcript::transcript_model::Block::User {
                    text: format!(
                        "stream benchmark prompt {index}: inspect the command output and summarize failures"
                    ),
                    image_labels: Vec::new(),
                    command: false,
                    sent_at_ms: None,
                },
                1 => smelt_transcript::transcript_model::Block::Text {
                    content: format!(
                        "## Earlier result {index}\n\n- parsed output\n- checked status\n\n{}",
                        "alpha beta gamma delta ".repeat(5)
                    )
                    .into(),
                },
                2 => smelt_transcript::transcript_model::Block::Thinking {
                    title: None,
                    summary_titles: Vec::new(),
                    content: format!("Inspecting earlier result {index} and comparing the logs.")
                        .into(),
                    kind: protocol::ReasoningKind::Raw,
                },
                _ => smelt_transcript::transcript_model::Block::Text {
                    content: format!(
                        "```text\nfinished previous task {index}\nstatus: ok\n```\n\nReady for the next command."
                    )
                    .into(),
                },
            };
            app.session.push_block(block);
        }
        0
    };
    if workload.uses_agent_turn() {
        app.start_turn(42);
    }
    app.render_unchecked();
    focus_transcript(&mut app);
    (app, resumed_bytes)
}

fn stream_benchmark_chunk_lengths(chunks: usize, final_bytes: usize) -> Vec<usize> {
    const WEIGHTS: [usize; 16] = [1, 1, 3, 8, 2, 1, 13, 2, 5, 1, 21, 3, 1, 8, 2, 34];
    let remaining = final_bytes.saturating_sub(chunks);
    let total_weight = (0..chunks)
        .map(|index| WEIGHTS[index % WEIGHTS.len()])
        .sum::<usize>();
    let mut lengths = (0..chunks)
        .map(|index| {
            let weight = WEIGHTS[index % WEIGHTS.len()];
            1 + ((remaining as u128 * weight as u128) / total_weight as u128) as usize
        })
        .collect::<Vec<_>>();
    let assigned = lengths.iter().sum::<usize>();
    for index in 0..final_bytes.saturating_sub(assigned) {
        lengths[index % chunks] += 1;
    }
    lengths
}

fn stream_benchmark_payload(index: usize, len: usize, bash: bool) -> String {
    let pattern = if bash {
        "\u{1b}[32mPASS\u{1b}[0m crate=smelt-tui test=streaming_output elapsed=12ms path=crates/tui/src/app.rs café 東京\nwarning: retrying deterministic fixture\n"
    } else {
        "## Streaming analysis\n\n- inspect `render_loop`\n- compare **frame tails**\n\n```rust\nlet status = Result::<(), Error>::Ok(());\n```\n\nThe next chunk crosses markdown boundaries.\n"
    };
    let chars = pattern.chars().collect::<Vec<_>>();
    let mut output = String::with_capacity(len);
    let mut position = index % chars.len();
    while output.len() < len {
        let character = chars[position];
        if output.len() + character.len_utf8() <= len {
            output.push(character);
        } else {
            output.push('x');
        }
        position = (position + 1) % chars.len();
    }
    output
}

fn stream_benchmark_source(final_bytes: usize) -> String {
    const PATTERN: &str = "pub fn streamed_value(input: usize) -> usize {\n    input.saturating_mul(2).saturating_add(1)\n}\n\n";
    let mut source = PATTERN.repeat(final_bytes.div_ceil(PATTERN.len()));
    source.truncate(final_bytes);
    source
}

fn append_streamed_output(output: &mut String, chunk: &str) {
    if !output.is_empty() {
        output.push('\n');
    }
    output.push_str(chunk);
}

fn stream_engine_event(
    kind: StreamEventKind,
    event: protocol::EngineEvent,
) -> StreamBenchmarkEvent {
    StreamBenchmarkEvent::Engine {
        kind,
        event: Box::new(event),
    }
}

fn stream_benchmark_events(
    workload: StreamWorkload,
    chunks: usize,
    final_bytes: usize,
    parallel_tools: usize,
) -> (Vec<StreamBenchmarkEvent>, usize) {
    let lengths = stream_benchmark_chunk_lengths(chunks, final_bytes);
    let mut events = Vec::with_capacity(chunks.saturating_mul(parallel_tools) + 16);
    let invocation_id = protocol::InvocationId::new(1);
    let call_id = "stream-benchmark-bash".to_string();
    let tool_started = || {
        stream_engine_event(
            StreamEventKind::Lifecycle,
            protocol::EngineEvent::Turn(TurnEvent::ToolStarted {
                invocation_id,
                call_id: call_id.clone(),
                tool_name: "bash".into(),
                args: std::collections::HashMap::from([(
                    "command".into(),
                    serde_json::json!("cargo nextest run --workspace --features smelt-tui/harness"),
                )]),
                called_at_ms: 0,
            }),
        )
    };
    let tool_output = |line: String| {
        stream_engine_event(
            StreamEventKind::ToolOutput,
            protocol::EngineEvent::Turn(TurnEvent::ToolOutput {
                invocation_id,
                call_id: call_id.clone(),
                line,
            }),
        )
    };
    let tool_finished = |output: String| {
        stream_engine_event(
            StreamEventKind::Lifecycle,
            protocol::EngineEvent::Turn(TurnEvent::ToolFinished {
                tool_name: "bash".into(),
                invocation_id,
                call_id: call_id.clone(),
                result: protocol::ToolOutcome::new(output, false, None),
                elapsed_ms: Some(1_250),
            }),
        )
    };

    let active_output_bytes = match workload {
        StreamWorkload::Text => {
            for (index, len) in lengths.into_iter().enumerate() {
                events.push(stream_engine_event(
                    StreamEventKind::Text,
                    protocol::EngineEvent::Turn(TurnEvent::TextDelta {
                        delta: stream_benchmark_payload(index, len, false),
                    }),
                ));
            }
            final_bytes
        }
        StreamWorkload::Bash => {
            events.push(tool_started());
            let mut output = String::with_capacity(final_bytes + chunks);
            for (index, len) in lengths.into_iter().enumerate() {
                let chunk = stream_benchmark_payload(index, len, true);
                append_streamed_output(&mut output, &chunk);
                events.push(tool_output(chunk));
            }
            let active_output_bytes = output.len();
            events.push(tool_finished(output));
            active_output_bytes
        }
        StreamWorkload::Mixed => {
            let reasoning_end = chunks / 8;
            let leading_text_end = chunks * 3 / 8;
            let tool_end = chunks * 7 / 8;
            events.push(stream_engine_event(
                StreamEventKind::Lifecycle,
                protocol::EngineEvent::Turn(TurnEvent::ReasoningPartStarted {
                    id: "stream-benchmark-reasoning".into(),
                    kind: protocol::ReasoningKind::Raw,
                }),
            ));
            let mut tool_started_sent = false;
            let mut output = String::with_capacity(final_bytes / 2 + chunks);
            let mut active_output_bytes = 0usize;
            for (index, len) in lengths.into_iter().enumerate() {
                if index < reasoning_end {
                    events.push(stream_engine_event(
                        StreamEventKind::Reasoning,
                        protocol::EngineEvent::Turn(TurnEvent::ReasoningPartDelta {
                            id: "stream-benchmark-reasoning".into(),
                            kind: protocol::ReasoningKind::Raw,
                            delta: stream_benchmark_payload(index, len, false),
                            title: None,
                        }),
                    ));
                } else if index < leading_text_end {
                    events.push(stream_engine_event(
                        StreamEventKind::Text,
                        protocol::EngineEvent::Turn(TurnEvent::TextDelta {
                            delta: stream_benchmark_payload(index, len, false),
                        }),
                    ));
                } else if index < tool_end {
                    if !tool_started_sent {
                        events.push(stream_engine_event(
                            StreamEventKind::Lifecycle,
                            protocol::EngineEvent::Turn(TurnEvent::ReasoningPartFinished {
                                id: "stream-benchmark-reasoning".into(),
                                kind: protocol::ReasoningKind::Raw,
                                title: None,
                                content: String::new(),
                            }),
                        ));
                        events.push(tool_started());
                        tool_started_sent = true;
                    }
                    let chunk = stream_benchmark_payload(index, len, true);
                    append_streamed_output(&mut output, &chunk);
                    active_output_bytes = output.len();
                    events.push(tool_output(chunk));
                } else {
                    if tool_started_sent {
                        events.push(tool_finished(std::mem::take(&mut output)));
                        tool_started_sent = false;
                    }
                    events.push(stream_engine_event(
                        StreamEventKind::Text,
                        protocol::EngineEvent::Turn(TurnEvent::TextDelta {
                            delta: stream_benchmark_payload(index, len, false),
                        }),
                    ));
                }
            }
            if tool_started_sent {
                events.push(tool_finished(std::mem::take(&mut output)));
            }
            active_output_bytes
        }
        StreamWorkload::Exec => {
            events.push(StreamBenchmarkEvent::ExecStarted {
                command: "cargo nextest run --workspace --features smelt-tui/harness".into(),
            });
            let mut output = String::with_capacity(final_bytes + chunks);
            for (index, len) in lengths.into_iter().enumerate() {
                let chunk = stream_benchmark_payload(index, len, true);
                append_streamed_output(&mut output, &chunk);
                events.push(StreamBenchmarkEvent::ExecOutput { chunk });
            }
            events.push(StreamBenchmarkEvent::ExecFinished);
            output.len()
        }
        StreamWorkload::WriteDraft => {
            let stream_id = "stream-benchmark-write-draft".to_string();
            let call_id = "stream-benchmark-write-call".to_string();
            let arguments = serde_json::to_string(&serde_json::json!({
                "file_path": "/tmp/stream-benchmark.rs",
                "content": stream_benchmark_source(final_bytes),
            }))
            .expect("serialize write_file arguments");
            events.push(stream_engine_event(
                StreamEventKind::Lifecycle,
                protocol::EngineEvent::Turn(TurnEvent::ToolCallDraftStarted {
                    stream_id: stream_id.clone(),
                    call_id: Some(call_id.clone()),
                    tool_name: Some("write_file".into()),
                    native: false,
                }),
            ));
            let argument_lengths = stream_benchmark_chunk_lengths(chunks, arguments.len());
            let mut offset = 0usize;
            for len in argument_lengths {
                let end = offset + len;
                events.push(stream_engine_event(
                    StreamEventKind::ToolDraft,
                    protocol::EngineEvent::Turn(TurnEvent::ToolCallDraftDelta {
                        stream_id: stream_id.clone(),
                        call_id: Some(call_id.clone()),
                        tool_name: Some("write_file".into()),
                        delta: arguments[offset..end].to_string(),
                    }),
                ));
                offset = end;
            }
            events.push(stream_engine_event(
                StreamEventKind::Lifecycle,
                protocol::EngineEvent::Turn(TurnEvent::ToolCallDraftFinished {
                    stream_id,
                    call_id,
                    tool_name: "write_file".into(),
                    arguments: arguments.clone(),
                }),
            ));
            arguments.len()
        }
        StreamWorkload::ExploreGroup => {
            const TOOL_NAMES: [&str; 4] = ["read_file", "grep", "glob", "outline"];
            let mut outputs = vec![String::with_capacity(final_bytes + chunks); parallel_tools];
            for tool_index in 0..parallel_tools {
                let invocation_id = protocol::InvocationId::new(tool_index as u64 + 1);
                let call_id = format!("stream-benchmark-explore-{tool_index}");
                let tool_name = TOOL_NAMES[tool_index % TOOL_NAMES.len()];
                let args = std::collections::HashMap::from([
                    (
                        "file_path".into(),
                        serde_json::json!(format!("crates/tui/src/group_{tool_index}.rs")),
                    ),
                    ("path".into(), serde_json::json!("crates/tui/src")),
                    ("pattern".into(), serde_json::json!("render|layout|stream")),
                ]);
                events.push(stream_engine_event(
                    StreamEventKind::Lifecycle,
                    protocol::EngineEvent::Turn(TurnEvent::ToolStarted {
                        invocation_id,
                        call_id,
                        tool_name: tool_name.into(),
                        args,
                        called_at_ms: tool_index as u64,
                    }),
                ));
            }
            for (chunk_index, len) in lengths.into_iter().enumerate() {
                for (tool_index, output) in outputs.iter_mut().enumerate() {
                    let invocation_id = protocol::InvocationId::new(tool_index as u64 + 1);
                    let call_id = format!("stream-benchmark-explore-{tool_index}");
                    let line = stream_benchmark_payload(
                        chunk_index + tool_index.saturating_mul(chunks),
                        len,
                        true,
                    );
                    append_streamed_output(output, &line);
                    events.push(stream_engine_event(
                        StreamEventKind::ToolOutput,
                        protocol::EngineEvent::Turn(TurnEvent::ToolOutput {
                            invocation_id,
                            call_id,
                            line,
                        }),
                    ));
                }
            }
            let active_output_bytes = outputs.iter().map(String::len).sum();
            for (tool_index, output) in outputs.into_iter().enumerate() {
                events.push(stream_engine_event(
                    StreamEventKind::Lifecycle,
                    protocol::EngineEvent::Turn(TurnEvent::ToolFinished {
                        tool_name: TOOL_NAMES[tool_index % TOOL_NAMES.len()].into(),
                        invocation_id: protocol::InvocationId::new(tool_index as u64 + 1),
                        call_id: format!("stream-benchmark-explore-{tool_index}"),
                        result: protocol::ToolOutcome::new(output, false, None),
                        elapsed_ms: Some(1_250),
                    }),
                ));
            }
            active_output_bytes
        }
    };

    if workload.uses_agent_turn() {
        events.push(stream_engine_event(
            StreamEventKind::Lifecycle,
            protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
                turn_id: 42,
                history: None,
                meta: None,
            }),
        ));
    }
    (events, active_output_bytes)
}

fn stream_frame_stats(snapshot: &smelt_perf::perf::Snapshot) -> Stats {
    let row = snapshot
        .durations
        .iter()
        .find(|row| row.label == "app:tick_compositor")
        .expect("stream benchmark renders at least one compositor frame");
    Stats {
        mean: row.total_us as f64 / row.count as f64 / 1_000.0,
        stddev: 0.0,
        min: f64::NAN, // Perf snapshots do not retain minima.
        p50: row.p50_us as f64 / 1_000.0,
        p95: row.p95_us as f64 / 1_000.0,
        p99: row.p99_us as f64 / 1_000.0,
        max: row.max_us as f64 / 1_000.0,
    }
}

fn print_stream_perf(workload: StreamWorkload, snapshot: &smelt_perf::perf::Snapshot) {
    const LABELS: &[&str] = &[
        "session:dispatch_engine_event",
        "app:tick_compositor",
        "compositor:layout",
        "compositor:project_transcript",
        "compositor:lua_renderers",
        "compositor:input",
        "session:history:open_store",
        "transcript:plan_viewport_projection",
        "transcript:navigation:block_from_anchor",
        "transcript:transcript_scene",
        "transcript:prepare_row_index",
        "transcript:prepare_row_index:rebuild_index",
        "transcript:row_index:collect_missing",
        "transcript:project_planned",
        "transcript:layout_cache:ensure_many",
        "transcript:layout_cache:ensure_measurement",
        "transcript:layout_cache:block_render_metadata",
        "transcript:layout_cache:compile_layouts",
        "transcript:layout_cache:render_range_to_buffer",
        "transcript:project_visible_range",
        "transcript:project_visible_range:buffer_install",
        "transcript:project_visible_range:clone_display_rows",
        "transcript:collect_nodes_range",
        "transcript:draft:append_json",
        "transcript:stream:append_tool_output",
        "transcript:stream:append_exec_output",
        "transcript:content:append_metadata",
        "transcript:content:append_hash",
        "transcript:content:append_file_layouts",
        "transcript:content:append_ansi_index",
        "transcript:content:append_markdown_index",
        "render:layout",
        "render:layout:cap",
        "render:layout:hbox:prepare",
        "render:layout:hbox:render_columns",
        "render:layout:hbox:runs",
        "render:layout:hbox:line",
        "render:layout:hbox:other",
        "render:layout:hbox:compose_rows",
        "render:layout:inline_syntax",
        "render:layout:measure_content_text",
        "render:layout:render_content_text",
        "render:layout:measure_text",
        "render:layout:render_text",
        "render:markdown",
    ];
    const VALUE_LABELS: &[&str] = &[
        "highlight:parsed_lines",
        "transcript:stream:tool_output_accumulated_bytes",
        "transcript:stream:exec_output_accumulated_bytes",
        "transcript:layout_cache:requested",
        "transcript:layout_cache:compiled",
        "transcript:layout_cache:key_miss",
        "transcript:layout_cache:entry_miss",
        "transcript:layout_cache:group_miss",
        "transcript:layout_cache:block_miss",
        "transcript:layout_cache:content_key_miss",
        "transcript:layout_cache:sidecar_key_miss",
        "transcript:layout_cache:renderer_key_miss",
        "transcript:layout_cache:context_key_miss",
        "transcript:row_index:exactify_missing",
        "transcript:prepare_row_index:blocks",
        "transcript:prepare_row_index:reused_index",
        "transcript:render_cache:retained_bytes",
        "transcript:render_cache:pinned_bytes",
        "transcript:render_cache:oversize_debt_bytes",
        "render:layout:measure_text_bytes",
        "render:layout:render_text_bytes",
        "render:layout:render_text_row_start",
    ];
    for row in snapshot
        .durations
        .iter()
        .filter(|row| LABELS.contains(&row.label))
    {
        eprintln!(
            "TRANSCRIPT_STREAM_PERF workload={} metric={} count={} total_us={} p50_us={} p95_us={} p99_us={} max_us={}",
            workload.label(),
            row.label,
            row.count,
            row.total_us,
            row.p50_us,
            row.p95_us,
            row.p99_us,
            row.max_us,
        );
    }
    for row in snapshot
        .allocs
        .iter()
        .filter(|row| LABELS.contains(&row.label))
    {
        eprintln!(
            "TRANSCRIPT_STREAM_PERF_ALLOC workload={} metric={} count={} allocs_total={} bytes_total={} bytes_p95={} bytes_max={}",
            workload.label(),
            row.label,
            row.count,
            row.allocs_total,
            row.bytes_total,
            row.bytes_p95,
            row.bytes_max,
        );
    }
    for row in snapshot
        .durations
        .iter()
        .filter(|row| row.max_us >= 10_000 && !LABELS.contains(&row.label))
    {
        eprintln!(
            "TRANSCRIPT_STREAM_PERF_HOT workload={} metric={} count={} total_us={} p50_us={} p95_us={} p99_us={} max_us={}",
            workload.label(),
            row.label,
            row.count,
            row.total_us,
            row.p50_us,
            row.p95_us,
            row.p99_us,
            row.max_us,
        );
    }
    for row in snapshot
        .allocs
        .iter()
        .filter(|row| row.bytes_max >= 10 * 1024 * 1024 && !LABELS.contains(&row.label))
    {
        eprintln!(
            "TRANSCRIPT_STREAM_PERF_ALLOC_HOT workload={} metric={} count={} allocs_total={} bytes_total={} bytes_p95={} bytes_max={}",
            workload.label(),
            row.label,
            row.count,
            row.allocs_total,
            row.bytes_total,
            row.bytes_p95,
            row.bytes_max,
        );
    }
    for row in snapshot
        .values
        .iter()
        .filter(|row| VALUE_LABELS.contains(&row.label))
    {
        eprintln!(
            "TRANSCRIPT_STREAM_PERF_VALUE workload={} metric={} count={} total={} p95={} p99={} max={}",
            workload.label(),
            row.label,
            row.count,
            row.total,
            row.p95,
            row.p99,
            row.max,
        );
    }
}

fn run_stream_benchmark_sample() -> StreamSample {
    let workload = StreamWorkload::from_env();
    let history_blocks = stream_benchmark_history_blocks();
    let resumed_bytes = stream_benchmark_resumed_bytes();
    let resumed_position = StreamResumePosition::from_env();
    let chunks = stream_benchmark_chunks();
    let final_bytes = stream_benchmark_final_bytes().max(chunks);
    let terminal_width = stream_benchmark_terminal_width();
    let terminal_height = stream_benchmark_terminal_height();
    let parallel_tools = stream_benchmark_parallel_tools();
    let scheduled = stream_benchmark_scheduled();
    let scroll = stream_benchmark_scroll();
    let idle_frames = stream_benchmark_idle_frames();
    let (events, active_output_bytes) =
        stream_benchmark_events(workload, chunks, final_bytes, parallel_tools);
    let event_count = events.len();
    let (mut app, resumed_bytes) = stream_benchmark_app(
        history_blocks,
        resumed_bytes,
        resumed_position,
        workload,
        terminal_width,
        terminal_height,
    );
    let mut dispatch_ms = Vec::with_capacity(event_count);
    let mut render_ms = Vec::with_capacity(event_count + chunks.div_ceil(8));
    let mut event_accumulators: [StreamEventAccumulator; StreamEventKind::COUNT] =
        std::array::from_fn(|_| StreamEventAccumulator::default());
    for accumulator in &mut event_accumulators {
        accumulator.dispatch_ms.reserve(event_count);
    }
    let mut traced_frames = 0usize;

    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    smelt_perf::alloc::set_enabled(true);
    let process_before = smelt_perf::alloc::snapshot();
    let (allocs_before, bytes_before) = smelt_perf::alloc::thread_snapshot();
    let total_start = std::time::Instant::now();
    for (index, event) in events.into_iter().enumerate() {
        if scheduled && index > 0 && index.is_multiple_of(16) {
            app.clock.advance(std::time::Duration::from_millis(20));
        }
        let kind = event.kind();
        let (event_allocs_before, event_bytes_before) = smelt_perf::alloc::thread_snapshot();
        let dispatch_start = std::time::Instant::now();
        match event {
            StreamBenchmarkEvent::Engine { event, .. } => {
                app.session.dispatch_engine_event(*event);
            }
            StreamBenchmarkEvent::ExecStarted { command } => {
                app.session.conversation.start_exec(command)
            }
            StreamBenchmarkEvent::ExecOutput { chunk } => {
                app.session.conversation.append_exec_output(chunk)
            }
            StreamBenchmarkEvent::ExecFinished => app.session.conversation.finish_exec(None),
        }
        app.sync();
        let dispatch_elapsed_ms = elapsed_ms(dispatch_start.elapsed());

        if scheduled {
            let render_start = std::time::Instant::now();
            if render_if_due(&mut app) {
                render_ms.push(elapsed_ms(render_start.elapsed()));
                traced_frames += 1;
            }
        } else {
            let render_start = std::time::Instant::now();
            app.render_unchecked();
            render_ms.push(elapsed_ms(render_start.elapsed()));
            traced_frames += 1;
        }

        if scroll && index.is_multiple_of(8) {
            let modifiers = if (index / 8).is_multiple_of(2) {
                KeyModifiers::CONTROL
            } else {
                KeyModifiers::NONE
            };
            let key = if modifiers == KeyModifiers::CONTROL {
                KeyCode::Char('u')
            } else {
                KeyCode::Char('G')
            };
            app.press_mod(key, modifiers);
            app.tui.request_urgent_render();
            let render_start = std::time::Instant::now();
            app.render_unchecked();
            render_ms.push(elapsed_ms(render_start.elapsed()));
            traced_frames += 1;
        }

        let (event_allocs_after, event_bytes_after) = smelt_perf::alloc::thread_snapshot();
        let event_allocs = event_allocs_after.saturating_sub(event_allocs_before);
        let event_bytes = event_bytes_after.saturating_sub(event_bytes_before);
        let accumulator = &mut event_accumulators[kind.index()];
        accumulator.dispatch_ms.push(dispatch_elapsed_ms);
        accumulator.allocs = accumulator.allocs.saturating_add(event_allocs);
        accumulator.bytes = accumulator.bytes.saturating_add(event_bytes);
        accumulator.max_event_bytes = accumulator.max_event_bytes.max(event_bytes);
        dispatch_ms.push(dispatch_elapsed_ms);
    }
    if scheduled {
        let mut drain_frames = 0usize;
        // A present-only effect can keep animating after the final content frame.
        while app.tui.frame_scheduler.needs_composition() {
            drain_frames = drain_frames.saturating_add(1);
            assert!(
                drain_frames <= 1_024,
                "stream content work did not settle within 1,024 frames"
            );
            app.clock.advance(std::time::Duration::from_millis(20));
            app.tick_runtime();
            app.tui.schedule_lua_frame();
            let render_start = std::time::Instant::now();
            if render_if_due(&mut app) {
                render_ms.push(elapsed_ms(render_start.elapsed()));
                traced_frames += 1;
            }
        }
    }
    for _ in 0..idle_frames {
        app.clock.advance(std::time::Duration::from_millis(16));
        app.tui
            .request_animation_render(std::time::Duration::from_millis(16));
        let render_start = std::time::Instant::now();
        if render_if_due(&mut app) {
            render_ms.push(elapsed_ms(render_start.elapsed()));
            traced_frames += 1;
        }
    }
    let total_ms = elapsed_ms(total_start.elapsed());
    let (allocs_after, bytes_after) = smelt_perf::alloc::thread_snapshot();
    let process_after = smelt_perf::alloc::snapshot();
    let process_delta = smelt_perf::alloc::delta(process_before, process_after);
    let perf_snapshot = smelt_perf::perf::snapshot();
    assert_no_full_session_reads(&perf_snapshot);
    let frame_latency = perf_snapshot
        .values
        .iter()
        .find(|row| row.label == "frame:request_to_flush:us");
    let request_to_flush_p99_ms = frame_latency.map_or(0.0, |row| row.p99 as f64 / 1_000.0);
    if scheduled && workload == StreamWorkload::Text {
        let interaction_frames = if scroll { event_count.div_ceil(8) } else { 0 };
        let burst_frames = event_count.div_ceil(16);
        assert!(
            traced_frames <= idle_frames + interaction_frames + burst_frames + 8,
            "text stream scheduler emitted {traced_frames} frames for {event_count} events, {idle_frames} idle frames, and {interaction_frames} urgent interactions"
        );
    }
    print_stream_perf(workload, &perf_snapshot);
    let frame = stream_frame_stats(&perf_snapshot);
    smelt_perf::alloc::set_enabled(false);
    smelt_perf::perf::set_enabled(false);

    let kinds = [
        StreamEventKind::Text,
        StreamEventKind::Reasoning,
        StreamEventKind::ToolDraft,
        StreamEventKind::ToolOutput,
        StreamEventKind::ExecOutput,
        StreamEventKind::Lifecycle,
    ];
    let event_samples = kinds
        .into_iter()
        .filter_map(|kind| {
            let accumulator = &event_accumulators[kind.index()];
            (!accumulator.dispatch_ms.is_empty()).then(|| StreamEventSample {
                kind,
                count: accumulator.dispatch_ms.len(),
                dispatch: Stats::from(&accumulator.dispatch_ms),
                allocs: accumulator.allocs,
                bytes: accumulator.bytes,
                max_event_bytes: accumulator.max_event_bytes,
            })
        })
        .collect();

    StreamSample {
        workload,
        history_blocks,
        resumed_bytes,
        resumed_position,
        terminal_width,
        terminal_height,
        parallel_tools,
        chunks,
        events: event_count,
        final_bytes,
        active_output_bytes,
        scheduled,
        scroll,
        idle_frames,
        total_ms,
        dispatch: Stats::from(&dispatch_ms),
        render: Stats::from(&render_ms),
        frame,
        event_samples,
        traced_frames,
        request_to_flush_p99_ms,
        thread_allocs: allocs_after.saturating_sub(allocs_before),
        thread_bytes: bytes_after.saturating_sub(bytes_before),
        process_alloc_bytes: process_delta.bytes_allocated,
        process_dealloc_bytes: process_delta.bytes_deallocated,
        process_retained_bytes: process_after.current_bytes as i64
            - process_before.current_bytes as i64,
    }
}

fn print_stream_sample(sample: &StreamSample) {
    for event in &sample.event_samples {
        println!(
            "TRANSCRIPT_STREAM_EVENT workload={} kind={} count={} dispatch_mean_ms={:.3} dispatch_p95_ms={:.3} dispatch_p99_ms={:.3} dispatch_max_ms={:.3} allocs={} bytes={} max_event_bytes={}",
            sample.workload.label(),
            event.kind.label(),
            event.count,
            event.dispatch.mean,
            event.dispatch.p95,
            event.dispatch.p99,
            event.dispatch.max,
            event.allocs,
            event.bytes,
            event.max_event_bytes,
        );
    }
    println!(
        "TRANSCRIPT_STREAM_SAMPLE workload={} history_blocks={} resumed_bytes={} resumed_position={} terminal_width={} terminal_height={} parallel_tools={} chunks={} events={} final_bytes={} active_output_bytes={} scheduled={} scroll={} idle_frames={} total_ms={:.3} dispatch_mean_ms={:.3} dispatch_p95_ms={:.3} dispatch_p99_ms={:.3} dispatch_max_ms={:.3} render_mean_ms={:.3} render_p95_ms={:.3} render_p99_ms={:.3} render_max_ms={:.3} frame_mean_ms={:.3} frame_p95_ms={:.3} frame_p99_ms={:.3} frame_max_ms={:.3} traced_frames={} request_to_flush_p99_ms={:.3} thread_allocs={} thread_bytes={} process_alloc_bytes={} process_dealloc_bytes={} process_retained_bytes={}",
        sample.workload.label(),
        sample.history_blocks,
        sample.resumed_bytes,
        sample.resumed_position.label(),
        sample.terminal_width,
        sample.terminal_height,
        sample.parallel_tools,
        sample.chunks,
        sample.events,
        sample.final_bytes,
        sample.active_output_bytes,
        sample.scheduled,
        sample.scroll,
        sample.idle_frames,
        sample.total_ms,
        sample.dispatch.mean,
        sample.dispatch.p95,
        sample.dispatch.p99,
        sample.dispatch.max,
        sample.render.mean,
        sample.render.p95,
        sample.render.p99,
        sample.render.max,
        sample.frame.mean,
        sample.frame.p95,
        sample.frame.p99,
        sample.frame.max,
        sample.traced_frames,
        sample.request_to_flush_p99_ms,
        sample.thread_allocs,
        sample.thread_bytes,
        sample.process_alloc_bytes,
        sample.process_dealloc_bytes,
        sample.process_retained_bytes,
    );
}

#[test]
#[ignore = "run with cargo xtask bench transcript"]
fn transcript_stream_benchmark_suite() {
    let runs = benchmark_runs();
    let mut samples = Vec::with_capacity(runs);
    for _ in 0..runs {
        let sample = run_stream_benchmark_sample();
        print_stream_sample(&sample);
        samples.push(sample);
    }
    let first = &samples[0];
    let case = format!(
        "{}-{}-chunks-{}kib-{}-history-{}mib-resumed{}{}",
        first.workload.label(),
        first.chunks,
        first.final_bytes >> 10,
        first.history_blocks,
        first.resumed_bytes >> 20,
        if first.scheduled { "-scheduled" } else { "" },
        if first.scroll { "-scroll" } else { "" },
    );
    bench::record_fields(
        "stream",
        &case,
        "ms",
        &samples,
        &[
            ("total", |s| s.total_ms),
            ("dispatch_p99", |s| s.dispatch.p99),
            ("render_p50", |s| s.render.p50),
            ("render_p99", |s| s.render.p99),
            ("request_to_flush_p99", |s| s.request_to_flush_p99_ms),
        ],
    );
    bench::record_fields(
        "stream",
        &case,
        "bytes",
        &samples,
        &[
            ("allocated", |s| s.process_alloc_bytes as f64),
            ("retained", |s| s.process_retained_bytes as f64),
        ],
    );
}

#[derive(Clone, Debug)]
struct HotPathSample {
    operation: &'static str,
    history_len: usize,
    history_item_bytes: usize,
    ms: f64,
    save_us: u64,
    commit_us: u64,
    begin_turn_us: u64,
    project_context_us: u64,
    thread_allocs: u64,
    thread_bytes_allocated: u64,
    process_bytes_allocated: u64,
    process_bytes_deallocated: u64,
    process_current_bytes_before: usize,
    process_current_bytes_after: usize,
    process_retained_bytes: i64,
    counters: HotPathCounters,
}

use crate::benchmark_config::HOT_PATH_OPERATIONS;

fn hot_path_history_len() -> usize {
    std::env::var("SMELT_TRANSCRIPT_HOT_PATH_HISTORY")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|rows| *rows >= 4)
        .unwrap_or(1024)
}

fn hot_path_history_item_bytes() -> usize {
    std::env::var("SMELT_TRANSCRIPT_HOT_PATH_ITEM_BYTES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0)
}

fn hot_path_heterogeneous() -> bool {
    matches!(
        std::env::var("SMELT_TRANSCRIPT_HOT_PATH_HETEROGENEOUS").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

fn hot_path_operation_filter() -> Option<std::collections::HashSet<String>> {
    let value = std::env::var("SMELT_TRANSCRIPT_HOT_PATH_OPERATIONS").ok()?;
    Some(
        crate::benchmark_config::named_list(&value, HOT_PATH_OPERATIONS.iter().copied())
            .expect("SMELT_TRANSCRIPT_HOT_PATH_OPERATIONS")
            .into_iter()
            .map(str::to_owned)
            .collect(),
    )
}

fn hot_path_fixture_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("SMELT_TRANSCRIPT_HOT_PATH_FIXTURE")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
}

fn hot_path_fixture_session_id() -> String {
    let session_id = std::env::var("SMELT_TRANSCRIPT_HOT_PATH_SESSION_ID")
        .expect("SMELT_TRANSCRIPT_HOT_PATH_SESSION_ID is required with a fixture");
    smelt_session::id::SessionId::parse(&session_id)
        .expect("SMELT_TRANSCRIPT_HOT_PATH_SESSION_ID must be a session ID");
    session_id
}

fn hot_path_session_id(_label: &str) -> String {
    static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let counter = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{nanos:032x}{:016x}{counter:016x}", std::process::id())
}

fn hot_path_user(text: &str) -> protocol::HistoryItem {
    protocol::HistoryItem::user(protocol::Content::text(text))
}

fn hot_path_assistant(text: &str) -> protocol::HistoryItem {
    protocol::HistoryItem::Assistant(protocol::AssistantStep::terminal(
        Some(protocol::Content::text(text)),
        None,
        Vec::new(),
    ))
}

fn hot_path_history_item(idx: usize, target_bytes: usize) -> protocol::HistoryItem {
    let prefix = if idx.is_multiple_of(2) {
        format!("hot path old user {idx}")
    } else {
        format!("hot path old assistant {idx}")
    };
    let mut text = String::with_capacity(prefix.len().max(target_bytes));
    text.push_str(&prefix);
    text.extend(std::iter::repeat_n(
        'x',
        target_bytes.saturating_sub(prefix.len()),
    ));
    if idx.is_multiple_of(2) {
        hot_path_user(&text)
    } else {
        hot_path_assistant(&text)
    }
}

fn heterogeneous_hot_path_history_item(idx: usize, target_bytes: usize) -> protocol::HistoryItem {
    match idx % 4 {
        0 => hot_path_history_item(idx, target_bytes),
        1 => protocol::HistoryItem::Assistant(protocol::AssistantStep::terminal(
            Some(protocol::Content::text(format!(
                "heterogeneous assistant markdown {idx}\n\n- item one\n- item two\n\n```rust\nfn row_{idx}() {{}}\n```"
            ))),
            Some(format!("reasoning for heterogeneous row {idx}")),
            Vec::new(),
        )),
        2 => protocol::HistoryItem::Assistant(protocol::AssistantStep::with_invocations(
            Some(protocol::Content::text(format!("tool completed for row {idx}"))),
            None,
            Vec::new(),
            vec![protocol::ToolInvocation {
                call_id: format!("heterogeneous-call-{idx}"),
                name: "heterogeneous_tool".into(),
                arguments: format!(r#"{{"row":{idx}}}"#),
                result: protocol::ToolOutcome::new(
                    format!("tool output for row {idx}\n{}", "output ".repeat(256)),
                    false,
                    Some(serde_json::json!({
                        "row": idx,
                        "payload": "metadata ".repeat(2 * 1024),
                        "paths": ["src/main.rs", "Cargo.toml"],
                    })),
                ),
                elapsed_ms: Some(idx as u64),
                called_at_ms: None,
                provider: None,
            }],
        )),
        _ => protocol::HistoryItem::note(protocol::HistoryNote::notice(format!(
            "background process {} finished successfully",
            idx / 4
        ))),
    }
}

fn saved_hot_path_app(
    label: &str,
    history_len: usize,
    checkpoint_first_live: Option<usize>,
) -> TestApp {
    let mut app = TestApp::builder().build();
    let mut session = app.new_session();
    session.id = hot_path_session_id(label);
    session.first_user_message = Some("hot path old user 0".into());
    let item_bytes = hot_path_history_item_bytes();
    let item = if hot_path_heterogeneous() {
        heterogeneous_hot_path_history_item
    } else {
        hot_path_history_item
    };
    session.history = (0..history_len).map(|idx| item(idx, item_bytes)).collect();
    if let Some(first_live_index) = checkpoint_first_live {
        session.checkpoint = Some(smelt_session::ContextCheckpoint {
            kind: "benchmark".into(),
            summary: "checkpointed benchmark prefix".into(),
            first_live_index: first_live_index.min(history_len),
            created_at_ms: smelt_session::now_ms(),
            tokens_before: Some(10_000),
            tokens_after_estimate: Some(1_000),
            tokens_after_estimate_history_len: Some(history_len),
            pre_checkpoint_context_tokens: None,
            pre_checkpoint_context_history_len: None,
        });
    }

    let session_id = session.id.clone();
    app.store_session(&session);
    drop(session);
    assert!(app.resume_session(&session_id), "resume hot path fixture");
    app
}

/// Resumes `session_id` from a copy of the sessions root at `fixture`, with
/// the isolated harness provider.
fn copied_fixture_app(fixture: &std::path::Path, session_id: &str) -> TestApp {
    assert!(
        fixture.is_dir(),
        "fixture sessions root does not exist: {}",
        fixture.display()
    );
    let mut app = TestApp::builder().with_vim(true).build();
    let destination_root = app.session.core.sessions.state_root().to_path_buf();
    let started = std::time::Instant::now();
    let copied_bytes = copy_fixture_tree(fixture, &destination_root);
    eprintln!(
        "TRANSCRIPT_FIXTURE_COPY session_id={} bytes={} ms={:.3}",
        session_id,
        copied_bytes,
        elapsed_ms(started.elapsed())
    );
    app.resume_session(session_id);
    assert_eq!(app.session.conversation.id(), session_id);
    assert!(
        !app.session.conversation.open().is_read_only(),
        "copied fixture opened read-only"
    );
    // Fixture providers need not exist in the isolated harness configuration.
    app.apply_model("test/test-model", false);
    assert_eq!(
        app.session
            .core
            .config
            .active_model()
            .map(|model| model.key.as_str()),
        Some("test/test-model"),
        "fixture must use the isolated harness provider"
    );
    app
}

fn copy_fixture_tree(source: &std::path::Path, destination: &std::path::Path) -> u64 {
    std::fs::create_dir_all(destination).expect("create fixture destination");
    let mut copied_bytes = 0_u64;
    for entry in std::fs::read_dir(source).expect("read fixture directory") {
        let entry = entry.expect("read fixture entry");
        let file_type = entry.file_type().expect("read fixture entry type");
        assert!(!file_type.is_symlink(), "fixture must not contain symlinks");
        let target = destination.join(entry.file_name());
        if file_type.is_dir() {
            copied_bytes = copied_bytes.saturating_add(copy_fixture_tree(&entry.path(), &target));
        } else if file_type.is_file() {
            copied_bytes = copied_bytes.saturating_add(
                std::fs::copy(entry.path(), target).expect("copy fixture database file"),
            );
        }
    }
    copied_bytes
}

fn assert_hot_path_at_most(
    snapshot: &smelt_perf::perf::Snapshot,
    operation: &str,
    metric: &str,
    max: u64,
) {
    let value = snapshot.value(metric).max;
    assert!(
        value <= max,
        "{operation} recorded {metric}={value}, expected <= {max}"
    );
}

fn capture_hot_path_sample(
    operation: &'static str,
    history_len: usize,
    body: impl FnOnce(),
) -> (HotPathSample, smelt_perf::perf::Snapshot) {
    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    let process_before = smelt_perf::alloc::snapshot();
    let (allocs_before, bytes_before) = smelt_perf::alloc::thread_snapshot();
    let start = std::time::Instant::now();
    body();
    let ms = elapsed_ms(start.elapsed());
    let (allocs_after, bytes_after) = smelt_perf::alloc::thread_snapshot();
    let process_after = smelt_perf::alloc::snapshot();
    let process_delta = smelt_perf::alloc::delta(process_before, process_after);
    let snapshot = smelt_perf::perf::snapshot();
    smelt_perf::perf::set_enabled(false);
    let sample = HotPathSample {
        operation,
        history_len,
        history_item_bytes: hot_path_history_item_bytes(),
        ms,
        save_us: snapshot.duration("persist:save").max_us,
        commit_us: snapshot.duration("store:commit").max_us,
        begin_turn_us: snapshot.duration("agent:begin_turn").max_us,
        project_context_us: snapshot.duration("agent:project_context").max_us,
        thread_allocs: allocs_after.saturating_sub(allocs_before),
        thread_bytes_allocated: bytes_after.saturating_sub(bytes_before),
        process_bytes_allocated: process_delta.bytes_allocated,
        process_bytes_deallocated: process_delta.bytes_deallocated,
        process_current_bytes_before: process_before.current_bytes,
        process_current_bytes_after: process_after.current_bytes,
        process_retained_bytes: process_after.current_bytes as i64
            - process_before.current_bytes as i64,
        counters: HotPathCounters::from(&snapshot),
    };
    (sample, snapshot)
}

fn run_noop_save_hot_path(history_len: usize) -> (HotPathSample, smelt_perf::perf::Snapshot) {
    let mut app = saved_hot_path_app("noop-save", history_len, None);
    let (sample, snapshot) = capture_hot_path_sample("noop_save", history_len, || {
        app.save_session();
        app.flush_persist();
    });
    assert_eq!(
        snapshot.value("session:save:skipped_unchanged").max,
        1,
        "no-op save did not take the unchanged fast path"
    );
    assert_hot_path_at_most(&snapshot, sample.operation, "store:commit:history_rows", 0);
    assert_hot_path_at_most(
        &snapshot,
        sample.operation,
        "store:commit:transcript_ops",
        0,
    );
    assert_no_full_session_reads(&snapshot);
    (sample, snapshot)
}

fn run_request_append_hot_path(history_len: usize) -> (HotPathSample, smelt_perf::perf::Snapshot) {
    let mut app = saved_hot_path_app("request-append", history_len, None);
    let (sample, snapshot) = capture_hot_path_sample("request_append", history_len, || {
        let source = app.commit_request_history_item(
            hot_path_user("hot path new user"),
            Some(smelt_core::Block::User {
                text: "hot path new user".into(),
                image_labels: vec![],
                command: false,
                sent_at_ms: None,
            }),
        );
        assert_eq!(
            source.items.len(),
            history_len,
            "the context precedes the new item"
        );
    });
    assert_hot_path_at_most(&snapshot, sample.operation, "store:commit:history_rows", 1);
    assert_hot_path_at_most(
        &snapshot,
        sample.operation,
        "store:commit:transcript_ops",
        1,
    );
    assert_no_full_session_reads(&snapshot);
    (sample, snapshot)
}

fn run_history_appended_hot_path(
    history_len: usize,
) -> (HotPathSample, smelt_perf::perf::Snapshot) {
    let mut app = saved_hot_path_app("history-appended", history_len, None);
    app.start_turn(1);
    let item = hot_path_assistant("hot path assistant update");
    let (sample, snapshot) = capture_hot_path_sample("history_appended", history_len, || {
        app.dispatch_engine_event(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
            turn_id: 1,
            delta: protocol::HistoryDelta::new(history_len, vec![item]),
        }));
        app.flush_persist();
    });
    assert_hot_path_at_most(&snapshot, sample.operation, "store:commit:history_rows", 1);
    assert_no_full_session_reads(&snapshot);
    (sample, snapshot)
}

fn run_turn_complete_hot_path(history_len: usize) -> (HotPathSample, smelt_perf::perf::Snapshot) {
    let mut app = saved_hot_path_app("turn-complete", history_len, None);
    let resume_writer = app.pause_persistence();
    app.start_turn(1);
    let meta = protocol::TurnMeta {
        elapsed_ms: 1,
        avg_tps: None,
        display_tps: None,
        interrupted: false,
    };
    let (sample, snapshot) = capture_hot_path_sample("turn_complete", history_len, || {
        app.dispatch_engine_event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
            turn_id: 1,
            history: None,
            meta: Some(meta),
        }));
    });
    assert_hot_path_at_most(&snapshot, sample.operation, "store:commit:history_rows", 0);
    assert_hot_path_at_most(
        &snapshot,
        sample.operation,
        "session:conversation_rows_scanned",
        16,
    );
    assert_hot_path_at_most(
        &snapshot,
        sample.operation,
        "session:conversation_rows_returned",
        16,
    );
    // Completion saves as soon as the prompt is idle. The UI must not wait
    // for the writer, but the metadata must be durable after a flush.
    assert!(app.session_document_has_unflushed_work());
    assert_eq!(snapshot.duration("store:commit").max_us, 0);
    resume_writer.send(()).unwrap();
    assert_eq!(
        app.flush_persist(),
        smelt_session::writer::PersistenceFlushOutcome::Durable
    );
    assert!(!app.session_document_has_unflushed_work());
    assert_no_full_session_reads(&snapshot);
    (sample, snapshot)
}

fn run_rewind_delete_hot_path(history_len: usize) -> (HotPathSample, smelt_perf::perf::Snapshot) {
    let mut app = saved_hot_path_app("rewind-delete", history_len, None);
    let transcript = app.tui.transcript.history();
    let rewind_history_idx = transcript
        .blocks()
        .iter()
        .rev()
        .find_map(|block_id| {
            (transcript.block_kind(*block_id) == Some("user"))
                .then(|| transcript.block_origin(*block_id))
                .flatten()
                .and_then(|origin| match origin {
                    smelt_core::BlockOrigin::History(history_idx) => Some(history_idx),
                    smelt_core::BlockOrigin::Accepted
                    | smelt_core::BlockOrigin::Pending
                    | smelt_core::BlockOrigin::Checkpoint { .. } => None,
                })
        })
        .expect("rewind benchmark history requires a user block");
    let expected_deleted = history_len.saturating_sub(rewind_history_idx) as u64;
    let (sample, snapshot) = capture_hot_path_sample("rewind_delete_suffix", history_len, || {
        let rewound = app.rewind_to_history(rewind_history_idx);
        assert!(
            rewound.is_some(),
            "rewind benchmark target must be a user block"
        );
        app.save_session();
        app.flush_persist();
    });
    assert_hot_path_at_most(&snapshot, sample.operation, "store:commit:history_rows", 0);
    assert_hot_path_at_most(
        &snapshot,
        sample.operation,
        "store:commit:history_rows_deleted",
        expected_deleted,
    );
    assert_no_full_session_reads(&snapshot);
    (sample, snapshot)
}

fn run_provider_history_hot_path(
    history_len: usize,
) -> (HotPathSample, smelt_perf::perf::Snapshot) {
    let first_live = history_len.saturating_sub(32);
    let app = saved_hot_path_app("provider-history", history_len, Some(first_live));
    let (sample, snapshot) = capture_hot_path_sample("provider_history_read", history_len, || {
        let history = app.session.model_history_source().unwrap().items;
        assert_eq!(history.len(), history_len - first_live + 1);
    });
    // Durable history leaves memory, so a request reads the items after the
    // checkpoint back from the store, and never the history before it.
    assert_hot_path_at_most(
        &snapshot,
        sample.operation,
        "store:history:rows_read",
        (history_len - first_live) as u64,
    );
    assert_no_full_session_reads(&snapshot);
    (sample, snapshot)
}

fn run_uncheckpointed_provider_history_hot_path(
    history_len: usize,
) -> (HotPathSample, smelt_perf::perf::Snapshot) {
    let app = saved_hot_path_app("provider-history-uncheckpointed", history_len, None);
    let (sample, snapshot) =
        capture_hot_path_sample("provider_history_uncheckpointed_read", history_len, || {
            let history = app.session.model_history_source().unwrap().items;
            assert_eq!(history.len(), history_len);
        });
    // Without a checkpoint the model reads the whole history, from the store
    // once it is durable.
    assert_hot_path_at_most(
        &snapshot,
        sample.operation,
        "store:history:rows_read",
        history_len as u64,
    );
    assert_no_full_session_reads(&snapshot);
    (sample, snapshot)
}

fn run_engine_request_materialization_hot_path(
    history_len: usize,
) -> (HotPathSample, smelt_perf::perf::Snapshot) {
    let app = saved_hot_path_app("engine-request-materialization", history_len, None);
    let (sample, snapshot) =
        capture_hot_path_sample("engine_request_materialization", history_len, || {
            let history = app.session.model_history_source().unwrap().items;
            let mut engine_history = {
                let _perf = smelt_perf::perf::begin("bench:engine_request:install_history");
                let mut installed = Vec::with_capacity(history.len() + 1);
                installed.push(protocol::HistoryItem::system("benchmark system prompt"));
                installed.extend(history);
                installed
            };
            assert_eq!(engine_history.len(), history_len + 1);

            let prepared = {
                let _perf = smelt_perf::perf::begin("bench:engine_request:prepare_messages");
                smelt_kernel::PreparedRequestMessages::new(
                    protocol::history_to_messages(&engine_history),
                    1,
                )
            };
            {
                let _perf =
                    smelt_perf::perf::begin("bench:engine_request:estimate_tokens_serialize");
                serde_json::to_writer(std::io::sink(), prepared.model())
                    .expect("measure serialized request view");
            }
            smelt_perf::perf::record_value(
                "bench:engine_request:prepare_message_count",
                prepared.model().len() as u64,
            );
            smelt_perf::perf::record_value(
                "bench:engine_request:provider_message_count",
                prepared.wire().len() as u64,
            );
            std::hint::black_box((&mut engine_history, prepared));
        });
    // The request reads the uncheckpointed history once, from the store.
    assert_hot_path_at_most(
        &snapshot,
        sample.operation,
        "store:history:rows_read",
        history_len as u64,
    );
    assert_no_full_session_reads(&snapshot);
    (sample, snapshot)
}

fn run_submit_hot_paths(
    configured_history_len: usize,
    fixture: Option<&std::path::Path>,
    include_submit: bool,
    include_render: bool,
) -> Vec<(HotPathSample, smelt_perf::perf::Snapshot)> {
    let mut app = fixture.map_or_else(
        || saved_hot_path_app("submit", configured_history_len, None),
        |fixture| copied_fixture_app(fixture, &hot_path_fixture_session_id()),
    );
    let history_len = app.session_message_count();
    app.tui.handle_resize(100, 32);
    app.render_unchecked();
    app.type_text("hot path submitted user message");
    app.clear_actions();

    let (submit, submit_snapshot) = capture_hot_path_sample("submit_enter", history_len, || {
        app.press(KeyCode::Enter);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        app.wait_for_turn_dispatch_until(deadline);
        app.feed_one(SourceEvent::Tick(0));
    });
    let started = app.actions().iter().find_map(|action| match action {
        Action::EngineSend(command) => match command.as_ref() {
            protocol::UiCommand::StartTurn(payload) => Some(payload),
            _ => None,
        },
        _ => None,
    });
    let Some(started) = started else {
        print_hot_path_perf(submit.operation, &submit_snapshot);
        let notification = app.toast().map(|notification| notification.summary);
        panic!(
            "submit_enter did not dispatch StartTurn; notification={notification:?}; action_count={}",
            app.actions().len()
        );
    };
    assert_eq!(
        started.history.items().unwrap().items.len(),
        history_len + 1
    );
    assert_eq!(
        app.actions()
            .iter()
            .filter(|action| {
                matches!(action, Action::EngineSend(command)
                    if matches!(command.as_ref(), protocol::UiCommand::StartTurn(_)))
            })
            .count(),
        1,
        "submit_enter must dispatch exactly one turn"
    );
    // Enter may append the current session context, a named-context tombstone,
    // and the submitted user item, but it must never rewrite persisted history.
    let max_dirty_history_rows = if fixture.is_some() { 3 } else { 2 };
    assert_hot_path_at_most(
        &submit_snapshot,
        submit.operation,
        "store:commit:history_rows",
        max_dirty_history_rows,
    );
    assert_hot_path_at_most(
        &submit_snapshot,
        submit.operation,
        "store:commit:history_rows_deleted",
        0,
    );
    assert_hot_path_at_most(
        &submit_snapshot,
        submit.operation,
        "store:commit:transcript_ops",
        1,
    );

    let mut samples = Vec::with_capacity(2);
    if include_submit {
        samples.push((submit, submit_snapshot));
    }
    if include_render {
        let (render, render_snapshot) =
            capture_hot_path_sample("submit_first_render", history_len, || {
                app.render_unchecked();
            });
        assert_no_full_session_reads(&render_snapshot);
        samples.push((render, render_snapshot));
    }
    samples
}

fn print_hot_path_perf(operation: &str, snapshot: &smelt_perf::perf::Snapshot) {
    let included = |label: &str| {
        [
            "agent:",
            "app:",
            "session:",
            "persist:",
            "store:",
            "engine:",
            "provider:",
            "transcript:",
            "tui:",
            "lua:",
            "bench:",
        ]
        .iter()
        .any(|prefix| label.starts_with(prefix))
    };
    for row in snapshot.durations.iter().filter(|row| included(row.label)) {
        eprintln!(
            "TRANSCRIPT_HOT_PATH_PERF_DURATION operation={} metric={} count={} last_us={} total_us={} p95_us={} max_us={}",
            operation, row.label, row.count, row.last_us, row.total_us, row.p95_us, row.max_us
        );
    }
    for row in snapshot.values.iter().filter(|row| included(row.label)) {
        eprintln!(
            "TRANSCRIPT_HOT_PATH_PERF_VALUE operation={} metric={} count={} last={} total={} p95={} max={}",
            operation, row.label, row.count, row.last, row.total, row.p95, row.max
        );
    }
    for row in snapshot.allocs.iter().filter(|row| included(row.label)) {
        eprintln!(
            "TRANSCRIPT_HOT_PATH_PERF_ALLOC operation={} metric={} count={} allocs_last={} allocs_total={} bytes_last={} bytes_total={} bytes_p95={} bytes_max={}",
            operation,
            row.label,
            row.count,
            row.allocs_last,
            row.allocs_total,
            row.bytes_last,
            row.bytes_total,
            row.bytes_p95,
            row.bytes_max
        );
    }
}

fn print_hot_path_sample(run: usize, sample: &HotPathSample) {
    let c = sample.counters;
    let fields: [(&str, String); 21] = [
        ("run", run.to_string()),
        ("operation", sample.operation.to_string()),
        ("history_len", sample.history_len.to_string()),
        ("history_item_bytes", sample.history_item_bytes.to_string()),
        ("ms", format!("{:.3}", sample.ms)),
        ("save_us", sample.save_us.to_string()),
        ("commit_us", sample.commit_us.to_string()),
        ("begin_turn_us", sample.begin_turn_us.to_string()),
        ("project_context_us", sample.project_context_us.to_string()),
        ("thread_allocs", sample.thread_allocs.to_string()),
        (
            "thread_bytes_allocated",
            sample.thread_bytes_allocated.to_string(),
        ),
        (
            "process_bytes_allocated",
            sample.process_bytes_allocated.to_string(),
        ),
        (
            "process_bytes_deallocated",
            sample.process_bytes_deallocated.to_string(),
        ),
        (
            "process_current_bytes_before",
            sample.process_current_bytes_before.to_string(),
        ),
        (
            "process_current_bytes_after",
            sample.process_current_bytes_after.to_string(),
        ),
        (
            "process_retained_bytes",
            sample.process_retained_bytes.to_string(),
        ),
        ("history_rows", c.history_rows.to_string()),
        ("history_deleted", c.history_deleted.to_string()),
        ("transcript_ops", c.transcript_ops.to_string()),
        ("transcript_deleted", c.transcript_deleted.to_string()),
        ("history_rows_read", c.history_rows_read.to_string()),
    ];
    let text = fields
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(" ");
    eprintln!("TRANSCRIPT_HOT_PATH_BENCH_SAMPLE {text}");
}

#[test]
#[ignore = "run with cargo xtask bench transcript"]
fn transcript_layout_hot_path_benchmark_suite() {
    let runs = benchmark_runs();
    let history_len = hot_path_history_len();
    let fixture = hot_path_fixture_dir();
    eprintln!(
        "TRANSCRIPT_HOT_PATH_BENCH_CONFIG runs={} history_len={} history_item_bytes={} heterogeneous={} fixture={}",
        runs,
        history_len,
        hot_path_history_item_bytes(),
        hot_path_heterogeneous(),
        fixture.as_ref().map_or_else(
            || "none".to_string(),
            |path| path.display().to_string()
        )
    );
    let operation_filter = hot_path_operation_filter().unwrap_or_else(|| {
        if fixture.is_some() {
            [
                "submit_enter".to_string(),
                "submit_first_render".to_string(),
            ]
            .into_iter()
            .collect()
        } else {
            HOT_PATH_OPERATIONS
                .iter()
                .map(|operation| (*operation).to_string())
                .collect()
        }
    });
    if fixture.is_some() {
        for operation in &operation_filter {
            assert!(
                matches!(operation.as_str(), "submit_enter" | "submit_first_render"),
                "real-session fixtures support only submit_enter and submit_first_render"
            );
        }
    }
    let enabled = |operation: &str| operation_filter.contains(operation);

    let mut samples = Vec::new();
    for run in 1..=runs {
        let mut run_samples = Vec::new();
        if enabled("noop_save") {
            run_samples.push(run_noop_save_hot_path(history_len));
        }
        if enabled("request_append") {
            run_samples.push(run_request_append_hot_path(history_len));
        }
        if enabled("history_appended") {
            run_samples.push(run_history_appended_hot_path(history_len));
        }
        if enabled("turn_complete") {
            run_samples.push(run_turn_complete_hot_path(history_len));
        }
        if enabled("rewind_delete_suffix") {
            run_samples.push(run_rewind_delete_hot_path(history_len));
        }
        if enabled("provider_history_read") {
            run_samples.push(run_provider_history_hot_path(history_len));
        }
        if enabled("provider_history_uncheckpointed_read") {
            run_samples.push(run_uncheckpointed_provider_history_hot_path(history_len));
        }
        if enabled("engine_request_materialization") {
            run_samples.push(run_engine_request_materialization_hot_path(history_len));
        }
        let include_submit = enabled("submit_enter");
        let include_render = enabled("submit_first_render");
        if include_submit || include_render {
            run_samples.extend(run_submit_hot_paths(
                history_len,
                fixture.as_deref(),
                include_submit,
                include_render,
            ));
        }
        for (sample, snapshot) in run_samples {
            print_hot_path_perf(sample.operation, &snapshot);
            print_hot_path_sample(run, &sample);
            samples.push(sample);
        }
    }

    for operation in HOT_PATH_OPERATIONS {
        let operation_samples = samples
            .iter()
            .filter(|sample| sample.operation == *operation)
            .map(|sample| sample.ms)
            .collect::<Vec<_>>();
        if operation_samples.is_empty() {
            continue;
        }
        let case = format!("{operation}-{history_len}-items");
        bench::record("hot-path", &case, "elapsed", "ms", &operation_samples);
        let allocated = samples
            .iter()
            .filter(|sample| sample.operation == *operation)
            .map(|sample| sample.process_bytes_allocated as f64)
            .collect::<Vec<_>>();
        bench::record("hot-path", &case, "allocated", "bytes", &allocated);
    }
}

fn saved_session_reader(app: &TestApp) -> smelt_store::SessionReader {
    let id = app.session.conversation.id().to_owned();
    app.session.core.sessions.reader(&id).expect("open session")
}

fn saved_archive_bench_app(
    checkpoint_count: usize,
) -> (TestApp, smelt_store::SessionReader, usize) {
    use smelt_session::{ContextCheckpoint, ContextCheckpointEvent};

    let mut app = TestApp::builder().build();
    let history_len = 1024;
    let mut session = app.new_session();
    session.history = (0..history_len)
        .map(|idx| hot_path_history_item(idx, 0))
        .collect();
    session.first_user_message = Some("hot path old user 0".into());
    let mut random = 42_u64;
    for index in 0..checkpoint_count {
        let words = [
            "session",
            "history",
            "checkpoint",
            "storage",
            "request",
            "transcript",
            "context",
            "summary",
            "provider",
            "revision",
            "message",
            "worker",
            "index",
            "turn",
            "metadata",
            "object",
        ];
        let mut summary = String::new();
        while summary.len() < 32 * 1024 {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            summary.push_str(words[(random >> 32) as usize % words.len()]);
            summary.push(' ');
        }
        session.checkpoint_events.push(ContextCheckpointEvent {
            kind: "auto".into(),
            summary: summary.into(),
            first_live_index: (index + 1) * 4,
            completed_at_history_len: (index + 1) * 4,
            created_at_ms: index as u64,
        });
    }
    // Keep the provider-visible tail identical in every fixture.
    session.checkpoint = Some(ContextCheckpoint {
        summary: "bounded active model context".into(),
        first_live_index: history_len - 4,
        ..Default::default()
    });
    let archive_bytes: usize = session
        .checkpoint_events
        .iter()
        .map(|event| event.summary.len())
        .sum();
    app.load_session(session);
    app.tui.handle_resize(100, 32);
    app.render_unchecked();
    let reader = saved_session_reader(&app);
    (app, reader, archive_bytes)
}

/// Measures a direct store fork with an unchanged archive. Fixture construction
/// and verification stay outside the sample.
#[test]
#[ignore = "manual resource acceptance; see TESTING.md"]
fn session_storage_store_fork_is_independent_of_archive_bytes() {
    let mut samples = Vec::new();
    for checkpoints in [0, 32, 128] {
        let (app, reader, archive_bytes) = saved_archive_bench_app(checkpoints);
        let source_id = reader.session_id().to_owned();
        let original = reader.state().unwrap();
        let target = app.new_session();
        let release = app.pause_persistence();
        let store = app.session.core.sessions.store();
        let mut head = None;
        let (sample, _) = capture_hot_path_sample("store_fork", checkpoints, || {
            head = Some(
                store
                    .fork(&source_id, &target.id, target.created_at_ms as i64)
                    .unwrap(),
            );
        });
        release.send(()).expect("resume source persistence actor");
        assert_eq!(head, Some(original.head));
        let copied = store.reader(&target.id).unwrap().state().unwrap();
        assert_eq!(
            copied.identity.parent_id.as_deref(),
            Some(source_id.as_str())
        );
        assert_eq!(copied.head, original.head);
        assert_archive_retained(&original, &copied);
        assert_eq!(reader.state().unwrap(), original);
        eprintln!(
            "STORE_FORK checkpoints={checkpoints} archive_bytes={archive_bytes} thread_alloc_bytes={} process_alloc_bytes={}",
            sample.thread_bytes_allocated, sample.process_bytes_allocated,
        );
        samples.push((checkpoints, sample.process_bytes_allocated));
    }
    let baseline = samples[0].1;
    for (checkpoints, allocated) in samples {
        assert!(allocated <= baseline + 256 * 1024,
            "{checkpoints} retained checkpoints inflate a store fork to {allocated} allocated bytes, baseline {baseline}");
    }
}

/// Measures actual command capture with many short retained records, independently
/// of archive body size. Cold resume and exact reads are outside the sample.
#[test]
#[ignore = "manual resource acceptance; see TESTING.md"]
fn session_storage_clean_fork_capture_is_independent_of_record_count() {
    use smelt_session::{ContextCheckpoint, ContextCheckpointEvent};

    smelt_perf::alloc::enable();
    let mut samples = Vec::new();
    for checkpoints in [0, 4096, 16_384] {
        let mut app = TestApp::builder().build();
        let mut session = app.new_session();
        let texts = [
            "synthetic user",
            "synthetic assistant",
            "synthetic current user",
            "synthetic current assistant",
        ];
        session.history = texts
            .iter()
            .enumerate()
            .map(|(index, text)| {
                if index % 2 == 0 {
                    protocol::HistoryItem::user(protocol::Content::text(*text))
                } else {
                    protocol::HistoryItem::Assistant(protocol::AssistantStep::terminal(
                        Some(protocol::Content::text(*text)),
                        None,
                        Vec::new(),
                    ))
                }
            })
            .collect();
        session.first_user_message = Some(texts[0].into());
        session.checkpoint_events = (0..checkpoints)
            .map(|index| ContextCheckpointEvent {
                kind: "auto".into(),
                summary: "short synthetic retained summary".into(),
                first_live_index: 2,
                completed_at_history_len: 2,
                created_at_ms: index as u64,
            })
            .collect::<Vec<_>>()
            .into();
        session.checkpoint = Some(ContextCheckpoint {
            summary: "bounded current context".into(),
            first_live_index: 2,
            ..Default::default()
        });
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        for (index, text) in texts.into_iter().enumerate() {
            transcript.push(if index % 2 == 0 {
                smelt_core::Block::User {
                    text: text.into(),
                    image_labels: Vec::new(),
                    command: false,
                    sent_at_ms: None,
                }
            } else {
                smelt_core::Block::Text {
                    content: text.to_string().into(),
                }
            });
        }
        let mut records = transcript.history.block_records();
        for (index, record) in records.iter_mut().enumerate() {
            record.origin = Some(smelt_core::BlockOrigin::History(index));
        }
        let store = app.session.core.sessions.store().clone();
        crate::session_fixtures::save_session(&app.session.core.sessions, &session, &records);
        assert!(app.resume_session(&session.id));
        assert_eq!(app.session_snapshot().id, session.id);
        app.render_unchecked();
        let reader = store.reader(&session.id).unwrap();
        let original = reader.state().unwrap();
        let history = reader
            .history_range(0, original.head.history_len.get())
            .unwrap();
        let transcript = reader
            .transcript_range(0, original.head.transcript_record_count.get())
            .unwrap();

        let (sample, _) = capture_hot_path_sample("fork_record_count", checkpoints, || {
            assert!(app.run_lua(r#"smelt.cmd.run("fork")"#));
        });
        app.wait_until("the fork is shown", |app| {
            app.session_snapshot().id != session.id
        });
        app.wait_for_session_lifecycle();
        let target_id = app.session_snapshot().id;
        let fork = store.reader(&target_id).unwrap();
        let saved = fork.state().unwrap();
        assert_eq!(
            saved.identity.parent_id.as_deref(),
            Some(session.id.as_str())
        );
        assert_eq!(saved.head, original.head);
        assert_archive_retained(&original, &saved);
        assert_eq!(
            fork.history_range(0, saved.head.history_len.get()).unwrap(),
            history
        );
        assert_eq!(
            fork.transcript_range(0, saved.head.transcript_record_count.get())
                .unwrap(),
            transcript
        );
        assert_eq!(reader.state().unwrap(), original);
        eprintln!("FORK_RECORD_COUNT records={checkpoints} ui_thread_alloc_bytes={} exact_content=true source_unchanged=true", sample.thread_bytes_allocated);
        samples.push((checkpoints, sample.thread_bytes_allocated));
    }
    let baseline = samples[0].1;
    for (checkpoints, allocated) in samples {
        assert!(allocated <= baseline + 256 * 1024,
            "{checkpoints} retained records inflate fork capture to {allocated} UI-thread bytes, baseline {baseline}");
    }
}

#[test]
#[ignore = "manual resource acceptance; see TESTING.md"]
fn session_storage_clean_fork_capture_is_independent_of_archive_bytes() {
    assert_archive_fork_capture_bounded(false);
}

#[test]
#[ignore = "manual resource acceptance; see TESTING.md"]
fn session_storage_preserved_fork_capture_is_independent_of_archive_bytes() {
    assert_archive_fork_capture_bounded(true);
}

// Keep worker persistence and verification outside the UI sample.
fn assert_archive_fork_capture_bounded(preserve_pending: bool) {
    let operation = if preserve_pending {
        "preserved_fork_request"
    } else {
        "clean_fork_request"
    };
    let mut samples = Vec::new();
    for checkpoints in [0, 32, 128] {
        let (mut app, reader, archive_bytes) = saved_archive_bench_app(checkpoints);
        let source_id = reader.session_id().to_owned();
        let original = reader.state().unwrap();
        let history = reader
            .history_range(0, original.head.history_len.get())
            .unwrap();
        let records = reader
            .transcript_range(0, original.head.transcript_record_count.get())
            .unwrap();
        let pending = preserve_pending.then(|| hot_path_user("preserved fork pending suffix"));
        if let Some(pending) = &pending {
            app.inject_commit_failure(smelt_store::StoreError::Owned {
                session_id: source_id.clone(),
            });
            app.session_append_history(pending.clone());
            app.save_session_and_flush();
            assert!(app.session_is_read_only());
            assert!(app.session_document_has_unflushed_work());
            assert_eq!(reader.state().unwrap(), original);
        } else {
            assert!(app.resume_session(&source_id));
            assert!(!app.session_is_read_only());
            assert!(!app.session_document_has_unflushed_work());
        }

        let (sample, perf) = capture_hot_path_sample(operation, checkpoints, || {
            assert!(app.run_lua(if preserve_pending {
                "smelt.session.fork()"
            } else {
                r#"smelt.cmd.run("fork")"#
            }));
        });
        app.wait_until("the fork is shown", |app| {
            app.session_snapshot().id != source_id
        });
        app.wait_for_session_lifecycle();
        let fork_id = app.session_snapshot().id;
        assert!(!app.session_is_read_only());
        assert!(!app.session_document_has_unflushed_work());
        let fork = app.session.core.sessions.reader(&fork_id).unwrap();
        let saved = fork.state().unwrap();
        assert_eq!(
            saved.identity.parent_id.as_deref(),
            Some(source_id.as_str())
        );
        assert_archive_retained(&original, &saved);
        assert_eq!(
            saved.head.history_len.get(),
            original.head.history_len.get() + u64::from(preserve_pending)
        );
        assert_eq!(
            fork.history_range(0, original.head.history_len.get())
                .unwrap(),
            history
        );
        assert_eq!(
            fork.history_range(
                original.head.history_len.get(),
                saved.head.history_len.get()
            )
            .unwrap(),
            pending.into_iter().collect::<Vec<_>>()
        );
        assert_eq!(
            fork.transcript_range(0, saved.head.transcript_record_count.get())
                .unwrap(),
            records
        );
        assert_eq!(reader.state().unwrap(), original);
        if !preserve_pending {
            assert_eq!(saved.head, original.head);
            assert_eq!(saved.metadata.title, original.metadata.title);
            assert_eq!(saved.metadata.slug, original.metadata.slug);
            assert_eq!(saved.turn_metas, original.turn_metas);
            assert_eq!(saved.metadata_snapshots, original.metadata_snapshots);
            assert_eq!(saved.context_snapshots, original.context_snapshots);
        }
        eprintln!("ARCHIVE_FORK operation={operation} checkpoints={checkpoints} archive_bytes={archive_bytes} thread_alloc_bytes={} process_alloc_bytes={}", sample.thread_bytes_allocated, sample.process_bytes_allocated);
        print_hot_path_perf(operation, &perf);
        samples.push((checkpoints, sample.thread_bytes_allocated));
    }
    let baseline = samples[0].1;
    for (checkpoints, allocated) in samples {
        assert!(allocated <= baseline + 256 * 1024,
            "{operation}: {checkpoints} retained checkpoints inflate capture to {allocated} UI-thread bytes, baseline {baseline}");
    }
}

fn assert_archive_retained(
    original: &smelt_store::SessionState,
    saved: &smelt_store::SessionState,
) {
    assert_eq!(saved.checkpoint_events, original.checkpoint_events);
    assert_eq!(saved.checkpoint, original.checkpoint);
    assert_eq!(saved.first_user_message, original.first_user_message);
}

/// Measures actual Lua title changes through canonical settlement with an unchanged
/// archive. Cold fixture construction and historical verification stay outside the sample.
#[test]
#[ignore = "manual resource acceptance; see TESTING.md"]
fn session_storage_title_save_allocations_are_bounded() {
    let mut samples = Vec::new();
    for checkpoints in [0, 32, 128] {
        let (mut app, reader, archive_bytes) = saved_archive_bench_app(checkpoints);
        let original = reader.state().expect("original archived state");
        let mut head = None;
        let (sample, perf) = capture_hot_path_sample("archive_title_hot_work", checkpoints, || {
            app.run_session_lua("smelt.session.set_title('bounded archive title')")
                .unwrap();
            head = Some(save_bench_fixture(&mut app, "archive title hot work"));
        });
        assert_eq!(head, Some(original.head));
        let saved = reader.state().expect("saved archived state");
        assert_eq!(saved.head, original.head);
        assert_eq!(
            saved.metadata.title.as_deref(),
            Some("bounded archive title")
        );
        assert_archive_retained(&original, &saved);
        let preparation = perf
            .allocs
            .iter()
            .find(|row| row.label == "session:capture_save")
            .expect("actual title-save capture must be instrumented");
        assert!(preparation.count > 0);
        eprintln!(
            "ARCHIVE_TITLE_HOT_WORK checkpoints={checkpoints} archive_bytes={archive_bytes} preparation_samples={} preparation_bytes_max={} preparation_bytes_total={} ui_alloc_bytes={} process_alloc_bytes={}",
            preparation.count, preparation.bytes_max, preparation.bytes_total,
            sample.thread_bytes_allocated, sample.process_bytes_allocated,
        );
        samples.push((
            checkpoints,
            preparation.bytes_max,
            sample.process_bytes_allocated,
        ));
    }
    let (_, baseline_preparation, baseline_process) = samples[0];
    for (checkpoints, preparation, process) in samples {
        assert!(
            preparation <= baseline_preparation + 256 * 1024,
            "{checkpoints} unchanged checkpoints inflate title preparation to {preparation} bytes, zero-archive baseline {baseline_preparation}",
        );
        assert!(
            process <= baseline_process + 1024 * 1024,
            "{checkpoints} unchanged checkpoints inflate title persistence to {process} process allocation bytes, zero-archive baseline {baseline_process}",
        );
    }
}

/// Exercises real title changes with fixed history, checkpoint archive and
/// provider context. A title save must not store the archive again.
#[test]
#[ignore = "manual resource acceptance; see TESTING.md"]
fn session_storage_title_saves_do_not_grow_with_archives() {
    const SAVES: u64 = 20;
    // Allows page churn and small metadata, but not another archive per save.
    const MAX_PHYSICAL_BYTES_PER_SAVE: u64 = 64 * 1024;
    let mut samples = Vec::new();
    for checkpoints in [0, 32, 128] {
        let (mut app, reader, archive_bytes) = saved_archive_bench_app(checkpoints);
        let store = app.session.core.sessions.store().clone();
        let before = reader
            .storage_stats(&store)
            .expect("initial storage accounting");
        let initial = reader.state().expect("initial archived state");
        for save in 0..SAVES {
            let title = format!("archive growth title {save:02}");
            app.run_session_lua(&format!("smelt.session.set_title({title:?})"))
                .unwrap();
            let head = save_bench_fixture(&mut app, "archive growth title");
            assert_eq!(head, initial.head);
            let state = reader.state().expect("saved archived state");
            assert_eq!(state.metadata.title.as_deref(), Some(title.as_str()));
            assert_archive_retained(&initial, &state);
        }
        let after = reader
            .storage_stats(&store)
            .expect("final storage accounting");
        let physical_growth = stored_bytes(&after).saturating_sub(stored_bytes(&before));
        eprintln!(
            "ARCHIVE_STORAGE_GROWTH checkpoints={checkpoints} archive_bytes={archive_bytes} saves={SAVES} physical_bytes_added={physical_growth} physical_bytes_per_save={} database_bytes={} wal_bytes={}",
            physical_growth / SAVES,
            after.database_bytes,
            after.wal_bytes,
        );
        samples.push((checkpoints, physical_growth));
    }
    for (checkpoints, physical_growth) in samples {
        assert!(
            physical_growth <= SAVES * MAX_PHYSICAL_BYTES_PER_SAVE,
            "{checkpoints} unchanged checkpoints repeated across title saves: \
             {physical_growth} new physical bytes, budget {}",
            SAVES * MAX_PHYSICAL_BYTES_PER_SAVE
        );
    }
}

fn stored_bytes(stats: &smelt_store::StorageStats) -> u64 {
    stats.database_bytes + stats.wal_bytes
}

/// A retained initial paste must not be stored again when only the title changes.
#[test]
#[ignore = "manual resource acceptance; see TESTING.md"]
fn session_storage_title_saves_do_not_store_the_initial_message_again() {
    const SAVES: u64 = 10;
    const MAX_PHYSICAL_BYTES_PER_SAVE: u64 = 64 * 1024;
    let mut samples = Vec::new();
    for message_bytes in [128, 256 * 1024, 1024 * 1024] {
        let mut random = 42_u64;
        let alphabet = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let mut message = String::with_capacity(message_bytes);
        for index in 0..message_bytes {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            message.push(if index % 80 == 79 {
                '\n'
            } else {
                alphabet[random as usize % alphabet.len()] as char
            });
        }
        let mut app = TestApp::builder().build();
        app.feed_one(SourceEvent::Term(crossterm::event::Event::Paste(
            message.clone(),
        )));
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();
        app.feed_one(SourceEvent::Tick(0));
        assert_eq!(
            app.session
                .conversation
                .session()
                .first_user_message
                .as_deref(),
            Some(message.as_str()),
            "terminal paste submission must retain the complete initial message"
        );
        app.discard_turn(smelt_harness::session::turn::TurnEnd::Complete);
        app.wait_for_turn_dispatch();
        save_bench_fixture(&mut app, "initial message growth");
        let store = app.session.core.sessions.store().clone();
        let reader = saved_session_reader(&app);
        let initial = reader.state().expect("initial message state");
        assert_eq!(
            initial.first_user_message.as_deref(),
            Some(message.as_str())
        );
        let before = reader
            .storage_stats(&store)
            .expect("initial storage accounting");
        let mut process_alloc_bytes = 0;
        let mut ui_alloc_bytes = 0;
        for save in 0..SAVES {
            let title = format!("initial message title {save:02}");
            let mut head = None;
            let (sample, _) = capture_hot_path_sample("initial_message_title", 1, || {
                app.run_session_lua(&format!("smelt.session.set_title({title:?})"))
                    .unwrap();
                head = Some(save_bench_fixture(&mut app, "initial message title"));
            });
            process_alloc_bytes += sample.process_bytes_allocated;
            ui_alloc_bytes += sample.thread_bytes_allocated;
            assert_eq!(head, Some(initial.head));
            let state = reader.state().expect("saved initial message state");
            assert_eq!(state.metadata.title.as_deref(), Some(title.as_str()));
            assert_eq!(state.first_user_message.as_deref(), Some(message.as_str()));
            let (_, metadata) = state
                .metadata_snapshots
                .last()
                .expect("title metadata snapshot");
            assert_eq!(metadata["title"].as_str(), Some(title.as_str()));
        }
        let after = reader
            .storage_stats(&store)
            .expect("final storage accounting");
        let physical_growth = stored_bytes(&after).saturating_sub(stored_bytes(&before));
        eprintln!(
            "INITIAL_MESSAGE_STORAGE_GROWTH message_bytes={message_bytes} saves={SAVES} physical_bytes_added={physical_growth} physical_bytes_per_save={} ui_alloc_bytes={ui_alloc_bytes} process_alloc_bytes={process_alloc_bytes} database_bytes={} wal_bytes={}",
            physical_growth / SAVES,
            after.database_bytes,
            after.wal_bytes,
        );
        samples.push((message_bytes, physical_growth));
    }
    for (message_bytes, physical_growth) in samples {
        assert!(
            physical_growth <= SAVES * MAX_PHYSICAL_BYTES_PER_SAVE,
            "{message_bytes} initial message bytes repeated across title saves: \
             {physical_growth} new physical bytes, budget {}",
            SAVES * MAX_PHYSICAL_BYTES_PER_SAVE
        );
    }
}

fn active_memory_bench_bytes() -> usize {
    env_positive_usize("SMELT_TRANSCRIPT_ACTIVE_MEMORY_BYTES", 50 * 1024 * 1024)
}

fn linux_memory_bytes(field: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let value_kib = status
        .lines()
        .find_map(|line| line.strip_prefix(field))?
        .split_ascii_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?;
    Some(value_kib.saturating_mul(1024))
}

#[test]
#[ignore = "run with cargo xtask bench transcript"]
fn transcript_active_memory_benchmark_suite() {
    const BLOCK_BYTES: usize = 32 * 1024;
    const SAVE_BATCH_BLOCKS: usize = 256;
    const SEARCH_TARGET: &str = "active-memory-unique-search-target";

    let target_bytes = active_memory_bench_bytes();
    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    let process_start = smelt_perf::alloc::snapshot();
    let started_at = std::time::Instant::now();
    let body =
        "active transcript canonical payload with markdown wrapping. ".repeat(BLOCK_BYTES / 72);
    let mut app = TestApp::builder().with_vim(true).build();
    app.tui.handle_resize(100, 32);
    let mut generated_bytes = 0usize;
    let mut block_count = 0usize;
    let mut marker_written = false;

    loop {
        let batch_end = block_count.saturating_add(SAVE_BATCH_BLOCKS);
        while generated_bytes < target_bytes && block_count < batch_end {
            let marker = if !marker_written && generated_bytes >= target_bytes / 2 {
                marker_written = true;
                SEARCH_TARGET
            } else {
                "ordinary-active-memory-block"
            };
            let content = format!("# Active block {block_count}\n\n{marker}\n\n{body}");
            generated_bytes = generated_bytes.saturating_add(content.len());
            app.session
                .push_block(smelt_transcript::transcript_model::Block::Text {
                    content: content.into(),
                });
            block_count += 1;
        }
        save_bench_fixture(&mut app, "active memory");
        if generated_bytes >= target_bytes {
            break;
        }
    }
    assert!(marker_written);
    let seeded_ms = elapsed_ms(started_at.elapsed());
    show_session_again(&mut app);
    let render_started_at = std::time::Instant::now();
    app.render_unchecked();
    let first_render_ms = elapsed_ms(render_started_at.elapsed());

    let gg_started_at = std::time::Instant::now();
    app.type_text("gg");
    app.render_unchecked();
    let gg_ms = elapsed_ms(gg_started_at.elapsed());
    let scroll_started_at = std::time::Instant::now();
    for _ in 0..20 {
        app.press_mod(KeyCode::Char('d'), KeyModifiers::CONTROL);
        app.render_unchecked();
    }
    let scroll_20_ms = elapsed_ms(scroll_started_at.elapsed());

    let search_ms = measure_search(&mut app, "active_memory", false, SEARCH_TARGET);
    let next_started_at = std::time::Instant::now();
    app.type_char('n');
    app.render_unchecked();
    let next_ms = elapsed_ms(next_started_at.elapsed());

    let process_end = smelt_perf::alloc::snapshot();
    let case = format!("{}mib-{block_count}-blocks", target_bytes >> 20);
    for (metric, ms) in [
        ("seed", seeded_ms),
        ("first_render", first_render_ms),
        ("gg", gg_ms),
        ("ctrl_d20", scroll_20_ms),
        ("search", search_ms),
        ("next", next_ms),
    ] {
        bench::record("memory", &case, metric, "ms", &[ms]);
    }
    for (metric, bytes) in [
        (
            "heap_retained",
            process_end
                .current_bytes
                .saturating_sub(process_start.current_bytes) as usize,
        ),
        (
            "rss",
            linux_memory_bytes("VmRSS:").unwrap_or_default() as usize,
        ),
        (
            "peak_rss",
            linux_memory_bytes("VmHWM:").unwrap_or_default() as usize,
        ),
    ] {
        bench::record("memory", &case, metric, "bytes", &[bytes as f64]);
    }
    smelt_perf::perf::set_enabled(false);
}

fn scaling_bench_block_counts() -> Vec<usize> {
    std::env::var("SMELT_TRANSCRIPT_SCALING_BLOCKS")
        .ok()
        .map(|value| {
            crate::benchmark_config::scaling_block_counts(&value)
                .expect("SMELT_TRANSCRIPT_SCALING_BLOCKS")
        })
        .unwrap_or_else(|| vec![2_000, 8_000, 32_000])
}

/// Whether the session is saved as it grows, as in the app, or never.
fn scaling_bench_saved() -> bool {
    std::env::var("SMELT_TRANSCRIPT_SCALING_UNSAVED").as_deref() != Ok("1")
}

fn scaling_bench_reps() -> usize {
    env_positive_usize("SMELT_TRANSCRIPT_BENCH_RUNS", 24)
}

/// One block of a repeating user/thinking/tool/answer agent turn.
fn scaling_bench_block(index: usize) -> smelt_transcript::transcript_model::Block {
    use smelt_transcript::transcript_model::Block;
    match index % 4 {
        0 => Block::User {
            text: format!("scaling prompt {index}: inspect the failing test and propose a fix"),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        },
        1 => Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            content: format!("Reading the output of step {index} and checking the module.").into(),
            kind: protocol::ReasoningKind::Raw,
        },
        2 => Block::Exec {
            command: format!("cargo test scaling_{index}"),
            output: (0..12)
                .map(|line| format!("test scaling_{index}::case_{line} ... ok"))
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
        },
        _ => Block::Text {
            content: format!(
                "## Result {index}\n\n- checked output\n- updated module\n\nThe list [ {index} never closes.\n\n{}",
                "alpha beta gamma delta ".repeat(6)
            )
            .into(),
        },
    }
}

fn scaling_bench_block_bytes(block: &smelt_transcript::transcript_model::Block) -> usize {
    block.raw_text().map(|text| text.len()).unwrap_or_default()
}

struct ScalingFixture {
    app: TestApp,
    build_ms: f64,
    content_bytes: usize,
    retained_bytes: i64,
    save_ms: Vec<f64>,
}

fn directory_bytes(path: &std::path::Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => directory_bytes(&entry.path()),
            Ok(meta) => meta.len(),
            Err(_) => 0,
        })
        .sum()
}

fn directory_files(path: &std::path::Path, out: &mut Vec<(u64, String)>) {
    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        match entry.metadata() {
            Ok(meta) if meta.is_dir() => directory_files(&entry.path(), out),
            Ok(meta) => out.push((meta.len(), entry.file_name().to_string_lossy().into_owned())),
            Err(_) => {}
        }
    }
}

fn scaling_save(app: &mut TestApp, save_ms: &mut Vec<f64>) {
    let started_at = std::time::Instant::now();
    save_bench_fixture(app, "scaling");
    save_ms.push(elapsed_ms(started_at.elapsed()));
}

fn scaling_bench_app(
    blocks: usize,
    saved: bool,
    block_at: fn(usize) -> smelt_transcript::transcript_model::Block,
) -> ScalingFixture {
    const SAVE_BATCH_BLOCKS: usize = 256;
    const RENDER_EVERY_BLOCKS: usize = 64;

    let heap_before = smelt_perf::alloc::snapshot().current_bytes as i64;
    if saved && scaling_bench_perf() {
        smelt_perf::perf::clear();
        smelt_perf::perf::set_enabled(true);
    }
    let mut save_ms = Vec::new();
    let started_at = std::time::Instant::now();
    let mut app = TestApp::builder().build();
    app.tui.handle_resize(100, 32);
    let mut content_bytes = 0usize;
    for index in 0..blocks {
        let block = block_at(index);
        content_bytes += scaling_bench_block_bytes(&block);
        app.session.push_block(block);
        if (index + 1) % RENDER_EVERY_BLOCKS == 0 {
            app.render_unchecked();
        }
        if saved && (index + 1) % SAVE_BATCH_BLOCKS == 0 {
            scaling_save(&mut app, &mut save_ms);
        }
    }
    if saved {
        scaling_save(&mut app, &mut save_ms);
    }
    app.render_unchecked();
    let build_ms = elapsed_ms(started_at.elapsed());
    if saved && scaling_bench_perf() {
        let snapshot = smelt_perf::perf::snapshot();
        smelt_perf::perf::set_enabled(false);
        for row in snapshot.durations.iter().take(30) {
            eprintln!(
                "TRANSCRIPT_SCALING_SAVE_PERF blocks={blocks} metric={} count={} total_us={} max_us={}",
                row.label, row.count, row.total_us, row.max_us
            );
        }
    }
    let retained_bytes = smelt_perf::alloc::snapshot().current_bytes as i64 - heap_before;
    ScalingFixture {
        app,
        build_ms,
        content_bytes,
        retained_bytes,
        save_ms,
    }
}

struct ScalingOpSample {
    ms: Vec<f64>,
    alloc_bytes_per_op: u64,
    perf: Option<smelt_perf::perf::Snapshot>,
}

fn scaling_bench_perf() -> bool {
    std::env::var("SMELT_TRANSCRIPT_SCALING_PERF").as_deref() == Ok("1")
}

fn scaling_measure(
    app: &mut TestApp,
    reps: usize,
    mut op: impl FnMut(&mut TestApp, usize),
) -> ScalingOpSample {
    for rep in 0..2 {
        op(app, rep);
    }
    let perf = scaling_bench_perf();
    if perf {
        smelt_perf::perf::clear();
        smelt_perf::perf::set_enabled(true);
    }
    smelt_perf::alloc::set_enabled(true);
    let (_, bytes_before) = smelt_perf::alloc::thread_snapshot();
    let mut times = Vec::with_capacity(reps);
    for rep in 0..reps {
        let started_at = std::time::Instant::now();
        op(app, rep + 2);
        times.push(elapsed_ms(started_at.elapsed()));
    }
    let (_, bytes_after) = smelt_perf::alloc::thread_snapshot();
    smelt_perf::alloc::set_enabled(false);
    let perf = perf.then(|| {
        let snapshot = smelt_perf::perf::snapshot();
        smelt_perf::perf::set_enabled(false);
        snapshot
    });
    ScalingOpSample {
        ms: times,
        alloc_bytes_per_op: bytes_after.saturating_sub(bytes_before) / reps as u64,
        perf,
    }
}

fn scaling_focus_transcript(app: &mut TestApp) {
    app.focus_transcript();
    let win = app.tui.transcript_win_mut();
    win.configure(|c| c.vim_enabled = true);
    win.set_vim_mode(VimMode::Normal);
}

const SCALING_OPS: [&str; 14] = [
    "prompt_key",
    "idle_frame",
    "gg_then_G",
    "ctrl_d",
    "fold_mid",
    "resize_width",
    "search_key",
    "append_block",
    "inspector_session_toggle",
    "inspector_session_tick",
    "inspector_timing_toggle",
    "inspector_timing_tick",
    "stream_delta",
    "spinner_frame",
];

fn run_scaling_sample(blocks: usize, saved: bool, reps: usize) -> Vec<ScalingOpSample> {
    use smelt_view::transcript_buf::FoldAction;
    use smelt_view::transcript_scene::RenderNodeId;

    let ScalingFixture {
        mut app,
        build_ms,
        content_bytes,
        retained_bytes,
        save_ms,
    } = scaling_bench_app(blocks, saved, scaling_bench_block);
    let fixture = format!("{blocks}-blocks{}", if saved { "" } else { "-unsaved" });
    if saved {
        let disk_bytes = directory_bytes(app.session.core.sessions.store().root());
        let mut files = Vec::new();
        directory_files(app.session.core.sessions.store().root(), &mut files);
        files.sort_by(|a, b| b.cmp(a));
        for (bytes, name) in files.iter().take(6) {
            eprintln!("TRANSCRIPT_SCALING_STORAGE_FILE blocks={blocks} bytes={bytes} name={name}");
        }
        bench::record("scaling", &fixture, "save", "ms", &save_ms);
        bench::record("scaling", &fixture, "disk", "bytes", &[disk_bytes as f64]);
    }
    for (metric, bytes) in [
        ("heap_retained", retained_bytes as f64),
        ("content", content_bytes as f64),
    ] {
        bench::record("scaling", &fixture, metric, "bytes", &[bytes]);
    }
    bench::record("scaling", &fixture, "build", "ms", &[build_ms]);

    let mut samples = Vec::with_capacity(SCALING_OPS.len());

    app.focus_prompt();
    samples.push(scaling_measure(&mut app, reps, |app, _| {
        app.type_char('x');
        app.render_unchecked();
    }));
    samples.push(scaling_measure(&mut app, reps, |app, _| {
        app.tui.request_urgent_render();
        app.render_unchecked();
    }));

    scaling_focus_transcript(&mut app);
    app.render_unchecked();
    samples.push(scaling_measure(&mut app, reps, |app, _| {
        app.type_char('g');
        app.type_char('g');
        app.render_unchecked();
        app.type_char('G');
        app.render_unchecked();
    }));
    app.type_char('g');
    app.type_char('g');
    app.render_unchecked();
    samples.push(scaling_measure(&mut app, reps, |app, _| {
        app.press_mod(KeyCode::Char('d'), KeyModifiers::CONTROL);
        app.render_unchecked();
    }));

    // A block of the kind the third slot holds, halfway through those that the UI
    // has now.
    let known = app.tui.transcript.history().blocks();
    let fold_id = known[known.len() / 8 * 4 + 2];
    samples.push(scaling_measure(&mut app, reps, |app, _| {
        let width = app.tui.transcript_width() as u16;
        app.tui.transcript.fold_node(
            &app.tui.lua,
            width,
            RenderNodeId::Block(fold_id),
            FoldAction::Toggle,
        );
        app.render_unchecked();
    }));
    samples.push(scaling_measure(&mut app, reps, |app, rep| {
        let width = if rep.is_multiple_of(2) { 120 } else { 100 };
        app.tui.handle_resize(width, 32);
        app.render_unchecked();
    }));
    app.type_char('/');
    app.type_text("scaling missing");
    app.render_unchecked();
    samples.push(scaling_measure(&mut app, reps, |app, rep| {
        if rep.is_multiple_of(2) {
            app.type_char('x');
        } else {
            app.press(KeyCode::Backspace);
        }
        app.render_unchecked();
    }));
    app.press(KeyCode::Esc);
    app.render_unchecked();

    app.type_char('G');
    app.render_unchecked();
    samples.push(scaling_measure(&mut app, reps, |app, rep| {
        app.session
            .push_block(scaling_bench_block(blocks + rep * 4 + 3));
        app.render_unchecked();
    }));

    // The inspector opens on the session tab; Tab leaves the timing tab as
    // the one F12 opens next.
    let key = KeyCode::F(12);
    for next_tab in [true, false] {
        samples.push(scaling_measure(&mut app, reps, |app, _| {
            app.press(key);
            app.render_unchecked();
            app.press(key);
            app.render_unchecked();
        }));
        app.press(key);
        assert!(
            app.render_to_frame().text().contains("─ inspector "),
            "{key:?} should open the inspector"
        );
        samples.push(scaling_measure(&mut app, reps, |app, _| {
            app.feed_one(SourceEvent::Tick(500));
            app.tick_timers();
            app.render_unchecked();
        }));
        if next_tab {
            app.press(KeyCode::Tab);
        }
        app.press(key);
        app.render_unchecked();
    }

    app.start_turn(9_001);
    let delta = "x".into();
    stream(
        &mut app,
        protocol::EngineEvent::Turn(TurnEvent::TextDelta { delta }),
    );
    app.render_unchecked();
    samples.push(scaling_measure(&mut app, reps, |app, rep| {
        let delta = format!(" streamed token {rep}");
        stream(
            app,
            protocol::EngineEvent::Turn(TurnEvent::TextDelta { delta }),
        );
        app.tui.request_urgent_render();
        app.render_unchecked();
    }));
    samples.push(scaling_measure(&mut app, reps, |app, _| {
        render_animation_frame(app);
    }));

    for (op, sample) in SCALING_OPS.iter().zip(&samples) {
        let case = format!("{fixture}-{op}");
        bench::record("scaling", &case, "elapsed", "ms", &sample.ms);
        let allocated = sample.alloc_bytes_per_op as f64;
        bench::record("scaling", &case, "allocated", "bytes", &[allocated]);
        let Some(perf) = &sample.perf else {
            continue;
        };
        for row in perf.durations.iter().take(16) {
            eprintln!(
                "TRANSCRIPT_SCALING_PERF saved={saved} blocks={blocks} op={op} metric={} count={} total_us={} max_us={}",
                row.label, row.count, row.total_us, row.max_us
            );
        }
    }
    samples
}

/// Sweeps transcript block count and reports how interactions that should not
/// depend on session size actually scale. The exponent column is the fitted
/// power between the smallest and largest session: ~0 is constant, ~1 linear.
#[test]
#[ignore = "run with cargo xtask bench transcript"]
fn transcript_scaling_benchmark_suite() {
    let counts = scaling_bench_block_counts();
    let saved = scaling_bench_saved();
    let reps = scaling_bench_reps();
    let results = counts
        .iter()
        .map(|blocks| run_scaling_sample(*blocks, saved, reps))
        .collect::<Vec<_>>();

    let first = *counts.first().expect("scaling block counts") as f64;
    let last = *counts.last().expect("scaling block counts") as f64;
    eprintln!();
    eprintln!(
        "TRANSCRIPT_SCALING_SUMMARY saved={saved} reps={reps} blocks={}",
        counts
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",")
    );
    eprintln!(
        "{:<20} {} {:>9}",
        "op",
        counts
            .iter()
            .map(|blocks| format!("{:>12}", format!("{blocks} ms")))
            .collect::<String>(),
        "exponent"
    );
    for (index, op) in SCALING_OPS.iter().enumerate() {
        let medians = results
            .iter()
            .map(|samples| Stats::from(&samples[index].ms).p50)
            .collect::<Vec<_>>();
        let exponent = if counts.len() > 1 && medians[0] > 0.0 {
            (medians[medians.len() - 1] / medians[0]).ln() / (last / first).ln()
        } else {
            0.0
        };
        eprintln!(
            "{op:<20} {} {exponent:>9.2}",
            medians
                .iter()
                .map(|ms| format!("{ms:>12.3}"))
                .collect::<String>()
        );
    }
}

/// A scaling block whose answers also carry inline code, quotes and a fenced
/// code block, so text objects and `%` have something to act on.
fn keys_bench_block(index: usize) -> smelt_transcript::transcript_model::Block {
    match index % 4 {
        3 => smelt_transcript::transcript_model::Block::Text {
            content: format!(
                "## Result {index}\n\nCall `keys_call({index}, b)` (see \"notes {index}\") then rerun it. The fix holds.\n\n```rust\nfn keys_bench_{index}(a: u32) -> u32 {{\n    (a + {index}) * 2\n}}\n```\n\n- checked output\n- updated module\n\nThe list [ {index} never closes.\n\n{}",
                "alpha beta gamma delta ".repeat(6)
            )
            .into(),
        },
        _ => scaling_bench_block(index),
    }
}

/// Feed `keys` to the app: characters as typed, `<C-x>` with Control, and
/// `<CR>` `<Esc>` `<Tab>` as their keys.
fn feed_keys(app: &mut TestApp, keys: &str) {
    let mut rest = keys;
    while let Some(c) = rest.chars().next() {
        if c == '<' {
            if let Some(end) = rest.find('>') {
                let name = &rest[1..end];
                rest = &rest[end + 1..];
                match name {
                    "CR" => app.press(KeyCode::Enter),
                    "Esc" => app.press(KeyCode::Esc),
                    "Tab" => app.press(KeyCode::Tab),
                    _ => {
                        let key = name
                            .strip_prefix("C-")
                            .and_then(|key| key.chars().next())
                            .unwrap_or_else(|| panic!("unknown key <{name}>"));
                        app.press_mod(KeyCode::Char(key), KeyModifiers::CONTROL);
                    }
                }
                continue;
            }
        }
        app.type_char(c);
        rest = &rest[c.len_utf8()..];
    }
}

/// Every transcript key, as `(name, setup, keys)`: `setup` puts the cursor in
/// place untimed, then `keys` and the frame they cause are timed.
const KEYS_BENCH_OPS: &[(&str, &str, &str)] = &[
    ("render", "50%", ""),
    ("j", "50%", "j"),
    ("k", "50%", "k"),
    ("100j", "50%", "100j"),
    ("gj", "50%", "gj"),
    ("l", "50%", "l"),
    ("w", "50%", "w"),
    ("b", "50%", "b"),
    ("e", "50%", "e"),
    ("ge", "50%", "ge"),
    ("W", "50%", "W"),
    ("B", "50%", "B"),
    ("100w", "50%", "100w"),
    ("$", "50%", "$"),
    ("^", "50%$", "^"),
    ("0", "50%$", "0"),
    ("gg", "50%", "gg"),
    ("G", "50%", "G"),
    ("50%", "gg", "50%"),
    ("}", "50%", "}"),
    ("{", "50%", "{"),
    ("20}", "50%", "20}"),
    (")", "50%", ")"),
    ("(", "50%", "("),
    ("%", "50%/keys_call<CR>f(", "%"),
    ("f(", "50%/keys_call<CR>0", "f("),
    (";", "50%/keys_call<CR>0f ", ";"),
    ("H", "50%", "H"),
    ("M", "50%", "M"),
    ("L", "50%", "L"),
    ("zz", "50%", "zz"),
    ("zt", "50%", "zt"),
    ("<C-d>", "50%", "<C-d>"),
    ("<C-u>", "50%", "<C-u>"),
    ("<C-f>", "50%", "<C-f>"),
    ("<C-b>", "50%", "<C-b>"),
    ("<C-e>", "50%", "<C-e>"),
    ("<C-y>", "50%", "<C-y>"),
    ("]]", "50%", "]]"),
    ("[[", "50%", "[["),
    ("]u", "50%", "]u"),
    ("[u", "50%", "[u"),
    ("]a", "50%", "]a"),
    ("]t", "50%", "]t"),
    ("10]u", "50%", "10]u"),
    ("<C-o>", "50%G", "<C-o>"),
    ("<Tab>", "50%G<C-o>", "<Tab>"),
    ("''", "50%G", "''"),
    ("*", "50%/keys_call<CR>", "*"),
    ("#", "50%/keys_call<CR>", "#"),
    ("n", "50%/keys_call<CR>", "n"),
    ("N", "50%/keys_call<CR>", "N"),
    ("/search", "50%", "/notes 1<CR>"),
    ("/common", "50%", "/keys_call<CR>"),
    ("yy", "50%", "yy"),
    ("yw", "50%", "yw"),
    ("y}", "50%", "y}"),
    ("yip", "50%", "yip"),
    ("yap", "50%", "yap"),
    ("yis", "50%/keys_call<CR>", "yis"),
    ("yiw", "50%", "yiw"),
    ("yi(", "50%/keys_call<CR>", "yi("),
    ("yi\"", "50%/notes<CR>", "yi\""),
    ("yi`", "50%/keys_call<CR>", "yi`"),
    ("yic", "50%/a + <CR>", "yic"),
    ("yac", "50%/a + <CR>", "yac"),
    ("vjy", "50%", "vjy"),
    ("Vjy", "50%", "Vjy"),
    ("vip", "50%", "vip"),
    ("gv", "50%vj<Esc>", "gv"),
    ("za", "50%", "za"),
    ("<CR>", "50%", "<CR>"),
    ("zM", "50%", "zM"),
    ("zR", "50%zM", "zR"),
    ("w@end", "G$", "w"),
    ("b@start", "gg0", "b"),
    ("ge@start", "gg0", "ge"),
    ("}@end", "G", "}"),
    ("{@start", "gg", "{"),
    (")@end", "G$", ")"),
    ("(@start", "gg0", "("),
    ("%@none", "50%/alpha<CR>", "%"),
    ("%@unmatched", "50%/never closes<CR>0", "%"),
    ("yi(@none", "50%/alpha<CR>", "yi("),
    ("yi[@unmatched", "50%/never closes<CR>", "yi["),
    ("]u@end", "G", "]u"),
    ("[u@start", "gg", "[u"),
];

/// Times every transcript key in sessions of growing size and reports which
/// ones scale with it. A key whose time grows with the session or passes a
/// frame budget is flagged.
#[test]
#[ignore = "run with cargo xtask bench transcript"]
fn transcript_keys_benchmark_suite() {
    const SLOW_MS: f64 = 4.0;
    let counts = scaling_bench_block_counts();
    let saved = scaling_bench_saved();
    let reps = scaling_bench_reps();
    // Comma-separated keys whose slowest timed run prints where its time went.
    let profiled = std::env::var("SMELT_TRANSCRIPT_KEYS_PERF").unwrap_or_default();
    let mut results: Vec<Vec<(f64, f64)>> = Vec::new();
    for &blocks in &counts {
        let mut app = scaling_bench_app(blocks, saved, keys_bench_block).app;
        scaling_focus_transcript(&mut app);
        app.render_unchecked();
        let mut per_op = Vec::with_capacity(KEYS_BENCH_OPS.len());
        for (name, setup, keys) in KEYS_BENCH_OPS {
            let mut times = Vec::with_capacity(reps);
            let profile = profiled.split(',').any(|key| key == *name);
            let mut slowest: Option<(f64, smelt_perf::perf::Snapshot)> = None;
            for rep in 0..reps + 2 {
                feed_keys(&mut app, "<Esc>zR");
                feed_keys(&mut app, setup);
                app.render_unchecked();
                if profile {
                    smelt_perf::perf::clear();
                    smelt_perf::perf::set_enabled(true);
                }
                let started_at = std::time::Instant::now();
                feed_keys(&mut app, keys);
                app.render_unchecked();
                let elapsed = elapsed_ms(started_at.elapsed());
                if profile {
                    let snapshot = smelt_perf::perf::snapshot();
                    smelt_perf::perf::set_enabled(false);
                    if rep >= 2 && slowest.as_ref().is_none_or(|(ms, _)| elapsed > *ms) {
                        slowest = Some((elapsed, snapshot));
                    }
                }
                if rep >= 2 {
                    times.push(elapsed);
                }
            }
            if let Some((_, snapshot)) = slowest {
                for row in snapshot.durations.iter().take(25) {
                    eprintln!(
                        "TRANSCRIPT_KEYS_PERF blocks={blocks} key={name} metric={} count={} total_us={} max_us={}",
                        row.label, row.count, row.total_us, row.max_us
                    );
                }
                for row in &snapshot.values {
                    eprintln!(
                        "TRANSCRIPT_KEYS_PERF blocks={blocks} key={name} value={} count={} last={}",
                        row.label, row.count, row.last
                    );
                }
            }
            let case = format!(
                "{blocks}-blocks{}-{name}",
                if saved { "" } else { "-unsaved" }
            );
            bench::record("keys", &case, "key_to_frame", "ms", &times);
            let stats = Stats::from(&times);
            per_op.push((stats.p50, stats.max));
        }
        results.push(per_op);
    }

    let first = *counts.first().expect("key bench block counts") as f64;
    let last = *counts.last().expect("key bench block counts") as f64;
    eprintln!();
    eprintln!("TRANSCRIPT_KEYS_SUMMARY saved={saved} reps={reps} slow_ms={SLOW_MS}");
    eprintln!(
        "{:<12} {} {:>10} {:>9}",
        "key",
        counts
            .iter()
            .map(|blocks| format!("{:>12}", format!("{blocks} ms")))
            .collect::<String>(),
        "max ms",
        "exponent"
    );
    for (index, (name, _, _)) in KEYS_BENCH_OPS.iter().enumerate() {
        let medians = results
            .iter()
            .map(|samples| samples[index].0)
            .collect::<Vec<_>>();
        let max = results
            .iter()
            .map(|samples| samples[index].1)
            .fold(0.0, f64::max);
        let exponent = if counts.len() > 1 && medians[0] > 0.0 {
            (medians[medians.len() - 1] / medians[0]).ln() / (last / first).ln()
        } else {
            0.0
        };
        let flag = if medians.iter().any(|ms| *ms > SLOW_MS) || exponent > 0.3 {
            "  SLOW"
        } else {
            ""
        };
        eprintln!(
            "{name:<12} {} {max:>10.3} {exponent:>9.2}{flag}",
            medians
                .iter()
                .map(|ms| format!("{ms:>12.3}"))
                .collect::<String>()
        );
    }
}
