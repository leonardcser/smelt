use super::scroll_trace::{TranscriptProjectionTargetTrace, TranscriptScrollTraceRenderInput};
use super::viewport::{AppliedTranscriptViewport, TranscriptProjectionPlan};
use super::*;
use smelt_transcript::content::tool_draft::ToolDraft;
use smelt_transcript::content::transcript::Transcript;
use smelt_transcript::transcript_model::{Block, ToolOutput, ToolState, ToolStatus};
use std::time::Duration;

/// A document, and the viewport that shows it.
struct View {
    lua: crate::lua::LuaRuntime,
    theme: Theme,
    document: TranscriptDocument,
    buf: Buffer,
    width: u16,
    rows: u16,
    top: RowIndex,
}

impl View {
    fn new(document: impl Into<TranscriptDocument>, width: u16, rows: u16) -> Self {
        Self {
            lua: crate::lua::LuaRuntime::new(),
            theme: Theme::default(),
            document: document.into(),
            buf: Buffer::new(smelt_edit::BufId(400), Default::default()),
            width,
            rows,
            top: 0,
        }
    }

    fn plan(&mut self) -> TranscriptProjectionPlan {
        self.document
            .plan_viewport_projection(&self.lua, self.width, self.rows, self.top, false)
    }

    fn apply(&mut self, plan: TranscriptProjectionPlan) -> AppliedTranscriptViewport {
        let applied =
            self.document
                .project_applied_viewport(&self.lua, &mut self.buf, &self.theme, plan);
        assert!(applied.has_exact_backing(self.rows));
        self.top = applied.materialized_rows.clamped_scroll;
        applied
    }

    fn scroll(&mut self, intent: TranscriptScrollIntent) -> AppliedTranscriptViewport {
        self.document.set_pending_scroll_intent(intent);
        self.redraw()
    }

    fn redraw(&mut self) -> AppliedTranscriptViewport {
        let plan = self.plan();
        self.apply(plan)
    }

    /// The text on screen.
    fn lines(&mut self) -> Vec<String> {
        let end = self.top + RowIndex::from(self.rows);
        let shown = self
            .document
            .display_rows(&self.lua, self.width, &self.theme, self.top..end);
        shown.rows.into_iter().map(|row| row.text).collect()
    }

    fn row_of(&mut self, text: &str) -> RowIndex {
        let blocks = self
            .document
            .materialize_block_snapshots(&self.lua, self.width);
        let block = blocks.iter().find(|block| block.first_line == text);
        block.unwrap().first_row
    }
}

fn texts(contents: impl IntoIterator<Item = String>) -> BlockHistory {
    let mut source = Transcript::new();
    for content in contents {
        source.push(Block::Text {
            content: content.into(),
        });
    }
    source.history
}

fn numbered(count: usize) -> BlockHistory {
    texts((0..count).map(|index| format!("block {index}")))
}

/// Blocks from one row to many, so that estimated heights are off.
fn varied(count: usize) -> BlockHistory {
    texts((0..count).map(|index| {
        let repeats = [1, 4, 4, 12, 12, 12, 28, 28, 28][index % 9];
        format!("block {index} {}", "wrapped text ".repeat(repeats))
    }))
}

fn draft(summary: String) -> Block {
    let mut draft = ToolDraft::new(
        "plan-stream".into(),
        Some("plan-call".into()),
        "present_plan".into(),
    );
    draft.summary = protocol::StyledLines::from_plain(summary);
    draft.append("{}".into());
    Block::ToolDraft(draft)
}

#[test]
fn a_document_without_rows_projects_into_a_viewport_without_rows() {
    let mut view = View::new(BlockHistory::default(), 80, 0);
    for _ in 0..2 {
        let applied = view.scroll(TranscriptScrollIntent::Tail);
        assert_eq!(applied.materialized_rows.materialized_rows, 0);
    }
}

#[test]
fn a_block_that_shrinks_between_plan_and_projection_keeps_the_viewport_backed() {
    let lines = |count| {
        let lines: Vec<_> = (0..count).map(|index| format!("line {index}")).collect();
        lines.join("\n")
    };
    let mut view = View::new(texts([lines(40)]), 80, 36);
    let id = view.document.first_block().unwrap();
    let plan = view.plan();
    view.document.history_mut().rewrite(
        id,
        Block::Text {
            content: lines(21).into(),
        },
    );
    let applied = view.apply(plan);
    assert_eq!(applied.materialized_rows.total_rows, 21);
    assert_eq!(applied.materialized_rows.row_base, 0);
}

