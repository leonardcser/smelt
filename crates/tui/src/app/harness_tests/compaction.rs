use super::*;
use protocol::TurnEvent;

/// Whether a serialized request asks the model to summarize the conversation.
fn asks_for_summary(request: &str) -> bool {
    request.contains(smelt_kernel::SUMMARY_TASK.lines().next().unwrap())
}

#[test]
fn smaller_model_compaction_stops_on_context_rejection() {
    for trigger in ["prepare", "recovery"] {
        let mut app = TestApp::builder().build();
        app.set_terminal_size(100, 30);
        let mut models = app.core_probe().config.available_models.clone();
        let mut smaller = models[0].clone();
        smaller.key = "test/smaller".into();
        smaller.model_name = "smaller".into();
        smaller.config.context_window = Some(128_000);
        models.push(smaller);
        app.set_available_models(models);
        app.set_context_window(Some(1_000_000));
        for i in 0..3 {
            app.session_append_history(protocol::HistoryItem::user(protocol::Content::text(
                format!("group {i}"),
            )));
        }
        app.set_context_token_baseline_for_harness(Some(400_000));
        assert!(app.run_lua(r#"smelt.cmd.run('model', {'test/smaller'})"#));
        assert!(app.run_lua(r#"assert(smelt.signal.get("model") == 'test/smaller')"#));
        app.set_context_window(Some(128_000));
        app.start_turn(42);
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let messages = protocol::history_to_messages(&app.model_history());
        let turn_id = app.current_turn_id().expect("active turn");
        app.dispatch_host_call(if trigger == "prepare" {
            engine::HostCall::PrepareRequest {
                turn_id,
                messages: smelt_kernel::PreparedRequestMessages::model_only(messages),
                estimated_tokens: 400_000,
                reply: tx,
            }
        } else {
            engine::HostCall::RecoverFromContextLimit {
                turn_id,
                messages,
                reply: tx,
            }
        });
        let sends = app.drain_engine_sends();
        for send in &sends {
            if let protocol::UiCommand::EngineAsk(ask) = send {
                assert_eq!(ask.target.model, "smaller");
            }
        }
        assert_eq!(ask_messages(sends).len(), 1);
        assert!(app.render_to_frame().text().contains("compacting"));
        app.dispatch_engine_event(protocol::EngineEvent::EngineAskResponse {
            id: app.pending_ask_id().expect("pending summary"),
            message: None,
            error: Some(protocol::ModelError {
                kind: protocol::ModelErrorKind::ContextWindow,
                message: "maximum context length exceeded".into(),
            }),
        });
        app.drive_lua_tasks();
        assert!(ask_messages(app.drain_engine_sends()).is_empty());
        assert!(
            matches!(rx.try_recv().expect("compaction finished").decision,
                smelt_kernel::RequestDecision::Abort(message) if message.contains("/compact")
            )
        );
        assert_eq!(protocol::history_to_messages(&app.model_history()).len(), 3);
        assert_ne!(app.working_probe().phase_label(), Some("compacting"));
        assert!(app.finish_turn());
        app.drive_lua_tasks();
        let frame = app.render_to_frame().text();
        assert!(frame.contains("archive and continue"), "{frame}");
        assert!(frame.contains("retry compaction"), "{frame}");
        let source = app.session_snapshot().id;
        app.press(KeyCode::Esc);
        app.drive_lua_tasks();
        assert_eq!(app.session_snapshot().id, source);
        assert!(app.run_lua(r#"assert(smelt.signal.get("model") == 'test/smaller')"#));
        app.drain_engine_sends();
        assert!(app.run_lua(r#"smelt.cmd.run('compact')"#));
        let retry_id = app
            .drain_engine_sends()
            .into_iter()
            .find_map(|command| match command {
                protocol::UiCommand::EngineAsk(ask)
                    if matches!(ask.reply, protocol::AskReply::Summary { .. }) =>
                {
                    Some(ask.id)
                }
                _ => None,
            })
            .expect("manual retry summary request");
        app.dispatch_engine_event(protocol::EngineEvent::EngineAskResponse {
            id: retry_id,
            message: None,
            error: Some(protocol::ModelError {
                kind: protocol::ModelErrorKind::ContextWindow,
                message: "maximum context length exceeded".into(),
            }),
        });
        app.drive_lua_tasks();
        let frame = app.render_to_frame().text();
        assert!(frame.contains("archive and continue"), "{trigger}: {frame}");
        assert_eq!(app.session_snapshot().id, source);
    }
}

#[test]
fn manual_compaction_can_retry_without_provider_usage() {
    let mut app = TestApp::builder().build();
    for item in protocol::history_from_messages(vec![
        user_message("previous request"),
        assistant_message("previous answer"),
        user_message("current task"),
    ]) {
        app.session_append_history(item);
    }
    app.set_context_token_baseline_for_harness(None);
    assert!(app.run_lua(r#"smelt.cmd.run('compact')"#));
    assert_eq!(ask_messages(app.drain_engine_sends()).len(), 1);
}

fn cache_sensitive_history() -> Vec<protocol::HistoryItem> {
    protocol::history_from_messages(vec![
        protocol::Message::user(protocol::Content::with_images(
            "inspect this image".into(),
            vec![(
                "diagram.png".into(),
                "data:image/png;base64,dGVzdA==".into(),
            )],
        )),
        protocol::Message::assistant_with_reasoning(
            None,
            Some("inspect the file".into()),
            Some(vec![protocol::ReasoningBlock {
                provider: protocol::ReasoningBlock::OPENAI_RESPONSES.into(),
                data: serde_json::json!({
                    "type": "reasoning",
                    "encrypted_content": "synthetic-encrypted-reasoning",
                    "content": null,
                    "summary": [],
                }),
            }]),
            Some(vec![protocol::ToolCall::new(
                "call_read".into(),
                protocol::FunctionCall {
                    name: "read_file".into(),
                    arguments: r#"{ "file_path": "diagram.png" }"#.into(),
                },
            )]),
        ),
        protocol::Message::tool("call_read".into(), "image attachment", false).with_attachments(
            vec![protocol::ToolAttachment::from_base64(
                protocol::ToolAttachmentModality::Image,
                "image/png",
                "dGVzdA==",
                Some("diagram.png".into()),
            )],
        ),
        assistant_message("a1"),
        user_message("u2"),
    ])
}

#[test]
fn identity_response_hook_preserves_model_message() {
    let mut app = TestApp::builder().build();
    app.start_turn(42);
    assert!(app.run_lua(
        r#"
        smelt.engine.on_response(function(message)
            return message
        end)
        "#,
    ));
    let original = protocol::history_to_messages(&cache_sensitive_history())
        .into_iter()
        .find(|message| message.reasoning_details.is_some())
        .expect("assistant message with provider reasoning");
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    app.dispatch_host_call(engine::HostCall::ProviderResponse {
        turn_id: app.current_turn_id().expect("active response turn"),
        message: original.clone(),
        reply: tx,
    });

    assert_eq!(rx.try_recv().expect("response hook reply"), Some(original));
}

#[test]
fn compaction_sends_the_full_model_messages() {
    for trigger in ["auto", "manual", "context_limit"] {
        let mut app = TestApp::builder().build();
        app.set_context_window(Some(100));
        for item in cache_sensitive_history() {
            app.session_append_history(item);
        }
        assert!(app.run_lua(
            r#"smelt.spawn(function()
                for _, message in ipairs(smelt.sessions.current():conversation().rows) do
                    if message.role == "user" then
                        _G.first_user = message.text
                        break
                    end
                end
            end)"#,
        ));
        app.drive_lua_tasks();
        assert_eq!(
            app.eval_lua::<String>("return _G.first_user").unwrap(),
            "inspect this image"
        );
        if trigger != "manual" {
            app.start_turn(42);
        }
        let full_history = protocol::history_to_messages(&app.model_history());
        let (tx, _rx) = tokio::sync::oneshot::channel();
        match trigger {
            "auto" => app.dispatch_host_call(engine::HostCall::PrepareRequest {
                turn_id: app.current_turn_id().expect("active request turn"),
                messages: smelt_kernel::PreparedRequestMessages::model_only(full_history.clone()),
                estimated_tokens: 200,
                reply: tx,
            }),
            "manual" => {
                app.set_context_token_baseline_for_harness(Some(200));
                assert!(app.run_lua(r#"smelt.cmd.run("compact")"#));
            }
            "context_limit" => app.dispatch_host_call(engine::HostCall::RecoverFromContextLimit {
                turn_id: app.current_turn_id().expect("active request turn"),
                messages: full_history.clone(),
                reply: tx,
            }),
            _ => unreachable!(),
        }

        let sends = app.drain_engine_sends();
        assert!(sends.iter().all(is_compaction_ask), "{trigger}");
        let asks = ask_messages(sends);
        assert_eq!(
            asks.len(),
            1,
            "{trigger} compaction should issue one EngineAsk"
        );
        let (system, messages) = &asks[0];
        assert_eq!(system, &app.assemble_system_prompt());
        assert_eq!(messages, &full_history, "{trigger}");
    }
}

async fn read_json_request(stream: &mut tokio::net::TcpStream) -> serde_json::Value {
    use tokio::io::AsyncReadExt;

    let mut request = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut chunk).await.expect("read request headers");
        assert!(read > 0, "request ended before headers");
        request.extend_from_slice(&chunk[..read]);
        if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let headers = String::from_utf8_lossy(&request[..header_end]);
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().expect("content length"))
        })
        .expect("request content-length");
    while request.len() < header_end + content_length {
        let read = stream.read(&mut chunk).await.expect("read request body");
        assert!(read > 0, "request ended before body");
        request.extend_from_slice(&chunk[..read]);
    }
    serde_json::from_slice(&request[header_end..header_end + content_length]).expect("JSON request")
}

#[test]
fn compact_command_reports_when_history_is_too_recent() {
    let mut app = TestApp::builder().build();
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u1")));

    assert!(app.run_lua(r#"smelt.cmd.run("compact")"#));

    assert!(app.lua_messages_contain("nothing old enough to compact"));
}

#[test]
fn compact_command_shows_preview_before_first_delta() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u1")));
    app.push_assistant_text("a1");
    app.set_context_token_baseline_for_harness(Some(500));

    assert!(app.run_lua(r#"smelt.cmd.run("compact")"#));

    let preview_id = app
        .conversation_probe()
        .transcript()
        .compaction_preview_id()
        .expect("/compact should create a preview before the provider responds");
    assert!(matches!(
        app.conversation_probe().transcript().history().block(preview_id),
        Some(smelt_transcript::transcript_model::Block::CompactionPreview { summary })
            if summary.is_empty()
    ));
    assert!(app.run_lua(
        r#"
        local context = smelt.session.status().context
        assert(context.state == "recalculating")
        assert(context.tokens == nil and context.previous_tokens == 500)
        "#,
    ));
    let frame = app.render_to_frame().text();
    assert!(frame.contains("compacting"), "frame: {frame}");
}

#[test]
fn compact_command_streams_preview_into_rendered_transcript() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u1")));
    app.push_assistant_text("a1");
    app.set_context_token_baseline_for_harness(Some(500));

    assert!(app.run_lua(r#"smelt.cmd.run("compact")"#));
    let ask_id = app
        .pending_ask_id()
        .expect("/compact registered ask callback");

    app.dispatch_engine_event(protocol::EngineEvent::EngineAskDelta {
        id: ask_id,
        delta: "# Goal\nstreamed via slash command".into(),
    });

    assert!(!app
        .render_to_frame()
        .text()
        .contains("streamed via slash command"));
    app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("compacting"), "frame: {frame}");
    assert!(
        frame.contains("streamed via slash command"),
        "frame: {frame}"
    );
}

#[test]
fn streaming_compaction_preview_keeps_sparse_projection_viewport_bounded() {
    let mut app = TestApp::builder().with_vim(true).build();
    let viewport_rows = 24;
    app.install_sparse_transcript_scroll_fixture(900, 80, viewport_rows);
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u1")));
    app.push_assistant_text("a1");
    app.set_context_token_baseline_for_harness(Some(500));

    assert!(app.run_lua(r#"smelt.cmd.run("compact")"#));
    let ask_id = app
        .pending_ask_id()
        .expect("/compact registered ask callback");
    let marker = "sparse compaction projection marker";

    app.dispatch_engine_event(protocol::EngineEvent::EngineAskDelta {
        id: ask_id,
        delta: format!("# Goal\n{}\n{marker}", "streaming summary ".repeat(1_000)),
    });
    app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
    app.tui
        .conversation
        .transcript_mut()
        .reset_projection_counters_for_harness();
    let frame = app.render_to_frame().text();

    assert!(frame.contains("compacting"), "frame: {frame}");
    assert!(frame.contains(marker), "frame: {frame}");
    let counters = app
        .conversation_probe()
        .transcript()
        .projection_counters_for_harness();
    assert_eq!(
        counters.full_layout_materializations, 0,
        "streaming a transient tail block must not materialize the full loaded transcript"
    );
    assert!(
        counters.max_range_materialized_rows <= usize::from(viewport_rows) * 2,
        "streaming projection materialized {} rows for a {viewport_rows}-row viewport",
        counters.max_range_materialized_rows
    );
}

#[test]
fn compact_command_keeps_completed_block_at_compaction_position() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(60, 12);
    app.commit_request_history_item(
        protocol::HistoryItem::user(protocol::Content::text("old user")),
        Some(smelt_transcript::transcript_model::Block::User {
            text: "old user".into(),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        }),
    );
    app.commit_request_history_item(
        protocol::HistoryItem::Assistant(protocol::AssistantStep::terminal(
            Some(protocol::Content::text("old assistant")),
            None,
            Vec::new(),
        )),
        Some(smelt_transcript::transcript_model::Block::Text {
            content: "old assistant".into(),
        }),
    );
    let retained = "retained user line\n".repeat(20);
    app.commit_request_history_item(
        protocol::HistoryItem::user(protocol::Content::text(retained.clone())),
        Some(smelt_transcript::transcript_model::Block::User {
            text: retained,
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        }),
    );
    app.set_context_token_baseline_for_harness(Some(500));
    app.follow_transcript_tail();

    assert!(app.run_lua(r#"smelt.cmd.run("compact")"#));
    let ask_id = app
        .pending_ask_id()
        .expect("/compact registered ask callback");
    app.dispatch_engine_event(protocol::EngineEvent::EngineAskResponse {
        id: ask_id,
        message: Some(protocol::Message::assistant(
            Some(protocol::Content::text("# Goal\ncompleted marker")),
            None,
            None,
        )),
        error: None,
    });
    app.drive_lua_tasks();

    let history = app.conversation_probe().transcript().history();
    let marker_id = *history
        .window()
        .last()
        .expect("completed marker at transcript tail");
    assert!(matches!(
        history.block(marker_id),
        Some(smelt_transcript::transcript_model::Block::Compacted { summary, kept })
            if summary == "# Goal\ncompleted marker"
                && kept == &[smelt_core::KeptHistoryItem::User {
                    text: "retained user line\n".repeat(20),
                }]
    ));
    let frame = app.render_to_frame().text();
    assert!(frame.contains("compacted"), "frame: {frame}");
}

#[test]
fn compact_command_preserves_kept_tool_presentations() {
    use protocol::ToolOutcome;
    use serde_json::json;

    let read_args = json!({"file_path":"example.rs", "offset":1, "limit":3});
    let mut inserted_cell = ToolOutcome::new(
        "inserted cell".into(),
        false,
        Some(json!({"edit_mode":"insert", "cell_type":"code"})),
    );
    inserted_cell
        .display_content
        .push(protocol::ToolDisplayContent {
            name: "new_source".into(),
            content: "first\nsecond\n".to_owned().into(),
        });
    let attached_image = ToolOutcome::from_parts(
        "image attached".into(),
        false,
        None,
        Vec::new(),
        vec![protocol::ToolAttachment::from_base64(
            protocol::ToolAttachmentModality::Image,
            "image/png",
            &"a".repeat(2_000_000),
            None,
        )],
    );
    let cases = [
        (
            "read_file",
            read_args.clone(),
            ToolOutcome::new("first\nsecond\nthird".into(), false, None),
            "3 lines",
        ),
        (
            "read_file",
            read_args.clone(),
            ToolOutcome::new("first\nsecond\nthird\n".into(), false, None),
            "3 lines",
        ),
        (
            "read_file",
            read_args,
            ToolOutcome::new("".into(), false, None),
            "0 lines",
        ),
        (
            "read_file",
            json!({"file_path":"diagram.png"}),
            attached_image,
            "1 lines",
        ),
        (
            "write_file",
            json!({"file_path":"example.rs", "content":"one\ntwo\n"}),
            ToolOutcome::new("wrote file".into(), false, None),
            "wrote 2 lines",
        ),
        (
            "edit_file",
            json!({"file_path":"example.rs", "old_string":"one", "new_string":"two\nthree"}),
            ToolOutcome::new("edited file".into(), false, None),
            "1 old line, 2 new lines",
        ),
        (
            "edit_notebook",
            json!({"notebook_path":"example.ipynb", "edit_mode":"delete"}),
            ToolOutcome::new(
                "deleted cell".into(),
                false,
                Some(json!({"edit_mode":"delete", "cell_type":"code"})),
            ),
            "deleted code cell",
        ),
        (
            "edit_notebook",
            json!({"notebook_path":"example.ipynb", "edit_mode":"insert"}),
            inserted_cell,
            "inserted code cell, 2 lines",
        ),
        (
            "grep",
            json!({"pattern":"example", "output_mode":"content"}),
            ToolOutcome::new(
                "grep output".into(),
                false,
                Some(
                    json!({"aaa": vec!["padding ".repeat(128); 32], "display_count":{"value":7,"unit":"match"}}),
                ),
            ),
            "7 matches",
        ),
        (
            "glob",
            json!({"pattern":"*.rs"}),
            ToolOutcome::new(
                "glob output".into(),
                false,
                Some(json!({"display_count":{"value":9,"unit":"file"}})),
            ),
            "9 files",
        ),
        (
            "find_symbol",
            json!({"query":"example"}),
            ToolOutcome::new(
                "symbol output".into(),
                false,
                Some(json!({"display_count":{"value":4,"unit":"symbol"}})),
            ),
            "4 symbols",
        ),
        (
            "load_skill",
            json!({"name":"example"}),
            ToolOutcome::new("first\nsecond".into(), false, None),
            "2 lines",
        ),
        (
            "write_file",
            json!({"file_path":"example.rs", "content":"one"}),
            ToolOutcome::new("permission denied marker".into(), true, None),
            "permission denied marker",
        ),
        (
            "edit_file",
            json!({"file_path":"example.rs", "old_string":"one", "new_string":"two"}),
            ToolOutcome::new("permission denied marker".into(), true, None),
            "permission denied marker",
        ),
    ];
    for (name, args, result, expected) in cases {
        let mut app = TestApp::builder().build();
        assert!(app.run_lua(
            r#"require('smelt.plugins.lsp').setup({})
               require('smelt.plugins.notebook')
               require('smelt.plugins.grep')
               require('smelt.plugins.glob')"#
        ));
        app.set_terminal_size(100, 40);
        let mut history = protocol::history_from_messages(vec![
            user_message("old user"),
            assistant_message("old assistant"),
        ]);
        history.push(protocol::HistoryItem::Assistant(
            protocol::AssistantStep::with_invocations(
                None,
                None,
                Vec::new(),
                vec![protocol::ToolInvocation {
                    call_id: "tool".into(),
                    name: name.into(),
                    arguments: args.to_string(),
                    result,
                    elapsed_ms: None,
                    called_at_ms: None,
                    provider: None,
                }],
            ),
        ));
        for item in history {
            app.session_append_history(item);
        }
        app.set_context_token_baseline_for_harness(Some(500));
        assert!(app.run_lua(r#"smelt.cmd.run("compact")"#));
        app.dispatch_engine_event(protocol::EngineEvent::EngineAskResponse {
            id: app.pending_ask_id().expect("pending compaction"),
            message: Some(assistant_message("# Goal\ncontinue")),
            error: None,
        });
        app.drive_lua_tasks();
        assert!(app.run_lua(r#"smelt.transcript.fold({ kind = 'compacted' }, 'open')"#));
        let frame = app.render_to_frame().text();
        assert!(frame.contains(expected), "{name}: {frame}");
        let history = app.conversation_probe().transcript().history();
        let marker = history
            .block(*history.window().last().expect("compaction marker"))
            .unwrap();
        let serialized = serde_json::to_string(marker).unwrap();
        assert!(
            serialized.len() < 100_000,
            "{name}: checkpoint is {} bytes",
            serialized.len()
        );
        assert!(
            !serialized.contains("data_url"),
            "{name}: checkpoint retained attachment payload"
        );

        app.save_session_and_flush();
        let session_id = app.session_snapshot().id.clone();
        assert!(app.resume_session(&session_id));
        assert!(app.run_lua(r#"smelt.transcript.fold({ kind = 'compacted' }, 'open')"#));
        let resumed_frame = app.render_to_frame().text();
        assert!(
            resumed_frame.contains(expected),
            "resumed {name}: {resumed_frame}"
        );
    }
}

#[test]
fn auto_compaction_requests_frame_before_coalesced_response_clears_preview() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    app.set_context_window(Some(100));
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u1")));
    app.push_assistant_text("a1");
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u2")));
    app.start_turn(42);

    let messages = protocol::history_to_messages(&app.model_history());
    let (tx, _rx) = tokio::sync::oneshot::channel();
    {
        app.dispatch_host_call(engine::HostCall::PrepareRequest {
            turn_id: app.current_turn_id().expect("active request turn"),
            messages: smelt_kernel::PreparedRequestMessages::model_only(messages),
            estimated_tokens: 200,
            reply: tx,
        });
    }
    let ask_id = app
        .drain_engine_sends()
        .into_iter()
        .filter_map(|cmd| match cmd {
            protocol::UiCommand::EngineAsk(ask) => {
                assert!(ask.stream, "auto-compaction EngineAsk should stream");
                Some(ask.id)
            }
            _ => None,
        })
        .next_back()
        .expect("prepare-request compaction should issue EngineAsk");

    app.dispatch_engine_event(protocol::EngineEvent::EngineAskDelta {
        id: ask_id,
        delta: "# Goal\nstreamed before response".into(),
    });
    let response = protocol::EngineEvent::EngineAskResponse {
        id: ask_id,
        message: Some(protocol::Message::assistant(
            Some(protocol::Content::text("# Goal\nfinal summary")),
            None,
            None,
        )),
        error: None,
    };
    app.tui
        .dispatch_engine_event_in_render_loop_to(response, &mut std::io::sink());

    // The frame painted before the response took effect.
    let streamed_frame = app.presented_frame().text();
    assert!(
        streamed_frame.contains("compacting"),
        "frame: {streamed_frame}"
    );
    assert!(
        streamed_frame.lines().any(|line| line.trim() == "#"),
        "frame: {streamed_frame}"
    );

    assert!(app
        .conversation_probe()
        .transcript()
        .compaction_preview_id()
        .is_none());
}

#[test]
fn ordered_prepare_request_paints_transient_streaming_state() {
    let mut app = TestApp::builder().build();
    app.start_turn(42);
    app.set_terminal_size(80, 24);
    assert!(app.run_bundled_lua(
        r#"
        smelt.spawn(function()
            smelt.engine.ask({
                inherit = true,
                messages = { { role = "user", content = "summarize" } },
                on_delta = function(delta)
                    __smelt_internal.session._set_compaction_preview(delta)
                end,
            })
            __smelt_internal.session._set_compaction_preview(nil)
        end)
        "#
    ));
    app.drive_lua_tasks();
    let ask_id = app.pending_ask_id().expect("pending ask id");
    app.render_to_frame();

    let marker = "ordered prepare streaming marker";
    app.inject_engine(protocol::EngineEvent::EngineAskDelta {
        id: ask_id,
        delta: format!("# Goal\n{marker}"),
    })
    .expect("queue compaction preview delta");
    app.inject_engine(protocol::EngineEvent::EngineAskResponse {
        id: ask_id,
        message: Some(protocol::Message::assistant(
            Some(protocol::Content::text("# Goal\nfinal summary")),
            None,
            None,
        )),
        error: None,
    })
    .expect("queue compaction preview response");
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    assert!(
        app.inject_host_call(engine::HostCall::PrepareRequest {
            turn_id: app.current_turn_id().expect("active request turn"),
            messages: smelt_kernel::PreparedRequestMessages::new(Vec::new(), 0),
            estimated_tokens: 0,
            reply: tx,
        })
        .is_ok(),
        "queue prepare request"
    );

    let mut streamed_frames = Vec::new();
    while let Ok(output) = app.try_receive_engine_output() {
        app.tui
            .dispatch_engine_output_in_render_loop_to(output, &mut std::io::sink());
        streamed_frames.push(app.presented_frame().text());
    }

    assert!(
        streamed_frames
            .iter()
            .any(|frame| frame.contains("compacting")
                && frame.lines().any(|line| line.trim() == "#")),
        "ordered prepare request skipped the transient frame: {streamed_frames:#?}"
    );
    app.drive_lua_tasks();
    assert!(
        app.conversation_probe()
            .transcript()
            .compaction_preview_id()
            .is_none(),
        "final response should clear the transient preview"
    );
    app.wait_for_project_context();
    assert!(matches!(
        rx.try_recv().expect("prepare request reply").decision,
        smelt_kernel::RequestDecision::Continue
    ));
}

#[test]
fn auto_compaction_does_not_recompact_checkpoint_summary_without_new_old_groups() {
    let mut app = compacting_app(false);

    let mut first = prepare_request_at(&mut app, 200);
    let ask_id = *sent_compaction_ids(&mut app)
        .last()
        .expect("first prepare request should compact");
    answer_ask(&mut app, ask_id, "# Goal\nsummary");
    assert!(matches!(
        first.try_recv().expect("first prepare reply").decision,
        smelt_kernel::RequestDecision::ReplaceHistory(_)
    ));
    let checkpoint = app
        .conversation_probe()
        .session()
        .checkpoint
        .as_ref()
        .expect("checkpoint installed");
    assert!(checkpoint.tokens_after_estimate.is_some());
    assert_eq!(
        checkpoint.tokens_after_estimate_history_len,
        Some(app.session_message_count())
    );

    let mut second = prepare_request_at(&mut app, 200);
    let sent = sent_compaction_ids(&mut app);
    assert!(
        sent.is_empty(),
        "second prepare re-entered compaction: {sent:?}"
    );
    assert!(matches!(
        second.try_recv().expect("second prepare reply").decision,
        smelt_kernel::RequestDecision::Continue
    ));
}

/// Auto-compacts at 80 tokens. With compact_ahead, the cold lead is 10 tokens.
fn compacting_app(ahead: bool) -> TestApp {
    let mut app = TestApp::builder().build();
    app.start_turn(42);
    let mut settings = app.core_probe().config.settings.clone();
    settings.auto_compact = true;
    settings.compact_threshold = 0.8;
    settings.compact_keep_recent_groups = 1.0;
    settings.compact_ahead = ahead;
    app.set_settings_for_harness(settings);
    app.set_context_window(Some(100));
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u1")));
    app.push_assistant_text("a1");
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u2")));
    app
}

fn prepare_request_at(
    app: &mut TestApp,
    estimated_tokens: u32,
) -> tokio::sync::oneshot::Receiver<engine::RequestReply> {
    let messages = protocol::history_to_messages(&app.model_history());
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dispatch_host_call(engine::HostCall::PrepareRequest {
        turn_id: app.current_turn_id().expect("active request turn"),
        messages: smelt_kernel::PreparedRequestMessages::model_only(messages),
        estimated_tokens,
        reply: tx,
    });
    app.drive_lua_tasks();
    rx
}

/// Compaction requests sent since the last call.
fn sent_compaction_ids(app: &mut TestApp) -> Vec<u64> {
    app.drain_engine_sends()
        .into_iter()
        .filter_map(|cmd| match cmd {
            protocol::UiCommand::EngineAsk(ask)
                if matches!(ask.reply, protocol::AskReply::Summary { .. }) =>
            {
                Some(ask.id)
            }
            _ => None,
        })
        .collect()
}

#[test]
fn an_unattended_session_compacts_when_automatic_compaction_is_off() {
    for (unattended, compactions) in [(false, 0), (true, 1)] {
        let mut app = compacting_app(false);
        let mut settings = app.core_probe().config.settings.clone();
        settings.auto_compact = false;
        settings.unattended = unattended;
        app.set_settings_for_harness(settings);
        let _reply = prepare_request_at(&mut app, 90);
        assert_eq!(sent_compaction_ids(&mut app).len(), compactions);
    }
}

fn answer_ask(app: &mut TestApp, id: u64, summary: &str) {
    app.dispatch_engine_event(protocol::EngineEvent::EngineAskResponse {
        id,
        message: Some(protocol::Message::assistant(
            Some(protocol::Content::text(summary)),
            None,
            None,
        )),
        error: None,
    });
    app.drive_lua_tasks();
}

fn model_texts(app: &TestApp) -> Vec<String> {
    app.model_history_messages()
        .iter()
        .filter_map(|message| message.content.as_ref().map(|c| c.as_text().to_string()))
        .collect()
}

fn decision(
    rx: &mut tokio::sync::oneshot::Receiver<engine::RequestReply>,
) -> Option<smelt_kernel::RequestDecision> {
    rx.try_recv().ok().map(|reply| reply.decision)
}

fn proceeds(rx: &mut tokio::sync::oneshot::Receiver<engine::RequestReply>) -> bool {
    matches!(decision(rx), Some(smelt_kernel::RequestDecision::Continue))
}

fn installs(rx: &mut tokio::sync::oneshot::Receiver<engine::RequestReply>) -> bool {
    matches!(
        decision(rx),
        Some(smelt_kernel::RequestDecision::ReplaceHistory(_))
    )
}

#[test]
fn threshold_without_a_head_start_waits_in_foreground() {
    for enabled in [false, true] {
        let mut app = compacting_app(enabled);
        assert!(proceeds(&mut prepare_request_at(
            &mut app,
            if enabled { 69 } else { 79 }
        )));
        assert!(sent_compaction_ids(&mut app).is_empty());
        let mut due = prepare_request_at(&mut app, 80);
        assert!(matches!(
            due.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        let [id] = sent_compaction_ids(&mut app)[..] else {
            panic!("one foreground ask")
        };
        answer_ask(&mut app, id, "summary");
        assert!(installs(&mut due));
    }
}

#[test]
fn ready_background_summary_installs_and_keeps_later_messages() {
    let mut app = compacting_app(true);
    assert!(proceeds(&mut prepare_request_at(&mut app, 70)));
    let [ask_id] = sent_compaction_ids(&mut app)[..] else {
        panic!("one background summary starts before the threshold");
    };
    answer_ask(&mut app, ask_id, "# Goal\nbackground summary");

    app.push_assistant_text("a2");
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u3")));
    assert!(installs(&mut prepare_request_at(&mut app, 99)));
    assert!(sent_compaction_ids(&mut app).is_empty());
    let texts = model_texts(&app);
    assert!(texts[0].contains("background summary"), "{texts:?}");
    assert_eq!(texts[1..], ["u2", "a2", "u3"]);
}

#[test]
fn running_background_summary_is_awaited_at_the_ceiling() {
    let mut app = compacting_app(true);
    let _start = prepare_request_at(&mut app, 70);
    let [ask_id] = sent_compaction_ids(&mut app)[..] else {
        panic!("one background summary starts before the threshold");
    };

    assert!(proceeds(&mut prepare_request_at(&mut app, 89)));
    let mut due = prepare_request_at(&mut app, 90);
    assert!(sent_compaction_ids(&mut app).is_empty());
    assert!(
        decision(&mut due).is_none(),
        "request waits for the summary"
    );

    answer_ask(&mut app, ask_id, "# Goal\nbackground summary");
    assert!(installs(&mut due));
}

#[test]
fn background_summary_serves_the_next_turn() {
    let mut app = compacting_app(true);
    let _start = prepare_request_at(&mut app, 70);
    let [ask_id] = sent_compaction_ids(&mut app)[..] else {
        panic!("one background summary starts before the threshold");
    };
    app.push_assistant_text("a2");
    assert!(app.finish_turn());
    answer_ask(&mut app, ask_id, "# Goal\nbackground summary");

    app.start_turn(43);
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u3")));
    assert!(installs(&mut prepare_request_at(&mut app, 99)));
    assert!(sent_compaction_ids(&mut app).is_empty());
    let texts = model_texts(&app);
    assert!(texts[0].contains("background summary"), "{texts:?}");
    assert_eq!(texts[1..], ["u2", "a2", "u3"]);
}

#[test]
fn cancelled_wait_leaves_background_summary_for_the_next_turn() {
    let mut app = compacting_app(true);
    let _start = prepare_request_at(&mut app, 70);
    let [ask_id] = sent_compaction_ids(&mut app)[..] else {
        panic!("one background summary starts before the threshold");
    };
    let _waiting = prepare_request_at(&mut app, 90);
    app.discard_turn(crate::app::TurnEnd::Cancelled);

    app.start_turn(43);
    let mut due = prepare_request_at(&mut app, 90);
    assert!(
        sent_compaction_ids(&mut app).is_empty(),
        "the summary keeps running"
    );
    answer_ask(&mut app, ask_id, "# Goal\nbackground summary");
    assert!(installs(&mut due));
}

#[test]
fn unavailable_background_summary_can_start_when_history_grows() {
    let mut app = compacting_app(true);
    let mut settings = app.core_probe().config.settings.clone();
    settings.compact_keep_recent_groups = 3.0;
    app.set_settings_for_harness(settings);
    app.set_context_window(Some(100));
    assert!(proceeds(&mut prepare_request_at(&mut app, 70)));
    assert!(sent_compaction_ids(&mut app).is_empty());
    app.push_assistant_text("a2");
    assert!(proceeds(&mut prepare_request_at(&mut app, 71)));
    assert_eq!(sent_compaction_ids(&mut app).len(), 1);
}

#[test]
fn failed_background_summary_restarts_on_the_next_request() {
    let mut app = compacting_app(true);
    let _start = prepare_request_at(&mut app, 70);
    let [ask_id] = sent_compaction_ids(&mut app)[..] else {
        panic!("one background summary starts before the threshold");
    };
    app.dispatch_engine_event(protocol::EngineEvent::EngineAskResponse {
        id: ask_id,
        message: None,
        error: Some(protocol::ModelError {
            kind: protocol::ModelErrorKind::Network,
            message: "connection reset".into(),
        }),
    });
    app.drive_lua_tasks();

    assert!(proceeds(&mut prepare_request_at(&mut app, 71)));
    assert_eq!(sent_compaction_ids(&mut app).len(), 1);
}

#[test]
fn compaction_logs_follow_one_job_without_message_contents() {
    thread_local! {
        static EVENTS: std::cell::RefCell<Vec<serde_json::Value>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    protocol::log::set_sink(|record| {
        if record.event == "compaction" {
            EVENTS.with_borrow_mut(|events| events.push(record.data.clone()));
        }
    });
    let mut app = compacting_app(true);
    let session = app.session_snapshot().id;
    let _start = prepare_request_at(&mut app, 70);
    let [id] = sent_compaction_ids(&mut app)[..] else {
        panic!("one summary")
    };
    answer_ask(&mut app, id, "private summary");
    assert!(installs(&mut prepare_request_at(&mut app, 80)));
    let events = EVENTS.take();
    for data in &events {
        assert_eq!(data["ask_id"], id);
        assert_eq!(data["session_id"], session);
        assert_eq!(data["kind"], "ahead");
        assert!(!data.to_string().contains("private summary"));
    }
    let phases: Vec<_> = events
        .iter()
        .map(|e| e["phase"].as_str().unwrap())
        .collect();
    assert_eq!(phases, ["started", "ready", "installed"]);
    assert_eq!(events[0]["started_tokens"], 70);
    assert_eq!(events[2]["trigger_tokens"], 80);
    assert_eq!(events[2]["context_estimate"]["total_context_tokens"], 80);
    assert_eq!(events[2]["ready_at_trigger"], true);
    assert!(events[2]["wait_ms"].is_number());
}

#[test]
fn context_recovery_reuses_a_matching_background_summary() {
    for ready in [false, true] {
        let mut app = compacting_app(true);
        let _start = prepare_request_at(&mut app, 70);
        let [id] = sent_compaction_ids(&mut app)[..] else {
            panic!("one summary")
        };
        if ready {
            answer_ask(&mut app, id, "summary");
        }
        app.push_assistant_text("later");
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        app.dispatch_host_call(engine::HostCall::RecoverFromContextLimit {
            turn_id: app.current_turn_id().unwrap(),
            messages: protocol::history_to_messages(&app.model_history()),
            reply: tx,
        });
        app.drive_lua_tasks();
        assert!(sent_compaction_ids(&mut app).is_empty());
        if !ready {
            answer_ask(&mut app, id, "summary");
        }
        assert!(installs(&mut rx));
        assert_eq!(model_texts(&app)[1..], ["u2", "later"]);
    }
}

#[test]
fn context_recovery_keeps_unrelated_history_out_of_the_session() {
    let mut app = compacting_app(true);
    let _start = prepare_request_at(&mut app, 70);
    let [id] = sent_compaction_ids(&mut app)[..] else {
        panic!("one summary")
    };
    answer_ask(&mut app, id, "live summary");
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    app.dispatch_host_call(engine::HostCall::RecoverFromContextLimit {
        turn_id: app.current_turn_id().unwrap(),
        messages: vec![
            user_message("other"),
            assistant_message("reply"),
            user_message("recent"),
        ],
        reply: tx,
    });
    let [fresh] = sent_compaction_ids(&mut app)[..] else {
        panic!("fresh summary")
    };
    answer_ask(&mut app, fresh, "other summary");
    let Some(smelt_kernel::RequestDecision::Replace(messages)) = decision(&mut rx) else {
        panic!("detached replacement")
    };
    assert_eq!(messages[1], user_message("recent"));
    assert_eq!(model_texts(&app), ["u1", "a1", "u2"]);

    assert!(installs(&mut prepare_request_at(&mut app, 80)));
    assert!(sent_compaction_ids(&mut app).is_empty());
    assert!(model_texts(&app)[0].contains("live summary"));
}

#[test]
fn compact_ahead_learns_per_profile_and_bounds_the_lead() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
        local clock, store = 0, smelt.state.persistent('compact_prediction')
        local function predictor()
            return require('smelt.compact_prediction').new(
                function() return clock end, {}, store)
        end
        local p = predictor()
        p.duration('slow', 100000)
        p.duration('fast', 20000)
        for i = 0, 10 do
            clock = i * 100000
            p.lead('main', 'slow', i * 10000, 400000)
        end
        local resumed = predictor()
        local learned = resumed.lead('main', 'slow', 0, 400000)
        assert(learned < 25000 and learned > 0)
        assert(resumed.lead('main', 'fast', 0, 400000) < learned)
        assert(resumed.lead('other', 'slow', 0, 400000) == 25000)
        assert(resumed.lead('main', 'slow', 0, 10000) <= 2500)
        "#,
    ));
}

#[test]
fn compact_ahead_prefers_the_summary_times_of_its_own_session() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
        local store = smelt.state.persistent('compact_prediction')
        store:set('growth:main', { 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1 })
        local function predictor()
            return require('smelt.compact_prediction').new(
                function() return 0 end, {}, store)
        end
        local long, short = predictor(), predictor()
        long.duration('summary', 300000)
        for _ = 1, 5 do short.duration('summary', 50000) end

        local function lead(p) return p.lead('main', 'summary', 0, 400000) end
        local shared = lead(predictor())
        assert(lead(short) == shared)
        assert(lead(long) > shared)

        for _ = 1, 3 do long.duration('summary', 50000) end
        assert(lead(long) == shared)

        long.duration('summary', 300000)
        long.duration('summary', 300000)
        assert(lead(long) > shared)
        long.reset_session()
        assert(lead(long) == shared)
        "#,
    ));
}

#[test]
fn rewind_cancels_a_running_background_summary() {
    let mut app = compacting_app(true);
    let _start = prepare_request_at(&mut app, 70);
    let [ask_id] = sent_compaction_ids(&mut app)[..] else {
        panic!("one summary")
    };
    assert!(app.finish_turn());
    app.rewind_to_start();
    app.drive_lua_tasks();
    assert!(app.drain_engine_sends().iter().any(|cmd| matches!(cmd,
        protocol::UiCommand::CancelAsk { id } if *id == ask_id
    )));
}

#[test]
fn rewind_discards_background_summary() {
    let mut app = compacting_app(true);
    let _start = prepare_request_at(&mut app, 70);
    let [ask_id] = sent_compaction_ids(&mut app)[..] else {
        panic!("one background summary starts before the threshold");
    };
    answer_ask(&mut app, ask_id, "# Goal\nbackground summary");

    assert!(app.finish_turn());
    app.rewind_to_start();
    app.start_turn(43);
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("v1")));
    app.push_assistant_text("b1");
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("v2")));
    let mut due = prepare_request_at(&mut app, 85);
    assert!(decision(&mut due).is_none());
    assert_eq!(
        sent_compaction_ids(&mut app).len(),
        1,
        "rewound history summarizes afresh"
    );
}

#[test]
fn engine_ask_delta_callbacks_can_update_compaction_preview_from_dispatch() {
    let mut app = TestApp::builder().build();
    assert!(app.run_bundled_lua(
        r#"
        smelt.spawn(function()
            smelt.engine.ask({
                inherit = true,
                messages = { { role = "user", content = "summarize" } },
                on_delta = function(delta)
                    __smelt_internal.session._set_compaction_preview(delta)
                end,
            })
        end)
        "#
    ));
    app.drive_lua_tasks();
    let ask_id = app.pending_ask_id().expect("pending ask id");

    app.dispatch_engine_event(protocol::EngineEvent::EngineAskDelta {
        id: ask_id,
        delta: "# Goal\nstream the summary".into(),
    });

    app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
    app.render_to_frame();
    let preview_id = app
        .conversation_probe()
        .transcript()
        .compaction_preview_id()
        .expect("compaction preview id");
    assert!(matches!(
        app.conversation_probe().transcript().history().block(preview_id),
        Some(smelt_transcript::transcript_model::Block::CompactionPreview { summary })
            if summary == "# Goal\nstream the summary"
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timed_render_loop_shows_compaction_preview_only_while_following_tail() {
    use crossterm::event::{MouseEvent, MouseEventKind};

    for scrolled_up in [false, true] {
        let mut app = TestApp::builder().build();
        app.set_terminal_size(80, 24);
        app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u1")));
        app.push_assistant_text("a1");
        for index in 0..40 {
            app.push_user_block(&format!("transcript row {index}: {}", "content ".repeat(8)));
            app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
                content: format!("assistant row {index}: {}", "response ".repeat(8)).into(),
            });
        }
        app.set_context_token_baseline_for_harness(Some(500));
        app.follow_transcript_tail();
        app.render_to_frame();

        assert!(app.run_lua(r#"smelt.cmd.run("compact")"#));
        let ask_id = app
            .pending_ask_id()
            .expect("/compact registered ask callback");

        if scrolled_up {
            let viewport = app
                .transcript_window()
                .viewport
                .expect("rendered transcript viewport");
            for _ in 0..6 {
                app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollUp,
                    column: viewport.rect.x.saturating_add(2),
                    row: viewport.rect.y.saturating_add(2),
                    modifiers: KeyModifiers::NONE,
                })));
                app.render_to_frame();
            }
            assert!(
                !app.transcript_window().following_tail,
                "wheel input should pin the transcript before streaming"
            );
        } else {
            assert!(app.transcript_window().following_tail);
        }

        let marker = "render-loop preview marker";
        let frames = app.run_scripted_render_loop([
            SourceEvent::Tick(20),
            SourceEvent::engine(protocol::EngineEvent::EngineAskDelta {
                id: ask_id,
                delta: "# Goal\n".into(),
            }),
            SourceEvent::Tick(20),
            SourceEvent::engine(protocol::EngineEvent::EngineAskDelta {
                id: ask_id,
                delta: marker.into(),
            }),
            SourceEvent::Tick(crate::app::test_harness::STREAM_REVEAL_LIMIT.as_millis() as u64),
            SourceEvent::engine(protocol::EngineEvent::EngineAskResponse {
                id: ask_id,
                message: Some(protocol::Message::assistant(
                    Some(protocol::Content::text("# Goal\nfinal checkpoint")),
                    None,
                    None,
                )),
                error: None,
            }),
        ]);
        let preview_frames: Vec<_> = frames
            .iter()
            .map(|frame| (frame.kind, frame.snapshot.text()))
            .filter(|(_, frame)| frame.contains(marker))
            .collect();

        if scrolled_up {
            assert!(
                preview_frames.is_empty(),
                "pinned transcript should not jump to the preview: {preview_frames:?}"
            );
            assert!(
                !app.transcript_window().following_tail,
                "streaming preview should preserve the pinned viewport"
            );
        } else {
            assert!(
                preview_frames.iter().any(|(kind, frame)| {
                    *kind == RenderLoopFrameKind::Normal && frame.contains("compacting")
                }),
                "no normal frame rendered the streaming preview body: {frames:#?}"
            );
        }
        assert!(
            app.conversation_probe()
                .transcript()
                .compaction_preview_id()
                .is_none(),
            "response should replace the transient preview"
        );
        assert!(app.run_lua(r#"assert(smelt.session.status().context.state == "ready")"#));
    }
}

#[test]
fn wheel_scroll_moves_while_compaction_preview_streams() {
    use crossterm::event::{MouseEvent, MouseEventKind};

    let mut app = TestApp::builder().build();
    app.set_terminal_size(80, 24);
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u1")));
    app.push_assistant_text("a1");
    for index in 0..40 {
        app.push_user_block(&format!("transcript row {index}: {}", "content ".repeat(8)));
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: format!("assistant row {index}: {}", "response ".repeat(8)).into(),
        });
    }
    app.set_context_token_baseline_for_harness(Some(500));
    app.follow_transcript_tail();
    app.render_to_frame();

    assert!(app.run_lua(r#"smelt.cmd.run("compact")"#));
    let ask_id = app
        .pending_ask_id()
        .expect("/compact registered ask callback");
    app.dispatch_engine_event(protocol::EngineEvent::EngineAskDelta {
        id: ask_id,
        delta: (1..=20)
            .map(|line| format!("summary line {line}"))
            .collect::<Vec<_>>()
            .join("\n"),
    });
    app.render_to_frame();

    let viewport = app
        .transcript_window()
        .viewport
        .expect("rendered transcript viewport");
    // Rows above the view can be measured while it streams, which moves
    // `scroll_top` without moving the content, so the content is the measure.
    let screen_row_of_top_block = |app: &mut TestApp| {
        let scroll_top = app.tui.transcript_scroll_top();
        app.tui
            .conversation
            .transcript()
            .visible_block_layout()
            .map(|(block, start, _)| (block, start as i64 - scroll_top as i64))
            .collect::<Vec<_>>()
    };
    for (step, distance) in [1, 2, 2, 3, 3, 3].into_iter().enumerate() {
        app.feed_one(SourceEvent::Tick(20));
        let before = screen_row_of_top_block(&mut app);
        app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: viewport.rect.x.saturating_add(2),
            row: viewport.rect.y.saturating_add(2),
            modifiers: KeyModifiers::NONE,
        })));
        app.dispatch_engine_event(protocol::EngineEvent::EngineAskDelta {
            id: ask_id,
            delta: format!(" streaming-{step}"),
        });
        app.render_to_frame();

        let after = screen_row_of_top_block(&mut app);
        let (block, row) = before[0];
        let moved = after
            .iter()
            .find(|(id, _)| *id == block)
            .map(|(_, after)| after - row);
        assert_eq!(
            moved,
            Some(distance),
            "wheel step {step} moves the content down {distance} rows while the preview streams"
        );
        assert!(!app.transcript_window().following_tail);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_engine_responses_compaction_streams_preview_before_response() {
    use std::sync::Arc;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    fn sse(events: &[&str]) -> String {
        events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect()
    }

    // Codex and OpenAI share the OpenAI Responses wire parser. Use OpenAI
    // identity here so the test does not depend on developer OAuth credentials.
    let first_events = sse(&[
        r#"{"type":"response.created","response":{"id":"resp_compaction","status":"in_progress","output":[]}}"#,
        r#"{"type":"response.output_item.added","output_index":0,"item":{"id":"msg_compaction","type":"message","status":"in_progress","role":"assistant","content":[]}}"#,
        r##"{"type":"response.output_text.delta","item_id":"msg_compaction","output_index":0,"content_index":0,"delta":"# Goal\nlive compaction marker"}"##,
    ]);
    let remaining_events = sse(&[
        r#"{"type":"response.output_text.delta","item_id":"msg_compaction","output_index":0,"content_index":0,"delta":" completed"}"#,
        r##"{"type":"response.output_text.done","item_id":"msg_compaction","output_index":0,"content_index":0,"text":"# Goal\nlive compaction marker completed"}"##,
        r##"{"type":"response.output_item.done","output_index":0,"item":{"id":"msg_compaction","type":"message","status":"completed","role":"assistant","content":[{"type":"output_text","text":"# Goal\nlive compaction marker completed","annotations":[]}]}}"##,
        r##"{"type":"response.completed","response":{"id":"resp_compaction","status":"completed","output":[{"id":"msg_compaction","type":"message","status":"completed","role":"assistant","content":[{"type":"output_text","text":"# Goal\nlive compaction marker completed","annotations":[]}]}],"usage":{"input_tokens":100,"output_tokens":5,"total_tokens":105}}}"##,
    ]);
    let full_len = first_events.len() + remaining_events.len();

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock provider");
    let address = listener.local_addr().expect("mock provider address");
    let (first_chunk_tx, first_chunk_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept provider request");
        let request = read_json_request(&mut stream).await;
        assert_eq!(request["stream"], true, "compaction request must stream");
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {full_len}\r\nConnection: close\r\n\r\n"
        );
        stream
            .write_all(headers.as_bytes())
            .await
            .expect("write response headers");
        stream
            .write_all(first_events.as_bytes())
            .await
            .expect("write first stream chunk");
        stream.flush().await.expect("flush first stream chunk");
        let _ = first_chunk_tx.send(request);
        let _ = release_rx.await;
        stream
            .write_all(remaining_events.as_bytes())
            .await
            .expect("write final stream chunk");
        stream.flush().await.expect("flush final stream chunk");
    });

    let engine_cwd = tempfile::tempdir().expect("create engine cwd");
    let engine = engine::start(
        engine::EngineConfig::new(
            engine_cwd.path().to_path_buf(),
            Arc::new(protocol::clock::RealClock),
        ),
        Box::new(smelt_kernel::NoTools),
    );
    let mut app = TestApp::builder()
        .with_cwd(engine_cwd.path())
        .with_engine(engine)
        .build();
    app.set_terminal_size(80, 24);
    app.use_model(smelt_core::config::ResolvedModel {
        key: "mock/compact".into(),
        provider_name: "mock".into(),
        model_name: "compact".into(),
        display_name: None,
        api_base: format!("http://{address}"),
        api_key_env: String::new(),
        provider_type: "openai".into(),
        config: protocol::ModelConfig::default(),
        catalog: protocol::ModelCatalogMetadata {
            default_reasoning_effort: Some(protocol::ReasoningEffort::Medium),
            supported_reasoning_efforts: vec![
                protocol::ReasoningEffort::Medium,
                protocol::ReasoningEffort::Max,
            ],
            ..Default::default()
        },
        agent: None,
    });
    assert!(app.run_lua(r#"smelt.reasoning.set("max")"#));
    for item in cache_sensitive_history() {
        app.session_append_history(item);
    }
    app.set_context_token_baseline_for_harness(Some(500));
    app.follow_transcript_tail();
    app.render_to_frame();
    assert!(app.run_lua(r#"smelt.cmd.run("compact")"#));

    let waiting_frame = app.render_to_frame().text();
    assert!(
        waiting_frame.contains("compacting"),
        "frame: {waiting_frame}"
    );
    assert!(
        !waiting_frame.contains("live compaction marker"),
        "provider delta arrived before the waiting frame: {waiting_frame}"
    );

    let request = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, first_chunk_rx)
        .await
        .expect("provider did not receive compaction request")
        .expect("mock provider stopped before first chunk");
    assert_eq!(request["reasoning"]["effort"], "max");
    assert_eq!(
        request["input"][1],
        serde_json::json!({
            "type": "reasoning",
            "encrypted_content": "synthetic-encrypted-reasoning",
            "content": null,
            "summary": [],
        })
    );
    assert_eq!(request["input"][2]["type"], "function_call");
    assert_eq!(request["input"][3]["type"], "function_call_output");

    let mut terminal_output = Vec::new();
    let mut streamed_frame = None;
    tokio::time::timeout(smelt_test_support::wait::WATCHDOG, async {
        while streamed_frame.is_none() {
            let output = app
                .tui
                .core
                .engine
                .recv_output()
                .await
                .expect("engine stopped while compaction streamed");
            // Provider output arrives over the network, spaced like real streaming.
            app.clock
                .advance(crate::app::render_loop::CONTINUATION_FRAME_INTERVAL);
            let is_delta = matches!(
                output,
                engine::EngineOutput::Event(protocol::EngineEvent::EngineAskDelta { .. })
            );
            let output_len_before = terminal_output.len();
            app.tui
                .dispatch_selected_engine_output_in_render_loop_to(output, &mut terminal_output);
            if is_delta {
                assert!(
                    terminal_output.len() > output_len_before,
                    "selected compaction delta did not paint the terminal"
                );
                streamed_frame = Some(app.presented_frame().text());
            }
        }
    })
    .await
    .expect("engine did not emit compaction delta");

    let frame = streamed_frame.expect("streaming frame");
    assert!(frame.contains("compacting"), "frame: {frame}");
    assert!(!frame.contains("live compaction marker"), "frame: {frame}");
    app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
    let next_iteration_frame = app.render_to_frame().text();
    assert!(
        next_iteration_frame.contains("live compaction marker"),
        "next event-loop frame: {next_iteration_frame}"
    );

    let _ = release_tx.send(());
    server.await.expect("mock provider server");
}

fn one_shot_response(id: &str, text: &str, input_tokens: u32) -> String {
    let message_id = format!("{id}_message");
    let events = [
        serde_json::json!({
            "type": "response.created",
            "response": { "id": id, "status": "in_progress", "output": [] }
        }),
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": message_id,
                "type": "message",
                "status": "in_progress",
                "role": "assistant",
                "content": []
            }
        }),
        serde_json::json!({
            "type": "response.output_text.delta",
            "item_id": message_id,
            "output_index": 0,
            "content_index": 0,
            "delta": text
        }),
        serde_json::json!({
            "type": "response.output_text.done",
            "item_id": message_id,
            "output_index": 0,
            "content_index": 0,
            "text": text
        }),
        serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": message_id,
                "type": "message",
                "status": "completed",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": text, "annotations": [] }]
            }
        }),
        serde_json::json!({
            "type": "response.completed",
            "response": {
                "id": id,
                "status": "completed",
                "output": [{
                    "id": message_id,
                    "type": "message",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": text, "annotations": [] }]
                }],
                "usage": {
                    "input_tokens": input_tokens,
                    "output_tokens": 3,
                    "total_tokens": input_tokens + 3
                }
            }
        }),
    ];
    events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_engine_context_failure_can_continue_with_archived_history() {
    use std::sync::Arc;
    use tokio::{io::AsyncWriteExt, net::TcpListener};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_json_request(&mut stream).await;
        assert_eq!(request["model"], "smaller");
        assert!(asks_for_summary(&request.to_string()));
        let body = r#"{"error":{"code":"context_length_exceeded","message":"maximum context length exceeded"}}"#;
        stream.write_all(format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_json_request(&mut stream).await;
        assert_eq!(request["model"], "smaller");
        let text = request.to_string();
        assert!(text.contains("history-archives"), "{text}");
        assert!(text.contains("CURRENT_TASK"), "{text}");
        assert!(!text.contains("OLD_HISTORY"), "{text}");
        assert!(!asks_for_summary(&text), "{text}");
        write_response(
            &mut stream,
            &one_shot_response("resp_archive", "continued from archive", 100),
        )
        .await;
    });
    let cwd = tempfile::tempdir().unwrap();
    let config = cwd.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("early.lua"),
        r#"smelt.builtins.disable({ plugins = { "title", "predict" } })"#,
    )
    .unwrap();
    let engine = engine::start(
        engine::EngineConfig::new(
            cwd.path().to_path_buf(),
            Arc::new(protocol::clock::RealClock),
        ),
        Box::new(smelt_kernel::NoTools),
    );
    let mut app = TestApp::builder()
        .with_cwd(cwd.path())
        .with_config_dir(&config)
        .with_engine(engine)
        .build();
    app.set_terminal_size(100, 30);
    let model = smelt_core::config::ResolvedModel {
        key: "mock/larger".into(),
        provider_name: "mock".into(),
        model_name: "larger".into(),
        display_name: None,
        api_base: format!("http://{address}"),
        api_key_env: String::new(),
        provider_type: "openai".into(),
        config: protocol::ModelConfig {
            context_window: Some(1_000_000),
            ..Default::default()
        },
        catalog: protocol::ModelCatalogMetadata::default(),
        agent: None,
    };
    app.use_model(model.clone());
    let mut smaller = model.clone();
    smaller.key = "mock/smaller".into();
    smaller.model_name = "smaller".into();
    smaller.config.context_window = Some(128_000);
    app.set_available_models(vec![model, smaller]);
    for _ in 0..10 {
        app.commit_request_history_item(
            protocol::HistoryItem::user(protocol::Content::text(format!(
                "OLD_HISTORY {}",
                "x".repeat(64_000)
            ))),
            None,
        );
    }
    assert!(app.run_lua(r#"smelt.cmd.run('model', {'mock/smaller'})"#));
    app.set_context_window(Some(128_000));
    let source = app.session_snapshot().id;
    app.start_submitted_turn("CURRENT_TASK");
    let mut terminal_output = Vec::new();
    for stage in 0..2 {
        tokio::time::timeout(smelt_test_support::wait::WATCHDOG, async {
            loop {
                tokio::select! {
                    output = app.tui.core.engine.recv_output() => {
                        let output = output.expect("engine output");
                        let complete = matches!(&output, engine::EngineOutput::Event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete { .. })));
                        app.tui.dispatch_selected_engine_output_in_render_loop_to(output, &mut terminal_output);
                        if complete { break; }
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(1)) => {
                        while let Some(event) = app.try_recv_app_event() { app.handle_app_event(event); }
                        app.tui.drain_persist_reports();
                        app.drain_idle_work();
                        app.pump_lua();
                        app.drive_lua_tasks();
                    }
                }
            }
        }).await.unwrap_or_else(|_| panic!("stage {stage} timed out: {}", app.render_to_frame().text()));
        if stage == 0 {
            app.drive_lua_tasks();
            assert_eq!(app.session_snapshot().id, source);
            let frame = app.render_to_frame().text();
            assert!(frame.contains("archive and continue"), "{frame}");
            assert!(!app.agent_running());
            app.pass_dialog_key_guard();
            app.press(KeyCode::Down);
            app.press(KeyCode::Down);
            app.press(KeyCode::Enter);
        }
    }
    server.await.unwrap();
    assert_ne!(app.session_snapshot().id, source);
    assert_eq!(
        app.core_probe().config.active_model().unwrap().key,
        "mock/smaller"
    );
    assert!(app
        .render_to_frame()
        .text()
        .contains("continued from archive"));
}

async fn write_response(stream: &mut tokio::net::TcpStream, body: &str) {
    use tokio::io::AsyncWriteExt;
    let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
    stream
        .write_all(response.as_bytes())
        .await
        .expect("write one-shot response");
    stream.shutdown().await.expect("shutdown response");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_engine_one_shot_auto_compaction_preserves_lifecycle() {
    use std::sync::Arc;
    use tokio::net::TcpListener;

    fn compacted_block_count(app: &TestApp) -> usize {
        let history = app.conversation_probe().transcript().history();
        (0..history.window().len())
            .filter(|index| {
                history
                    .block_id_at(*index)
                    .and_then(|id| history.block_kind(id))
                    == Some("compacted")
            })
            .count()
    }

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock provider");
    let address = listener.local_addr().expect("mock provider address");
    let summary = [
        "SUMMARY_HEAD_MUST_BE_CAPPED",
        "summary line 02",
        "summary line 03",
        "summary line 04",
        "summary line 05",
        "summary line 06",
        "summary line 07",
        "summary line 08",
        "summary line 09",
        "summary line 10",
        "summary line 11",
        "SUMMARY_TAIL_MUST_BE_VISIBLE",
    ]
    .join("\n");
    let server_summary = summary.clone();
    let server = tokio::spawn(async move {
        for request_index in 0..2 {
            let (mut stream, _) = listener.accept().await.expect("accept provider request");
            let request = read_json_request(&mut stream).await;
            let request_text = request.to_string();
            let (id, content, input_tokens) = if request_index == 0 {
                assert!(
                    asks_for_summary(&request_text),
                    "first request should compact context: {request_text}"
                );
                ("resp_compaction", server_summary.as_str(), 120)
            } else {
                assert!(
                    request_text.contains("SUMMARY_TAIL_MUST_BE_VISIBLE"),
                    "foreground request should use checkpointed model history: {request_text}"
                );
                assert!(
                    !request_text.contains("old user 1"),
                    "foreground request should omit the compacted prefix: {request_text}"
                );
                ("resp_foreground", "foreground complete", 55)
            };
            write_response(&mut stream, &one_shot_response(id, content, input_tokens)).await;
        }
        if let Ok(Ok((mut stream, _))) =
            tokio::time::timeout(std::time::Duration::from_millis(500), listener.accept()).await
        {
            let request = read_json_request(&mut stream).await;
            panic!("unexpected third provider request: {request}");
        }
    });

    let engine_cwd = tempfile::tempdir().expect("create engine cwd");
    let config_dir = engine_cwd.path().join("config");
    std::fs::create_dir_all(&config_dir).expect("create test config");
    std::fs::write(
        config_dir.join("early.lua"),
        r#"smelt.builtins.disable({ plugins = { "title", "predict" } })"#,
    )
    .expect("write early init");
    let engine = engine::start(
        engine::EngineConfig::new(
            engine_cwd.path().to_path_buf(),
            Arc::new(protocol::clock::RealClock),
        ),
        Box::new(smelt_kernel::NoTools),
    );
    let mut app = TestApp::builder()
        .with_cwd(engine_cwd.path())
        .with_config_dir(&config_dir)
        .with_engine(engine)
        .build();
    app.set_terminal_size(80, 24);
    app.use_model(smelt_core::config::ResolvedModel {
        key: "mock/compact".into(),
        provider_name: "mock".into(),
        model_name: "compact".into(),
        display_name: None,
        api_base: format!("http://{address}"),
        api_key_env: String::new(),
        provider_type: "openai".into(),
        config: protocol::ModelConfig::default(),
        catalog: protocol::ModelCatalogMetadata::default(),
        agent: None,
    });
    app.set_context_window(Some(200));
    let mut settings = app.core_probe().config.settings.clone();
    settings.auto_compact = true;
    settings.compact_threshold = 0.5;
    settings.compact_keep_recent_groups = 2.0;
    app.set_settings_for_harness(settings);
    for index in 1..=3 {
        let user = format!("old user {index}");
        app.commit_request_history_item(
            protocol::HistoryItem::user(protocol::Content::text(user.clone())),
            Some(smelt_transcript::transcript_model::Block::User {
                text: user,
                image_labels: Vec::new(),
                command: false,
                sent_at_ms: None,
            }),
        );
        let assistant = format!("old assistant {index}");
        app.commit_request_history_item(
            protocol::HistoryItem::Assistant(protocol::AssistantStep::terminal(
                Some(protocol::Content::text(assistant.clone())),
                None,
                Vec::new(),
            )),
            Some(smelt_transcript::transcript_model::Block::Text {
                content: assistant.into(),
            }),
        );
    }
    app.set_context_token_baseline_for_harness(Some(20));
    app.follow_transcript_tail();
    app.render_to_frame();
    let submitted = "new unaccounted context ".repeat(30);
    app.start_submitted_turn(&submitted);

    let mut terminal_output = Vec::new();
    let mut waiting_frame = None;
    let mut preview_frame = None;
    let mut marker_count_after_response = None;
    let mut marker_count_after_history_update = None;
    let mut final_frame = None;
    let mut saw_turn_complete = false;
    tokio::time::timeout(smelt_test_support::wait::WATCHDOG, async {
        while !saw_turn_complete {
            let output = app
                .tui
                .core
                .engine
                .recv_output()
                .await
                .expect("engine stopped during one-shot compaction");
            let is_compaction_delta = matches!(
                &output,
                engine::EngineOutput::Event(protocol::EngineEvent::EngineAskDelta { .. })
            );
            let is_prepare_request = matches!(
                &output,
                engine::EngineOutput::HostCall(engine::HostCall::PrepareRequest { .. })
            );
            let is_compaction_response = matches!(
                &output,
                engine::EngineOutput::Event(protocol::EngineEvent::EngineAskResponse { .. })
            );
            let is_history_update = matches!(
                &output,
                engine::EngineOutput::Event(protocol::EngineEvent::Turn(
                    TurnEvent::HistoryUpdated { .. }
                ))
            );
            saw_turn_complete = matches!(
                &output,
                engine::EngineOutput::Event(protocol::EngineEvent::Turn(
                    TurnEvent::TurnComplete { .. }
                ))
            );

            app.tui
                .dispatch_selected_engine_output_in_render_loop_to(output, &mut terminal_output);
            app.wait_for_project_context();
            if is_compaction_delta {
                app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
            }
            let frame = app.render_to_frame().text();
            if is_prepare_request && waiting_frame.is_none() && frame.contains("compacting") {
                waiting_frame = Some(frame.clone());
            }
            if frame.contains("SUMMARY_TAIL_MUST_BE_VISIBLE") {
                preview_frame = Some(frame.clone());
            }
            if is_compaction_response {
                marker_count_after_response = Some(compacted_block_count(&app));
            }
            if is_history_update {
                marker_count_after_history_update = Some(compacted_block_count(&app));
            }
            final_frame = Some(frame);
        }
    })
    .await
    .expect("one-shot compaction turn timed out");

    server.await.expect("mock provider server");
    let waiting_frame = waiting_frame.expect("waiting compaction frame");
    assert!(waiting_frame.contains("compacting"));
    let preview_frame = preview_frame.expect("one-shot compaction preview frame");
    for expected in [
        "summary line 09",
        "summary line 10",
        "summary line 11",
        "SUMMARY_TAIL_MUST_BE_VISIBLE",
    ] {
        assert!(
            preview_frame.contains(expected),
            "one-shot preview omitted tail line {expected:?}:\n{preview_frame}"
        );
    }
    assert!(
        !preview_frame.contains("summary line 08")
            && !preview_frame.contains("SUMMARY_HEAD_MUST_BE_CAPPED"),
        "one-shot preview should retain exactly four summary tail lines:\n{preview_frame}"
    );
    assert_eq!(marker_count_after_response, Some(1));
    assert_eq!(marker_count_after_history_update, Some(1));
    assert_eq!(compacted_block_count(&app), 1);
    assert!(app
        .conversation_probe()
        .transcript()
        .compaction_preview_id()
        .is_none());
    let final_frame = final_frame.expect("final foreground frame");
    assert!(final_frame.contains("foreground complete"));
    assert!(
        final_frame.contains("58 (28%)"),
        "foreground usage should restore authoritative context:\n{final_frame}"
    );
    assert!(
        waiting_frame.contains("20 (10%)"),
        "context usage disappeared while compacting:\n{waiting_frame}"
    );
}

#[test]
fn delayed_host_calls_cannot_claim_a_replacement_turn() {
    for replace_turn in [false, true] {
        for kind in ["prepare", "recover", "response"] {
            let mut app = TestApp::builder().build();
            app.start_turn(42);
            app.tui.lua.core_shared().hooks.prepare_request.clear();
            app.tui.lua.core_shared().hooks.context_limit.clear();
            app.tui.lua.core_shared().hooks.response.clear();
            assert!(app.run_bundled_lua(
                r#"
                _G.hook_calls = 0
                local function pending(_, reply)
                    _G.hook_calls = _G.hook_calls + 1
                    _G.pending_reply = reply
                    _G.compaction = __smelt_internal.session._context_recalculation("compacting")
                    __smelt_internal.session._set_compaction_preview("CURRENT_PREVIEW")
                end
                smelt.engine.on_prepare_request(pending)
                smelt.engine.on_context_limit(pending)
                smelt.engine.on_response(function(message)
                    _G.hook_calls = _G.hook_calls + 1
                    __smelt_internal.session._set_compaction_preview("STALE_PREVIEW")
                    return message
                end)
            "#
            ));
            let (reply, mut response) = tokio::sync::oneshot::channel();
            let (provider_reply, mut provider_response) = tokio::sync::oneshot::channel();
            let delayed = match kind {
                "prepare" => engine::HostCall::PrepareRequest {
                    turn_id: 42,
                    messages: smelt_kernel::PreparedRequestMessages::model_only(Vec::new()),
                    estimated_tokens: 200,
                    reply,
                },
                "recover" => engine::HostCall::RecoverFromContextLimit {
                    turn_id: 42,
                    messages: Vec::new(),
                    reply,
                },
                "response" => engine::HostCall::ProviderResponse {
                    turn_id: 42,
                    message: assistant_message("STALE_RESPONSE"),
                    reply: provider_reply,
                },
                _ => unreachable!(),
            };
            let mut current_response = None;
            if replace_turn {
                app.type_text("NEXT_TASK");
                app.press(KeyCode::Enter);
                app.press(KeyCode::Enter);
                app.press(KeyCode::Enter);
                app.wait_for_turn_dispatch();
                assert_ne!(app.current_turn_id(), Some(42));
                let (reply, response) = tokio::sync::oneshot::channel();
                current_response = Some(response);
                app.dispatch_host_call(engine::HostCall::PrepareRequest {
                    turn_id: app.current_turn_id().expect("replacement turn"),
                    messages: smelt_kernel::PreparedRequestMessages::model_only(Vec::new()),
                    estimated_tokens: 0,
                    reply,
                });
            } else {
                app.press(KeyCode::Esc);
                app.press(KeyCode::Esc);
                assert!(!app.agent_running());
            }
            let turn_id = app.current_turn_id();
            let history = app.model_history();
            app.tui.dispatch_selected_engine_output_in_render_loop_to(
                engine::EngineOutput::HostCall(delayed),
                &mut std::io::sink(),
            );
            assert!(app.run_lua(&format!(
                "assert(hook_calls == {})",
                usize::from(replace_turn)
            )));
            assert_eq!(app.current_turn_id(), turn_id);
            assert_eq!(app.model_history(), history);
            if kind == "response" {
                assert!(provider_response.try_recv().unwrap().is_none());
            } else {
                assert!(matches!(
                    response.try_recv().unwrap().decision,
                    smelt_kernel::RequestDecision::Stop
                ));
            }
            if let Some(mut current_response) = current_response {
                assert!(matches!(
                    current_response.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                ));
                assert_eq!(app.working_probe().phase_label(), Some("compacting"));
                app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
                assert!(app.render_to_frame().text().contains("CURRENT_PREVIEW"));
            }
        }
    }
}

#[test]
fn request_hook_drop_clears_pending_work() {
    let mut app = TestApp::builder().build();
    app.start_turn(42);
    app.tui.lua.core_shared().hooks.prepare_request.clear();
    assert!(app.run_lua(
        r#"smelt.engine.on_prepare_request(function(_, reply) _G.pending_reply = reply end)"#
    ));
    let (reply, mut response) = tokio::sync::oneshot::channel();
    app.dispatch_host_call(engine::HostCall::PrepareRequest {
        turn_id: app.current_turn_id().expect("active request turn"),
        messages: smelt_kernel::PreparedRequestMessages::model_only(Vec::new()),
        estimated_tokens: 0,
        reply,
    });
    assert!(app.run_lua("pending_reply = nil; collectgarbage('collect')"));
    assert!(matches!(
        response.try_recv().map(|reply| reply.decision),
        Ok(smelt_kernel::RequestDecision::Continue)
    ));
    assert_eq!(app.working_probe().phase_label(), Some("working"));
}

#[test]
fn non_compaction_request_hook_does_not_defer_force_pop() {
    let mut app = TestApp::builder().build();
    app.start_turn(42);
    app.tui.lua.core_shared().hooks.prepare_request.clear();
    assert!(app.run_lua(
        r#"smelt.engine.on_prepare_request(function(_, reply) _G.pending_reply = reply end)"#
    ));
    let (reply, _response) = tokio::sync::oneshot::channel();
    app.dispatch_host_call(engine::HostCall::PrepareRequest {
        turn_id: app.current_turn_id().expect("active request turn"),
        messages: smelt_kernel::PreparedRequestMessages::model_only(Vec::new()),
        estimated_tokens: 0,
        reply,
    });
    app.type_text("NEXT_TASK");
    app.press(KeyCode::Enter);
    app.press(KeyCode::Enter);
    app.press(KeyCode::Enter);
    assert_ne!(app.current_turn_id(), Some(42));
    assert_eq!(app.queued_request_count(), 0);
    assert_eq!(app.working_probe().phase_label(), Some("working"));
}

#[test]
fn cancelled_turn_without_usage_preserves_context_token_baseline() {
    let mut app = TestApp::builder().build();
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u1")));
    app.push_assistant_text("a1");
    app.set_context_token_baseline_for_harness(Some(500));
    app.start_turn(7);

    app.discard_turn(crate::app::TurnEnd::Cancelled);

    assert_eq!(app.session_snapshot().context_tokens, Some(500));
    assert_eq!(app.session_snapshot().context_tokens_history_len, Some(2));
}

#[test]
fn late_compaction_callbacks_preserve_new_preview() {
    fn compaction_ask(app: &mut TestApp) -> u64 {
        app.drain_engine_sends()
            .into_iter()
            .filter_map(|command| match command {
                protocol::UiCommand::EngineAsk(ask)
                    if matches!(ask.reply, protocol::AskReply::Summary { .. }) =>
                {
                    Some(ask.id)
                }
                _ => None,
            })
            .next_back()
            .expect("compaction asks for a summary")
    }
    fn prepare(app: &mut TestApp) -> u64 {
        let messages = protocol::history_to_messages(&app.model_history());
        let (tx, _rx) = tokio::sync::oneshot::channel();
        app.dispatch_host_call(engine::HostCall::PrepareRequest {
            turn_id: app.current_turn_id().expect("active request turn"),
            messages: smelt_kernel::PreparedRequestMessages::model_only(messages),
            estimated_tokens: 200,
            reply: tx,
        });
        compaction_ask(app)
    }

    let mut failures = Vec::new();
    for (replace_turn, late_response) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let mut app = TestApp::builder().build();
        app.set_terminal_size(80, 24);
        app.set_context_window(Some(100));
        app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u1")));
        app.push_assistant_text("a1");
        app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("u2")));
        app.start_turn(42);
        let old_ask = prepare(&mut app);
        app.dispatch_engine_event(protocol::EngineEvent::EngineAskDelta {
            id: old_ask,
            delta: "OLD_SUMMARY".into(),
        });
        if replace_turn {
            app.discard_turn(crate::app::TurnEnd::Cancelled);
            app.start_turn(43);
        }

        let new_ask = prepare(&mut app);
        assert_ne!(old_ask, new_ask);
        app.dispatch_engine_event(protocol::EngineEvent::EngineAskDelta {
            id: new_ask,
            delta: "NEW_SUMMARY".into(),
        });
        app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
        assert!(app.render_to_frame().text().contains("NEW_SUMMARY"));
        assert_eq!(app.working_probe().phase_label(), Some("compacting"));

        if late_response {
            app.dispatch_engine_event(protocol::EngineEvent::EngineAskResponse {
                id: old_ask,
                message: None,
                error: Some(protocol::ModelError {
                    kind: protocol::ModelErrorKind::Cancelled,
                    message: "cancelled".into(),
                }),
            });
        } else {
            app.dispatch_engine_event(protocol::EngineEvent::EngineAskDelta {
                id: old_ask,
                delta: "_LATE_DELTA".into(),
            });
        }
        app.drive_lua_tasks();
        let frame = app.render_to_frame().text();
        let phase = app.working_probe().phase_label();
        if !frame.contains("NEW_SUMMARY") || phase != Some("compacting") {
            failures.push(format!(
                "late_response={late_response}, phase={phase:?}, frame:\n{frame}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_engine_compaction_preserves_queued_inputs() {
    use std::sync::Arc;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    const SENT_AT_MS: u64 = 1_742_567_823_000;
    for recovery in [false, true] {
        for action in ["promote", "steer", "pop", "multi", "withdraw"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let foreground_count = if action == "multi" { 3 } else { 1 };
            let server = tokio::spawn(async move {
                if recovery {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let request = read_json_request(&mut stream).await;
                    assert!(!asks_for_summary(&request.to_string()));
                    let body = r#"{"error":{"message":"maximum context length exceeded","type":"invalid_request_error","code":"context_length_exceeded"}}"#;
                    stream.write_all(format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
                    ).as_bytes()).await.unwrap();
                    stream.shutdown().await.unwrap();
                }
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_json_request(&mut stream).await;
                assert!(asks_for_summary(&request.to_string()));
                let body = one_shot_response("summary", "CHECKPOINT_READY", 40);
                let prefix_len: usize = body.split_inclusive("\n\n").take(3).map(str::len).sum();
                stream.write_all(format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()
                ).as_bytes()).await.unwrap();
                stream
                    .write_all(&body.as_bytes()[..prefix_len])
                    .await
                    .unwrap();
                release_rx.await.unwrap();
                stream
                    .write_all(&body.as_bytes()[prefix_len..])
                    .await
                    .unwrap();
                stream.shutdown().await.unwrap();

                let mut requests = Vec::new();
                for index in 0..foreground_count {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let request = read_json_request(&mut stream).await;
                    assert!(
                        request.to_string().contains("CHECKPOINT_READY"),
                        "{request}"
                    );
                    assert!(
                        !asks_for_summary(&request.to_string()),
                        "compaction restarted: {request}"
                    );
                    requests.push(request);
                    write_response(
                        &mut stream,
                        &one_shot_response(
                            &format!("answer_{index}"),
                            &format!("ANSWER_{index}"),
                            55,
                        ),
                    )
                    .await;
                }
                requests
            });

            let cwd = tempfile::tempdir().unwrap();
            let config_dir = cwd.path().join("config");
            std::fs::create_dir_all(&config_dir).unwrap();
            std::fs::write(
                config_dir.join("early.lua"),
                r#"smelt.builtins.disable({ plugins = { "title", "predict" } })"#,
            )
            .unwrap();
            let engine = engine::start(
                engine::EngineConfig::new(
                    cwd.path().to_path_buf(),
                    Arc::new(protocol::clock::RealClock),
                ),
                Box::new(smelt_kernel::NoTools),
            );
            let mut app = TestApp::builder()
                .with_cwd(cwd.path())
                .with_config_dir(&config_dir)
                .with_engine(engine)
                .with_wall_time(std::time::UNIX_EPOCH + Duration::from_millis(SENT_AT_MS))
                .build();
            app.set_terminal_size(80, 24);
            app.use_model(smelt_core::config::ResolvedModel {
                key: "mock/compact".into(),
                provider_name: "mock".into(),
                model_name: "compact".into(),
                display_name: None,
                api_base: format!("http://{address}"),
                api_key_env: String::new(),
                provider_type: "openai".into(),
                config: protocol::ModelConfig::default(),
                catalog: protocol::ModelCatalogMetadata::default(),
                agent: None,
            });
            app.set_context_window(Some(1_000_000));
            let mut settings = app.core_probe().config.settings.clone();
            settings.auto_compact = true;
            settings.compact_threshold = 0.8;
            settings.compact_keep_recent_groups = 1.0;
            app.set_settings_for_harness(settings);
            app.commit_request_history_item(
                protocol::HistoryItem::user(protocol::Content::text("OLD_USER")),
                None,
            );
            app.commit_request_history_item(
                protocol::HistoryItem::Assistant(protocol::AssistantStep::terminal(
                    Some(protocol::Content::text("OLD_ANSWER")),
                    None,
                    Vec::new(),
                )),
                None,
            );
            app.set_context_token_baseline_for_harness(Some(if recovery { 20 } else { 900_000 }));
            app.start_submitted_turn("CURRENT_TASK");
            let original_turn = app.current_turn_id();
            let mut release = Some(release_tx);
            let mut completed = 0;
            let expected_turns = foreground_count + usize::from(matches!(action, "pop" | "multi"));
            let mut terminal_output = Vec::new();
            tokio::time::timeout(smelt_test_support::wait::WATCHDOG, async {
                while completed < expected_turns {
                    let output = tokio::select! {
                        output = app.tui.core.engine.recv_output() => output.expect("engine output"),
                        _ = tokio::time::sleep(Duration::from_millis(1)) => {
                            while let Some(event) = app.try_recv_app_event() {
                                app.handle_app_event(event);
                            }
                            app.tui.drain_persist_reports();
                            app.drain_idle_work();
                            app.pump_lua();
                            continue;
                        }
                    };
                    let summary_delta = matches!(&output, engine::EngineOutput::Event(
                        protocol::EngineEvent::EngineAskDelta { delta, .. }
                    ) if delta.contains("CHECKPOINT_READY"));
                    if let engine::EngineOutput::Event(protocol::EngineEvent::Turn(
                        TurnEvent::TurnComplete { meta, .. },
                    )) = &output {
                        assert!(!meta.as_ref().unwrap().interrupted, "recovery={recovery}, action={action}");
                        completed += 1;
                    }
                    app.tui.dispatch_selected_engine_output_in_render_loop_to(
                        output,
                        &mut terminal_output,
                    );
                    if summary_delta {
                        assert_eq!(app.working_probe().phase_label(), Some("compacting"));
                        app.clock.advance(Duration::from_secs(1));
                        app.type_text("QUEUED_FIRST");
                        if action == "steer" {
                            app.press_mod(KeyCode::Char('q'), KeyModifiers::CONTROL);
                        } else {
                            app.press(KeyCode::Enter);
                            if action == "multi" {
                                for text in ["QUEUED_SECOND", "QUEUED_THIRD"] {
                                    app.type_text(text);
                                    app.press(KeyCode::Enter);
                                }
                            }
                            app.press(KeyCode::Enter);
                        }
                        if matches!(action, "pop" | "multi") {
                            app.press(KeyCode::Enter);
                            app.press(KeyCode::Enter);
                        } else if action == "withdraw" {
                            app.press(KeyCode::Esc);
                            app.press(KeyCode::Esc);
                            assert_eq!(app.queued_request_count(), 0);
                        }
                        assert_eq!(
                            app.current_turn_id(),
                            original_turn,
                            "recovery={recovery}, action={action}"
                        );
                        assert_eq!(app.working_probe().phase_label(), Some("compacting"));
                        app.clock.advance(Duration::from_secs(60));
                        release.take().expect("one compaction").send(()).unwrap();
                    }
                    app.render_to_frame();
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "compaction timed out: recovery={recovery}, action={action}, frame:\n{}",
                    app.render_to_frame().text()
                )
            });
            let requests = server.await.unwrap();
            for (index, request) in requests.iter().enumerate() {
                let text = request["input"].to_string();
                assert_eq!(
                    text.matches("QUEUED_FIRST").count(),
                    usize::from(action != "withdraw"),
                    "recovery={recovery}, action={action}: {text}"
                );
                assert!(text.contains("CURRENT_TASK"), "{text}");
                assert!(!text.contains("OLD_USER"), "{text}");
                if action == "multi" {
                    assert_eq!(
                        text.matches("QUEUED_SECOND").count(),
                        usize::from(index >= 1)
                    );
                    assert_eq!(
                        text.matches("QUEUED_THIRD").count(),
                        usize::from(index >= 2)
                    );
                }
            }
            assert!(!app.agent_running());
            assert_eq!(app.queued_request_count(), 0);
            app.save_session_and_flush();
            let session_id = app.session_snapshot().id;
            let history =
                crate::app::history::load_saved_session(&app.core_probe().sessions, &session_id)
                    .expect("saved canonical history")
                    .history;
            for (content, expected_time) in [
                ("CURRENT_TASK", SENT_AT_MS),
                ("QUEUED_FIRST", SENT_AT_MS + 1_000),
                ("QUEUED_SECOND", SENT_AT_MS + 1_000),
                ("QUEUED_THIRD", SENT_AT_MS + 1_000),
            ] {
                if (content == "QUEUED_FIRST" && action == "withdraw")
                    || (matches!(content, "QUEUED_SECOND" | "QUEUED_THIRD") && action != "multi")
                {
                    continue;
                }
                assert!(
                    history.iter().any(|item| matches!(item,
                        protocol::HistoryItem::User { content: actual, sent_at_ms: Some(time), .. }
                            if actual.text_content() == content && *time == expected_time
                    )),
                    "submission time lost: recovery={recovery}, action={action}, content={content}, history={history:?}"
                );
            }
            let text = serde_json::to_string(&history).unwrap();
            assert_eq!(
                text.matches("QUEUED_FIRST").count(),
                usize::from(action != "withdraw"),
                "persisted history, recovery={recovery}, action={action}: {text}"
            );
            assert!(text.contains("CURRENT_TASK"), "{text}");
            assert!(
                text.contains("OLD_USER"),
                "canonical prefix was lost: {text}"
            );
            if action == "multi" {
                assert_eq!(text.matches("QUEUED_SECOND").count(), 1);
                assert_eq!(text.matches("QUEUED_THIRD").count(), 1);
            }
        }
    }
}
