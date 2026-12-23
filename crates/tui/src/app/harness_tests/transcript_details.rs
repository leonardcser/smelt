use super::*;

/// The blocks resident for a `LUA_SPARSE_RECORDS`-record transcript stay within one record
/// window and the record above it.
fn assert_lua_detail_stays_in_one_window(
    snapshot: &crate::app::transcript::TranscriptMemorySnapshot,
    context: &str,
) {
    assert!(
        snapshot.window_records < LUA_SPARSE_RECORDS && snapshot.offstage_blocks <= 1,
        "{context}: {snapshot:?}"
    );
}

/// Records of the sparse Lua detail transcript: several record windows.
const LUA_SPARSE_RECORDS: usize = 3000;

#[test]
fn lua_transcript_detail_apis_load_sparse_windows_without_retaining_them() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 32);
    for index in 0..LUA_SPARSE_RECORDS {
        let marker = match index {
            10 => "lua sparse early exact marker",
            index if index == LUA_SPARSE_RECORDS - 1 => "lua sparse tail exact marker",
            _ => "ordinary lua sparse content",
        };
        let content = format!("block {index}: {marker}");
        if index == 10 {
            app.push_transcript_block(smelt_core::Block::User {
                text: content,
                image_labels: Vec::new(),
                command: false,
                sent_at_ms: None,
            });
        } else {
            app.push_transcript_block(smelt_core::Block::Text {
                content: content.into(),
            });
        }
    }
    app.save_session_and_flush();
    let loaded = crate::app::transcript::LoadedTranscript::stored_tail(
        app.core_probe()
            .sessions
            .address(app.session_snapshot().id.clone()),
        100,
        32,
    )
    .expect("load sparse transcript");
    app.clear_transcript();
    app.replace_loaded_transcript_for_harness(loaded);
    app.render_silent();

    app.run_lua_result(
        r#"
            _G.lua_sparse_tail_text = nil
            _G.lua_sparse_tail_block_count = nil
            _G.lua_sparse_tail_last_row = nil
            local immediate_text = smelt.transcript.loaded_text_expensive(function(text)
                _G.lua_sparse_tail_text = text
            end)
            local immediate_blocks = smelt.transcript.loaded_blocks_expensive(function(blocks)
                _G.lua_sparse_tail_block_count = #blocks
                _G.lua_sparse_tail_last_row = blocks[#blocks].first_row
            end)
            assert(type(immediate_text) == "string")
            assert(type(immediate_blocks) == "table")
            assert(lua_sparse_tail_text == nil)
            assert(lua_sparse_tail_block_count == nil)
        "#,
    )
    .expect("request sparse tail transcript details");
    app.render_silent();
    app.run_lua_result(
        r#"
            assert(lua_sparse_tail_text:find("lua sparse tail exact marker", 1, true))
            assert(lua_sparse_tail_block_count > 0)
            local rows = smelt.transcript.rows(lua_sparse_tail_last_row, 1)
            assert(type(rows) == "table")
        "#,
    )
    .expect("materialize sparse tail transcript details");
    let tail_snapshot = app.conversation_probe().transcript().memory_snapshot();
    assert!(
        tail_snapshot.window_loads < 100,
        "simultaneous Lua detail requests duplicated window loads: {tail_snapshot:?}"
    );
    assert_lua_detail_stays_in_one_window(
        &tail_snapshot,
        "Lua detail operation retained more than its window",
    );

    assert!(app.run_lua(
        r#"
            local view = assert(smelt.transcript.view())
            local target = assert(view:previous_block({ role = "user" }))
            assert(target.first_line:find("lua sparse early exact marker", 1, true))
            assert(smelt.transcript.reveal(target, { move_cursor = true }))
        "#,
    ));
    app.render_silent();
    app.run_lua_result(
        r#"
            _G.lua_sparse_early_text = nil
            smelt.transcript.loaded_text_expensive(function(text)
                _G.lua_sparse_early_text = text
            end)
        "#,
    )
    .expect("request sparse early transcript text");
    app.render_silent();
    app.run_lua_result(
        r#"
            assert(lua_sparse_early_text:find("lua sparse early exact marker", 1, true))
        "#,
    )
    .expect("materialize sparse early transcript text");
    let early_snapshot = app.conversation_probe().transcript().memory_snapshot();
    assert!(early_snapshot.window_loads > tail_snapshot.window_loads);
    assert_lua_detail_stays_in_one_window(
        &early_snapshot,
        "Lua reveal/detail retained more than its window",
    );

    app.run_lua_result(
        r#"
            smelt.transcript.loaded_text_expensive(function(_)
                error("stale detail callback must not run")
            end)
        "#,
    )
    .expect("request transcript detail before Lua reload");
    app.reload_lua();
    app.render_silent();
    let stale_snapshot = app.conversation_probe().transcript().memory_snapshot();
    assert_lua_detail_stays_in_one_window(
        &stale_snapshot,
        "stale Lua detail request retained more than its window",
    );

    app.run_lua_result(
        r#"
            smelt.transcript.loaded_text_expensive(function(_)
                error("intentional transcript detail callback failure")
            end)
        "#,
    )
    .expect("request failing transcript detail callback");
    app.render_silent();
    let error_snapshot = app.conversation_probe().transcript().memory_snapshot();
    assert_lua_detail_stays_in_one_window(
        &error_snapshot,
        "failed Lua detail callback retained more than its window",
    );
}