#[test]
fn a_scroll_trace_frame_says_what_was_asked_and_where_the_view_landed() {
    let mut view = View::new(numbered(30), 80, 10);
    view.document.set_scroll_trace_enabled(true);
    view.document
        .set_next_scroll_trace_input(TranscriptScrollTraceRenderInput {
            input_event_or_tick: "unit_wheel_tick".to_string(),
            scroll_intent: TranscriptScrollIntent::Tail,
            window_scroll_before: 12,
            window_scroll_after_input: 9,
        });
    let applied = view.scroll(TranscriptScrollIntent::Tail);

    let frames = view.document.take_scroll_trace_frames();
    let [frame] = &frames[..] else {
        panic!("expected one frame, got {frames:?}");
    };
    assert_eq!(frame.input_event_or_tick, "unit_wheel_tick");
    assert_eq!(frame.scroll_intent, TranscriptScrollIntent::Tail);
    assert_eq!(frame.window_scroll_before, 12);
    assert_eq!(frame.window_scroll_after_input, 9);
    assert_eq!(
        frame.projection_target,
        TranscriptProjectionTargetTrace::Tail
    );
    let rows = applied.materialized_rows;
    assert_eq!(frame.resolved_scroll_top, rows.clamped_scroll);
    assert_eq!(frame.materialized_range, rows.materialized_range());
    assert!(!frame.placeholder_rows_visible);
    assert_eq!(
        frame.viewport_anchor_after,
        Some(TranscriptViewportAnchor::Tail)
    );
    assert!(frame.first_visible_content_anchor.is_some());
    assert!(!frame.visible_block_ids.is_empty());
    assert_eq!(frame.render_or_projection_ms, None);
}

#[test]
fn a_scroll_in_an_unfinished_tool_draft_counts_from_the_row_shown() {
    let lines = |prefix: &str, count| -> Vec<_> {
        (0..count)
            .map(|index| format!("{prefix} {index}"))
            .collect()
    };
    let mut source = Transcript::new();
    let id = source
        .push(draft(lines("draft line", 30).join("\n")))
        .unwrap();
    let mut view = View::new(source.history, 80, 5);
    view.scroll(TranscriptScrollIntent::ApproximateRowSeek(10));
    assert_eq!(view.top, 10);

    let mut rewritten = lines("new draft prefix", 5);
    rewritten.extend(lines("draft line", 30));
    view.document
        .history_mut()
        .rewrite(id, draft(rewritten.join("\n")));
    view.scroll(TranscriptScrollIntent::UserDelta { rows: -3 });
    assert_eq!(view.top, 7);
}

#[test]
fn a_redraw_without_a_scroll_keeps_the_view() {
    let mut view = View::new(numbered(40), 80, 5);
    view.scroll(TranscriptScrollIntent::ApproximateRowSeek(8));
    assert_eq!(view.top, 8);
    let shown = view.lines();
    view.redraw();
    assert_eq!(view.top, 8);
    assert_eq!(view.lines(), shown);
}

#[test]
fn scrolls_between_two_frames_add_up() {
    let mut view = View::new(numbered(40), 80, 5);
    view.scroll(TranscriptScrollIntent::ApproximateRowSeek(20));
    let delta = |rows| TranscriptScrollIntent::UserDelta { rows };
    view.document.set_pending_scroll_intent(delta(-1));
    view.scroll(delta(-2));
    assert_eq!(view.top, 17);
}

#[test]
fn scrolling_moves_by_the_rows_asked_for_over_blocks_not_laid_out_yet() {
    let step = 3;
    for (start, rows) in [
        (TranscriptScrollIntent::Tail, -(step as isize)),
        (TranscriptScrollIntent::ApproximateRowSeek(0), step as isize),
    ] {
        let mut view = View::new(varied(400), 24, 12);
        view.scroll(start);
        for count in 0..600 {
            let before = view.lines();
            view.scroll(TranscriptScrollIntent::UserDelta { rows });
            let after = view.lines();
            assert_eq!(after.len(), before.len());
            let (kept, shown) = if rows < 0 {
                (&before[..before.len() - step], &after[step..])
            } else {
                (&before[step..], &after[..after.len() - step])
            };
            assert_eq!(shown, kept, "step {count} of {rows} rows, top {}", view.top);
        }
    }
}

