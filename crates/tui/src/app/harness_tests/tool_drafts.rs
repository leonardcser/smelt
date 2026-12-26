use super::*;
use protocol::TurnEvent;

#[test]
fn prepared_edit_file_diff_survives_promotion_until_tool_finish() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(120, 40);
    app.start_turn(7);

    let call_id = "edit-file-flicker-call".to_string();
    let stream_id = "edit-file-flicker-stream".to_string();
    let dir = tempfile::tempdir().expect("create edit preview fixture directory");
    let file = dir.path().join("preview.rs");
    let path = file.to_string_lossy().into_owned();
    let old_content = "fn main() {\n    println!(\"flicker-old\");\n}\n";
    let new_content = "fn main() {\n    println!(\"flicker-new\");\n}\n";
    let old_string = "println!(\"flicker-old\");";
    let new_string = "println!(\"flicker-new\");";
    std::fs::write(&file, old_content).expect("write edit preview fixture");

    let revision = app
        .session
        .core
        .workspace
        .metadata(std::path::Path::new(&path))
        .unwrap()
        .revision;
    app.session
        .core
        .files
        .record_read(&path, old_content.to_string(), (1, 1000), revision);
    assert!(app
        .eval_lua::<bool>(
            "local p = smelt.transcript.get_tool_presentation('edit_file'); return p ~= nil and type(p.body) == 'function'",
        )
        .unwrap());
    let args = std::collections::HashMap::from([
        ("file_path".to_string(), serde_json::json!(path.as_str())),
        ("old_string".to_string(), serde_json::json!(old_string)),
        ("new_string".to_string(), serde_json::json!(new_string)),
        ("replace_all".to_string(), serde_json::json!(false)),
    ]);
    let arguments = serde_json::to_string(&serde_json::json!({
        "file_path": path.as_str(),
        "old_string": old_string,
        "new_string": new_string,
        "replace_all": false,
    }))
    .unwrap();

    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolCallDraftStarted {
            stream_id: stream_id.clone(),
            call_id: Some(call_id.clone()),
            tool_name: Some("edit_file".into()),
            native: false,
        },
    )));
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolCallDraftFinished {
            stream_id,
            call_id: call_id.clone(),
            tool_name: "edit_file".into(),
            arguments,
        },
    )));
    let draft_frame = app.render_to_frame().text();
    assert!(
        !draft_frame.contains("replacement snippet (not validated)"),
        "{draft_frame}"
    );
    assert_edit_file_diff_visible(&draft_frame, "received-snippet");
    assert_eq!(
        evaluate_tool_decision(&mut app, 1, &call_id, "edit_file", &args),
        protocol::Decision::Ask
    );

    let invocation_id = protocol::InvocationId::new(1);
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolStarted {
            invocation_id,
            call_id: call_id.clone(),
            tool_name: "edit_file".into(),
            args,
            called_at_ms: 0,
        },
    )));
    let block_id = app
        .conversation_probe()
        .records()
        .history()
        .last_transcript_block_id()
        .expect("tool block");
    let preview_output = app
        .conversation_probe()
        .records()
        .history()
        .tool_state(block_id)
        .and_then(|state| state.preview_output.as_deref())
        .expect("promoted finished draft should keep immutable preview output");
    assert_eq!(
        preview_output
            .content_field("old_content")
            .map(smelt_transcript::transcript_content::TranscriptContent::snapshot)
            .as_deref(),
        Some(old_content)
    );
    assert_eq!(
        preview_output
            .content_field("new_content")
            .map(smelt_transcript::transcript_content::TranscriptContent::snapshot)
            .as_deref(),
        Some(new_content)
    );
    let pending_frame = app.render_to_frame().text();
    assert_edit_file_diff_visible(&pending_frame, "pending-promoted");

    let revision = app
        .session
        .core
        .workspace
        .metadata(std::path::Path::new(&path))
        .unwrap()
        .revision;
    app.session
        .core
        .files
        .record_write(&path, new_content.to_string(), revision);
    let after_write_frame = app.render_to_frame().text();
    assert_edit_file_diff_visible(&after_write_frame, "pending-after-file-state-write");

    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolFinished {
            tool_name: "edit_file".into(),
            invocation_id,
            call_id: call_id.clone(),
            result: protocol::ToolOutcome::new(
                format!("edited {path}"),
                false,
                Some(serde_json::json!({ "path": path.as_str() })),
            )
            .with_display_content(vec![
                protocol::ToolDisplayContent::new("old_content", old_content.into()),
                protocol::ToolDisplayContent::new("new_content", new_content.into()),
            ]),
            elapsed_ms: Some(5),
        },
    )));
    assert!(
        app.conversation_probe()
            .records()
            .history()
            .tool_state(block_id)
            .is_some_and(|state| state.preview_output.is_none()),
        "finished tool should rely on output metadata instead of preview output"
    );
    let finished_frame = app.render_to_frame().text();
    assert_edit_file_diff_visible(&finished_frame, "finished");
}

