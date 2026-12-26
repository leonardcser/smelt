//! Layout benchmarks for the transcript projection.
#![allow(clippy::all)]

use smelt_edit::*;
use smelt_transcript::content::transcript::Transcript;
use smelt_transcript::transcript_model::{Block, BlockHistory, ToolOutput, ToolState, ToolStatus};
use smelt_view::transcript_buf::*;

fn test_lua() -> smelt_core::lua::runtime::LuaRuntime {
    let lua = smelt_core::lua::runtime::LuaRuntime::new();
    let clock: std::sync::Arc<dyn protocol::clock::Clock> = std::sync::Arc::new(
        protocol::clock::VirtualClock::new(std::time::Instant::now(), std::time::SystemTime::now()),
    );
    lua.shared().set_clock(clock);
    lua
}

#[allow(clippy::too_many_arguments)]
fn project_with_lua(
    projection: &mut TranscriptProjection,
    lua: &smelt_core::lua::runtime::LuaRuntime,
    buf: &mut Buffer,
    history: &mut BlockHistory,
    width: u16,
    theme: &Theme,
    scroll_target: ScrollTarget,
    viewport_rows: u16,
) -> MaterializedRows {
    let plan = projection.plan_projection(lua, history, width, scroll_target, viewport_rows);
    projection.project_planned(lua, buf, history, theme, plan)
}

