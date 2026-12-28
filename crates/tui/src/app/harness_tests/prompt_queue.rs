//! What the user sends while the session works: the queue, steering and interrupts.

use super::*;
use futures_util::FutureExt;
use protocol::session::TurnPause;
use smelt_harness::session::status::Intake;
use smelt_harness::session::turn::TurnEnd;
use smelt_harness::session::working::TurnPhase;
use smelt_harness::session::QueuedInput;
use smelt_kernel::queue::{QueueStage, MAX_QUEUED_MESSAGES};
use smelt_transcript::transcript_model::Block;

fn queue_stages(app: &TestApp) -> Vec<String> {
    let queued = app.tui.viewer().expect("a UI").queued();
    queued.iter().map(|input| input.stage.clone()).collect()
}

fn insert_prompt_image(app: &mut TestApp, label: &str) {
    let mut pctx = crate::input::prompt_ctx_mut(&mut app.tui.ui);
    app.tui.prompt.input.insert_image(
        &mut pctx,
        label.to_string(),
        format!("data:image/png;base64,{label}"),
    );
}

#[test]
fn queued_input_waits_for_a_usable_model() {
    let mut app = TestApp::builder().build();
    let set_key = |app: &mut TestApp, key: &str| {
        let config = &mut app.session.core.config;
        config.active_model_mut().unwrap().api_key_env = key.into();
        config.revision += 1;
    };
    set_key(&mut app, "SMELT_TEST_NO_SUCH_KEY");
    let input = QueuedInput::request_from_text("hello", "hello", 1);
    assert!(app.session.enqueue(QueueStage::Turn, input));
    assert!(app.session.start_next_queued_input_if_idle());
    // It does not try again until something changes.
    assert!(!app.session.start_next_queued_input_if_idle());
    assert_eq!(app.session.queued_texts(), ["hello"]);

    set_key(&mut app, "");
    assert!(app.session.start_next_queued_input_if_idle());
    app.wait_for_turn_dispatch();
    assert!(app.queue_is_empty());
}

/// The rows above the prompt once `text` is submitted, before the session hears
/// of it and after it answered. The next frame shows the first.
fn queued_before_and_after_answer(
    app: &mut TestApp,
    text: &str,
    stage: QueueStage,
) -> [Vec<String>; 2] {
    app.sync();
    app.tui.submit_prompt(Some(text.into()), stage);
    app.tui.render_normal_to(&mut std::io::sink());
    let frame = app.presented_frame().text();
    let before = app.queued_texts();
    for text in &before {
        assert!(frame.contains(text), "{text} is not in the frame:\n{frame}");
    }
    app.sync();
    [before, app.queued_texts()]
}

#[test]
fn a_message_shows_as_sending_until_the_session_queues_it() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    let queued = queued_before_and_after_answer(&mut app, "after this", QueueStage::Turn);
    assert_eq!(queued, [["after this"], ["after this"]]);

    // The session puts a steer first.
    let queued = queued_before_and_after_answer(&mut app, "right now", QueueStage::Request);
    let (sending, answered) = (["after this", "right now"], ["right now", "after this"]);
    assert_eq!(queued, [sending, answered]);
}

#[test]
fn input_that_starts_at_once_shows_as_sending_until_it_is_in_the_transcript() {
    for (line, shown) in [("begin", "begin"), ("!true", "true")] {
        let mut app = TestApp::builder().build();
        let queued = queued_before_and_after_answer(&mut app, line, QueueStage::Turn);
        assert_eq!(queued, [vec![line], vec![]]);
        let history = app.tui.transcript.history();
        let blocks = history.blocks().iter().map(|id| history.block(*id));
        let entries = blocks.map(|block| match block {
            Some(Block::User { text, .. }) => text.clone(),
            Some(Block::Exec { command, .. }) => command.clone(),
            other => panic!("unexpected entry {other:?}"),
        });
        assert_eq!(entries.collect::<Vec<_>>(), [shown]);
    }
}

#[test]
fn a_message_can_be_cancelled_before_the_session_answers() {
    let mut app = TestApp::builder().build();
    app.sync();
    app.tui
        .submit_prompt(Some("not yet".into()), QueueStage::Turn);
    app.dispatch_term(crossterm::event::Event::Key(
        crossterm::event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    ));
    app.sync();
    assert!(!app.agent_running());
    assert_eq!(app.state().prompt_text, "not yet");
    assert!(app.tui.transcript.is_empty());
}

#[test]
fn a_message_waits_in_the_queue_for_a_provider_limit() {
    let mut app = TestApp::builder().build();
    app.session.conversation.turns.pause = Some(TurnPause {
        kind: Some(protocol::ModelErrorKind::Quota),
        retry_at_ms: None,
    });
    let queued = queued_before_and_after_answer(&mut app, "later", QueueStage::Turn);
    assert_eq!(queued, [["later"], ["later"]]);
}

#[test]
fn a_steer_shows_behind_other_messages_while_no_turn_takes_it() {
    let mut app = TestApp::builder().build();
    let works = r#"_G.works = smelt.work.busy("indexing")"#;
    assert!(app.run_session_lua(works).is_ok());
    for (text, stage, waits) in [
        ("first", QueueStage::Turn, vec!["first"]),
        ("steer", QueueStage::Request, vec!["first", "steer"]),
    ] {
        let queued = queued_before_and_after_answer(&mut app, text, stage);
        assert_eq!(queued, [waits.clone(), waits]);
    }
    assert_eq!(queue_stages(&app), ["turn", "turn"]);
}

