use super::*;
use protocol::TurnEvent;

#[test]
fn response_draft_rejection_removes_only_attempt_output() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolStarted {
            invocation_id: protocol::InvocationId::new(99),
            call_id: "background".into(),
            tool_name: "background_probe".into(),
            args: Default::default(),
            called_at_ms: 0,
        },
    )));
    let before = app
        .conversation_probe()
        .transcript()
        .history()
        .window()
        .len();
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ReasoningPartDelta {
            id: "raw:0".into(),
            kind: protocol::ReasoningKind::Raw,
            delta: "rejected thought".into(),
            title: None,
        },
    )));
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::TextDelta {
            delta: "rejected answer".into(),
        },
    )));
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolCallDraftStarted {
            stream_id: "draft".into(),
            call_id: Some("bad-call".into()),
            tool_name: Some("read_file".into()),
            native: false,
        },
    )));
    // Background factual output must survive rejection of a model response.
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolOutput {
            invocation_id: protocol::InvocationId::new(99),
            call_id: "background".into(),
            line: "background output".into(),
        },
    )));
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ResponseDraftRejected,
    )));
    assert_eq!(
        app.conversation_probe()
            .transcript()
            .history()
            .window()
            .len(),
        before
    );
    let frame = app.render_to_frame().text();
    assert!(!frame.contains("rejected thought"));
    assert!(!frame.contains("rejected answer"));
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::TextDelta {
            delta: "valid answer".into(),
        },
    )));
    app.render_to_frame();
    app.feed_one(SourceEvent::Tick(
        crate::app::test_harness::STREAM_REVEAL_LIMIT.as_millis() as u64,
    ));
    assert!(app.render_to_frame().text().contains("valid answer"));
    app.assert_invariants();
}

#[test]
fn rewritten_response_replaces_visible_draft_with_structured_reasoning() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::TextDelta {
            delta: "discarded provider answer".into(),
        },
    )));
    app.render_to_frame();
    app.feed_one(SourceEvent::Tick(
        crate::app::test_harness::STREAM_REVEAL_LIMIT.as_millis() as u64,
    ));
    assert!(app
        .render_to_frame()
        .text()
        .contains("discarded provider answer"));
    for event in [
        EngineEvent::Turn(TurnEvent::ResponseDraftRejected),
        EngineEvent::Turn(TurnEvent::Reasoning {
            kind: protocol::ReasoningKind::Summary,
            title: Some("Safety".into()),
            content: "Checked before acting.".into(),
        }),
        EngineEvent::Turn(TurnEvent::Text {
            content: "accepted hook answer".into(),
        }),
        EngineEvent::Turn(TurnEvent::ResponseDraftAccepted),
    ] {
        app.feed_one(SourceEvent::engine(event));
    }
    let frame = app.render_to_frame().text();
    assert!(!frame.contains("discarded provider answer"));
    assert!(frame.contains("accepted hook answer"));
    assert!(frame.contains("Safety"));
    app.assert_invariants();
}

#[test]
fn response_draft_acceptance_separates_attempts() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    for event in [
        EngineEvent::Turn(TurnEvent::TextDelta {
            delta: "accepted answer".into(),
        }),
        EngineEvent::Turn(TurnEvent::ResponseDraftAccepted),
        EngineEvent::Turn(TurnEvent::TextDelta {
            delta: "rejected answer".into(),
        }),
        EngineEvent::Turn(TurnEvent::ResponseDraftRejected),
    ] {
        app.feed_one(SourceEvent::engine(event));
    }
    let frame = app.render_to_frame().text();
    assert!(frame.contains("accepted answer"));
    assert!(!frame.contains("rejected answer"));
    app.assert_invariants();
}

#[test]
fn renderer_extensions_wrap_streamed_answers_once_they_finish() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
        smelt.extend("transcript.root", "test.answer_marker", function(next, block, ctx)
          if block.kind == "assistant" then
            return smelt.layout.vbox({ smelt.layout.text("answer-marker"), next(block, ctx) })
          end
          return next(block, ctx)
        end)
        "#,
    ));
    app.start_turn(1);
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::TextDelta {
            delta: "streamed ".into(),
        },
    )));
    app.render_silent();
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::TextDelta {
            delta: "answer".into(),
        },
    )));
    app.render_silent();
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id: 1,
            history: None,
            meta: Some(protocol::TurnMeta {
                elapsed_ms: 1,
                avg_tps: None,
                display_tps: None,
                interrupted: false,
            }),
        },
    )));
    let frame = app.render_to_frame().text();
    assert!(frame.contains("answer-marker"), "{frame}");
    assert!(frame.contains("streamed answer"), "{frame}");
    app.assert_invariants();
}

#[test]
fn response_draft_rejection_preserves_cancelled_previous_turn() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::TextDelta {
            delta: "retained partial answer".into(),
        },
    )));
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id: 1,
            history: None,
            meta: Some(protocol::TurnMeta {
                elapsed_ms: 1,
                avg_tps: None,
                display_tps: None,
                interrupted: true,
            }),
        },
    )));
    assert!(app
        .render_to_frame()
        .text()
        .contains("retained partial answer"));
    app.start_turn(2);
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::TextDelta {
            delta: "rejected next answer".into(),
        },
    )));
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ResponseDraftRejected,
    )));
    let frame = app.render_to_frame().text();
    assert!(frame.contains("retained partial answer"));
    assert!(!frame.contains("rejected next answer"));
    app.assert_invariants();
}