fn push_large_mixed_transcript_fixture(transcript: &mut Transcript, target_bytes: usize) -> usize {
    let mut approx_bytes = 0usize;
    let mut i = 0usize;
    while approx_bytes < target_bytes {
        let user = format!(
            "Investigate transcript layout batch {i}. {}",
            "preserve exact copy navigation scrollbar resize preview ".repeat(8)
        );
        approx_bytes += user.len();
        transcript.push(Block::User {
            text: user,
            image_labels: vec![],
            command: false,
            sent_at_ms: None,
        });

        let markdown = large_mixed_markdown_payload(i);
        approx_bytes += markdown.len();
        transcript.push(Block::Text {
            content: markdown.into(),
        });

        if i.is_multiple_of(5) {
            let reasoning = format!(
                "{}\n{}",
                "consider cached width-independent measurement ".repeat(20),
                "validate row-count and copy-source equivalence ".repeat(20)
            );
            approx_bytes += reasoning.len();
            transcript.push(Block::Thinking {
                title: None,
                summary_titles: Vec::new(),
                content: reasoning.into(),
                kind: protocol::ReasoningKind::Raw,
            });
        }

        if i.is_multiple_of(7) {
            let command = format!("python scripts/analyze_layout.py --batch {i}");
            let output = (0..24)
                .map(|j| {
                    format!(
                        "result {i}.{j}: {}",
                        "tool output wraps and truncates ".repeat(10)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            approx_bytes += command.len() + output.len();
            transcript.push(Block::Exec {
                command,
                output: output.into(),
            });
        }

        if i.is_multiple_of(11) {
            let call_id = format!("mixed-fixture-call-{i}");
            let output = (0..80)
                .map(|j| {
                    format!(
                        "tool line {i}.{j}: {}",
                        "visible materialization ".repeat(12)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            approx_bytes += output.len();
            transcript.push_tool_call(
                Block::ToolCall {
                    call_id: call_id.clone(),
                    name: "edit_file".into(),
                    summary: protocol::StyledLines::from_plain(format!("edit mixed_{i}.rs")),
                    args: std::collections::HashMap::new().into(),
                },
                ToolState {
                    status: ToolStatus::Ok,
                    elapsed: Some(std::time::Duration::from_millis(1_250)),
                    called_at_ms: None,
                    elapsed_active: false,
                    output: Some(Box::new(ToolOutput {
                        content: output.into(),
                        is_error: false,
                        metadata: None,
                        content_fields: Vec::new(),
                    })),
                    user_message: None,
                    preview_output: None,
                    in_background: false,
                    background_outcome: None,
                },
            );
        }

        i += 1;
    }
    approx_bytes
}

fn large_mixed_markdown_payload(i: usize) -> String {
    format!(
            "# Batch {i}\n\n{}\n\n| file | rows | notes |\n| --- | ---: | --- |\n| transcript_{i}.rs | {} | {} |\n| render_{i}.rs | {} | {} |\n\n```rust\nfn batch_{i}() {{\n    let rows = {};\n    println!(\"{{rows}}\");\n}}\n```\n\n- {}\n- {}",
            "markdown paragraphs with inline `code`, **bold spans**, links, and wrap pressure ".repeat(18),
            i * 3 + 1,
            "table cells wrap under preview width ".repeat(8),
            i * 3 + 2,
            "copy source must remain markdown exact ".repeat(8),
            i * 17,
            "resize should preserve visible block anchors ".repeat(10),
            "first render should not materialize irrelevant rows ".repeat(10),
        )
}

fn approx_history_bytes(history: &BlockHistory) -> usize {
    let mut bytes = 0usize;
    for id in history.blocks() {
        if let Some(block) = history.block(*id) {
            bytes += block.raw_text().map_or(0, |text| text.len());
            if let Block::ToolCall { .. } = block {
                if let Some(state) = history.tool_state(*id) {
                    bytes += state
                        .output
                        .as_ref()
                        .map_or(0, |output| output.content.len());
                }
            }
        }
    }
    bytes
}

fn push_markdown_heavy_transcript_fixture(
    transcript: &mut Transcript,
    target_bytes: usize,
) -> usize {
    let mut approx_bytes = 0usize;
    let mut i = 0usize;
    while approx_bytes < target_bytes {
        let content = format!(
                "# Markdown-heavy document {i}\n\n{}\n\n## Table\n\n| column | value | notes |\n| --- | ---: | --- |\n| alpha | {} | {} |\n| beta | {} | {} |\n\n## Code\n\n```rust\nfn markdown_heavy_{i}() -> usize {{\n    let mut total = 0;\n    for n in 0..{} {{ total += n; }}\n    total\n}}\n```\n\n{}\n\n{}",
                "Paragraph with links, `inline code`, emphasis, and wrap pressure. ".repeat(42),
                i * 11 + 1,
                "table cells intentionally contain enough content to wrap at narrow widths ".repeat(18),
                i * 11 + 2,
                "copy/search/source exactness must survive markdown measurement ".repeat(18),
                i % 127 + 32,
                "- bullet item with long content ".repeat(44),
                "> quoted reasoning line ".repeat(36),
            );
        approx_bytes += content.len();
        transcript.push(Block::Text {
            content: content.into(),
        });
        i += 1;
    }
    approx_bytes
}

fn push_tool_output_heavy_transcript_fixture(
    transcript: &mut Transcript,
    target_bytes: usize,
) -> usize {
    let mut approx_bytes = 0usize;
    let mut i = 0usize;
    while approx_bytes < target_bytes {
        let call_id = format!("tool-output-heavy-{i}");
        let command = format!("cargo test package_{i} -- --nocapture");
        let output = (0..160)
            .map(|j| {
                format!(
                    "tool output line {i}.{j}: {}",
                    "ansi-free terminal output wraps exactly and keeps tail caps honest ".repeat(8)
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        approx_bytes += command.len() + output.len();
        transcript.push_tool_call(
            Block::ToolCall {
                call_id: call_id.clone(),
                name: "bash".into(),
                summary: protocol::StyledLines::from_plain(command),
                args: std::collections::HashMap::new().into(),
            },
            ToolState {
                status: ToolStatus::Ok,
                elapsed: Some(std::time::Duration::from_millis(2_000 + i as u64)),
                called_at_ms: None,
                elapsed_active: false,
                output: Some(Box::new(ToolOutput {
                    content: output.into(),
                    is_error: false,
                    metadata: None,
                    content_fields: Vec::new(),
                })),
                user_message: None,
                preview_output: None,
                in_background: false,
                background_outcome: None,
            },
        );
        i += 1;
    }
    approx_bytes
}

fn push_many_tiny_blocks_transcript_fixture(
    transcript: &mut Transcript,
    target_bytes: usize,
) -> usize {
    let mut approx_bytes = 0usize;
    let mut i = 0usize;
    while approx_bytes < target_bytes {
        let text = format!("tiny block {i} alpha beta gamma");
        approx_bytes += text.len();
        let _ = match i % 6 {
            0 => transcript.push(Block::User {
                text,
                image_labels: vec![],
                command: false,
                sent_at_ms: None,
            }),
            1 => transcript.push(Block::Text {
                content: text.into(),
            }),
            2 => transcript.push(Block::CodeLine {
                content: format!("let tiny_{i} = {i};"),
                lang: "rust".into(),
            }),
            3 => transcript.push(Block::Thinking {
                title: None,
                summary_titles: Vec::new(),
                content: text.into(),
                kind: protocol::ReasoningKind::Raw,
            }),
            4 => transcript.push(Block::Compacted {
                summary: text,
                kept: Vec::new(),
            }),
            _ => transcript.push(Block::Delivery {
                text,
                event: protocol::DeliveryEvent::default(),
                body: None,
            }),
        };
        i += 1;
    }
    approx_bytes
}

fn push_few_huge_blocks_transcript_fixture(
    transcript: &mut Transcript,
    target_bytes: usize,
) -> usize {
    let mut approx_bytes = 0usize;
    let mut i = 0usize;
    while approx_bytes < target_bytes {
        let content = format!(
            "# Huge block {i}\n\n{}\n\n```text\n{}\n```\n\n{}",
            "large paragraph with wrapping pressure and markdown spans `code` **bold** "
                .repeat(900),
            "preformatted output still contributes exact rows without visible materialization\n"
                .repeat(420),
            "closing paragraph ".repeat(700),
        );
        approx_bytes += content.len();
        transcript.push(Block::Text {
            content: content.into(),
        });
        i += 1;
    }
    approx_bytes
}

#[derive(Clone, Copy)]
struct TranscriptBenchWorkload {
    name: &'static str,
    target_bytes: usize,
    build: fn(&mut Transcript, usize) -> usize,
}

#[derive(Clone, Copy, Debug)]
struct TranscriptBenchSample {
    input_bytes: usize,
    generated_bytes: usize,
    blocks: usize,
    total_rows: RowIndex,
    first_ms: f64,
    resize_ms: f64,
    theme_ms: f64,
    scroll12_ms: f64,
    visible_ms: f64,
    copy_ms: f64,
    append_ms: f64,
    no_cache_ms: f64,
    allocs: u64,
    bytes_allocated: u64,
    alloc_current_bytes: usize,
    alloc_peak_bytes: usize,
    visible_rows: usize,
    copied_rows: RowIndex,
    appended_rows: RowIndex,
    scroll_materialized_rows: u64,
    first_counters: TranscriptProjectionCounters,
    resize_counters: TranscriptProjectionCounters,
    theme_counters: TranscriptProjectionCounters,
    scroll_counters: TranscriptProjectionCounters,
    visible_counters: TranscriptProjectionCounters,
    copy_counters: TranscriptProjectionCounters,
    append_counters: TranscriptProjectionCounters,
    no_cache_counters: TranscriptProjectionCounters,
}

use smelt_test_support::bench::record_fields;

fn elapsed_ms(elapsed: std::time::Duration) -> f64 {
    elapsed.as_secs_f64() * 1_000.0
}

fn selectable_copy_range_from_rows(
    start_row: RowIndex,
    rows: &DisplayRows,
    total_rows: RowIndex,
) -> Option<DocRange> {
    rows.rows.iter().enumerate().find_map(|(offset, row)| {
        let selectable = row
            .selectable_ranges
            .iter()
            .find(|range| range.start < range.end)?;
        let row_idx = start_row.saturating_add(offset as RowIndex);
        Some(DocRange {
            start: smelt_edit::DocPosition {
                row: row_idx,
                byte_col: selectable.start,
            },
            end: smelt_edit::DocPosition {
                row: row_idx.saturating_add(79).min(total_rows.saturating_sub(1)),
                byte_col: usize::MAX,
            },
        })
    })
}

fn find_selectable_copy_range(
    projection: &mut TranscriptProjection,
    lua: &smelt_core::lua::runtime::LuaRuntime,
    history: &mut BlockHistory,
    width: u16,
    theme: &Theme,
    preferred_row: RowIndex,
    total_rows: RowIndex,
) -> Option<DocRange> {
    if total_rows == 0 {
        return None;
    }
    let chunk = 80;
    let start = preferred_row.min(total_rows.saturating_sub(1));
    for row in (start..total_rows).step_by(chunk as usize) {
        let rows = projection.display_rows_for_range(
            lua,
            history,
            width,
            theme,
            row..row.saturating_add(chunk).min(total_rows),
        );
        if let Some(range) = selectable_copy_range_from_rows(row, &rows, total_rows) {
            if !projection
                .copy_range(lua, history, width, theme, range, BlockMarkdown::default())
                .kill_ring
                .is_empty()
            {
                return Some(range);
            }
        }
    }
    let mut row = start;
    while row > 0 {
        row = row.saturating_sub(chunk).min(row);
        let rows = projection.display_rows_for_range(
            lua,
            history,
            width,
            theme,
            row..row.saturating_add(chunk).min(total_rows),
        );
        if let Some(range) = selectable_copy_range_from_rows(row, &rows, total_rows) {
            if !projection
                .copy_range(lua, history, width, theme, range, BlockMarkdown::default())
                .kill_ring
                .is_empty()
            {
                return Some(range);
            }
        }
    }
    None
}

fn print_layout_alloc_snapshot(workload: &str, snapshot: &smelt_perf::perf::Snapshot) {
    for row in snapshot
        .allocs
        .iter()
        .filter(|row| row.label.starts_with("transcript:"))
    {
        eprintln!(
                "TRANSCRIPT_LAYOUT_ALLOC workload={} metric={} count={} allocs_last={} allocs_total={} bytes_last={} bytes_total={} bytes_p95={} bytes_max={}",
                workload,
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

fn transcript_bench_runs() -> usize {
    std::env::var("SMELT_TRANSCRIPT_BENCH_RUNS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|runs| *runs > 0)
        .unwrap_or(3)
}

fn transcript_bench_workloads() -> Vec<TranscriptBenchWorkload> {
    use crate::benchmark_config::{named_list, LayoutKind, LAYOUT_WORKLOADS};
    let filter = std::env::var("SMELT_TRANSCRIPT_BENCH_WORKLOADS").ok();
    let names = filter.as_deref().map(|value| {
        named_list(value, LAYOUT_WORKLOADS.iter().map(|entry| entry.0))
            .expect("SMELT_TRANSCRIPT_BENCH_WORKLOADS")
    });
    LAYOUT_WORKLOADS
        .iter()
        .filter(|entry| names.as_ref().is_none_or(|names| names.contains(&entry.0)))
        .map(|&(name, target_bytes, kind)| TranscriptBenchWorkload {
            name,
            target_bytes,
            build: match kind {
                LayoutKind::Mixed => push_large_mixed_transcript_fixture,
                LayoutKind::Markdown => push_markdown_heavy_transcript_fixture,
                LayoutKind::ToolOutput => push_tool_output_heavy_transcript_fixture,
                LayoutKind::TinyBlocks => push_many_tiny_blocks_transcript_fixture,
                LayoutKind::HugeBlocks => push_few_huge_blocks_transcript_fixture,
            },
        })
        .collect()
}

fn assert_projection_bench_gates(
    counters: TranscriptProjectionCounters,
    label: &str,
    max_rows: usize,
) {
    assert!(
        counters.max_range_materialized_rows <= max_rows,
        "{label} materialized {} rows, expected <= {max_rows}",
        counters.max_range_materialized_rows,
    );
    assert!(
        counters.max_range_materialized_blocks <= max_rows,
        "{label} materialized {} blocks, expected <= {max_rows}",
        counters.max_range_materialized_blocks,
    );
}

fn run_transcript_bench_sample(workload: TranscriptBenchWorkload) -> TranscriptBenchSample {
    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    smelt_perf::alloc::set_enabled(true);

    let lua = test_lua();
    let mut transcript = Transcript::new();
    let generated_bytes = (workload.build)(&mut transcript, workload.target_bytes);
    let input_bytes = approx_history_bytes(&transcript.history);
    let blocks = transcript.history.blocks().len();
    let theme = Theme::default();

    let mut cold = TranscriptProjection::new();
    let mut cold_buf = Buffer::new(smelt_edit::BufId(77), Default::default());
    let alloc_start = smelt_perf::alloc::snapshot();
    let first_start = std::time::Instant::now();
    let first = project_with_lua(
        &mut cold,
        &lua,
        &mut cold_buf,
        &mut transcript.history,
        100,
        &theme,
        ScrollTarget::Tail,
        40,
    );
    let first_ms = elapsed_ms(first_start.elapsed());
    let first_alloc = smelt_perf::alloc::delta(alloc_start, smelt_perf::alloc::snapshot());
    let first_snapshot = smelt_perf::perf::snapshot();
    print_layout_alloc_snapshot(workload.name, &first_snapshot);
    let first_counters = cold.counters();

    cold.reset_counters();
    let resize_start = std::time::Instant::now();
    let resized = project_with_lua(
        &mut cold,
        &lua,
        &mut cold_buf,
        &mut transcript.history,
        72,
        &theme,
        ScrollTarget::ExactRow(first.clamped_scroll),
        40,
    );
    let resize_ms = elapsed_ms(resize_start.elapsed());
    let resize_counters = cold.counters();

    cold.invalidate_theme();
    cold.reset_counters();
    let theme_start = std::time::Instant::now();
    let themed = project_with_lua(
        &mut cold,
        &lua,
        &mut cold_buf,
        &mut transcript.history,
        72,
        &theme,
        ScrollTarget::ExactRow(resized.clamped_scroll),
        40,
    );
    let theme_ms = elapsed_ms(theme_start.elapsed());
    let theme_counters = cold.counters();

    cold.reset_counters();
    let scroll_start = std::time::Instant::now();
    let mut scroll_materialized_rows = 0u64;
    let max_scroll = resized.total_rows.saturating_sub(1);
    let step = (resized.total_rows / 12).max(1);
    for i in 0..12u64 {
        let row = i.saturating_mul(step).min(max_scroll);
        let rows = project_with_lua(
            &mut cold,
            &lua,
            &mut cold_buf,
            &mut transcript.history,
            72,
            &theme,
            ScrollTarget::ExactRow(row),
            40,
        );
        scroll_materialized_rows = scroll_materialized_rows.saturating_add(rows.materialized_rows);
    }
    let scroll12_ms = elapsed_ms(scroll_start.elapsed());
    let scroll_counters = cold.counters();

    cold.reset_counters();
    let visible_start = std::time::Instant::now();
    let mid = resized.total_rows / 2;
    let visible =
        cold.display_rows_for_range(&lua, &mut transcript.history, 72, &theme, mid..mid + 80);
    let visible_ms = elapsed_ms(visible_start.elapsed());
    let visible_counters = cold.counters();

    let mut copy_probe = TranscriptProjection::new();
    copy_probe.set_inline_options(cold.inline_options().clone());
    let copy_range = find_selectable_copy_range(
        &mut copy_probe,
        &lua,
        &mut transcript.history,
        72,
        &theme,
        mid,
        resized.total_rows,
    )
    .expect("benchmark transcript should contain selectable display text");
    copy_probe.reset_counters();
    let copy_start = std::time::Instant::now();
    let copied = copy_probe.copy_range(
        &lua,
        &mut transcript.history,
        72,
        &theme,
        copy_range,
        BlockMarkdown::default(),
    );
    let copy_ms = elapsed_ms(copy_start.elapsed());
    let copy_counters = copy_probe.counters();

    let mut no_cache = TranscriptProjection::new();
    let mut no_cache_buf = Buffer::new(smelt_edit::BufId(80), Default::default());
    let no_cache_start = std::time::Instant::now();
    let no_cache_projection = project_with_lua(
        &mut no_cache,
        &lua,
        &mut no_cache_buf,
        &mut transcript.history,
        100,
        &theme,
        ScrollTarget::Tail,
        40,
    );
    let no_cache_ms = elapsed_ms(no_cache_start.elapsed());
    let no_cache_counters = no_cache.counters();

    transcript.push(Block::Text {
        content: "live append benchmark tail\n".repeat(16).into(),
    });
    cold.reset_counters();
    let append_start = std::time::Instant::now();
    let appended = project_with_lua(
        &mut cold,
        &lua,
        &mut cold_buf,
        &mut transcript.history,
        72,
        &theme,
        ScrollTarget::Tail,
        40,
    );
    let append_ms = elapsed_ms(append_start.elapsed());
    let append_counters = cold.counters();
    let appended_rows = appended.total_rows.saturating_sub(resized.total_rows);

    assert!(generated_bytes >= workload.target_bytes);
    assert!(input_bytes > 0);
    assert!(first.total_rows > 0);
    assert!(resized.total_rows > 0);
    assert_eq!(themed.total_rows, resized.total_rows);
    assert!(
        !visible.rows.is_empty(),
        "visible range was empty at mid={mid} total_rows={} counters={visible_counters:?}",
        resized.total_rows
    );
    assert!(
        !copied.kill_ring.is_empty(),
        "copy range was empty at start={:?} end={:?} total_rows={} counters={copy_counters:?}",
        copy_range.start,
        copy_range.end,
        resized.total_rows
    );
    assert_eq!(no_cache_projection.total_rows, first.total_rows);
    assert!(
        appended.materialized_rows > 0,
        "live append repaint produced no materialized rows: {appended:?}"
    );
    assert!(first_counters.layout_cache > 0);
    assert!(first_counters.layout_cache <= blocks);
    assert!(resize_counters.layout_cache <= blocks);
    assert!(resize_counters.exact_height_measured_blocks <= blocks);
    assert!(theme_counters.layout_cache <= blocks);
    assert!(theme_counters.exact_height_measured_blocks <= blocks);
    assert!(scroll_counters.layout_cache <= blocks);
    assert!(scroll_counters.exact_height_measured_blocks <= blocks);
    assert!(visible_counters.layout_cache <= blocks);
    assert!(visible_counters.exact_height_measured_blocks <= blocks);
    assert!(copy_counters.layout_cache <= blocks);
    assert!(copy_counters.exact_height_measured_blocks <= blocks);
    assert!(append_counters.layout_cache <= blocks + 1);
    assert!(append_counters.exact_height_measured_blocks <= blocks + 1);
    assert_eq!(no_cache_counters.layout_cache, first_counters.layout_cache);
    for (counters, label) in [
        (first_counters, "first paint"),
        (resize_counters, "resize"),
        (theme_counters, "theme refresh"),
        (visible_counters, "visible range"),
        (append_counters, "live append"),
        (no_cache_counters, "no-cache first paint"),
        (scroll_counters, "scroll jump"),
    ] {
        assert_projection_bench_gates(counters, label, 80);
    }
    // Copy needs a neighboring row on each side to resolve partial groups.
    assert_projection_bench_gates(copy_counters, "copy range", 80 + 2);
    assert!(
        scroll_counters.range_materialized_rows <= 12 * 80,
        "scroll benchmark materialized {} rows over 12 jumps, expected <= 960",
        scroll_counters.range_materialized_rows,
    );

    smelt_perf::alloc::set_enabled(false);
    smelt_perf::perf::set_enabled(false);
    smelt_perf::perf::clear();

    TranscriptBenchSample {
        input_bytes,
        generated_bytes,
        blocks,
        total_rows: first.total_rows,
        first_ms,
        resize_ms,
        theme_ms,
        scroll12_ms,
        visible_ms,
        copy_ms,
        append_ms,
        no_cache_ms,
        allocs: first_alloc.allocs,
        bytes_allocated: first_alloc.bytes_allocated,
        alloc_current_bytes: first_alloc.current_bytes,
        alloc_peak_bytes: first_alloc.peak_bytes,
        visible_rows: visible.rows.len(),
        copied_rows: copy_range
            .end
            .row
            .saturating_sub(copy_range.start.row)
            .saturating_add(1),
        appended_rows,
        scroll_materialized_rows,
        first_counters,
        resize_counters,
        theme_counters,
        scroll_counters,
        visible_counters,
        copy_counters,
        append_counters,
        no_cache_counters,
    }
}

fn print_transcript_bench_summary(
    workload: TranscriptBenchWorkload,
    samples: &[TranscriptBenchSample],
) {
    let sample = samples[0];
    let case = workload.name;
    record_fields(
        "layout",
        case,
        "ms",
        samples,
        &[
            ("first", |s| s.first_ms),
            ("resize", |s| s.resize_ms),
            ("theme", |s| s.theme_ms),
            ("scroll12", |s| s.scroll12_ms),
            ("visible", |s| s.visible_ms),
            ("copy", |s| s.copy_ms),
            ("append", |s| s.append_ms),
            ("no_cache", |s| s.no_cache_ms),
        ],
    );
    record_fields(
        "layout",
        case,
        "count",
        samples,
        &[
            ("allocs", |s| s.allocs as f64),
            ("rows", |s| s.total_rows as f64),
            ("visible_rows", |s| s.visible_rows as f64),
            ("copied_rows", |s| s.copied_rows as f64),
            ("appended_rows", |s| s.appended_rows as f64),
            ("scroll_materialized_rows", |s| {
                s.scroll_materialized_rows as f64
            }),
        ],
    );
    record_fields(
        "layout",
        case,
        "bytes",
        samples,
        &[("allocated", |s| s.bytes_allocated as f64)],
    );
    eprintln!(
            "TRANSCRIPT_LAYOUT_BENCH_COUNTERS workload={} first={:?} resize={:?} theme={:?} scroll12={:?} visible={:?} copy={:?} append={:?} no_cache={:?}",
            workload.name,
            sample.first_counters,
            sample.resize_counters,
            sample.theme_counters,
            sample.scroll_counters,
            sample.visible_counters,
            sample.copy_counters,
            sample.append_counters,
            sample.no_cache_counters,
        );
}

pub(crate) fn run_layout_benchmark() {
    let runs = transcript_bench_runs();
    let workloads = transcript_bench_workloads();
    assert!(!workloads.is_empty(), "no benchmark workloads selected");
    eprintln!(
        "TRANSCRIPT_LAYOUT_BENCH runs={runs} workloads={}",
        workloads.len()
    );
    for workload in workloads {
        let _warmup = run_transcript_bench_sample(workload);
        let mut samples = Vec::with_capacity(runs);
        for run in 0..runs {
            let sample = run_transcript_bench_sample(workload);
            eprintln!(
                    "TRANSCRIPT_LAYOUT_BENCH_SAMPLE workload={} run={} input_bytes={} generated_bytes={} blocks={} rows={} first_ms={:.3} resize_ms={:.3} theme_ms={:.3} scroll12_ms={:.3} visible_ms={:.3} copy_ms={:.3} append_ms={:.3} no_cache_ms={:.3} allocs={} bytes_allocated={} alloc_current_bytes={} alloc_peak_bytes={}",
                    workload.name,
                    run + 1,
                    sample.input_bytes,
                    sample.generated_bytes,
                    sample.blocks,
                    sample.total_rows,
                    sample.first_ms,
                    sample.resize_ms,
                    sample.theme_ms,
                    sample.scroll12_ms,
                    sample.visible_ms,
                    sample.copy_ms,
                    sample.append_ms,
                    sample.no_cache_ms,
                    sample.allocs,
                    sample.bytes_allocated,
                    sample.alloc_current_bytes,
                    sample.alloc_peak_bytes,
                );
            samples.push(sample);
        }
        print_transcript_bench_summary(workload, &samples);
    }
}