#[test]
fn a_command_with_an_image_is_a_message_even_while_the_session_is_idle() {
    let mut app = TestApp::builder().build();
    let register =
        r#"smelt.cmd.register("probe", function() _G.ran = true end, { home = "session" })"#;
    assert!(app.run_session_lua(register).is_ok());
    app.sync();
    app.type_text("/probe ");
    insert_prompt_image(&mut app, "pic.png");
    app.press(KeyCode::Enter);
    app.sync();
    let ran: bool = app
        .session
        .eval_lua("return _G.ran == true")
        .expect("whether it ran");
    assert!(!ran);
    assert!(app.agent_running());
}

#[test]
fn a_command_stays_in_the_queue_only_if_it_waits_for_the_turn() {
    let mut app = TestApp::builder().build();
    for busy in ["run", "reject", "queue_command"] {
        let register = format!(
            r#"smelt.cmd.register("{busy}", function() end, {{ busy = "{busy}", home = "session" }})"#
        );
        assert!(app.run_session_lua(&register).is_ok());
    }
    let varies = r#"smelt.cmd.register("varies", function() end, {
        busy = "queue_command", busy_fn = function() return "run" end, home = "session",
    })"#;
    assert!(app.run_session_lua(varies).is_ok());
    app.start_turn(1);
    for (line, waits) in [
        ("/varies now", false),
        ("/run", false),
        ("/reject", false),
        ("!true", false),
        ("/queue_command", true),
    ] {
        let [before, after] = queued_before_and_after_answer(&mut app, line, QueueStage::Turn);
        assert_eq!(before, [line]);
        assert_eq!(after.contains(&line.to_owned()), waits, "{line}");
    }
}

#[test]
fn a_message_can_be_taken_back_before_the_session_answers() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.sync();
    app.tui
        .submit_prompt(Some("not yet".into()), QueueStage::Turn);
    assert!(app.tui.unqueue());
    app.sync();
    assert!(app.queue_is_empty());
    assert_eq!(app.state().prompt_text, "not yet");
    assert!(app.agent_running());
}

/// Asserts that every frame until the session settled shows each of `texts`
/// exactly once, whether it waits, is in the prompt or in the transcript.
fn assert_each_frame_shows_once(app: &mut TestApp, texts: &[&str]) {
    let mut frames = 0;
    app.sync_with(|tui| {
        tui.render_normal_to(&mut std::io::sink());
        let frame = tui.ui.flushed_snapshot().text();
        for text in texts {
            assert_eq!(frame.matches(text).count(), 1, "{text}:\n{frame}");
        }
        frames += 1;
    });
    assert!(frames > 0);
}

#[test]
fn queued_messages_move_to_the_prompt_within_one_frame() {
    for cancels in [false, true] {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        for text in ["first message", "second message"] {
            app.type_text(text);
            app.press(KeyCode::Enter);
        }
        app.sync();
        if cancels {
            app.tui.cancel_work();
        } else {
            assert!(app.tui.unqueue());
        }
        assert_each_frame_shows_once(&mut app, &["first message", "second message"]);
        assert_eq!(app.state().prompt_text, "first message\nsecond message");
        assert!(app.queue_is_empty());
    }
}

#[test]
fn a_message_taken_back_at_once_shows_in_every_frame() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.sync();
    app.tui
        .submit_prompt(Some("not yet".into()), QueueStage::Turn);
    assert!(app.tui.unqueue());
    assert_each_frame_shows_once(&mut app, &["not yet"]);
    assert_eq!(app.state().prompt_text, "not yet");
}

#[test]
fn a_message_without_an_answer_moves_from_the_transcript_to_the_prompt_within_one_frame() {
    let mut app = TestApp::builder().build();
    app.start_submitted_turn("wrong prompt");
    app.tui.cancel_work();
    assert_each_frame_shows_once(&mut app, &["wrong prompt"]);
    assert_eq!(app.state().prompt_text, "wrong prompt");
    assert!(!app.agent_running());
}

#[test]
fn a_pending_withdrawal_keeps_its_recipient() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.type_text("steer");
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
    let mut first = Box::pin(
        app.tui
            .viewer()
            .unwrap()
            .session()
            .act(smelt_control::Action::Unqueue),
    );
    app.sync();
    app.type_text("later");
    app.press(KeyCode::Enter);
    assert!(app.tui.unqueue());
    app.sync();
    assert!((&mut first).now_or_never().is_none());
    app.answer_withdraw();
    let answer = first.now_or_never().unwrap().unwrap();
    assert_eq!(answer.prompt.unwrap().text, "steer");
    assert_eq!(app.state().queued_inputs, ["later"]);
    assert!(app.tui.unqueue());
    app.sync();
    assert_eq!(app.state().prompt_text, "later");
}

#[test]
fn taking_back_a_steer_that_the_agent_read_is_answered() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.type_text("steer");
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
    let id = app.sent_steer_id("steer");
    let viewer = app.tui.viewer().expect("a UI");
    let mut answer = Box::pin(viewer.session().act(smelt_control::Action::Unqueue));
    app.sync();
    assert!((&mut answer).now_or_never().is_none());
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        protocol::TurnEvent::Steered {
            turn_id: 1,
            ids: vec![id],
            delta: protocol::HistoryDelta::new(
                app.session_message_count(),
                vec![super::prompt::user_item("steer")],
            ),
        },
    )));
    let acted = answer.now_or_never().expect("an answer").expect("no error");
    assert_eq!(acted.prompt, None);
}