#[test]
fn response_draft_acceptance_separates_reasoning_summaries() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    let summary = |title: &str| {
        EngineEvent::Turn(TurnEvent::ReasoningPartFinished {
            id: title.into(),
            kind: protocol::ReasoningKind::Summary,
            title: Some(title.into()),
            content: title.into(),
        })
    };
    for event in [
        summary("accepted summary"),
        EngineEvent::Turn(TurnEvent::ResponseDraftAccepted),
        summary("rejected summary"),
        EngineEvent::Turn(TurnEvent::ResponseDraftRejected),
    ] {
        app.feed_one(SourceEvent::engine(event));
    }
    let frame = app.render_to_frame().text();
    assert!(frame.contains("accepted summary"));
    assert!(!frame.contains("rejected summary"));
    app.assert_invariants();
}

#[test]
fn response_draft_acceptance_separates_batched_output() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    for (label, boundary) in [
        (
            "accepted",
            EngineEvent::Turn(TurnEvent::ResponseDraftAccepted),
        ),
        (
            "rejected",
            EngineEvent::Turn(TurnEvent::ResponseDraftRejected),
        ),
    ] {
        app.feed_one(SourceEvent::engine(EngineEvent::Turn(
            TurnEvent::Reasoning {
                kind: protocol::ReasoningKind::Summary,
                title: Some(format!("{label} summary")),
                content: format!("{label} summary"),
            },
        )));
        app.feed_one(SourceEvent::engine(EngineEvent::Turn(TurnEvent::Text {
            content: format!("{label} answer"),
        })));
        app.feed_one(SourceEvent::engine(boundary));
    }
    let frame = app.render_to_frame().text();
    assert!(frame.contains("accepted summary"));
    assert!(frame.contains("accepted answer"));
    assert!(!frame.contains("rejected summary"));
    assert!(!frame.contains("rejected answer"));
    app.assert_invariants();
}

#[test]
fn response_draft_rejection_survives_unrelated_tool_start() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::TextDelta {
            delta: "rejected answer".into(),
        },
    )));
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolStarted {
            invocation_id: protocol::InvocationId::new(99),
            call_id: "background".into(),
            tool_name: "background_probe".into(),
            args: Default::default(),
            called_at_ms: 0,
        },
    )));
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolOutput {
            invocation_id: protocol::InvocationId::new(99),
            call_id: "background".into(),
            line: "factual output".into(),
        },
    )));
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ResponseDraftRejected,
    )));
    let frame = app.render_to_frame().text();
    assert!(!frame.contains("rejected answer"));
    assert!(frame.contains("background_probe"));
    app.assert_invariants();
}

#[test]
fn auxiliary_draft_callbacks_respect_a_dead_guard() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
        __ask_guard = smelt.guard():latest("ask")
        __ask_callbacks = 0
        local function count() __ask_callbacks = __ask_callbacks + 1 end
        smelt.spawn(function()
            local _, err = smelt.engine.ask({ system = "test", question = "test", guard = __ask_guard,
                on_delta = count, on_draft_rejected = count })
            __ask_error = err.kind
        end)
    "#
    ));
    app.drive_lua_tasks();
    let id = app.pending_ask_id().expect("guarded ask callbacks");
    app.feed_one(SourceEvent::engine(EngineEvent::EngineAskDraftRejected {
        id,
    }));
    assert!(app.run_lua(
        "assert(__ask_callbacks == 1); smelt.guard():latest('ask'); assert(not __ask_guard:alive())"
    ));
    for event in [
        EngineEvent::EngineAskDelta {
            id,
            delta: "stale".into(),
        },
        EngineEvent::EngineAskDraftRejected { id },
        EngineEvent::EngineAskResponse {
            id,
            message: None,
            error: None,
        },
    ] {
        app.feed_one(SourceEvent::engine(event));
    }
    app.drive_lua_tasks();
    assert!(app.run_lua("assert(__ask_callbacks == 1 and __ask_error == 'cancelled')"));
    assert!(app.pending_ask_id().is_none());
    app.assert_invariants();
}

#[test]
fn starting_a_new_turn_keeps_long_tool_names_materialized_at_tail() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolStarted {
            invocation_id: protocol::InvocationId::new(1),
            call_id: "call-1".into(),
            tool_name: format!("\0\0%\0\0\0c{}", "\u{1c}".repeat(68)),
            args: std::collections::HashMap::new(),
            called_at_ms: 1,
        },
    )));
    app.render_to_frame();

    app.start_turn(255);

    app.render_to_frame();
    app.assert_invariants();
}

#[test]
fn fresh_session_render_does_not_probe_uncreated_transcript_store() {
    let mut app = TestApp::builder().build();
    let session_dir = app.tui.conversation.open().artifact_dir();
    assert!(
        !session_dir.exists(),
        "fresh session should not be persisted before its first message"
    );

    for _ in 0..3 {
        app.render_silent();
    }

    let transcript = app.tui.conversation.transcript();
    assert_eq!(
        transcript.projection_count_for_harness(),
        1,
        "unchanged frames must reuse the retained transcript projection"
    );
    assert_eq!(
        transcript.store_open_attempt_count_for_harness(),
        0,
        "rendering a fresh session must not probe a transcript store that cannot exist yet"
    );
}