fn assert_edit_file_diff_visible(frame: &str, stage: &str) {
    assert!(
        frame.contains("flicker-old") && frame.contains("flicker-new"),
        "edit_file diff not visible at {stage}:\n{frame}"
    );
}

fn evaluate_tool_decision(
    app: &mut TestApp,
    request_id: u64,
    call_id: &str,
    tool_name: &str,
    args: &std::collections::HashMap<String, serde_json::Value>,
) -> protocol::Decision {
    app.feed_one(SourceEvent::engine(EngineEvent::ToolEvaluationRequest {
        request_id,
        invocation_id: protocol::InvocationId::new(request_id),
        call_id: call_id.into(),
        tool_name: tool_name.into(),
        args: args.clone(),
        mode: protocol::AgentMode::read(),
    }));
    app.wait_for_tool_evaluation(request_id).decision
}

#[derive(Clone, Copy)]
enum EditFileReadState {
    Unread,
    Fresh,
    Stale,
}

struct InvalidEditFileCase {
    name: &'static str,
    content: &'static str,
    old_string: &'static str,
    new_string: &'static str,
    read_state: EditFileReadState,
    error: &'static str,
}

#[test]
fn invalid_edit_file_drafts_are_removed_after_preflight_rejection() {
    let cases = [
        InvalidEditFileCase {
            name: "unread",
            content: "const BEFORE_UNREAD: i32 = 1;\n",
            old_string: "BEFORE_UNREAD",
            new_string: "AFTER_UNREAD",
            read_state: EditFileReadState::Unread,
            error: "read the file with read_file before editing",
        },
        InvalidEditFileCase {
            name: "stale",
            content: "const BEFORE_STALE: i32 = 1;\n",
            old_string: "BEFORE_STALE",
            new_string: "AFTER_STALE",
            read_state: EditFileReadState::Stale,
            error: "file has been modified since last read; use read_file to read the current contents before editing",
        },
        InvalidEditFileCase {
            name: "missing-string",
            content: "const PRESENT_ONLY: i32 = 1;\n",
            old_string: "MISSING_TARGET",
            new_string: "MISSING_REPLACEMENT",
            read_state: EditFileReadState::Fresh,
            error: "old_string not found in file",
        },
        InvalidEditFileCase {
            name: "duplicate-match",
            content: "DUPLICATE_TARGET\nDUPLICATE_TARGET\n",
            old_string: "DUPLICATE_TARGET",
            new_string: "DUPLICATE_REPLACEMENT",
            read_state: EditFileReadState::Fresh,
            error: "old_string matched 2 times; make it unique or set replace_all to true",
        },
        InvalidEditFileCase {
            name: "identical-replacement",
            content: "const IDENTICAL_TARGET: i32 = 1;\n",
            old_string: "IDENTICAL_TARGET",
            new_string: "IDENTICAL_TARGET",
            read_state: EditFileReadState::Fresh,
            error: "old_string and new_string are identical",
        },
    ];

    for (index, case) in cases.iter().enumerate() {
        assert_invalid_edit_file_lifecycle(case, 100 + index as u64);
    }
}