#[test]
fn empty_enter_promotes_turn_queue_to_request_queue() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.type_text("check this first");
    app.press(KeyCode::Enter);
    assert_eq!(
        app.state().queued_inputs,
        vec!["check this first".to_string()]
    );
    assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

    app.clear_actions();
    app.press(KeyCode::Enter);

    assert!(app.agent_running());
    assert_eq!(
        app.state().queued_inputs,
        vec!["check this first".to_string()]
    );
    assert_eq!(queue_stages(&app), vec!["request".to_string()]);
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                if input.provider_content().text_content() == "check this first")
    )));
}

#[test]
fn empty_enter_promotes_turn_queue_during_compacting() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.session.working.begin(TurnPhase::Compacting);

    app.type_text("check this first");
    app.press(KeyCode::Enter);
    assert_eq!(
        app.state().queued_inputs,
        vec!["check this first".to_string()]
    );
    assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

    app.clear_actions();
    app.press(KeyCode::Enter);

    assert!(app.agent_running());
    assert_eq!(
        app.state().queued_inputs,
        vec!["check this first".to_string()]
    );
    assert_eq!(queue_stages(&app), vec!["request".to_string()]);
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                if input.provider_content().text_content() == "check this first")
    )));
    assert!(!app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(_))
    )));
}

#[test]
fn enter_promotes_queued_image_prompt_to_current_request() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.type_text("see ");
    insert_prompt_image(&mut app, "pic.png");

    app.press(KeyCode::Enter);

    assert_eq!(app.state().queued_inputs, vec!["see [pic.png]".to_string()]);
    assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

    app.clear_actions();
    app.press(KeyCode::Enter);

    assert_eq!(queue_stages(&app), vec!["request".to_string()]);
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
            if input.provider_content().image_count() == 1)
    )));
}

#[test]
fn queued_image_starts_next_turn_with_attachment() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.type_text("inspect ");
    insert_prompt_image(&mut app, "pic.png");
    app.press(KeyCode::Enter);

    app.clear_actions();
    assert!(app.finish_turn());
    let _ = app.flush_persist();
    app.start_next_queued_input_if_idle();
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));

    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(payload)
            if payload.input.provider_content().image_count() == 1)
    )));
}

#[test]
fn request_queue_with_image_steers_and_unqueues_attachment() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.type_text("see ");
    insert_prompt_image(&mut app, "pic.png");

    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);

    assert_eq!(app.state().queued_inputs, vec!["see [pic.png]".to_string()]);
    assert_eq!(queue_stages(&app), vec!["request".to_string()]);
    assert_eq!(app.state().prompt_text, "");
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
            if matches!(input, protocol::StartTurnInput::User {
                content,
                display: Some(display),
                image_placement: Some(placement),
                command: false,
                ..
            } if content.image_count() == 1
                && display == "see [pic.png]"
                && placement.source == format!("see {}", crate::input::ATTACHMENT_MARKER)
                && placement.image_indices == [0]))
    )));

    app.clear_actions();
    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);

    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Withdraw { ids } if ids.len() == 1)
    )));
    assert_eq!(
        app.state().queued_inputs,
        vec!["see [pic.png]".to_string()],
        "the steer stays queued until the engine gives it back"
    );
    assert_eq!(app.state().prompt_text, "");

    app.answer_withdraw();

    assert!(app.agent_running());
    assert!(app.state().queued_inputs.is_empty());
    assert_eq!(
        app.state().prompt_text,
        format!("see {}", crate::input::ATTACHMENT_MARKER)
    );
    assert_eq!(app.prompt_attachment_count(), 1);
}

#[test]
fn unqueue_preserves_image_order_and_existing_prompt() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.type_text("first ");
    insert_prompt_image(&mut app, "one.png");
    app.press(KeyCode::Enter);
    app.type_text("second ");
    insert_prompt_image(&mut app, "two.png");
    app.press(KeyCode::Enter);
    app.type_text("draft");
    insert_prompt_image(&mut app, "draft.png");

    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);

    let marker = crate::input::ATTACHMENT_MARKER;
    assert_eq!(
        app.state().prompt_text,
        format!("first {marker}\nsecond {marker}\ndraft{marker}")
    );
    let pctx = crate::input::prompt_ctx_ref(&app.tui.ui);
    let labels: Vec<_> = pctx
        .buf
        .attachments
        .iter()
        .map(|attachment| attachment.display_label())
        .collect();
    assert_eq!(labels, ["[one.png]", "[two.png]", "[draft.png]"]);
}

#[test]
fn image_only_prompt_survives_queue_unqueue_and_requeue() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    insert_prompt_image(&mut app, "pic.png");
    app.press(KeyCode::Enter);
    assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);
    assert_eq!(
        app.state().prompt_text,
        crate::input::ATTACHMENT_MARKER.to_string()
    );

    app.clear_actions();
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
    assert_eq!(queue_stages(&app), vec!["request".to_string()]);
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
            if input.provider_content().image_count() == 1)
    )));
}