#[test]
fn the_scrollbar_puts_its_thumb_where_it_was_dragged() {
    let mut view = View::new(numbered(240), 32, 12);
    let applied = view.scroll(TranscriptScrollIntent::Tail);
    let bar = smelt_edit::ScrollbarState::new(31, applied.materialized_rows.total_rows, view.rows)
        .expect("scrollbar");
    let last = bar.metrics(0).max_thumb_top;
    let mut previous = 0;
    for thumb_top in 0..=last {
        view.scroll(TranscriptScrollIntent::ScrollbarFraction {
            numerator: u64::from(thumb_top),
            denominator: u64::from(last),
        });
        let shown = bar.metrics(view.top).thumb_top;
        assert!(
            shown.abs_diff(thumb_top) <= 1 && shown >= previous,
            "thumb {thumb_top} shows at {shown}, after {previous}"
        );
        previous = shown;
    }
}

#[test]
fn a_revealed_block_gets_the_requested_screen_row() {
    let mut view = View::new(varied(200), 80, 6);
    let block_id = BlockId::new(100);
    view.scroll(TranscriptScrollIntent::RevealBlock {
        block_id,
        screen_padding_top: 2,
        cursor: None,
    });
    let (_, first_row, _) = view
        .document
        .visible_block_layout()
        .find(|(id, _, _)| *id == block_id)
        .expect("the block shows");
    assert_eq!(first_row - view.top, 2);
}

fn copy_without_earlier_entries() -> (
    TranscriptDocument,
    smelt_transcript::feed::Replica,
    protocol::feed::Update,
) {
    use protocol::feed::{EntryChange, Page, Update, Wanted};

    let mut latest = numbered(100).latest_entries(usize::MAX);
    let recent = latest.changes.split_off(60);
    let entries: Vec<_> = std::mem::replace(&mut latest.changes, recent)
        .into_iter()
        .filter_map(|change| match change {
            EntryChange::Insert { entry, .. } => Some(entry),
            _ => None,
        })
        .collect();
    let Some(EntryChange::Insert { after, entry }) = latest.changes.first_mut() else {
        panic!("expected an entry");
    };
    *after = None;
    let before = entry.id;
    let start = Update {
        reset: true,
        transcript: Some(latest),
        ..Update::default()
    };
    let page = Update {
        page: Some(Box::new(Page {
            wanted: Wanted::before(before),
            entries,
            first: Some(0),
            end: false,
            prompt: None,
        })),
        ..Update::default()
    };
    let mut document = TranscriptDocument::default();
    let mut replica = smelt_transcript::feed::Replica::default();
    replica
        .apply(document.history_mut(), &start, std::time::Instant::now())
        .unwrap();
    assert_eq!(replica.earlier(), 60);
    (document, replica, page)
}

#[test]
fn a_scrolled_view_stays_on_its_text_when_earlier_entries_arrive() {
    let (document, mut replica, page) = copy_without_earlier_entries();
    let mut view = View::new(document, 80, 10);
    view.scroll(TranscriptScrollIntent::ApproximateRowSeek(20));
    view.scroll(TranscriptScrollIntent::UserDelta { rows: 2 });
    let shown = view.lines();
    assert!(shown[0].contains("block 71"), "{shown:?}");
    let previous = |view: &View| {
        let block = view.document.previous_navigation_block(&["assistant"]);
        block.unwrap().first_line
    };
    let before = previous(&view);

    replica
        .apply(
            view.document.history_mut(),
            &page,
            std::time::Instant::now(),
        )
        .unwrap();
    assert_eq!(previous(&view), before);
    view.scroll(TranscriptScrollIntent::UserDelta { rows: -2 });
    assert!(view.lines()[0].contains("block 70"), "{:?}", view.lines());
}

#[test]
fn a_selection_stays_on_its_text_when_earlier_entries_arrive() {
    let (document, mut replica, page) = copy_without_earlier_entries();
    let mut view = View::new(document, 80, 10);
    let marks = |view: &mut View| {
        let (start, end) = (view.row_of("block 70"), view.row_of("block 75"));
        smelt_edit::DocMarks {
            last_visual: None,
            cursor: DocPosition {
                row: end,
                byte_col: 5,
            },
            selection_anchor: Some(DocPosition {
                row: start,
                byte_col: 2,
            }),
            press: None,
            unit_range: None,
            view_top: Some(start),
        }
    };
    let shown = marks(&mut view);
    let keep = |view: &mut View| view.document.keep_marks(&view.lua, view.width, shown, true);
    assert_eq!(keep(&mut view), shown);

    replica
        .apply(
            view.document.history_mut(),
            &page,
            std::time::Instant::now(),
        )
        .unwrap();
    let kept = keep(&mut view);
    let moved = marks(&mut view);
    assert_ne!(moved, shown);
    assert_eq!(kept, moved);
}