fn assert_invalid_edit_file_lifecycle(case: &InvalidEditFileCase, request_id: u64) {
    let dir = tempfile::tempdir().expect("create edit fixture directory");
    let file = dir.path().join(format!("{}.rs", case.name));
    let path = file.to_string_lossy();
    std::fs::write(&file, case.content).expect("write edit fixture");

    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 24);
    app.start_turn(7);
    match case.read_state {
        EditFileReadState::Unread => {}
        EditFileReadState::Fresh => app.record_file_read(&path, case.content),
        EditFileReadState::Stale => app.session.core.files.record_read(
            &path,
            case.content.to_string(),
            (0, case.content.len()),
            0,
        ),
    }

    let call_id = format!("invalid-edit-file-{}", case.name);
    let stream_id = format!("{call_id}-stream");
    let args = std::collections::HashMap::from([
        ("file_path".to_string(), serde_json::json!(path.as_ref())),
        ("old_string".to_string(), serde_json::json!(case.old_string)),
        ("new_string".to_string(), serde_json::json!(case.new_string)),
        ("replace_all".to_string(), serde_json::json!(false)),
    ]);
    let arguments = serde_json::to_string(&args).unwrap();

    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolCallDraftStarted {
            stream_id: stream_id.clone(),
            call_id: Some(call_id.clone()),
            tool_name: Some("edit_file".into()),
            native: false,
        },
    )));
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolCallDraftFinished {
            stream_id,
            call_id: call_id.clone(),
            tool_name: "edit_file".into(),
            arguments,
        },
    )));

    let draft_frame = app.render_to_frame().text();
    assert!(draft_frame.contains("* edit_file"), "frame: {draft_frame}");
    assert!(
        !draft_frame.contains("replacement snippet (not validated)"),
        "{draft_frame}"
    );

    if !matches!(case.read_state, EditFileReadState::Fresh) {
        assert!(draft_frame.contains(case.error), "frame: {draft_frame}");
        assert_no_speculative_edit(&draft_frame, case, "draft");
    }
    let invocation_id = protocol::InvocationId::new(request_id);
    let decision = evaluate_tool_decision(&mut app, request_id, &call_id, "edit_file", &args);
    assert_eq!(
        decision,
        protocol::Decision::Error(case.error.into()),
        "case: {}",
        case.name
    );

    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolRejected {
            invocation_id,
            call_id,
            tool_name: "edit_file".into(),
            args,
            result: protocol::ToolOutcome::new(case.error.into(), true, None),
            elapsed_ms: Some(1),
            called_at_ms: 0,
        },
    )));
    let error_frame = app.render_to_frame().text();
    assert!(
        error_frame.contains(case.error),
        "case: {}; frame: {error_frame}",
        case.name
    );
    assert_no_speculative_edit(&error_frame, case, "rejected");
    let block_id = app
        .conversation_probe()
        .records()
        .history()
        .last_transcript_block_id()
        .expect("rejected edit block");
    assert_eq!(
        app.conversation_probe()
            .records()
            .history()
            .tool_state(block_id)
            .map(|state| state.status),
        Some(smelt_core::ToolStatus::Err),
        "case: {}",
        case.name
    );
}

fn assert_no_speculative_edit(frame: &str, case: &InvalidEditFileCase, stage: &str) {
    assert!(
        !frame.contains(case.old_string) && !frame.contains(case.new_string),
        "{} edit rendered speculative content at {stage}:\n{frame}",
        case.name
    );
}