#[test]
fn repeated_image_and_literal_label_rewind_to_exact_positions() {
    let mut app = TestApp::builder().build();
    app.type_text("original");
    app.press(KeyCode::Enter);
    let _ = app.flush_persist();
    app.type_text("literal [pic.png] before ");
    insert_prompt_image(&mut app, "pic.png");
    let id = app.tui.prompt_buf().attachments[0].clone();
    app.type_text(" between ");
    {
        let pctx = crate::input::prompt_ctx_mut(&mut app.tui.ui);
        let pos = pctx.buf.source().len();
        let copy = smelt_buffer::attachment::Attachment::image(
            "copy.png".into(),
            id.data_url().to_owned(),
        );
        pctx.buf.text_mut().insert_marker(pos, copy);
        pctx.buf.text_mut().insert_marker(pos, id);
        pctx.win.set_cpos(pctx.buf.source().len());
    }
    app.type_text(" after");
    let expected = app.state().prompt_text;
    app.press(KeyCode::Enter);
    app.press(KeyCode::Enter);
    app.press(KeyCode::Enter);
    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);

    assert_eq!(app.state().prompt_text, expected);
    let pctx = crate::input::prompt_ctx_ref(&app.tui.ui);
    let labels: Vec<_> = pctx.buf.attachments.iter().map(|a| a.label()).collect();
    assert_eq!(labels, ["pic.png", "pic.png", "copy.png"]);
    assert_eq!(pctx.buf.attachments[0], pctx.buf.attachments[1]);
}

#[test]
fn promoted_image_interrupts_into_new_message_and_can_rewind() {
    let mut app = TestApp::builder().build();
    app.type_text("original");
    app.press(KeyCode::Enter);
    let _ = app.flush_persist();
    app.type_text("inspect ");
    insert_prompt_image(&mut app, "first.png");
    app.type_text(" then ");
    insert_prompt_image(&mut app, "second.png");
    app.press(KeyCode::Enter);
    app.press(KeyCode::Enter);
    assert_eq!(queue_stages(&app), vec!["request".to_string()]);

    app.clear_actions();
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(payload)
            if payload.input.provider_content().image_count() == 2)
    )));
    assert!(app.state().queued_inputs.is_empty());
    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);
    app.wait_for_rewind();
    assert_eq!(
        app.state().prompt_text,
        format!("inspect {0} then {0}", crate::input::ATTACHMENT_MARKER)
    );
    let labels: Vec<_> = app
        .tui
        .prompt_buf()
        .attachments
        .iter()
        .map(|a| a.label())
        .collect();
    assert_eq!(labels, ["first.png", "second.png"]);
}

#[test]
fn paused_turn_resumes_then_sends_queued_image_and_rewinds_it() {
    let mut app = TestApp::builder().build();
    app.type_text("original");
    app.press(KeyCode::Enter);
    let _ = app.flush_persist();
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        protocol::TurnEvent::TurnError {
            message: "quota exceeded".into(),
            kind: Some(protocol::ModelErrorKind::Quota),
            retry_at_ms: None,
        },
    )));
    app.wait_for_turn_dispatch();
    assert_eq!(app.session.intake(), Intake::Paused);
    app.type_text("retry with ");
    insert_prompt_image(&mut app, "pic.png");
    app.press(KeyCode::Enter);
    assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

    app.clear_actions();
    app.press(KeyCode::Enter);
    assert!(app.agent_running() || app.session.turn_submission_is_pending());
    assert_eq!(queue_stages(&app), vec!["turn".to_string()]);
    assert!(!app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(payload)
            if payload.input.provider_content().image_count() == 1)
    )));

    app.wait_for_turn_dispatch();
    assert!(app.finish_turn());
    app.wait_for_turn_dispatch();
    app.start_next_queued_input_if_idle();
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(payload)
            if payload.input.provider_content().image_count() == 1)
    )));
    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);
    app.wait_for_rewind();
    assert_eq!(
        app.state().prompt_text,
        format!("retry with {}", crate::input::ATTACHMENT_MARKER)
    );
    assert_eq!(app.prompt_attachment_count(), 1);
}

#[test]
fn full_queue_keeps_image_in_prompt() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    for _ in 0..MAX_QUEUED_MESSAGES {
        app.push_queued_message("waiting".to_string());
    }
    insert_prompt_image(&mut app, "pic.png");
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);

    assert_eq!(app.session.queue().len(), MAX_QUEUED_MESSAGES);
    assert_eq!(
        app.state().prompt_text,
        crate::input::ATTACHMENT_MARKER.to_string()
    );
    assert_eq!(app.prompt_attachment_count(), 1);
    assert!(!app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { .. })
    )));
}

#[test]
fn ctrl_enter_queues_prompt_to_current_request() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.push_queued_message("next turn".to_string());
    app.type_text("right now");

    app.clear_actions();
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);

    assert!(app.agent_running());
    assert_eq!(
        app.state().queued_inputs,
        vec!["right now".to_string(), "next turn".to_string()]
    );
    assert_eq!(
        queue_stages(&app),
        vec!["request".to_string(), "turn".to_string()]
    );
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                if input.provider_content().text_content() == "right now")
    )));
}