#[test]
fn streaming_search_tool_summaries_keep_patterns_while_absolute_paths_collapse() {
    for (tool_name, pattern) in [
        (
            "grep",
            "FunctionTarget::Private.*true|Private,.*true|private_live_only_fn",
        ),
        ("glob", "crates/**/*.rs"),
    ] {
        let mut app = TestApp::builder().build();
        assert!(app.run_lua(&format!("require('smelt.plugins.{tool_name}')")));
        app.set_terminal_size(120, 12);
        app.start_turn(1);
        let stream_id = format!("{tool_name}-stream");
        let call_id = format!("{tool_name}-call");

        app.feed_one(SourceEvent::engine(EngineEvent::Turn(
            TurnEvent::ToolCallDraftStarted {
                stream_id: stream_id.clone(),
                call_id: Some(call_id.clone()),
                tool_name: Some(tool_name.into()),
                native: false,
            },
        )));
        app.feed_one(SourceEvent::engine(EngineEvent::Turn(
            TurnEvent::ToolCallDraftDelta {
                stream_id: stream_id.clone(),
                call_id: Some(call_id.clone()),
                tool_name: Some(tool_name.into()),
                delta: format!(r#"{{"pattern":{}"#, serde_json::to_string(pattern).unwrap()),
            },
        )));
        app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
        let pattern_frame = app.render_to_frame().text();
        let expected_pattern = format!("* {tool_name} {pattern}");
        assert!(
            pattern_frame.contains(&expected_pattern),
            "pattern frame regressed for {tool_name}: {pattern_frame}"
        );

        let cwd = app.cwd_str().to_string();
        let serialized_cwd = serde_json::to_string(&cwd).unwrap();
        let partial_cwd = serialized_cwd
            .strip_suffix('"')
            .expect("serialized path ends with a quote");
        app.feed_one(SourceEvent::engine(EngineEvent::Turn(
            TurnEvent::ToolCallDraftDelta {
                stream_id: stream_id.clone(),
                call_id: Some(call_id.clone()),
                tool_name: Some(tool_name.into()),
                delta: format!(r#","path":{}"#, partial_cwd),
            },
        )));
        app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
        let hidden_path_frame = app.render_to_frame().text();
        assert!(
            hidden_path_frame.contains(&expected_pattern),
            "absolute workspace prefix blanked {tool_name}'s stable pattern: {hidden_path_frame}"
        );
        assert!(
            !hidden_path_frame.contains(&format!("{pattern} in ")),
            "hidden path left a dangling separator for {tool_name}: {hidden_path_frame}"
        );

        app.feed_one(SourceEvent::engine(EngineEvent::Turn(
            TurnEvent::ToolCallDraftDelta {
                stream_id,
                call_id: Some(call_id),
                tool_name: Some(tool_name.into()),
                delta: "/crates/core/src/content".into(),
            },
        )));
        app.feed_one(SourceEvent::Tick(
            crate::app::test_harness::STREAM_REVEAL_LIMIT.as_millis() as u64,
        ));
        let relative_path_frame = app.render_to_frame().text();
        assert!(
            relative_path_frame.contains(&format!(
                "* {tool_name} {pattern} in crates/core/src/content"
            )),
            "workspace-relative path did not replace the fallback for {tool_name}: {relative_path_frame}"
        );
    }
}

#[test]
fn assistant_inline_math_keeps_operators_and_fraction_structure() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 18);
    assert!(app.run_lua("smelt.settings.math_rendering = 'unicode'"));
    app.start_turn(42);
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(TurnEvent::Text {
        content: r"The product is \(a*b*c\) and the ratio is $\frac{a}{b}$.".into(),
    })));
    let text = app.render_to_frame().text();
    assert!(text.contains("a · b · c"), "{text}");
    assert!(text.contains("(a)/(b)"), "{text}");
}

#[test]
fn empty_engine_output_is_a_transcript_noop() {
    let mut app = TestApp::builder().build();
    app.start_turn(42);
    let before = app.transcript_block_count();

    for event in [
        EngineEvent::Turn(TurnEvent::Text {
            content: String::new(),
        }),
        EngineEvent::Turn(TurnEvent::Text {
            content: "  \n\t".into(),
        }),
        EngineEvent::Turn(TurnEvent::Reasoning {
            kind: protocol::ReasoningKind::Raw,
            title: None,
            content: "  \n\t".into(),
        }),
        EngineEvent::Turn(TurnEvent::ReasoningPartFinished {
            id: "summary".into(),
            kind: protocol::ReasoningKind::Summary,
            title: Some("  ".into()),
            content: "\n\t".into(),
        }),
    ] {
        app.feed_one(SourceEvent::engine(event));
    }

    assert_eq!(app.transcript_block_count(), before);
    assert!(app.agent_running());
}