#[test]
fn unread_edit_notebook_draft_shows_the_error_instead_of_the_source() {
    let dir = tempfile::tempdir().expect("create notebook fixture directory");
    let file = dir.path().join("unread.ipynb");
    std::fs::write(&file, r#"{"cells":[]}"#).expect("write notebook fixture");
    let arguments = serde_json::json!({
        "notebook_path": file.to_string_lossy(),
        "cell_number": 0,
        "new_source": "UNREAD_NOTEBOOK_SOURCE",
    })
    .to_string();

    let mut app = TestApp::builder().build();
    assert!(app
        .run_config_lua("require('smelt.plugins.notebook')")
        .is_ok());
    app.set_terminal_size(100, 24);
    app.start_turn(7);
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolCallDraftStarted {
            stream_id: "unread-notebook".into(),
            call_id: Some("unread-notebook".into()),
            tool_name: Some("edit_notebook".into()),
            native: false,
        },
    )));
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolCallDraftFinished {
            stream_id: "unread-notebook".into(),
            call_id: "unread-notebook".into(),
            tool_name: "edit_notebook".into(),
            arguments,
        },
    )));

    let frame = app.render_to_frame().text();
    assert!(
        frame.contains("read the notebook with read_file before editing"),
        "frame: {frame}"
    );
    assert!(!frame.contains("UNREAD_NOTEBOOK_SOURCE"), "frame: {frame}");
}

#[test]
fn native_edit_file_draft_shows_the_edit_for_a_file_smelt_never_read() {
    let dir = tempfile::tempdir().expect("create edit fixture directory");
    let file = dir.path().join("native.rs");
    std::fs::write(&file, "const NATIVE_BEFORE: i32 = 1;\n").expect("write edit fixture");
    let arguments = serde_json::json!({
        "file_path": file.to_string_lossy(),
        "old_string": "NATIVE_BEFORE",
        "new_string": "NATIVE_AFTER",
    })
    .to_string();

    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 24);
    app.start_turn(7);
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolCallDraftStarted {
            stream_id: "native-edit".into(),
            call_id: Some("native-edit".into()),
            tool_name: Some("edit_file".into()),
            native: true,
        },
    )));
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::ToolCallDraftFinished {
            stream_id: "native-edit".into(),
            call_id: "native-edit".into(),
            tool_name: "edit_file".into(),
            arguments,
        },
    )));

    let frame = app.render_to_frame().text();
    assert!(!frame.contains("before editing"), "frame: {frame}");
    assert!(
        frame.contains("NATIVE_BEFORE") && frame.contains("NATIVE_AFTER"),
        "frame: {frame}"
    );
}

#[test]
fn stale_edit_notebook_is_rejected_in_preflight() {
    let dir = tempfile::tempdir().expect("create notebook fixture directory");
    let file = dir.path().join("stale.ipynb");
    let path = file.to_string_lossy();
    let content = r#"{"cells":[]}"#;
    std::fs::write(&file, content).expect("write notebook fixture");

    let mut app = TestApp::builder().build();
    assert!(app
        .run_session_lua("require('smelt.plugins.notebook')")
        .is_ok());
    app.start_turn(7);
    app.session
        .core
        .files
        .record_read(&path, content.to_string(), (0, content.len()), 0);

    let args = std::collections::HashMap::from([(
        "notebook_path".into(),
        serde_json::json!(path.as_ref()),
    )]);
    let decision =
        evaluate_tool_decision(&mut app, 92, "stale-edit-notebook", "edit_notebook", &args);
    assert_eq!(
        decision,
        protocol::Decision::Error(
            "notebook has been modified since last read; use read_file to read the current contents before editing".into()
        )
    );
}