#[test]
fn ctrl_enter_slash_command_queues_expansion_to_current_request() {
    let mut app = TestApp::builder().build();
    assert!(app
        .run_session_lua(
            r#"
            smelt.cmd.register("request-body", function(ctx)
                local arg = ctx.args[1]
                smelt.engine.submit_command({
                    name = "request-body",
                    body = "expanded " .. (arg or ""),
                    display = "request-body " .. (arg or ""),
                })
            end, { busy = "queue_request" })
        "#
        )
        .is_ok());
    app.start_turn(1);
    app.push_queued_message("next turn".to_string());
    app.type_text("/request-body now");

    app.clear_actions();
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);

    assert_eq!(
        app.state().queued_inputs,
        vec!["/request-body now".to_string(), "next turn".to_string()]
    );
    assert_eq!(
        queue_stages(&app),
        vec!["request".to_string(), "turn".to_string()]
    );
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                if input.provider_content().text_content() == "expanded now"
                    && matches!(input, protocol::StartTurnInput::User { command: true, .. }))
    )));
}

#[test]
fn empty_enter_interrupts_promoted_request_queue() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.type_text("run now");
    app.press(KeyCode::Enter);
    app.press(KeyCode::Enter);
    assert_eq!(queue_stages(&app), vec!["request".to_string()]);

    app.clear_actions();
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));

    assert!(app.agent_running());
    assert!(app.state().queued_inputs.is_empty());
    assert!(
        !app.actions().iter().any(|action| matches!(
            action,
            Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Withdraw { .. })
        )),
        "the cancel ends the turn's steers, so none is withdrawn"
    );
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Cancel)
    )));
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(payload) if payload.input.provider_content().text_content() == "run now")
    )));
}

fn pending_queued_interrupt() -> (TestApp, std::sync::mpsc::Sender<()>) {
    let mut app = TestApp::builder().build();
    app.start_submitted_turn("initial");
    app.flush_persist();
    for message in ["first", "second"] {
        app.type_text(message);
        app.press(KeyCode::Enter);
    }
    let (started, release) = app.session.hold_turn_input();
    app.press(KeyCode::Enter);
    app.tui.submit_prompt(None, QueueStage::Turn);
    assert_each_frame_shows_once(&mut app, &["first", "second"]);
    started
        .recv_timeout(smelt_test_support::wait::WATCHDOG)
        .unwrap();
    app.drain_engine_sends();
    for _ in 0..4 {
        app.press(KeyCode::Enter);
    }
    assert!(!app.drain_engine_sends().iter().any(|command| matches!(
        command,
        protocol::UiCommand::Steer { .. } | protocol::UiCommand::Cancel
    )));
    (app, release)
}

#[test]
fn replacing_a_queued_request_during_preparation_steers_the_replacement() {
    let (mut app, release) = pending_queued_interrupt();
    assert!(app.tui.unqueue());
    app.sync();
    assert_eq!(app.state().prompt_text, "second");
    app.type_text(" edited");
    app.press(KeyCode::Enter);
    app.press(KeyCode::Enter);
    release.send(()).unwrap();
    app.wait_for_turn_dispatch();
    let sends = app.drain_engine_sends();
    assert!(!sends
        .iter()
        .any(|cmd| matches!(cmd, protocol::UiCommand::Cancel)));
    assert!(sends
        .iter()
        .any(|cmd| matches!(cmd, protocol::UiCommand::Steer { input, .. }
        if input.provider_content().text_content() == "second edited")));
}

#[test]
fn rapid_queued_interrupts_keep_both_messages_in_model_context() {
    let (mut app, release) = pending_queued_interrupt();
    release.send(()).unwrap();
    app.wait_for_turn_dispatch();

    let sends = app.drain_engine_sends();
    assert!(!sends
        .iter()
        .any(|cmd| matches!(cmd, protocol::UiCommand::Steer { .. })));
    let last = sends
        .iter()
        .rev()
        .find_map(|command| match command {
            protocol::UiCommand::StartTurn(payload) => Some(payload),
            _ => None,
        })
        .unwrap();
    assert_eq!(last.input.provider_content().text_content(), "second");
    let history = &last.history.items().unwrap().items;
    let users: Vec<_> = history
        .iter()
        .filter_map(|item| match item {
            protocol::HistoryItem::User { content, .. } => Some(content.text_content()),
            _ => None,
        })
        .collect();
    assert_eq!(users, ["initial", "first"]);
    assert!(app.state().queued_inputs.is_empty());
}

#[test]
fn turn_dispatches_while_the_session_writer_is_busy() {
    let mut app = TestApp::builder().build();
    app.type_text("baseline");
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.finish_turn());
    let _ = app.flush_persist();

    let release_persistence = app.pause_persistence();
    app.type_text("next request");
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();

    assert!(app.agent_running());
    assert!(!app.session.turn_submission_is_pending());
    assert!(!app.session_is_read_only());
    assert_eq!(app.state().prompt_text, "");
    release_persistence
        .send(())
        .expect("release session writer");
    assert!(matches!(
        app.flush_persist(),
        smelt_session::writer::PersistenceFlushOutcome::Durable
    ));
    assert!(!app.session_is_read_only());
}

#[test]
fn queued_process_status_dispatches_while_the_session_writer_is_busy() {
    let mut app = TestApp::builder().build();
    app.type_text("baseline");
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.finish_turn());
    let _ = app.flush_persist();

    let release_persistence = app.pause_persistence();
    let note = protocol::HistoryNote::notice("background process finished");
    assert!(app.session.start_delivery(note));
    app.wait_for_turn_dispatch();
    assert!(app.agent_running());
    assert!(!app.session.turn_submission_is_pending());
    release_persistence
        .send(())
        .expect("release session writer");
}