#[test]
fn fast_streaming_keeps_thinking_before_answer() {
    for paint_after_event in [false, true] {
        let mut app = TestApp::builder().build();
        app.set_terminal_size(120, 24);
        app.start_turn(42);
        app.render_to_frame();

        let thinking = "The user is asking for a longer story. Let me write a longer, more developed version of that lighthouse story.";
        for event in [
            EngineEvent::Turn(TurnEvent::ReasoningPartStarted {
                id: "raw:0".into(),
                kind: protocol::ReasoningKind::Raw,
            }),
            EngineEvent::Turn(TurnEvent::ReasoningPartDelta {
                id: "raw:0".into(),
                kind: protocol::ReasoningKind::Raw,
                title: None,
                delta: thinking.strip_suffix(" lighthouse story.").unwrap().into(),
            }),
            EngineEvent::Turn(TurnEvent::ReasoningPartDelta {
                id: "raw:0".into(),
                kind: protocol::ReasoningKind::Raw,
                title: None,
                delta: " lighthouse story.".into(),
            }),
            EngineEvent::Turn(TurnEvent::TextDelta {
                delta: "The".into(),
            }),
            EngineEvent::Turn(TurnEvent::TextDelta {
                delta: " lighthouse stood on the cliff.".into(),
            }),
            EngineEvent::Turn(TurnEvent::ReasoningPartFinished {
                id: "raw:0".into(),
                kind: protocol::ReasoningKind::Raw,
                title: None,
                content: thinking.into(),
            }),
        ] {
            app.inject_engine(event).unwrap();
        }
        let mut frames = Vec::new();
        while let Ok(output) = app.try_receive_engine_output() {
            app.tui
                .dispatch_engine_output_in_render_loop_to(output, &mut std::io::sink());
            frames.push(app.presented_frame().text());
            if paint_after_event {
                frames.push(app.render_to_frame().text());
            }
        }
        assert!(
            frames
                .iter()
                .any(|frame| frame.lines().any(|line| line.trim() == "T")),
            "no frame painted the first answer character while draining the stream"
        );
        frames.push(app.render_to_frame().text());
        assert!(
            !frames
                .last()
                .unwrap()
                .contains("The lighthouse stood on the cliff."),
            "late reasoning completion flushed the answer animation"
        );
        app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
        frames.push(app.render_to_frame().text());
        assert!(frames
            .last()
            .unwrap()
            .contains("The lighthouse stood on the cliff."));
        for frame in frames {
            let Some(answer_row) = frame.lines().position(|line| {
                let text = line.trim().trim_start_matches('│').trim_start();
                text.starts_with("The lighthouse")
                    || (!line.contains('│') && matches!(text, "T" | "The"))
            }) else {
                continue;
            };
            let thinking_row = frame
                .lines()
                .position(|line| line.contains(thinking))
                .expect(&frame);
            assert!(thinking_row < answer_row, "stream reordered: {frame}");
            assert!(
                frame.lines().nth(thinking_row).unwrap().contains("│ "),
                "thinking gutter missing: {frame}"
            );
            assert!(
                !frame.lines().nth(answer_row).unwrap().contains('│'),
                "answer has thinking gutter: {frame}"
            );
        }
    }
}

#[test]
fn main_transcript_paints_a_selected_delta_before_a_coalesced_turn_completion() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(70, 22);
    app.start_turn(42);
    app.render_to_frame();

    app.inject_engine(EngineEvent::Turn(TurnEvent::TextDelta {
        delta: "coalesced live transcript marker".into(),
    }))
    .expect("queue transcript delta");
    app.inject_engine(EngineEvent::Turn(TurnEvent::TurnComplete {
        turn_id: 42,
        history: None,
        meta: None,
    }))
    .expect("queue turn completion");

    let selected_delta = app
        .try_receive_engine_output()
        .expect("select loop should receive the first delta");
    app.tui
        .dispatch_engine_output_in_render_loop_to(selected_delta, &mut std::io::sink());
    app.tui
        .drain_ready_engine_outputs_for_frame_to(&mut std::io::sink());

    // The frame painted before the turn completed.
    let streamed_frame = app.presented_frame().text();
    assert!(
        streamed_frame.lines().any(|line| line.trim() == "c"),
        "no frame painted the selected delta: {streamed_frame}"
    );

    assert!(app
        .render_to_frame()
        .text()
        .contains("coalesced live transcript marker"));
    assert!(!app.agent_running(), "turn completion was not dispatched");
}

#[test]
fn main_transcript_streams_before_a_busy_engine_queue_completes_the_turn() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(70, 22);
    app.start_turn(42);
    app.render_to_frame();

    let queued_deltas = crate::app::READY_QUEUE_DRAIN_MAX_ITEMS_PER_FRAME * 2;
    for index in 0..queued_deltas {
        app.inject_engine(EngineEvent::Turn(TurnEvent::TextDelta {
            delta: format!("live transcript marker {index}\n"),
        }))
        .expect("queue transcript delta");
    }
    app.inject_engine(EngineEvent::Turn(TurnEvent::TurnComplete {
        turn_id: 42,
        history: None,
        meta: None,
    }))
    .expect("queue turn completion");

    app.tui
        .drain_ready_engine_outputs_for_frame_to(&mut std::io::sink());
    app.render_to_frame();
    app.feed_one(SourceEvent::Tick(16));
    let frame = app.render_to_frame().text();
    assert!(frame.contains("live transcript marker"), "frame: {frame}");
    assert!(
        app.agent_running(),
        "turn completed before a streaming frame"
    );
    assert!(
        app.streaming_state().text,
        "streaming text was flushed early"
    );

    for _ in 0..=queued_deltas {
        if !app.agent_running() {
            break;
        }
        app.tui
            .drain_ready_engine_outputs_for_frame_to(&mut std::io::sink());
    }
    assert!(!app.agent_running(), "turn completion was not drained");
    assert!(
        !app.streaming_state().text,
        "streaming text was not finalized"
    );
}

#[test]
fn tool_output_paints_before_a_coalesced_tool_completion() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(70, 22);
    app.start_turn(42);
    app.render_to_frame();

    let invocation_id = protocol::InvocationId::new(1);
    let call_id = "streaming-tool".to_string();
    app.inject_engine(EngineEvent::Turn(TurnEvent::ToolStarted {
        invocation_id,
        call_id: call_id.clone(),
        tool_name: "bash".into(),
        args: std::collections::HashMap::from([("command".into(), serde_json::json!("sleep 1"))]),
        called_at_ms: 0,
    }))
    .expect("queue tool start");
    app.inject_engine(EngineEvent::Turn(TurnEvent::ToolOutput {
        invocation_id,
        call_id: call_id.clone(),
        line: "coalesced live tool marker".into(),
    }))
    .expect("queue tool output");
    app.inject_engine(EngineEvent::Turn(TurnEvent::ToolFinished {
        tool_name: "bash".into(),
        invocation_id,
        call_id,
        result: protocol::ToolOutcome::new("done".into(), false, None),
        elapsed_ms: Some(10),
    }))
    .expect("queue tool completion");

    let selected_start = app
        .try_receive_engine_output()
        .expect("select loop should receive the tool start");
    app.tui
        .dispatch_engine_output_in_render_loop_to(selected_start, &mut std::io::sink());
    app.tui
        .drain_ready_engine_outputs_for_frame_to(&mut std::io::sink());

    // The frame painted before the tool completed.
    let streamed_frame = app.presented_frame().text();
    assert!(
        streamed_frame.contains("coalesced live tool marker"),
        "no frame painted the tool output: {streamed_frame}"
    );
}