#[test]
fn streamed_summary_parts_keep_earlier_parts_shown_once() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(60, 24);
    app.start_turn(1);
    app.render_to_frame();
    let parts = [
        ("a", "Checking", "First body."),
        ("b", "Weighing a much longer second title", "Second body."),
        ("c", "Deciding", "Third body."),
    ];
    for (index, (id, title, body)) in parts.iter().enumerate() {
        app.feed_one(SourceEvent::engine(EngineEvent::Turn(
            TurnEvent::ReasoningPartStarted {
                id: (*id).into(),
                kind: protocol::ReasoningKind::Summary,
            },
        )));
        let text: Vec<char> = format!("**{title}**\n\n{body}").chars().collect();
        for chunk in text.chunks(5) {
            app.feed_one(SourceEvent::engine(EngineEvent::Turn(
                TurnEvent::ReasoningPartDelta {
                    id: (*id).into(),
                    kind: protocol::ReasoningKind::Summary,
                    title: None,
                    delta: chunk.iter().collect(),
                },
            )));
            for _ in 0..3 {
                let frame = app.render_to_frame().text();
                for (_, _, earlier) in &parts[..index] {
                    assert_eq!(frame.matches(earlier).count(), 1, "{earlier:?} in\n{frame}");
                }
                app.clock.advance(std::time::Duration::from_millis(15));
            }
        }
        app.feed_one(SourceEvent::engine(EngineEvent::Turn(
            TurnEvent::ReasoningPartFinished {
                id: (*id).into(),
                kind: protocol::ReasoningKind::Summary,
                title: Some((*title).into()),
                content: (*body).into(),
            },
        )));
    }
    let frame = app.render_to_frame().text();
    for (_, _, body) in parts {
        assert_eq!(frame.matches(body).count(), 1, "{body:?} in\n{frame}");
    }
}

#[test]
fn parallel_edit_drafts_show_completed_diff_at_once() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 30);
    app.start_turn(7);
    let dir = tempfile::tempdir().unwrap();
    let content = "fn alpha() {\n    let value = compute(1, 2);\n    println!(\"{value}\");\n}\n";
    let old = "    let value = compute(1, 2);\n    println!(\"{value}\");";
    let new = "    let value = compute_fast(1, 2, 3);\n    eprintln!(\"{value:?}\");";
    let encoded = serde_json::to_string(new).unwrap();
    let (head, tail) = encoded.split_at(encoded.len() / 2);
    // Chat Completions finishes every parallel call only when the response
    // ends, so each completed edit stays a draft while the next one streams.
    for (index, name) in ["a.rs", "b.rs"].into_iter().enumerate() {
        let file = dir.path().join(name);
        let path = file.to_string_lossy().into_owned();
        std::fs::write(&file, content).unwrap();
        let revision = app
            .session
            .core
            .workspace
            .metadata(std::path::Path::new(&path))
            .unwrap()
            .revision;
        app.session
            .core
            .files
            .record_read(&path, content.to_string(), (1, 1000), revision);
        let stream_id = format!("stream-{index}");
        let call_id = format!("call-{index}");
        app.feed_one(SourceEvent::engine(EngineEvent::Turn(
            TurnEvent::ToolCallDraftStarted {
                stream_id: stream_id.clone(),
                call_id: Some(call_id.clone()),
                tool_name: Some("edit_file".into()),
                native: false,
            },
        )));
        for delta in [
            format!(
                r#"{{"file_path":{},"old_string":{},"new_string":{head}"#,
                serde_json::to_string(&path).unwrap(),
                serde_json::to_string(old).unwrap()
            ),
            format!("{tail}}}"),
        ] {
            app.feed_one(SourceEvent::engine(EngineEvent::Turn(
                TurnEvent::ToolCallDraftDelta {
                    stream_id: stream_id.clone(),
                    call_id: Some(call_id.clone()),
                    tool_name: Some("edit_file".into()),
                    delta,
                },
            )));
            app.clock.advance(std::time::Duration::from_millis(30));
            app.render_to_frame();
        }
        let frame = app.render_to_frame().text();
        let block = frame
            .split(&format!("* edit_file {path}"))
            .nth(1)
            .unwrap_or_default();
        for line in [
            "1 -     let value = compute(1, 2);",
            "2 -     println!(\"{value}\");",
            "1 +     let value = compute_fast(1, 2, 3);",
            "2 +     eprintln!(\"{value:?}\");",
        ] {
            assert!(
                block.contains(line),
                "{name}: completed draft diff typed in instead of showing `{line}`:\n{frame}"
            );
        }
    }
}