#[test]
fn input_after_a_stopped_turn_starts_a_new_turn() {
    for cancelled in [false, true] {
        let mut app = TestApp::builder().build();
        app.start_submitted_turn("initial request");
        app.flush_persist();
        let release = app.pause_persistence();
        app.discard_turn(if cancelled {
            TurnEnd::Cancelled { by: None }
        } else {
            TurnEnd::Complete
        });
        assert!(!app.agent_running());
        app.drain_engine_sends();
        app.type_text("follow-up");
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();
        assert!(queue_stages(&app).is_empty());
        assert!(app.agent_running());
        assert!(app.state().queued_inputs.is_empty());
        assert!(app.actions().iter().all(|action| !matches!(
            action,
            Action::EngineSend(command)
                if matches!(command.as_ref(), protocol::UiCommand::Steer { .. } | protocol::UiCommand::Cancel)
        )));
        release.send(()).unwrap();
    }
}

#[test]
fn ctrl_c_can_quit_while_a_stopped_turn_is_being_persisted() {
    for cancelled in [false, true] {
        let mut app = TestApp::builder().build();
        app.start_submitted_turn("initial request");
        app.flush_persist();
        let release = app.pause_persistence();
        app.discard_turn(if cancelled {
            TurnEnd::Cancelled { by: None }
        } else {
            TurnEnd::Complete
        });
        assert!(app.tui.dispatch_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        ))));
        release.send(()).unwrap();
        app.flush_persist();
    }
}

#[test]
fn explicit_queue_acceptance_waits_only_for_provider_limits() {
    use protocol::ModelErrorKind;

    for kind in [
        Some(ModelErrorKind::Cancelled),
        Some(ModelErrorKind::Quota),
        Some(ModelErrorKind::RateLimited),
        Some(ModelErrorKind::Network),
        None,
    ] {
        let waits = matches!(
            kind,
            Some(ModelErrorKind::Quota | ModelErrorKind::RateLimited)
        );
        for target in [QueueStage::Turn, QueueStage::Request] {
            for full in [false, true] {
                let mut app = TestApp::builder().build();
                let pause = TurnPause {
                    kind,
                    retry_at_ms: Some(123_000),
                };
                app.session.conversation.turns.pause = Some(pause);
                if full {
                    for _ in 0..MAX_QUEUED_MESSAGES {
                        assert!(app.session.queue_mut().try_push(
                            QueueStage::Turn,
                            QueuedInput::request_from_text("queued", "queued", 0)
                        ));
                    }
                }
                assert_eq!(
                    app.session.enqueue(
                        target,
                        QueuedInput::request_from_text("follow-up", "follow-up", 0),
                    ),
                    !full,
                );
                assert_eq!(
                    app.session.conversation.turns.pause,
                    if !full && !waits { None } else { Some(pause) },
                );
                if !full {
                    app.sync();
                    let expected = if waits { target } else { QueueStage::Turn };
                    assert_eq!(queue_stages(&app), vec![expected.as_str()]);
                }
            }
        }
    }
}

#[test]
fn command_after_cancellation_dispatches_without_an_extra_enter() {
    for (busy, modifiers) in [
        ("queue_command", KeyModifiers::NONE),
        ("queue_command", KeyModifiers::CONTROL),
        ("queue_request", KeyModifiers::NONE),
        ("queue_request", KeyModifiers::CONTROL),
    ] {
        let mut app = TestApp::builder().build();
        assert!(app.run_lua(&format!(
            r#"smelt.cmd.register("follow-up", function()
                smelt.engine.submit_command({{ name = "follow-up", body = "next request", display = "follow-up" }})
            end, {{ busy = "{busy}" }})"#
        )));
        app.start_submitted_turn("initial request");
        app.flush_persist();
        let release = app.pause_persistence();
        app.discard_turn(TurnEnd::Cancelled { by: None });
        app.type_text("/follow-up");
        app.press_mod(KeyCode::Enter, modifiers);
        app.wait_for_turn_dispatch();
        assert!(queue_stages(&app).is_empty());
        assert!(app.agent_running(), "command stayed paused: {busy}");
        assert!(app.state().queued_inputs.is_empty());
        release.send(()).unwrap();
    }
}

#[test]
fn interrupt_starts_queued_request_while_the_writer_is_paused() {
    let mut app = TestApp::builder().build();
    app.type_text("first turn");
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.agent_running());
    let _ = app.flush_persist();
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        protocol::TurnEvent::ToolStarted {
            invocation_id: protocol::InvocationId::new(1),
            call_id: "call-1".into(),
            tool_name: "read_file".into(),
            args: std::collections::HashMap::new(),
            called_at_ms: 1,
        },
    )));

    app.type_text("run now");
    app.press(KeyCode::Enter);
    app.press(KeyCode::Enter);
    assert_eq!(queue_stages(&app), vec!["request".to_string()]);

    let release_persistence = app.pause_persistence();

    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.agent_running(), "queued request did not start");
    assert!(app.state().queued_inputs.is_empty());

    release_persistence
        .send(())
        .expect("release terminal transition");
    let flush = app.flush_persist();
    assert!(
        matches!(
            flush,
            smelt_session::writer::PersistenceFlushOutcome::Durable
        ),
        "terminal transition did not become durable: {flush:?}"
    );

    assert!(
        !app.session_is_read_only(),
        "queued request made the session read-only: {}",
        app.session.conversation.open().read_only_reason()
    );
    assert!(app.session_snapshot().history.iter().any(|item| {
        matches!(item, protocol::HistoryItem::User { content, .. }
            if content.text_content() == "run now")
    }));

    app.set_session_title(
        "Writable after interrupt".into(),
        "writable-after-interrupt".into(),
        None,
    );
    let _ = app.flush_persist();
    assert_eq!(
        app.session_snapshot().title.as_deref(),
        Some("Writable after interrupt")
    );
}