#[test]
fn a_link_out_of_view_is_found_by_laying_out_only_its_block() {
    let url = "https://example.test/exact-action";
    let mut view = View::new(
        texts((0..240).map(|index| {
            if index == 120 {
                format!("target [link]({url})")
            } else {
                format!("block {index}")
            }
        })),
        80,
        10,
    );
    let first_row = view.row_of(&format!("target [link]({url})"));
    let shown =
        view.document
            .display_rows(&view.lua, view.width, &view.theme, first_row..first_row + 2);
    let pos = (first_row..)
        .zip(&shown.rows)
        .find_map(|(row, shown)| {
            let action = shown.actions.first()?;
            Some(DocPosition {
                row,
                byte_col: smelt_edit::text::cell_to_byte(&shown.text, action.cell_start),
            })
        })
        .expect("a link");

    view.document.reset_projection_counters();
    let mut display =
        TranscriptDisplayDocument::new(&mut view.document, &view.lua, view.width, &view.theme);
    assert_eq!(
        display.action_at(pos),
        Some(smelt_core::buffer::SpanAction::OpenUrl(url.to_string()))
    );
    let counters = view.document.projection_counters();
    assert_eq!(counters.full_row_builds, 0);
    assert_eq!(counters.max_range_materialized_blocks, 1);
}

#[test]
fn a_position_in_a_group_follows_its_first_block_into_another_group() {
    let lua = LuaRuntime::new();
    let width = 80;
    let mut source = Transcript::new();
    for (index, name) in ["read_file", "grep"].into_iter().enumerate() {
        source.push_tool_call(
            Block::ToolCall {
                call_id: format!("group-call-{index}"),
                name: name.into(),
                summary: format!("{name} complete").into(),
                args: HashMap::new().into(),
            },
            ToolState {
                status: ToolStatus::Ok,
                elapsed: Some(Duration::from_millis(1)),
                called_at_ms: None,
                elapsed_active: false,
                output: Some(Box::new(ToolOutput {
                    content: format!("{name} output").into(),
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
    let mut document = TranscriptDocument::from(source.history);
    let original = document
        .node_at_row(&lua, width, 0)
        .expect("built-in explore group");
    assert!(matches!(
        original.id,
        smelt_view::transcript_scene::RenderNodeId::Group(_)
    ));
    let position = DocPosition {
        row: original.first_row + original.rows - 1,
        byte_col: 0,
    };
    let mark = document.mark_position(&lua, width, position);
    let match_row = document
        .node_row_at_row(&lua, width, position.row)
        .expect("a node at the last row");

    lua.lua
        .load(
            r#"
            smelt.transcript.groups.register({
              name = "replacement_explore",
              priority = 1000,
              min = 2,
              default_view = "collapsed",
              selector = {
                kind = "tool",
                names = { "read_file", "grep" },
                terminal = true,
              },
            })
            smelt.extend("transcript.root", "test.replacement_explore", function(next, node, ctx)
              if node.kind ~= "group" or node.name ~= "replacement_explore" then
                return next(node, ctx)
              end
              return smelt.layout.vbox({
                smelt.layout.text("replacement"),
                smelt.layout.text("details"),
              })
            end)
            "#,
        )
        .exec()
        .expect("register replacement transcript group");

    let resolved = document.position_of_mark(&lua, width, mark);
    let replacement = document
        .node_at_row(&lua, width, resolved.row)
        .expect("replacement group at resolved cursor");
    assert!(matches!(
        replacement.id,
        smelt_view::transcript_scene::RenderNodeId::Group(_)
    ));
    assert_ne!(replacement.id, original.id);
    assert!(resolved.row >= replacement.first_row);
    assert!(resolved.row < replacement.first_row + replacement.rows);

    let resolved_match = document
        .row_for_node_row(&lua, width, match_row)
        .expect("the row follows the replacement group");
    let shown = document
        .node_at_row(&lua, width, resolved_match)
        .expect("replacement group at the followed row");
    assert_eq!(shown.id, replacement.id);
}