#[test]
fn provider_tool_completion_reuses_streamed_content_identity() {
    let mut app = TestApp::builder().build();
    app.start_turn(42);
    let invocation_id = protocol::InvocationId::new(1);
    let call_id = "streamed-identity".to_string();

    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolStarted {
            invocation_id,
            call_id: call_id.clone(),
            tool_name: "bash".into(),
            args: std::collections::HashMap::new(),
            called_at_ms: 0,
        },
    )));
    for line in ["first streamed line", "second streamed line"] {
        app.feed_one(SourceEvent::engine(EngineEvent::Turn(
            TurnEvent::ToolOutput {
                invocation_id,
                call_id: call_id.clone(),
                line: line.into(),
            },
        )));
    }
    app.render_silent();

    let block_id = app
        .conversation_probe()
        .transcript()
        .history()
        .last_transcript_block_id()
        .expect("tool block");
    let streamed_id = app
        .conversation_probe()
        .transcript()
        .history()
        .tool_state(block_id)
        .and_then(|state| state.output.as_ref())
        .map(|output| output.content.id())
        .expect("streamed output");

    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolFinished {
            tool_name: "bash".into(),
            invocation_id,
            call_id,
            result: protocol::ToolOutcome::new(
                "provider final payload must not replace streamed content".into(),
                false,
                Some(serde_json::json!({ "exit_code": 0 })),
            )
            .with_display_content(vec![protocol::ToolDisplayContent::new(
                "summary",
                "display summary".into(),
            )]),
            elapsed_ms: Some(10),
        },
    )));

    let output = app
        .conversation_probe()
        .transcript()
        .history()
        .tool_state(block_id)
        .and_then(|state| state.output.as_ref())
        .expect("finished output");
    assert_eq!(output.content.id(), streamed_id);
    assert_eq!(
        output.content.snapshot(),
        "first streamed line\nsecond streamed line"
    );
    assert_eq!(output.metadata, Some(serde_json::json!({ "exit_code": 0 })));
    assert_eq!(
        output
            .content_field("summary")
            .map(|content| content.snapshot()),
        Some("display summary".to_string())
    );
}

#[test]
fn a_running_turn_repaints_only_when_the_working_indicator_asks() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.animate_with_virtual_clock();
    app.start_turn(42);
    assert_eq!(
        app.tui.animation_frame_interval(),
        None,
        "waiting on the model must not run the frame loop"
    );

    let mut dots = std::collections::HashSet::new();
    for _ in 0..8 {
        let frame = app.advance_animation(150);
        dots.insert(app.working_dot_style(&frame).expect("styled working dot"));
    }
    assert!(
        dots.len() >= 4,
        "the coal keeps breathing on its own timer: {dots:?}"
    );

    app.finish_turn();
    for _ in 0..10 {
        app.advance_animation(150);
    }
    app.clear_timers();
    app.run_lua("smelt.prompt.top:invalidate()");
    app.advance_animation(150);
    // A failed background upgrade check arms its retry, minutes ahead, at any point.
    let next_second = app.tui.core.clock.instant_now() + std::time::Duration::from_secs(1);
    assert!(
        app.tui
            .core
            .timers
            .next_deadline()
            .is_none_or(|deadline| deadline > next_second),
        "a cooled coal stops asking for frames"
    );

    app.type_text("alpha");
    app.press(KeyCode::Esc);
    app.type_char('y');
    app.type_char('y');
    assert_eq!(
        app.tui.animation_frame_interval(),
        Some(std::time::Duration::from_millis(16)),
        "a yank flash follows the user's input at full rate"
    );
}

#[test]
fn a_focused_overlay_runs_the_frame_loop_only_for_tick_handlers() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        win = smelt.win.new(smelt.buf.new())
        smelt.overlay.new({layout = smelt.ui.leaf(win), width = 20, height = 5})
        win:focus()
        "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    assert!(app.tui.ui.focused_overlay().is_some());
    assert_eq!(
        app.tui.animation_frame_interval(),
        None,
        "an idle overlay repaints on demand"
    );
    app.run_lua_result(r#"win:on("tick", function() end)"#)
        .unwrap();
    assert_eq!(
        app.tui.animation_frame_interval(),
        Some(std::time::Duration::from_millis(16)),
        "tick handlers keep their per-frame cadence"
    );
}

#[test]
fn timer_every_runs_while_idle() {
    let mut app = TestApp::builder().build();
    app.clear_timers();
    app.run_lua("_G.ticks = 0; smelt.timer.every(1000, function() _G.ticks = _G.ticks + 1 end)");
    for _ in 0..3 {
        app.clock.advance(std::time::Duration::from_secs(1));
        app.tick_timers();
        app.drive_lua_tasks();
    }
    assert_eq!(
        app.lua_int_global("ticks"),
        Some(3),
        "timer.every runs every second without any repaint"
    );
}

