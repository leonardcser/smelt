use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stored_lua_conversation_reads_in_a_task() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.ensure_writer_ready();
    for text in ["first user", "second user"] {
        app.session.stage_request_history_item(
            protocol::HistoryItem::user(protocol::Content::text(text)),
            Some(smelt_core::Block::User {
                text: text.into(),
                image_labels: Vec::new(),
                command: false,
                sent_at_ms: None,
            }),
        );
    }
    app.save_session_and_flush();
    let id = app.session_snapshot().id.clone();
    assert!(app.resume_session(&id));
    app.run_lua_result(
        r#"
        smelt.spawn(function()
            local session = smelt.sessions.current()
            local all = session:conversation().rows
            local last = session:messages({ limit = 1 }).rows
            read = all[1].text .. "," .. all[2].text .. "|" .. last[1].text .. "|" .. #last
        end)
    "#,
    )
    .unwrap();
    tokio::time::timeout(smelt_test_support::wait::WATCHDOG, async {
        while app
            .eval_lua::<Option<String>>("return read")
            .unwrap()
            .is_none()
        {
            app.feed_one(SourceEvent::LuaWakeup);
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        app.eval_lua::<String>("return read").unwrap(),
        "first user,second user|second user|1"
    );
}

#[test]
fn what_lua_waits_for_ends_quietly_when_the_ui_leaves_the_session() {
    let mut app = TestApp::builder().build();
    app.run_session_lua("smelt.skills.list = function() smelt.sleep(60000) end")
        .unwrap();
    app.run_lua_result(
        r#"
        smelt.spawn(function()
            local answer, err = smelt.engine.ask({ system = "s", messages = { { role = "user", content = "hi" } } })
            asked = answer == nil and err.kind
        end)
        smelt.spawn(function() smelt.skills.list() end)
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    app.sync();
    assert_eq!(
        app.eval_lua::<Option<String>>("return asked").unwrap(),
        None
    );

    app.run_prompt_command("/clear");
    app.sync();

    let log = app.tui.lua.core_shared().services.messages.lock().unwrap();
    let errors: Vec<_> = log.entries().iter().map(|entry| &entry.full).collect();
    assert!(errors.is_empty(), "{errors:?}");
    drop(log);
    assert_eq!(app.eval_lua::<String>("return asked").unwrap(), "cancelled");
}