#[test]
fn empty_enter_promotes_queued_custom_command_expansion() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    assert!(app.run_session_lua(
        r#"smelt.engine.submit_command({ name = "queued-custom", body = "custom body", display = "queued-custom" })"#
    ).is_ok());
    assert_eq!(
        app.state().queued_inputs,
        vec!["/queued-custom".to_string()]
    );
    assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

    app.clear_actions();
    app.press(KeyCode::Enter);

    assert!(app.agent_running());
    assert_eq!(
        app.state().queued_inputs,
        vec!["/queued-custom".to_string()]
    );
    assert_eq!(queue_stages(&app), vec!["request".to_string()]);
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                if input.provider_content().text_content() == "custom body"
                    && matches!(input, protocol::StartTurnInput::User { command: true, .. }))
    )));
}

#[test]
fn queue_request_busy_command_enqueues_expanded_request() {
    let mut app = TestApp::builder().build();
    assert!(app
        .run_session_lua(
            r#"
            smelt.cmd.register("qbody", function(ctx)
                local arg = ctx.args[1]
                smelt.engine.submit_command({
                    name = "qbody",
                    body = "expanded " .. (arg or ""),
                    display = "qbody " .. (arg or ""),
                })
            end, { busy = "queue_request" })
        "#
        )
        .is_ok());
    app.start_turn(1);
    app.type_text("/qbody arg");
    app.press(KeyCode::Enter);

    assert_eq!(app.state().queued_inputs, vec!["/qbody arg".to_string()]);
    assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

    app.clear_actions();
    app.press(KeyCode::Enter);

    assert_eq!(queue_stages(&app), vec!["request".to_string()]);
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                if input.provider_content().text_content() == "expanded arg"
                    && matches!(input, protocol::StartTurnInput::User { command: true, .. }))
    )));
}

#[test]
fn queue_request_busy_command_overrides_survive_interrupt_start() {
    let mut app = TestApp::builder().build();
    assert!(app
        .run_session_lua(
            r#"
            smelt.cmd.register("qoverride", function(_)
                smelt.engine.submit_command({
                    name = "qoverride",
                    body = "override body",
                    overrides = { reasoning_effort = "high" },
                    display = "qoverride",
                })
            end, { busy = "queue_request" })
        "#
        )
        .is_ok());
    app.start_turn(1);
    app.type_text("/qoverride");
    app.press(KeyCode::Enter);
    app.press(KeyCode::Enter);
    assert_eq!(queue_stages(&app), vec!["request".to_string()]);

    app.clear_actions();
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));

    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(payload)
            if payload.input.provider_content().text_content() == "override body"
                && payload.reasoning_effort == protocol::ReasoningEffort::High)
    )));
}

#[test]
fn invalid_busy_callback_rejects_prompt_submission_without_running_or_queueing() {
    for body in ["error('policy failed')", "return 'invalid'", "return {}"] {
        for modifiers in [KeyModifiers::NONE, KeyModifiers::CONTROL] {
            let mut app = TestApp::builder().build();
            assert!(app
                .run_session_lua(&format!(
                    r#"
                smelt.cmd.register("probe", function() _G.probe_ran = 1 end, {{
                    busy = "run",
                    busy_fn = function(arg)
                        assert(smelt.engine.state().turn_active)
                        assert(arg == "some arguments")
                        {body}
                    end,
                }})
            "#
                ))
                .is_ok());
            app.start_turn(1);
            app.type_text("/probe some arguments");
            app.press_mod(KeyCode::Enter, modifiers);
            assert!(app.state().queued_inputs.is_empty());
            assert_eq!(app.session.lua_int_global("probe_ran"), None);
            assert!(app.lua_messages_contain("cannot resolve /probe busy behavior"));
            assert_eq!(app.current_turn_id(), Some(1));
            assert!(app.agent_running());
        }
    }
}

#[test]
fn blocked_slash_command_does_not_enqueue_while_running() {
    let mut app = TestApp::builder().build();
    assert!(app.run_session_lua(
        r#"
            smelt.cmd.register("blocked", function(_)
                _G.blocked_ran = 1
                smelt.engine.submit_command({ name = "blocked", body = "should not run", display = "blocked" })
            end, { busy = "reject" })
        "#
    ).is_ok());
    app.start_turn(1);
    app.type_text("/blocked arg");
    app.press(KeyCode::Enter);

    assert!(app.state().queued_inputs.is_empty());
    assert_eq!(app.session.lua_int_global("blocked_ran"), None);
}