#[test]
fn the_working_indicator_paints_on_a_wall_clock_grid_without_laying_the_bar_out() {
    let mut app = TestApp::builder().build();
    app.animate_with_virtual_clock();
    app.run_lua(
        r#"
        _G.layouts, _G.paints = 0, {}
        smelt.prompt.top:add("zz_probe", function()
          _G.layouts = _G.layouts + 1
          return nil
        end)
        smelt.paint.frame(function()
          _G.paints[#_G.paints + 1] = smelt.time.now_ms()
        end)
        "#,
    );
    app.start_turn(42);
    for _ in 0..1200 {
        app.advance_animation(1);
    }

    let paints: Vec<i64> = app.eval_lua("return _G.paints").unwrap();
    let painted: std::collections::HashSet<i64> = paints.iter().copied().collect();
    let first_frame = (paints[0] + 21) / 22 * 22;
    let missed: Vec<i64> = (0..50)
        .map(|frame| first_frame + frame * 22)
        .filter(|at| !painted.contains(at))
        .collect();
    assert!(
        missed.is_empty(),
        "every 22 ms wall-clock frame is painted, so each 110 ms sweep step \
         lasts exactly five frames; missed {missed:?} in {paints:?}"
    );
    let layouts: usize = app.eval_lua("return _G.layouts").unwrap();
    assert!(
        layouts * 4 < paints.len(),
        "the animation paints over the laid-out bar: {layouts} layouts for {} frames",
        paints.len()
    );
}

#[test]
fn truncated_live_output_is_replaced_by_the_final_bounded_output() {
    let mut app = TestApp::builder().build();
    app.start_turn(42);
    let invocation_id = protocol::InvocationId::new(1);
    let call_id = "truncated-preview".to_string();

    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolStarted {
            invocation_id,
            call_id: call_id.clone(),
            tool_name: "bash".into(),
            args: std::collections::HashMap::new(),
            called_at_ms: 0,
        },
    )));
    for line in [
        "line 1",
        "line 2",
        smelt_tools::process::LIVE_OUTPUT_TRUNCATION_NOTICE,
    ] {
        app.feed_one(SourceEvent::engine(EngineEvent::Turn(
            TurnEvent::ToolOutput {
                invocation_id,
                call_id: call_id.clone(),
                line: line.into(),
            },
        )));
    }
    app.render_silent();
    let block_id = app
        .conversation_probe()
        .transcript()
        .history()
        .last_transcript_block_id()
        .expect("tool block");

    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolFinished {
            tool_name: "bash".into(),
            invocation_id,
            call_id,
            result: protocol::ToolOutcome::new("line 1\nline 2\nline 3".into(), false, None),
            elapsed_ms: Some(10),
        },
    )));

    let output = app
        .conversation_probe()
        .transcript()
        .history()
        .tool_state(block_id)
        .and_then(|state| state.output.as_ref())
        .expect("finished output");
    assert_eq!(output.content.snapshot(), "line 1\nline 2\nline 3");
}

#[test]
fn oversized_provider_output_is_sliced_before_completion_and_turn_finalization() {
    const SLICE_BYTES: usize = 4 * 1024 * 1024;

    let mut app = TestApp::builder().build();
    app.start_turn(42);
    let invocation_id = protocol::InvocationId::new(1);
    let call_id = "bounded-provider-output".to_string();
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolStarted {
            invocation_id,
            call_id: call_id.clone(),
            tool_name: "bash".into(),
            args: std::collections::HashMap::new(),
            called_at_ms: 0,
        },
    )));

    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolOutput {
            invocation_id,
            call_id: call_id.clone(),
            line: "x".repeat(3 * SLICE_BYTES),
        },
    )));
    app.render_silent();
    let block_id = app
        .conversation_probe()
        .transcript()
        .history()
        .last_transcript_block_id()
        .expect("tool block");
    let streamed_id = app
        .conversation_probe()
        .transcript()
        .history()
        .tool_state(block_id)
        .and_then(|state| state.output.as_ref())
        .map(|output| output.content.id())
        .expect("streamed output");
    assert_eq!(
        app.conversation_probe()
            .transcript()
            .history()
            .tool_state(block_id)
            .and_then(|state| state.output.as_ref())
            .map(|output| output.content.len()),
        Some(SLICE_BYTES),
        "provider dispatch must ingest only the first bounded slice"
    );

    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolFinished {
            tool_name: "bash".into(),
            invocation_id,
            call_id,
            result: protocol::ToolOutcome::new(
                "provider final payload must not replace streamed content".into(),
                false,
                Some(serde_json::json!({ "exit_code": 0 })),
            ),
            elapsed_ms: Some(10),
        },
    )));
    assert_eq!(
        app.conversation_probe()
            .transcript()
            .history()
            .tool_state(block_id)
            .map(|state| state.status),
        Some(smelt_transcript::transcript_model::ToolStatus::Pending),
        "tool completion must wait for queued output slices"
    );

    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id: 42,
            history: None,
            meta: None,
        },
    )));
    assert!(
        app.tui.conversation.is_active(),
        "turn completion must wait for queued output slices"
    );
    assert_eq!(
        app.conversation_probe()
            .transcript()
            .history()
            .tool_state(block_id)
            .and_then(|state| state.output.as_ref())
            .map(|output| output.content.len()),
        Some(2 * SLICE_BYTES),
        "the pre-event transient frame must ingest at most one slice"
    );

    app.render_silent();
    let state = app
        .conversation_probe()
        .transcript()
        .history()
        .tool_state(block_id)
        .expect("streaming tool state");
    assert_eq!(
        state.status,
        smelt_transcript::transcript_model::ToolStatus::Pending
    );
    assert_eq!(
        state.output.as_ref().map(|output| output.content.len()),
        Some(3 * SLICE_BYTES)
    );

    app.render_silent();
    let state = app
        .conversation_probe()
        .transcript()
        .history()
        .tool_state(block_id)
        .expect("completed tool state");
    let output = state.output.as_ref().expect("completed output");
    assert_eq!(
        state.status,
        smelt_transcript::transcript_model::ToolStatus::Ok
    );
    assert_eq!(output.content.id(), streamed_id);
    assert_eq!(output.content.snapshot(), "x".repeat(3 * SLICE_BYTES));
    assert_eq!(output.metadata, Some(serde_json::json!({ "exit_code": 0 })));
    assert!(
        app.tui.conversation.is_active(),
        "turn finalization must remain queued behind tool completion"
    );

    app.render_silent();
    assert!(
        !app.tui.conversation.is_active(),
        "turn completes after retained output and tool lifecycle settle"
    );
}

