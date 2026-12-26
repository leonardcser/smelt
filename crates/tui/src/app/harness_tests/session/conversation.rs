use super::*;

#[test]
fn streaming_save_keeps_deltas_that_arrive_after_its_capture() {
    let mut app = TestApp::builder().build();
    app.start_submitted_turn("initial request");
    let release = app.pause_persistence();
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        protocol::TurnEvent::TextDelta {
            delta: "captured streaming text α".into(),
        },
    )));
    app.save_session();
    assert!(!app.session.conversation.document().has_uncaptured_work());
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        protocol::TurnEvent::TextDelta {
            delta: " newer text 界".into(),
        },
    )));
    assert!(app.session.conversation.document().has_uncaptured_work());
    release.send(()).unwrap();
    app.save_session_and_flush();
    assert!(!app.session.conversation.open().has_unflushed_work());

    let reader = app
        .session
        .core
        .sessions
        .reader(&app.session_snapshot().id)
        .unwrap();
    let count = reader.head().unwrap().transcript_record_count.get();
    let saved = reader.transcript_range(count - 1, count).unwrap();
    let record =
        smelt_core::TranscriptBlockRecord::try_from(saved.into_iter().next().unwrap()).unwrap();
    assert_eq!(
        record.block.raw_text().unwrap(),
        "captured streaming text α newer text 界"
    );
    assert_eq!(record.content_hash, record.block.content_hash());
}