#[test]
fn empty_enter_does_not_interrupt_for_turn_only_status_item() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    let note = protocol::HistoryNote::notice("Background process 42 exited.");
    app.session
        .queue_mut()
        .try_push(QueueStage::Turn, QueuedInput::Delivery(note));

    app.clear_actions();
    app.press(KeyCode::Enter);

    assert!(app.agent_running());
    assert_eq!(
        app.state().queued_inputs,
        vec!["Background process 42 exited.".to_string()]
    );
    assert_eq!(queue_stages(&app), vec!["turn".to_string()]);
    assert!(!app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Cancel | protocol::UiCommand::Steer { .. } | protocol::UiCommand::StartTurn(_))
    )));
}

#[test]
fn empty_enter_busy_without_agent_does_not_promote_to_request() {
    let mut app = TestApp::builder().build();
    assert!(app
        .run_session_lua("_G._busy_handle = smelt.work.busy('busy')")
        .is_ok());
    app.type_text("wait for busy");
    app.press(KeyCode::Enter);
    assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

    app.clear_actions();
    app.press(KeyCode::Enter);

    assert!(!app.agent_running());
    assert_eq!(app.state().queued_inputs, vec!["wait for busy".to_string()]);
    assert_eq!(queue_stages(&app), vec!["turn".to_string()]);
    assert!(!app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { .. })
    )));
}

#[test]
fn steered_ack_drains_only_request_queue() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.push_queued_message("request now".to_string());
    app.push_queued_message("next turn".to_string());
    app.press(KeyCode::Enter);
    assert_eq!(
        queue_stages(&app),
        vec!["request".to_string(), "turn".to_string()]
    );

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        protocol::TurnEvent::Steered {
            turn_id: 1,
            ids: vec![app.sent_steer_id("request now")],
            delta: protocol::HistoryDelta::new(
                app.session_message_count(),
                vec![
                    protocol::HistoryItem::user(protocol::Content::text("request now"))
                        .with_sent_at_ms(1_742_567_823_000),
                ],
            ),
        },
    )));

    assert_eq!(app.state().queued_inputs, vec!["next turn".to_string()]);
    assert_eq!(queue_stages(&app), vec!["turn".to_string()]);

    app.clear_actions();
    app.press(KeyCode::Enter);

    assert_eq!(app.state().queued_inputs, vec!["next turn".to_string()]);
    assert_eq!(queue_stages(&app), vec!["request".to_string()]);
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::Steer { input, .. }
                if input.provider_content().text_content() == "next turn")
    )));
}

#[test]
fn interrupt_keeps_pending_delivery_before_queued_message() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.session
        .handle_job_completed(smelt_tools::process::JobCompletion {
            id: "4242".into(),
            name: None,
            exit_code: Some(0),
            termination: protocol::JobTermination::Exited,
            output: String::new(),
        });
    app.push_queued_message("interrupt now".to_string());
    app.press(KeyCode::Enter);
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();

    let history = app.session_history();
    let delivery = history
        .iter()
        .position(|item| {
            item.as_note()
                .is_some_and(|note| note.delivery_event().is_some())
        })
        .expect("the delivery joins the history");
    let message = history
        .iter()
        .position(|item| {
            matches!(item, protocol::HistoryItem::User { content, .. }
                if content.text_content() == "interrupt now")
        })
        .expect("the queued message starts the next turn");
    assert!(delivery < message);
    assert!(app.session.conversation.pending.appends().is_empty());
}

#[test]
fn interrupt_starts_request_queue_before_turn_queue() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.push_queued_message("run first".to_string());
    app.push_queued_message("run second".to_string());
    app.press(KeyCode::Enter);
    assert_eq!(
        queue_stages(&app),
        vec!["request".to_string(), "turn".to_string()]
    );

    app.clear_actions();
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));

    assert!(app.agent_running());
    assert_eq!(app.state().queued_inputs, vec!["run second".to_string()]);
    assert_eq!(queue_stages(&app), vec!["turn".to_string()]);
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(payload) if payload.input.provider_content().text_content() == "run first")
    )));
}

#[test]
fn empty_enter_continue_does_not_add_user_block() {
    let mut app = TestApp::builder().build();
    app.type_text("before");
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    let first_turn_id = app.current_turn_id().expect("first turn starts");
    app.push_assistant_text("done");
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        protocol::TurnEvent::TurnComplete {
            turn_id: first_turn_id,
            history: None,
            meta: None,
        },
    )));
    let user_blocks_before = app
        .tui
        .transcript
        .history()
        .blocks()
        .iter()
        .filter_map(|id| app.tui.transcript.history().block(*id))
        .filter(|block| matches!(block, Block::User { .. }))
        .count();
    app.clear_actions();

    app.wait_for_turn_dispatch();
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));

    assert!(app.agent_running());
    let history = app.tui.transcript.history();
    let user_blocks_after = history
        .blocks()
        .iter()
        .filter_map(|id| history.block(*id))
        .filter(|block| matches!(block, Block::User { .. }))
        .count();
    assert_eq!(user_blocks_after, user_blocks_before);
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(cmd) if matches!(cmd.as_ref(), protocol::UiCommand::StartTurn(payload) if payload.input.provider_content().is_empty())
    )));
}

#[test]
fn busy_submit_queues_without_starting_agent_turn() {
    let mut app = TestApp::builder().build();
    app.session.core.busy.push_token("background".to_string());
    app.type_text("run later");

    app.press(KeyCode::Enter);

    let state = app.state();
    assert!(
        !state.agent_running,
        "busy-only submit should not start an agent turn immediately"
    );
    assert_eq!(state.queued_inputs, vec!["run later".to_string()]);
    assert_eq!(state.prompt_text, "");
}