#[test]
fn oversized_output_does_not_block_an_independent_tool() {
    const SLICE_BYTES: usize = 4 * 1024 * 1024;

    let mut app = TestApp::builder().build();
    app.start_turn(42);
    let first_invocation = protocol::InvocationId::new(1);
    let second_invocation = protocol::InvocationId::new(2);
    assert!(
        app.dispatch_engine_event(EngineEvent::Turn(TurnEvent::ToolStarted {
            invocation_id: first_invocation,
            call_id: "large-tool".into(),
            tool_name: "bash".into(),
            args: std::collections::HashMap::new(),
            called_at_ms: 0,
        }))
    );
    let first_block = app
        .conversation_probe()
        .transcript()
        .history()
        .last_transcript_block_id()
        .expect("large tool block");
    assert!(
        app.dispatch_engine_event(EngineEvent::Turn(TurnEvent::ToolStarted {
            invocation_id: second_invocation,
            call_id: "small-tool".into(),
            tool_name: "bash".into(),
            args: std::collections::HashMap::new(),
            called_at_ms: 0,
        }))
    );
    let second_block = app
        .conversation_probe()
        .transcript()
        .history()
        .last_transcript_block_id()
        .expect("small tool block");

    assert!(
        app.dispatch_engine_event(EngineEvent::Turn(TurnEvent::ToolOutput {
            invocation_id: first_invocation,
            call_id: "large-tool".into(),
            line: "a".repeat(2 * SLICE_BYTES),
        }))
    );
    assert!(
        app.dispatch_engine_event(EngineEvent::Turn(TurnEvent::ToolOutput {
            invocation_id: second_invocation,
            call_id: "small-tool".into(),
            line: "small output".into(),
        }))
    );
    assert!(
        app.dispatch_engine_event(EngineEvent::Turn(TurnEvent::ToolFinished {
            tool_name: "bash".into(),
            invocation_id: second_invocation,
            call_id: "small-tool".into(),
            result: protocol::ToolOutcome::new("ignored final output".into(), false, None),
            elapsed_ms: Some(1),
        }))
    );

    let history = app.conversation_probe().transcript().history();
    assert_eq!(
        history.tool_state(second_block).map(|state| state.status),
        Some(smelt_transcript::transcript_model::ToolStatus::Ok)
    );
    assert_eq!(
        history
            .tool_state(second_block)
            .and_then(|state| state.output.as_ref())
            .map(|output| output.content.snapshot()),
        Some("small output".to_string())
    );
    assert_eq!(
        history
            .tool_state(first_block)
            .and_then(|state| state.output.as_ref())
            .map(|output| output.content.len()),
        Some(SLICE_BYTES),
        "independent tool events must not synchronously drain the large output"
    );

    assert!(
        app.dispatch_engine_event(EngineEvent::Turn(TurnEvent::ToolFinished {
            tool_name: "bash".into(),
            invocation_id: first_invocation,
            call_id: "large-tool".into(),
            result: protocol::ToolOutcome::new("ignored final output".into(), false, None),
            elapsed_ms: Some(2),
        }))
    );
    app.render_silent();
    assert_eq!(
        app.conversation_probe()
            .transcript()
            .history()
            .tool_state(first_block)
            .and_then(|state| state.output.as_ref())
            .map(|output| output.content.len()),
        Some(SLICE_BYTES),
        "the first render boundary only schedules queued indexing"
    );
    app.render_silent();
    app.render_silent();
    assert_eq!(
        app.conversation_probe()
            .transcript()
            .history()
            .tool_state(first_block)
            .map(|state| state.status),
        Some(smelt_transcript::transcript_model::ToolStatus::Ok)
    );
}

#[test]
fn cancellation_discards_queued_provider_output_and_lifecycle_events() {
    const SLICE_BYTES: usize = 4 * 1024 * 1024;

    let mut app = TestApp::builder().build();
    app.start_turn(42);
    let invocation_id = protocol::InvocationId::new(1);
    assert!(
        app.dispatch_engine_event(EngineEvent::Turn(TurnEvent::ToolStarted {
            invocation_id,
            call_id: "cancelled-large-tool".into(),
            tool_name: "bash".into(),
            args: std::collections::HashMap::new(),
            called_at_ms: 0,
        }))
    );
    let block_id = app
        .conversation_probe()
        .transcript()
        .history()
        .last_transcript_block_id()
        .expect("tool block");
    assert!(
        app.dispatch_engine_event(EngineEvent::Turn(TurnEvent::ToolOutput {
            invocation_id,
            call_id: "cancelled-large-tool".into(),
            line: "x".repeat(3 * SLICE_BYTES),
        }))
    );
    assert!(
        app.dispatch_engine_event(EngineEvent::Turn(TurnEvent::ToolFinished {
            tool_name: "bash".into(),
            invocation_id,
            call_id: "cancelled-large-tool".into(),
            result: protocol::ToolOutcome::new("ignored final output".into(), false, None),
            elapsed_ms: Some(1),
        }))
    );
    assert!(
        app.dispatch_engine_event(EngineEvent::Turn(TurnEvent::TurnComplete {
            turn_id: 42,
            history: None,
            meta: None,
        }))
    );

    app.cancel();
    for _ in 0..4 {
        app.render_silent();
    }

    let state = app
        .conversation_probe()
        .transcript()
        .history()
        .tool_state(block_id)
        .expect("cancelled tool state");
    assert_eq!(
        state.output.as_ref().map(|output| output.content.len()),
        Some(SLICE_BYTES),
        "queued slices must not append after cancellation"
    );
    assert_ne!(
        state.status,
        smelt_transcript::transcript_model::ToolStatus::Ok,
        "deferred completion must not apply after cancellation"
    );
    assert!(!app.agent_running());
}

#[test]
fn streaming_tool_output_preserves_decomposed_unicode_across_frames() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 22);
    app.start_turn(42);
    let invocation_id = protocol::InvocationId::new(1);
    let call_id = "unicode-stream".to_string();
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolStarted {
            invocation_id,
            call_id: call_id.clone(),
            tool_name: "bash".into(),
            args: std::collections::HashMap::from([(
                "command".into(),
                serde_json::json!("unicode output"),
            )]),
            called_at_ms: 0,
        },
    )));

    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolOutput {
            invocation_id,
            call_id: call_id.clone(),
            line: "[1/2] Bestellung 10500 besta".into(),
        },
    )));
    app.render_silent();
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolOutput {
            invocation_id,
            call_id: call_id.clone(),
            line: "\u{308}tigt.pdf\n[2/2] Commande 10551 confirme".into(),
        },
    )));
    app.render_silent();
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolOutput {
            invocation_id,
            call_id,
            line: "\u{301}e.pdf\n".into(),
        },
    )));

    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("[1/2] Bestellung 10500 besta\u{308}tigt.pdf"),
        "frame: {frame}"
    );
    assert!(
        frame.contains("[2/2] Commande 10551 confirme\u{301}e.pdf"),
        "frame: {frame}"
    );
}

#[test]
fn repeated_provider_call_ids_keep_distinct_live_tool_blocks() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    app.start_turn(42);

    let invocations = [
        (
            protocol::InvocationId::new(1),
            "printf first",
            1_700_000_000_111,
            "first output",
        ),
        (
            protocol::InvocationId::new(2),
            "printf second",
            1_700_000_000_222,
            "second output",
        ),
    ];
    let mut block_ids = Vec::new();

    for (invocation_id, command, called_at_ms, _) in invocations {
        app.feed_one(SourceEvent::engine(EngineEvent::Turn(
            TurnEvent::ToolStarted {
                invocation_id,
                call_id: "duplicate".into(),
                tool_name: "bash".into(),
                args: std::collections::HashMap::from([(
                    "command".into(),
                    serde_json::json!(command),
                )]),
                called_at_ms,
            },
        )));
        block_ids.push(
            app.conversation_probe()
                .transcript()
                .history()
                .last_transcript_block_id()
                .expect("tool block"),
        );
    }

    assert_ne!(
        block_ids[0], block_ids[1],
        "each invocation needs its own block"
    );

    for ((invocation_id, _, _, output), block_id) in invocations.into_iter().zip(&block_ids) {
        app.feed_one(SourceEvent::engine(EngineEvent::Turn(
            TurnEvent::ToolFinished {
                tool_name: "bash".into(),
                invocation_id,
                call_id: "duplicate".into(),
                result: protocol::ToolOutcome::new(output.into(), false, None),
                elapsed_ms: Some(10),
            },
        )));
        assert_eq!(
            app.conversation_probe()
                .transcript()
                .history()
                .tool_state(*block_id)
                .and_then(|state| state.output.as_ref())
                .map(|output| output.content.snapshot()),
            Some(output.to_string())
        );
    }

    let records = app
        .conversation_probe()
        .transcript()
        .history()
        .block_records_with_ids();
    let restored =
        smelt_transcript::transcript_model::BlockHistory::from_block_records_with_ids(records);
    let restored_records = restored.block_records_with_ids();

    for ((_, _, called_at_ms, output), block_id) in invocations.into_iter().zip(block_ids) {
        let state = restored_records
            .iter()
            .find(|record| record.block_id == block_id)
            .and_then(|record| record.record.tool_state.as_ref())
            .expect("persisted tool state");
        assert_eq!(state.called_at_ms, Some(called_at_ms));
        assert_eq!(
            state
                .output
                .as_ref()
                .map(|output| output.content.snapshot()),
            Some(output.to_string())
        );
    }
}

#[test]
fn parallel_pending_tool_timers_refresh_live() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 20);
    app.start_turn(7);
    for (id, call_id, path) in [(1, "read-a", "a.rs"), (2, "read-b", "b.rs")] {
        app.feed_one(SourceEvent::engine(EngineEvent::Turn(
            TurnEvent::ToolStarted {
                invocation_id: protocol::InvocationId::new(id),
                call_id: call_id.into(),
                tool_name: "read_file".into(),
                args: std::collections::HashMap::from([(
                    "file_path".into(),
                    serde_json::json!(path),
                )]),
                called_at_ms: 0,
            },
        )));
    }

    app.render_silent();
    assert!(app.run_lua("smelt.transcript.fold('all', 'open')"));
    let initial = app.render_to_frame().text();
    assert_eq!(initial.matches("2.0s").count(), 0);

    app.feed_one(SourceEvent::Tick(2_000));
    let live = app.render_to_frame().text();

    let live_tool_timers = live
        .lines()
        .filter(|line| line.contains("read_file") && line.contains("  2.0s"))
        .count();
    assert_eq!(
        live_tool_timers, 2,
        "both pending tool timers should repaint before either call finishes:\n{live}"
    );
}
