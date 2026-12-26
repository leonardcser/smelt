use super::*;
use protocol::TurnEvent;

fn prompt_has_command_highlight(app: &mut TestApp) -> bool {
    app.render_silent();
    !app.ui_probe()
        .buf(crate::app::PROMPT_EDIT_BUF)
        .expect("prompt buffer")
        .highlights_at(0)
        .is_empty()
}

#[test]
fn theme_metadata_tracks_launch_reload_and_failed_candidates() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    let renderer = r#"
        smelt.extend("transcript.root", "test.replace", function(_)
            return smelt.layout.text('palette: ' .. tostring(smelt.theme.current().light)
                .. ' / ' .. tostring(smelt.theme.current().syntax))
        end)
    "#;
    std::fs::write(
        &init,
        format!("smelt.theme.apply('catppuccin-mocha')\n{renderer}"),
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    app.set_terminal_size(80, 24);
    app.push_transcript_block(smelt_core::Block::Text {
        content: "fallback renderer".into(),
    });
    assert!(app
        .render_to_frame()
        .text()
        .contains("palette: false / Catppuccin Mocha"));

    for (source, succeeds, palette) in [
        (
            format!("smelt.theme.apply('catppuccin-latte')\n{renderer}"),
            true,
            "palette: true / Catppuccin Latte",
        ),
        (
            "smelt.theme.apply('catppuccin-mocha'); error('reject candidate')".into(),
            false,
            "palette: true / Catppuccin Latte",
        ),
        (renderer.into(), true, "palette: false / nil"),
    ] {
        let generation = app.lua_probe().id();
        std::fs::write(&init, source).unwrap();
        app.reload_lua();
        assert_eq!(app.tui.lua.failure().is_none(), succeeds);
        assert_eq!(app.lua_probe().id(), generation + u64::from(succeeds));
        app.set_terminal_size(79, 24);
        app.render_silent();
        app.set_terminal_size(80, 24);
        let frame = app.render_to_frame();
        assert!(
            frame.text().contains(palette),
            "want {palette}: {}",
            frame.text()
        );
    }
}

#[test]
fn session_tint_groups_are_replaceable_and_invalid_layers_are_atomic() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        smelt.theme.set('SmeltSlug', { bg = 42 })
        smelt.theme.set('Custom', { bg = 7, bold = true })
        smelt.extend('theme.tint_groups', 'test', function(_, color) return { Custom = { fg = color } } end)
        smelt.theme.set_session({ tint = 111 })
        assert(smelt.theme.get('SmeltSlug').bg == 42)
        local style = smelt.theme.get('Custom')
        assert(style.fg == 111 and style.bg == 7 and style.bold)
        smelt.theme.set('Custom', { bg = 8 })
        assert(smelt.theme.get('Custom').bg == 8 and smelt.theme.get('Custom').fg == 111)
        assert(not pcall(smelt.theme.set_session, { tint = 999 }))
        assert(not pcall(smelt.theme.set_session, { theme = 'no-such-theme' }))
        assert(smelt.theme.session().tint == 111 and smelt.theme.get('Custom').fg == 111)
        smelt.theme.set_session({})
        assert(smelt.theme.get('Custom').fg == nil and smelt.theme.get('Custom').bg == 8)
    "#,
    )
    .unwrap();
}

#[test]
fn active_tint_follows_the_new_mapping_only_after_a_successful_reload() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    let mapping = |group: &str| {
        format!("smelt.extend('theme.tint_groups', 'test', function(_, c) return {{ {group} = {{ fg = c }} }} end)")
    };
    std::fs::write(&init, mapping("First")).unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    app.run_lua_result("smelt.theme.set_session({ tint = 111 })")
        .unwrap();
    std::fs::write(
        &init,
        format!("{}; error('broken config')", mapping("Second")),
    )
    .unwrap();
    app.reload_lua();
    app.run_lua_result("assert(smelt.theme.get('First').fg == 111)")
        .unwrap();
    std::fs::write(&init, mapping("Second")).unwrap();
    app.reload_lua();
    app.run_lua_result(
        "assert(smelt.theme.get('Second').fg == 111); assert(smelt.theme.get('First').fg == nil)",
    )
    .unwrap();
    app.run_lua_result("smelt.theme.set_layer(nil, { Custom = { fg = 87 } })")
        .unwrap();
    app.reload_lua();
    app.run_lua_result(
        "assert(not smelt.theme.session().tint and smelt.theme.get('Custom').fg == 87)",
    )
    .unwrap();
}

#[test]
fn session_theme_and_color_show_over_config_and_ready_handlers() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
        smelt.theme.set("SmeltStatusBg", { bg = 52 })
        smelt.events.on("ready", function()
            smelt.theme.apply("dracula")
            smelt.theme.set("SmeltSlug", { bg = { dark = 33, light = 34 } })
        end)
        "#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    for command in ["/theme catppuccin-latte", "/color mint"] {
        app.type_text(command);
        app.press(KeyCode::Enter);
        app.drive_lua_tasks();
    }
    let session_shows = r#"
        assert(smelt.theme.current().syntax == "Catppuccin Latte")
        assert(smelt.theme.get("SmeltSlug").bg == 115)
        assert(smelt.theme.get("SmeltSeparator").fg == 115)
        assert(smelt.theme.get("SmeltStatusBg").bg ~= 52)
        local session = smelt.theme.session()
        assert(session.theme == "catppuccin-latte" and session.tint == 115)
    "#;
    app.run_lua_result(session_shows).unwrap();

    app.run_lua_result(
        r#"smelt.theme.apply("dracula"); smelt.theme.set("SmeltSlug", { bg = 33 })"#,
    )
    .unwrap();
    app.run_lua_result(session_shows).unwrap();

    app.reload_lua();
    app.run_lua_result(session_shows).unwrap();

    app.run_lua_result("smelt.theme.set_session({ tint = false })")
        .unwrap();
    app.run_lua_result(
        r#"
        local session = smelt.theme.session()
        assert(session.theme == nil and session.tint == nil)
        assert(smelt.theme.get("SmeltSlug").bg == 33)
        assert(smelt.theme.current().syntax ~= "Catppuccin Latte")
        "#,
    )
    .unwrap();
}

#[test]
fn session_appearance_changed_during_unload_reaches_the_new_generation() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        smelt.events.on("unload", function()
            smelt.theme.set_session({ tint = 81 })
        end)
    "#,
    )
    .unwrap();
    app.reload_lua();
    app.run_lua_result("assert(smelt.theme.get('SmeltSlug').bg == 81)")
        .unwrap();
    assert_eq!(
        app.tui.ui.theme().get("SmeltSlug").bg,
        Some(smelt_core::style::Color::AnsiValue(81))
    );
}

#[test]
fn launch_and_reload_evaluate_each_config_phase_once_per_generation() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config_dir = root.path().join("config");
    let runtime_dir = root.path().join("runtime");
    let runtime_smelt = runtime_dir.join("smelt");
    let project_dir = root.path().join("project");
    let project_config_dir = project_dir.join(".smelt");

    std::fs::create_dir_all(config_dir.join("lua")).unwrap();
    std::fs::create_dir_all(runtime_smelt.join("commands")).unwrap();
    std::fs::create_dir_all(&project_config_dir).unwrap();

    let color_command = format!(
        "_G.__autoload_count = (_G.__autoload_count or 0) + 1\n{}",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../runtime/lua/smelt/commands/color.lua"
        ))
    );
    std::fs::write(runtime_smelt.join("commands/color.lua"), color_command).unwrap();
    std::fs::write(
        config_dir.join("early.lua"),
        "_G.__early_count = (_G.__early_count or 0) + 1\n",
    )
    .unwrap();
    std::fs::write(
        config_dir.join("init.lua"),
        "_G.__config_count = (_G.__config_count or 0) + 1\nrequire('count')\n",
    )
    .unwrap();
    std::fs::write(
        config_dir.join("lua/count.lua"),
        "_G.__module_count = (_G.__module_count or 0) + 1\n",
    )
    .unwrap();
    std::fs::write(
        project_config_dir.join("early.lua"),
        "_G.__project_early_count = (_G.__project_early_count or 0) + 1\n",
    )
    .unwrap();
    std::fs::write(
        project_config_dir.join("init.lua"),
        "_G.__project_count = (_G.__project_count or 0) + 1\n",
    )
    .unwrap();

    smelt_core::trust::TrustStore::new(home.join("state/smelt"))
        .mark_trusted(&project_dir)
        .unwrap();

    let mut app = TestApp::builder()
        .with_runtime_home(&home)
        .with_config_dir(&config_dir)
        .with_runtime_override(runtime_dir)
        .with_cwd(&project_dir)
        .build();

    assert_eq!(
        app.lua_probe().id(),
        1,
        "launch must replace the early generation"
    );
    for name in [
        "__early_count",
        "__autoload_count",
        "__config_count",
        "__module_count",
        "__project_early_count",
        "__project_count",
    ] {
        assert_eq!(app.lua_int_global(name), Some(1), "{name} launch count");
    }

    app.reload_lua();

    assert_eq!(
        app.lua_probe().id(),
        2,
        "reload must commit the next generation"
    );
    for name in [
        "__autoload_count",
        "__config_count",
        "__module_count",
        "__project_count",
    ] {
        assert_eq!(app.lua_int_global(name), Some(1), "{name} reload count");
    }
}

#[test]
fn internal_lua_capabilities_stay_private_across_user_sources_and_reload() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config_dir = root.path().join("config");
    let runtime_dir = root.path().join("runtime");
    let project_dir = root.path().join("project");
    let project_config_dir = project_dir.join(".smelt");
    let project_runtime_dir = project_config_dir.join("runtime/smelt");

    std::fs::create_dir_all(config_dir.join("lua")).unwrap();
    std::fs::create_dir_all(runtime_dir.join("smelt/commands")).unwrap();
    std::fs::create_dir_all(&project_runtime_dir).unwrap();

    let probe = r#"
        assert(__smelt_internal == nil)
        assert(rawget(_G, "__smelt_internal") == nil)
        assert(rawget(_G, "__smelt_lifecycle_latest__") == nil)
        assert(rawget(_G, "__smelt_raw_engine_ask__") == nil)
        assert(rawget(_G, "__smelt_raw_tools_register__") == nil)
        assert(rawget(smelt.confirm, "__resolve") == nil)
        assert(smelt.notebook == nil)
        assert(rawget(smelt.session, "_rewind_active_turn_if_clean") == nil)
        assert(package.loaded.__smelt_internal == nil)
        assert(not pcall(require, "__smelt_internal"))
        assert(debug == nil or type(debug.getregistry) ~= "function")
        assert(type(smelt.state.get("internal-privacy-probe")) == "table")
        assert(smelt.ns("internal-privacy-probe") ~= nil)
    "#;
    let source = |marker: &str| format!("{probe}\n_G.{marker} = true\n");

    std::fs::write(
        config_dir.join("init.lua"),
        format!("{}\nrequire('privacy')\n", source("user_init_private")),
    )
    .unwrap();
    std::fs::write(
        config_dir.join("lua/privacy.lua"),
        source("user_plugin_private"),
    )
    .unwrap();
    std::fs::write(
        project_config_dir.join("init.lua"),
        format!(
            "{}\nrequire('smelt.project_privacy_probe')\n",
            source("project_init_private")
        ),
    )
    .unwrap();
    // A user override keeps the name of a bundled module. Source origin, not
    // module name, determines capability access.
    std::fs::write(
        runtime_dir.join("smelt/commands/color.lua"),
        source("user_override_private"),
    )
    .unwrap();
    std::fs::write(
        project_runtime_dir.join("project_privacy_probe.lua"),
        source("project_override_private"),
    )
    .unwrap();

    smelt_core::trust::TrustStore::new(home.join("state/smelt"))
        .mark_trusted(&project_dir)
        .unwrap();

    let mut app = TestApp::builder()
        .with_runtime_home(&home)
        .with_config_dir(&config_dir)
        .with_runtime_override(runtime_dir)
        .with_cwd(&project_dir)
        .build();

    let markers = [
        "user_init_private",
        "user_plugin_private",
        "project_init_private",
        "user_override_private",
        "project_override_private",
    ];
    for marker in markers {
        assert!(
            app.eval_lua::<bool>(&format!("return {marker}"))
                .unwrap_or(false),
            "{marker} launch probe"
        );
    }

    let generation = app.lua_probe().id();
    app.reload_lua();
    assert_eq!(app.lua_probe().id(), generation.wrapping_add(1));
    for marker in markers {
        assert!(
            app.eval_lua::<bool>(&format!("return {marker}"))
                .unwrap_or(false),
            "{marker} reload probe"
        );
    }

    let committed_generation = app.lua_probe().id();
    std::fs::write(
        config_dir.join("init.lua"),
        format!("{probe}\nerror('internal privacy candidate probe complete')\n"),
    )
    .unwrap();
    app.reload_lua();
    assert_eq!(app.lua_probe().id(), committed_generation);
    assert!(app.lua_messages_contain("internal privacy candidate probe complete"));
    assert!(app.run_lua(probe));
}

#[test]
fn generation_zero_respects_lua_vim_config_unless_startup_overrides_it() {
    let root = tempfile::tempdir().unwrap();
    let init = root.path().join("init.lua");
    std::fs::write(&init, "smelt.settings.vim = true\n").unwrap();

    let app = TestApp::builder().with_config_dir(root.path()).build();
    assert!(app.core_probe().config.settings.vim);

    let app = TestApp::builder()
        .with_config_dir(root.path())
        .with_vim(false)
        .build();
    assert!(!app.core_probe().config.settings.vim);
}

#[test]
fn generation_zero_filters_explicit_mode_cycle_against_final_lua_modes() {
    let root = tempfile::tempdir().unwrap();
    let init = root.path().join("init.lua");
    std::fs::write(
        &init,
        r#"smelt.mode.register({ name = "review", after = "read" })"#,
    )
    .unwrap();
    let read = AgentMode::read();
    let review = AgentMode::parse("review").unwrap();
    let unavailable = AgentMode::parse("unavailable").unwrap();

    let app = TestApp::builder()
        .with_config_dir(root.path())
        .with_mode_cycle(vec![read.clone(), review.clone(), unavailable])
        .build();

    assert_eq!(app.session.core.config.mode_cycle, vec![read, review]);
}

#[test]
fn lua_config_auto_reload_success_notifies_for_real_edits() {
    let mut app = TestApp::builder().build();
    assert!(app.state().notification.is_none());

    app.reload_lua_config();

    assert!(app.state().notification.is_some());
}

#[test]
fn manual_lua_reload_success_notifies() {
    let mut app = TestApp::builder().build();

    app.reload_lua();

    assert!(app.state().notification.is_some());
}

#[test]
fn reloaded_transcript_view_watcher_receives_current_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
        smelt.transcript.watch_view(function(view)
          _G.watched_transcript_revision = view.revision
        end)
        "#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    app.render_silent();
    let revision = app
        .lua_int_global("watched_transcript_revision")
        .expect("initial committed transcript view");

    app.reload_lua();
    assert_eq!(app.lua_int_global("watched_transcript_revision"), None);
    app.render_silent();
    assert_eq!(
        app.lua_int_global("watched_transcript_revision"),
        Some(revision)
    );
}

#[test]
fn candidate_layout_registration_does_not_invoke_committed_composer() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(&init, "").unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let committed_generation = app.lua_probe().id();
    let marker = "committed composer invoked during candidate load";

    assert!(app.run_lua(&format!(
        r#"
        smelt.ui.source('screen', 'root', function()
          error({marker:?})
        end)
        "#
    )));
    app.clear_lua_messages();

    app.reload_lua();

    assert_eq!(app.lua_probe().id(), committed_generation.wrapping_add(1));
    assert!(
        app.lua_probe()
            .core_shared()
            .services
            .messages
            .lock()
            .unwrap()
            .entries()
            .iter()
            .all(|entry| !entry.full.contains(marker)),
        "a staged layout declaration must not refresh the committed composer"
    );
}

#[test]
fn failed_lua_reload_preserves_the_committed_command_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
        smelt.settings.autoupgrade = "off"
        local buffer = smelt.buf.new({ name = "phase3.transaction.buffer" })
        buffer:set_source("committed")
        smelt.cmd.register("committed_command", function()
            _G.__committed_command_ran = true
            _G.__committed_buffer_source = buffer:source()
        end)
        "#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let command_names = app.lua_probe().command_names_handle();
    let committed_generation = app.lua_probe().id();
    let committed_runtime = app.core_probe().config.clone();
    assert!(command_names.lock().unwrap().contains("committed_command"));
    app.type_text("/committed_command");
    assert!(prompt_has_command_highlight(&mut app));

    std::fs::write(
        &init,
        r#"
        smelt.settings.autoupgrade = "off"
        local buffer = smelt.buf.new({ name = "phase3.transaction.buffer" })
        buffer:set_source("discarded")
        smelt.settings.show_slug = false
        smelt.signal.new("phase3_candidate_only", 1)
        smelt.signal.on("phase3_candidate_only", function() end)
        smelt.timer.after(60000, function() end)
        smelt.provider.register("discarded", {
            type = "openai-compatible",
            api_base = "https://discarded.invalid/v1",
            models = { "discarded-model" },
        })
        smelt.events.on("ready", function()
            error("discarded ready handler ran")
        end)
        error("candidate failed after declarations")
        "#,
    )
    .unwrap();
    app.reload_lua();

    assert_eq!(app.lua_probe().id(), committed_generation);
    assert_eq!(app.core_probe().config, committed_runtime);
    assert!(
        prompt_has_command_highlight(&mut app),
        "a failed candidate must leave prompt recognition on the committed catalog"
    );
    assert!(!app
        .core_probe()
        .timers
        .contains_generation(committed_generation.wrapping_add(1)));
    assert!(!app.core_probe().signals.contains("phase3_candidate_only"));
    assert!(
        command_names.lock().unwrap().contains("committed_command"),
        "a failed candidate must leave the committed command callable"
    );
    let committed_buffer = app
        .ui_probe()
        .named_buf("phase3.transaction.buffer")
        .expect("committed named buffer");
    assert_eq!(
        app.ui_probe().buf(committed_buffer).unwrap().source(),
        "committed"
    );
    assert!(app.lua_probe().run_command("committed_command", None));
    assert!(app.run_lua("assert(_G.__committed_command_ran == true)"));
    let failure_message_count = app
        .lua_probe()
        .core_shared()
        .services
        .messages
        .lock()
        .unwrap()
        .entries()
        .len();
    app.reload_lua();
    assert_eq!(app.lua_probe().id(), committed_generation);
    assert_eq!(
        app.lua_probe()
            .core_shared()
            .services
            .messages
            .lock()
            .unwrap()
            .entries()
            .len(),
        failure_message_count,
        "equal candidate failures should remain one sticky diagnostic"
    );

    std::fs::write(
        &init,
        r#"
        smelt.settings.autoupgrade = "off"
        smelt.cmd.register("replacement_command", function() end)
        "#,
    )
    .unwrap();
    app.reload_lua();

    assert_eq!(app.lua_probe().id(), committed_generation.wrapping_add(1));
    let replacement_names = app.lua_probe().command_names_handle();
    let replacement_names = replacement_names.lock().unwrap();
    assert!(replacement_names.contains("replacement_command"));
    assert!(!replacement_names.contains("committed_command"));
    drop(replacement_names);
    assert!(
        !prompt_has_command_highlight(&mut app),
        "a committed candidate must reparse the prompt against its catalog"
    );
}

#[test]
fn repeated_failed_candidates_do_not_leak_handles_or_resources() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
        smelt.cmd.register("committed_before_failed_leak_check", function() end)
        "#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();

    app.assert_no_handle_leak_across_failed_reload(&init);
    app.reload_lua();

    assert!(app
        .lua_probe()
        .command_names_handle()
        .lock()
        .unwrap()
        .contains("committed_before_failed_leak_check"));
}

#[test]
fn failed_candidate_rejects_external_effects_and_recovers() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    let immediate_effect = tmp.path().join("candidate-effect.txt");
    let ready_effect = tmp.path().join("candidate-ready.txt");
    std::fs::write(
        &init,
        r#"
        smelt.settings.autoupgrade = "off"
        smelt.cmd.register("committed_external_guard", function()
            _G.__committed_external_guard = true
        end)
        "#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let committed_generation = app.lua_probe().id();

    let immediate_path = serde_json::to_string(&immediate_effect.to_string_lossy()).unwrap();
    let ready_path = serde_json::to_string(&ready_effect.to_string_lossy()).unwrap();
    std::fs::write(
        &init,
        format!(
            r#"
            smelt.settings.autoupgrade = "off"
            smelt.notify.info("discarded candidate notice", "phase3-candidate")
            smelt.log.info("discarded_candidate_log")
            smelt.events.on("ready", function()
                smelt.fs.write({ready_path}, "ran")
            end)
            smelt.fs.write({immediate_path}, "must not run")
            "#
        ),
    )
    .unwrap();
    app.reload_lua();

    assert_eq!(app.lua_probe().id(), committed_generation);
    assert!(!immediate_effect.exists());
    assert!(!ready_effect.exists());
    assert!(app
        .lua_probe()
        .run_command("committed_external_guard", None));
    assert!(app.run_lua("assert(_G.__committed_external_guard == true)"));
    let messages = app
        .lua_probe()
        .core_shared()
        .services
        .messages
        .lock()
        .unwrap();
    assert!(
        messages
            .entries()
            .iter()
            .all(|entry| entry.source != "phase3-candidate"),
        "discarded candidate notices must not reach the live message log"
    );
    drop(messages);

    std::fs::write(
        &init,
        format!(
            r#"
            smelt.settings.autoupgrade = "off"
            smelt.cmd.register("recovered_external_guard", function() end)
            smelt.notify.info("committed candidate notice", "phase3-committed")
            smelt.log.info("committed_candidate_log")
            smelt.events.on("ready", function()
                smelt.fs.write({ready_path}, "ran")
            end)
            "#
        ),
    )
    .unwrap();
    app.reload_lua();

    assert_eq!(app.lua_probe().id(), committed_generation.wrapping_add(1));
    assert_eq!(std::fs::read_to_string(ready_effect).unwrap(), "ran");
    assert!(app
        .lua_probe()
        .core_shared()
        .services
        .messages
        .lock()
        .unwrap()
        .entries()
        .iter()
        .any(|entry| entry.source == "phase3-committed"));
    assert!(app
        .lua_probe()
        .command_names_handle()
        .lock()
        .unwrap()
        .contains("recovered_external_guard"));
}

#[test]
fn reload_applies_env_writes_only_when_candidate_commits() {
    let committed = "SMELT_TEST_RELOAD_ENV_COMMITTED";
    let discarded = "SMELT_TEST_RELOAD_ENV_DISCARDED";
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(&init, "").unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();

    std::fs::write(
        &init,
        format!(
            r#"
            smelt.os.setenv("{committed}", "staged")
            assert(smelt.os.getenv("{committed}") == "staged")
            assert(os.getenv("{committed}") == "staged")
            smelt.cmd.register("env_reload_committed", function() end)
            "#
        ),
    )
    .unwrap();
    app.reload_lua();

    assert!(app.tui.lua.failure().is_none());
    assert_eq!(std::env::var(committed).as_deref(), Ok("staged"));

    std::fs::write(
        &init,
        format!(
            r#"
            smelt.os.setenv("{discarded}", "staged")
            smelt.os.unsetenv("{committed}")
            error("discard candidate")
            "#
        ),
    )
    .unwrap();
    app.reload_lua();

    assert!(app.tui.lua.failure().is_some());
    assert!(std::env::var(discarded).is_err());
    assert_eq!(std::env::var(committed).as_deref(), Ok("staged"));
}

#[test]
fn bundled_composition_uses_live_effect_guards() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"smelt.cmd.register("committed_before_bundled_guard", function() end)"#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let committed_generation = app.lua_probe().id();

    std::fs::write(&init, "smelt.mode.cycle()").unwrap();
    app.reload_lua();

    assert_eq!(app.lua_probe().id(), committed_generation);
    let failure = app
        .tui
        .lua
        .failure()
        .expect("the direct effect should fail candidate loading");
    assert!(
        failure
            .message
            .contains("smelt.mode.set is unavailable while loading a Lua candidate"),
        "unexpected candidate failure: {failure}"
    );
    assert!(app
        .lua_probe()
        .command_names_handle()
        .lock()
        .unwrap()
        .contains("committed_before_bundled_guard"));

    std::fs::write(
        &init,
        r#"
        smelt.cmd.register("call_bundled_after_commit", function()
            smelt.mode.cycle()
            _G.__bundled_guard_called_after_commit = true
        end)
        "#,
    )
    .unwrap();
    app.reload_lua();

    assert_eq!(app.lua_probe().id(), committed_generation.wrapping_add(1));
    assert!(app.tui.lua.failure().is_none());
    assert!(app.run_lua("smelt.mode.cycle(); _G.__bundled_guard_called_after_commit = true"));
    assert!(app.run_lua("assert(_G.__bundled_guard_called_after_commit == true)"));
}

#[test]
fn candidate_rejects_direct_perf_mutations() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"smelt.cmd.register("committed_before_perf_candidate", function() end)"#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let committed_generation = app.lua_probe().id();

    for effect in ["smelt.perf.set_enabled(true)", "smelt.perf.clear()"] {
        smelt_perf::perf::set_enabled(false);
        std::fs::write(&init, effect).unwrap();
        app.reload_lua();
        assert!(!smelt_perf::perf::enabled());
        assert_eq!(app.lua_probe().id(), committed_generation);
        assert!(app
            .lua_probe()
            .command_names_handle()
            .lock()
            .unwrap()
            .contains("committed_before_perf_candidate"));
    }
}

#[test]
fn candidate_rejects_raw_lua_external_effects() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    let protected = tmp.path().join("protected.txt");
    let protected_lua = serde_json::to_string(&protected.to_string_lossy()).unwrap();
    std::fs::write(
        &init,
        r#"smelt.cmd.register("committed_before_raw_effect_candidate", function() end)"#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let committed_generation = app.lua_probe().id();

    std::fs::write(&protected, "preserved").unwrap();
    std::fs::write(
        &init,
        format!("assert(os.execute('rm ' .. {protected_lua}))"),
    )
    .unwrap();
    app.reload_lua();
    assert_eq!(std::fs::read_to_string(&protected).unwrap(), "preserved");
    assert_eq!(app.lua_probe().id(), committed_generation);
    assert!(app
        .lua_probe()
        .command_names_handle()
        .lock()
        .unwrap()
        .contains("committed_before_raw_effect_candidate"));
}

#[test]
fn candidate_filesystem_watchers_activate_only_at_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"smelt.cmd.register("watcher_committed", function() end)"#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let committed_generation = app.lua_probe().id();
    let missing = tmp.path().join("missing");
    let missing = serde_json::to_string(&missing.to_string_lossy()).unwrap();
    std::fs::write(
        &init,
        format!(
            r#"
            smelt.fs.watch({missing}, function() end)
            error("discard watcher candidate")
            "#
        ),
    )
    .unwrap();

    app.reload_lua();

    assert_eq!(app.lua_probe().id(), committed_generation);
    assert!(app
        .lua_probe()
        .command_names_handle()
        .lock()
        .unwrap()
        .contains("watcher_committed"));

    let watched = tmp.path().join("watched");
    std::fs::create_dir(&watched).unwrap();
    let watched = serde_json::to_string(&watched.to_string_lossy()).unwrap();
    std::fs::write(
        &init,
        format!(r#"smelt.fs.watch({watched}, function() end)"#),
    )
    .unwrap();
    app.reload_lua();
    assert_eq!(app.lua_probe().id(), committed_generation.wrapping_add(1));
}

#[test]
fn mcp_and_lsp_declarations_apply_only_after_candidate_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    let config = |name: &str, fail: bool| {
        format!(
            r#"
            smelt.mcp.register("{name}", {{ command = {{ "cat" }} }})
            smelt.lsp.configure({{
                servers = {{
                    ["{name}"] = {{ cmd = {{ "{name}-language-server" }} }},
                }},
            }})
            {}
            "#,
            if fail {
                "error('discard candidate')"
            } else {
                ""
            }
        )
    };

    std::fs::write(&init, config("committed", false)).unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    app.reload_lua();
    let committed_generation = app.lua_probe().id();
    assert!(app
        .lua_probe()
        .desired()
        .config
        .mcp
        .contains_key("committed"));
    assert!(app
        .session
        .lua
        .shared()
        .services
        .lsp
        .config_snapshot()
        .servers
        .contains_key("committed"));

    std::fs::write(&init, config("discarded", true)).unwrap();
    app.reload_lua();
    assert_eq!(app.lua_probe().id(), committed_generation);
    assert!(app
        .lua_probe()
        .desired()
        .config
        .mcp
        .contains_key("committed"));
    let live_lsp = app.session.lua.shared().services.lsp.config_snapshot();
    assert!(live_lsp.servers.contains_key("committed"));
    assert!(!live_lsp.servers.contains_key("discarded"));

    std::fs::write(&init, config("replacement", false)).unwrap();
    app.reload_lua();
    assert_eq!(app.lua_probe().id(), committed_generation.wrapping_add(1));
    assert!(app
        .lua_probe()
        .desired()
        .config
        .mcp
        .contains_key("replacement"));
    let live_lsp = app.session.lua.shared().services.lsp.config_snapshot();
    assert!(live_lsp.servers.contains_key("replacement"));
    assert!(!live_lsp.servers.contains_key("committed"));
}

#[test]
fn failed_early_lua_candidate_preserves_committed_generation_and_recovers() {
    let tmp = tempfile::tempdir().unwrap();
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let init = config_dir.join("init.lua");
    std::fs::write(
        &init,
        r#"
        smelt.cmd.register("early_phase_committed", function()
            _G.__early_phase_committed = true
        end)
        "#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(&config_dir).build();

    let early = config_dir.join("early.lua");
    std::fs::write(
        &early,
        r#"
        smelt.provider.register("early-provider", {
            type = "openai-compatible",
            api_base = "https://early.invalid/v1",
            models = { "early-model" },
        })
        "#,
    )
    .unwrap();
    app.reload_lua();
    let committed_generation = app.lua_probe().id();
    assert!(app.lua_probe().manifest.files.contains_key(&early));
    assert!(app.lua_probe().manifest.files.contains_key(&init));
    assert!(app
        .session
        .core
        .config
        .available_models
        .iter()
        .any(|model| model.key == "early-provider/early-model"));

    std::fs::write(&early, "this is not valid Lua @@@").unwrap();
    app.reload_lua();

    assert_eq!(app.lua_probe().id(), committed_generation);
    assert!(app.lua_probe().run_command("early_phase_committed", None));
    assert!(app.run_lua("assert(_G.__early_phase_committed == true)"));

    std::fs::write(&early, "-- fixed\n").unwrap();
    app.reload_lua();
    assert_eq!(app.lua_probe().id(), committed_generation.wrapping_add(1));
}

#[test]
fn changed_early_launch_declarations_use_defaults_and_warn_for_restart() {
    let config = tempfile::tempdir().unwrap();
    let config_dir = config.path().join("smelt");
    let mut app = TestApp::builder().with_config_dir(&config_dir).build();
    let early = config_dir.join("early.lua");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        &early,
        r#"
        smelt.cli.register_flag({
            name = "phase3_new_flag",
            kind = "string",
            default = "candidate-default",
        })
        "#,
    )
    .unwrap();

    app.reload_lua();

    assert!(app.run_lua("assert(smelt.cli.get('phase3_new_flag') == 'candidate-default')"));
    assert_eq!(app.lua_probe().warnings().len(), 1);
    assert!(app.lua_probe().warnings()[0].contains("restart smelt"));
}

#[test]
fn config_keys_bound_to_unknown_actions_warn() {
    let config = tempfile::tempdir().unwrap();
    let config_dir = config.path().join("smelt");
    let mut app = TestApp::builder().with_config_dir(&config_dir).build();
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("init.lua"),
        r#"
        smelt.keymap.set("n", "<S-Tab>", "next_projet", { scope = "diff" })
        smelt.keymap.set("n", "<space>x", "explode", { scope = "diff" })
        smelt.keymap.set("n", "<C-n>", "next_project", { scope = "diff" })
        smelt.keymap.set("n", "<C-y>", "custom", { scope = "diff" })
        smelt.keymap.on_action("diff", "custom", function() end)
        smelt.keymap.set("n", "<C-y>", "parent_only", { scope = "messages" })
        smelt.keymap.on_action("dialog", "parent_only", function() end)
        "#,
    )
    .unwrap();

    app.reload_lua();

    assert_eq!(
        app.lua_probe().warnings(),
        [
            "keymap `<space>x`: scope `diff` has no action `explode`",
            "keymap `<S-Tab>`: scope `diff` has no action `next_projet`; did you mean `next_project`?",
            "keymap `<C-y>`: scope `messages` has no action `parent_only`",
        ]
    );
}

#[test]
fn failed_candidate_at_each_filesystem_load_phase_recovers() {
    let project = tempfile::tempdir().unwrap();
    let smelt_dir = project.path().join(".smelt");
    std::fs::create_dir_all(&smelt_dir).unwrap();
    let project_init = smelt_dir.join("init.lua");
    std::fs::write(
        &project_init,
        r#"smelt.cmd.register("phase3_project", function() end)"#,
    )
    .unwrap();

    let init_dir = tempfile::tempdir().unwrap();
    let init = init_dir.path().join("init.lua");
    std::fs::write(
        &init,
        r#"smelt.cmd.register("phase3_committed", function() end)"#,
    )
    .unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let runtime_smelt = runtime.path().join("smelt");
    std::fs::create_dir_all(runtime_smelt.join("commands")).unwrap();
    let mut app = TestApp::builder()
        .with_config_dir(init_dir.path())
        .with_runtime_override(runtime.path().to_path_buf())
        .with_cwd(project.path())
        .build();
    app.mark_project_trusted(project.path()).unwrap();
    app.reload_lua();
    let mut committed_generation = app.lua_probe().id();
    assert!(app
        .lua_probe()
        .command_names_handle()
        .lock()
        .unwrap()
        .contains("phase3_project"));

    std::fs::write(&project_init, "this is not valid project Lua @@@").unwrap();
    app.mark_project_trusted(project.path()).unwrap();
    app.reload_lua();
    assert_eq!(app.lua_probe().id(), committed_generation);
    assert!(app
        .lua_probe()
        .command_names_handle()
        .lock()
        .unwrap()
        .contains("phase3_project"));
    std::fs::write(
        &project_init,
        r#"smelt.cmd.register("phase3_project_recovered", function() end)"#,
    )
    .unwrap();
    app.mark_project_trusted(project.path()).unwrap();
    app.reload_lua();
    committed_generation = app.lua_probe().id();

    let autoload_override = runtime_smelt.join("commands/color.lua");
    std::fs::write(&autoload_override, "error('autoload candidate failure')").unwrap();
    app.reload_lua();
    assert_eq!(app.lua_probe().id(), committed_generation);
    std::fs::write(&autoload_override, "return true\n").unwrap();
    app.reload_lua();
    committed_generation = app.lua_probe().id();
    assert!(app
        .lua_probe()
        .manifest
        .files
        .contains_key(&autoload_override));
    std::fs::remove_file(&autoload_override).unwrap();

    let bootstrap_override = runtime_smelt.join("bootstrap/task.lua");
    std::fs::create_dir_all(bootstrap_override.parent().unwrap()).unwrap();
    let bootstrap_effect = runtime.path().join("bootstrap-effect.txt");
    let bootstrap_effect_json = serde_json::to_string(&bootstrap_effect.to_string_lossy()).unwrap();
    std::fs::write(
        &bootstrap_override,
        format!(r#"smelt.fs.write({bootstrap_effect_json}, "must not run")"#),
    )
    .unwrap();
    app.reload_lua();
    assert_eq!(app.lua_probe().id(), committed_generation);
    assert!(!bootstrap_effect.exists());

    std::fs::write(&bootstrap_override, "this is not valid bootstrap Lua @@@").unwrap();
    app.reload_lua();
    assert_eq!(app.lua_probe().id(), committed_generation);
    std::fs::remove_file(&bootstrap_override).unwrap();
    app.reload_lua();
    assert_eq!(app.lua_probe().id(), committed_generation.wrapping_add(1));
}

#[test]
fn provider_reload_rebuilds_the_running_model_catalog() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(&init, "-- initially empty\n").unwrap();
    let mut app = TestApp::builder()
        .with_config_dir(tmp.path())
        .without_model()
        .build();

    std::fs::write(
        &init,
        r#"
        smelt.provider.register("phase0", {
            type = "openai-compatible",
            api_base = "https://example.invalid/v1",
            models = { "model-a" },
        })
        "#,
    )
    .unwrap();
    app.reload_lua();
    assert!(app
        .run_session_lua(
            r#"
        _G.__phase0_provider_count = #smelt.provider.list()
        _G.__phase0_model_count = #smelt.model.list()
        "#,
        )
        .is_ok());
    assert_eq!(
        app.session.lua_int_global("__phase0_provider_count"),
        Some(1)
    );
    assert_eq!(
        app.session.lua_int_global("__phase0_model_count"),
        Some(1),
        "committed provider declarations must immediately reach the model picker"
    );
}

#[test]
fn manual_reload_refreshes_context_window_without_restarting_session() {
    use smelt_harness::session::context_window::{
        ContextWindowRequest, ContextWindowTarget, ContextWindowUpdate,
    };

    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
        smelt.provider.register("local", {
            type = "openai-compatible",
            api_base = "https://example.invalid/v1",
            models = { "test-model" },
        })
        "#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text(
        "keep this conversation",
    )));
    let session_id = app.session_snapshot().id.clone();
    let history = app.model_history();
    let target = ContextWindowTarget::from_active(app.session.core.config.active_model().unwrap());
    app.session
        .request_context_window(ContextWindowRequest::Reconcile);
    let mut revision = app.session.context_window_status().desired_revision;
    app.session
        .apply_context_window_update(ContextWindowUpdate {
            revision,
            target: target.clone(),
            result: Ok(Some(32_768)),
        });

    for window in [131_072, 16_384] {
        let previous = app.session.core.config.context_window;
        app.reload_lua();
        assert!(app.session.lua.failure().is_none());
        let status = app.session.context_window_status();
        assert_eq!(status.desired_revision, revision + 1);
        assert_eq!(status.observed_revision, revision);
        assert_eq!(app.session.core.config.context_window, previous);
        assert_eq!(app.session_snapshot().id, session_id);
        assert_eq!(app.model_history(), history);

        app.session
            .apply_context_window_update(ContextWindowUpdate {
                revision,
                target: target.clone(),
                result: Ok(Some(8_192)),
            });
        assert_eq!(app.session.core.config.context_window, previous);

        revision = status.desired_revision;
        app.session
            .apply_context_window_update(ContextWindowUpdate {
                revision,
                target: target.clone(),
                result: Ok(Some(window)),
            });
        app.sync();
        assert!(app.run_lua(&format!(
            "assert(smelt.session.status().context.window == {window})"
        )));
        assert_eq!(
            app.session.context_window_status().observed_revision,
            revision
        );
    }

    let status = app.session.context_window_status();
    app.reload_lua_config();
    assert!(app.session.lua.failure().is_none());
    assert_eq!(app.session.context_window_status(), status);
    assert_eq!(app.session.core.config.context_window, Some(16_384));

    std::fs::write(&init, "error('invalid candidate')").unwrap();
    app.reload_lua();
    assert!(app.session.lua.failure().is_some());
    assert_eq!(app.session.context_window_status(), status);
    assert_eq!(app.session.core.config.context_window, Some(16_384));
    assert_eq!(app.session_snapshot().id, session_id);
    assert_eq!(app.model_history(), history);
}

#[test]
fn reload_clears_surviving_prompt_keymaps() {
    let mut app = TestApp::builder().with_vim(false).build();
    assert!(app.run_lua(
        r#"
            smelt.prompt.win:key("left", function() end)
            smelt.keymap.on_action("prompt", "move_left", function() end)
            "#,
    ));

    app.reload_lua();
    app.type_text("ab");
    app.press(KeyCode::Left);
    app.type_char('X');

    assert_eq!(app.state().prompt_text, "aXb");
    assert_eq!(app.prompt_cpos(), 2);
}

#[test]
fn reload_clears_prompt_marks_and_failed_candidates_keep_them() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(&init, "").unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    assert!(
        app.run_lua(r#"smelt.prompt.mark(smelt.ns("test.ghost"), 0, { virt_text = "ZGHOSTZ" })"#)
    );
    assert!(app.render_to_frame().text().contains("ZGHOSTZ"));

    std::fs::write(&init, "error('reject candidate')").unwrap();
    app.reload_lua();
    assert!(app.tui.lua.failure().is_some());
    assert!(app.render_to_frame().text().contains("ZGHOSTZ"));

    std::fs::write(&init, "").unwrap();
    app.reload_lua();
    assert!(app.tui.lua.failure().is_none());
    app.type_text("hi");
    let frame = app.render_to_frame().text();
    assert!(!frame.contains("ZGHOSTZ"), "{frame}");
    assert_eq!(app.prompt_source(), "hi");
}

#[test]
fn reload_recompiles_transcript_renderer_extensions_and_rejects_stale_ir() {
    fn write_renderer(path: &std::path::Path, marker: Option<&str>) {
        let source = marker.map_or_else(
            || "-- default transcript renderer only\n".to_string(),
            |marker| {
                format!(
                    r#"
                    smelt.extend("transcript.root", "reload-tool-marker", function(next, block, ctx)
                      if block.kind == "tool" then
                        return smelt.layout.text("{marker} " .. (block.name or "tool"))
                      end
                      return next(block, ctx)
                    end)
                    "#,
                )
            },
        );
        std::fs::write(path, source).expect("write init.lua");
    }

    fn transcript_rows(app: &mut TestApp) -> Vec<String> {
        app.materialize_loaded_transcript_display_rows()
            .iter()
            .cloned()
            .collect()
    }

    let tmp = tempfile::tempdir().expect("temp init dir");
    let init = tmp.path().join("init.lua");
    write_renderer(&init, Some("reload-marker-v1"));

    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    app.set_terminal_size(100, 30);
    let invocation_id = app.start_tool(
        "reload-call-1".into(),
        "bash".into(),
        protocol::StyledLines::from_plain("echo reload"),
        std::collections::HashMap::new(),
    );
    app.finish_tool(
        invocation_id,
        smelt_transcript::transcript_model::ToolStatus::Ok,
        Some(Box::new(smelt_transcript::transcript_model::ToolOutput {
            content: "reload output".into(),
            is_error: false,
            metadata: None,
            content_fields: Vec::new(),
        })),
        Some(Duration::from_millis(1200)),
    );

    let first = transcript_rows(&mut app).join("\n");
    assert!(first.contains("reload-marker-v1 bash"), "{first}");
    assert!(!first.contains("reload-marker-v2"), "{first}");

    write_renderer(&init, Some("reload-marker-v2"));
    app.reload_lua();
    let second = transcript_rows(&mut app).join("\n");
    assert!(second.contains("reload-marker-v2 bash"), "{second}");
    assert!(!second.contains("reload-marker-v1"), "{second}");

    write_renderer(&init, None);
    app.reload_lua();
    let default = transcript_rows(&mut app).join("\n");
    assert!(default.contains("* bash echo reload"), "{default}");
    assert!(!default.contains("reload-marker-v2"), "{default}");
}

#[test]
fn named_redeclaration_replaces_omitted_options_and_keeps_view() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
        local buf = smelt.buf.new({ name = "w.buf", undo = 5 })
        buf:set_lines({ "a", "b", "c", "d", "e" })
        buf:set_readonly(true)
        smelt.buf.new({ name = "md.buf", mode = "markdown" })
        _G.w = smelt.win.new(buf, {
            name = "w.win", wrap = false, hide_cursor = true, vim_enabled = true, prefix = "> ",
            pad_left = 2, gutter = "none", style = { fg = 1 }, focus_on_click = smelt.prompt.win,
        })
        _G.w:set_row_highlights({ { first = 2, style = "Visual" } })
        "#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let buf = app.ui_probe().named_buf("w.buf").expect("named buf");
    let markdown = app.ui_probe().named_buf("md.buf").expect("named buf");
    assert!(app.ui_probe().buf(markdown).unwrap().has_parser());
    let win = app.ui_probe().named_win("w.win").expect("named win");
    {
        let buffer = app.ui_probe().buf(buf).unwrap();
        assert!(buffer.readonly);
        assert_eq!(buffer.history.limit(), 5);
        let window = app.ui_probe().win(win).unwrap();
        assert!(!window.wrap() && window.config().hide_cursor && window.vim_enabled());
        assert!(window.config().prefix.is_some());
    }
    app.run_lua_result("w:set_cursor(4)").unwrap();
    assert_eq!(app.ui_probe().win(win).unwrap().cursor_row(), 3);

    std::fs::write(
        &init,
        r#"
        smelt.win.new(smelt.buf.new({ name = "w.buf" }), { name = "w.win" })
        smelt.buf.new({ name = "md.buf" })
        "#,
    )
    .unwrap();
    app.reload_lua();

    assert_eq!(app.ui_probe().named_buf("w.buf"), Some(buf));
    assert_eq!(app.ui_probe().named_win("w.win"), Some(win));
    assert!(!app.ui_probe().buf(markdown).unwrap().has_parser());
    let buffer = app.ui_probe().buf(buf).unwrap();
    assert!(!buffer.readonly);
    assert_eq!(
        buffer.history.limit(),
        smelt_edit::UndoHistory::DEFAULT_LIMIT
    );
    assert_eq!(buffer.lines().len(), 5, "content is view state and stays");
    let window = app.ui_probe().win(win).unwrap();
    let config = window.config();
    let default = smelt_edit::WindowConfig::lua_default();
    assert!(config.wrap && !config.hide_cursor && !config.vim_enabled);
    assert_eq!(config.gutters, default.gutters);
    assert!(config.gutter.is_some());
    assert!(config.prefix.is_none() && config.style.is_none() && config.click_focus.is_none());
    assert!(config.row_highlights.is_empty());
    assert_eq!(window.cursor_row(), 3, "the cursor is view state and stays");
}

#[test]
fn reload_lua_refreshes_overlay_title_from_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");

    let body = |title: &str| {
        format!(
            r#"
                local state = smelt.state.get("plug")
                local function attach()
                    local buf = smelt.buf.new({{ name = "plug.buf" }})
                    local win = smelt.win.new(buf, {{ name = "plug.win" }})
                    smelt.overlay.new({{
                        name = "plug",
                        title = "{title}",
                        anchor = "screen_at", corner = "nw",
                        row = 0, col = 0, width = 40, height = 10,
                        layout = smelt.ui.leaf(win),
                    }})
                end
                state.open = true
                attach()
                "#
        )
    };
    std::fs::write(&init, body("v1")).unwrap();

    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    {
        assert_eq!(read_overlay_title(&app, "plug").as_deref(), Some("v1"));
    }
    let id1 = app.ui_probe().named_overlay("plug").unwrap();

    std::fs::write(&init, body("v2")).unwrap();
    {
        app.reload_lua();
    }
    let id2 = app
        .ui_probe()
        .named_overlay("plug")
        .expect("overlay survives");
    assert_eq!(id1, id2, "OverlayId preserved across reload");
    {
        assert_eq!(read_overlay_title(&app, "plug").as_deref(), Some("v2"));
    }
}

#[test]
fn reload_carries_plain_state_exactly_and_names_what_stays_behind() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
            local s = smelt.state.get("carried")
            if s.cfg == nil then
                s.cfg = { panel = { width = 80, ratio = 0.5, history = { 1, 2, 3 } } }
                s.by_id = { [7] = "seven" }
                s.off = false
                s.timer = smelt.timer.every(100000, function() end)
                s.shared_panel = s.cfg.panel
            end
            "#,
    )
    .unwrap();

    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    app.reload_lua();
    let warnings = app.lua_probe().warnings().to_vec();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains(r#"smelt.state.get("carried").timer is a userdata"#));
    assert!(warnings[0].contains(
        r#"smelt.state.get("carried").shared_panel is the same table as smelt.state.get("carried").cfg.panel"#
    ));
    // A slot no generation reads still carries over.
    std::fs::write(&init, "").unwrap();
    app.reload_lua();

    let carried: bool = app
        .eval_lua(
            r#"
            local s = smelt.state.get("carried")
            local panel = s.cfg.panel
            return math.type(panel.width) == "integer" and panel.ratio == 0.5
                and panel.history[3] == 3 and s.by_id[7] == "seven"
                and s.by_id["7"] == nil and s.off == false
                and s.timer == nil and s.shared_panel == nil
            "#,
        )
        .unwrap();
    assert!(carried);
    assert!(app.lua_probe().warnings().is_empty());
}

#[test]
fn persistent_state_refuses_writes_in_a_module_body() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("init.lua"),
        r#"
        local store = smelt.state.persistent("module_body")
        assert(store:get("value") == nil)
        _G.write_ok, _G.write_error = pcall(store.set, store, "value", 1)
        "#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    app.run_lua_result(
        r#"
        assert(_G.write_ok == false)
        assert(tostring(_G.write_error):find("unavailable while loading"), tostring(_G.write_error))
        "#,
    )
    .unwrap();
}

#[test]
fn persistent_state_is_shared_by_running_sessions() {
    let home = tempfile::tempdir().unwrap();
    let mut first = TestApp::builder().with_runtime_home(home.path()).build();
    let mut second = TestApp::builder().with_runtime_home(home.path()).build();
    let open = r#"store = smelt.state.persistent("shared_probe")"#;
    first.run_lua_result(open).unwrap();
    second.run_lua_result(open).unwrap();

    first
        .run_lua_result(r#"store:set("a", { list = { 1, 2 } })"#)
        .unwrap();
    second.run_lua_result(r#"store:set("b", true)"#).unwrap();
    first
        .run_lua_result(
            r#"
            assert(store:get("a").list[2] == 2 and store:get("b") == true)
            store:get("a").list[2] = 9
            assert(store:get("a").list[2] == 2)
            store:set("a", nil)
            "#,
        )
        .unwrap();
    second
        .run_lua_result(r#"local all = store:all(); assert(all.a == nil and all.b == true)"#)
        .unwrap();
}

#[test]
fn persistent_update_runs_again_when_the_key_changed_meanwhile() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        local store = smelt.state.persistent("retry_probe")
        store:set("n", 1)
        local runs = 0
        local result = store:update("n", function(n)
            runs = runs + 1
            if runs == 1 then store:set("n", 10) end
            return n + 1
        end)
        assert(runs == 2 and result == 11 and store:get("n") == 11)
        "#,
    )
    .unwrap();
}

#[test]
fn direct_reload_clears_pending_scheduled_reload() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(&init, "_G.reload_count = (_G.reload_count or 0) + 1\n").unwrap();

    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    assert_eq!(app.lua_int_global("reload_count"), Some(1));

    assert!(app.schedule_lua_reload(false));
    app.reload_lua();

    app.wait_for_workspace();
    assert!(!app.lua_transition_pending());
    assert_eq!(
        app.lua_int_global("reload_count"),
        Some(1),
        "a committed reload installs a fresh Lua global environment"
    );
}

#[test]
fn reload_replaces_anonymous_lua_resources_and_keeps_named() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
        local named = smelt.win.new(smelt.buf.new({ name = "mix.buf" }), { name = "mix.win" })
        smelt.overlay.new({
            name = "mix",
            anchor = "screen_at", corner = "nw",
            row = 0, col = 0, width = 30, height = 8,
            layout = smelt.ui.leaf(named),
        })
        local anonymous = smelt.win.new(smelt.buf.new(), {})
        smelt.overlay.new({
            anchor = "screen_at", corner = "se",
            row = 0, col = 0, width = 20, height = 5,
            layout = smelt.ui.leaf(anonymous),
        })
        smelt.win.new(smelt.buf.new(), {})
        "#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    // The first reload settles what the bundled runtime opens once the
    // layout is known, such as the splash banner.
    app.reload_lua();
    app.render_silent();
    let lua_resources = |app: &TestApp| {
        let ui = app.ui_probe();
        let wins = ui
            .iter_wins()
            .filter(|(_, window)| window.owned_by() == smelt_edit::Owner::Lua)
            .count();
        let bufs = ui
            .iter_bufs()
            .filter(|(id, _)| smelt_edit::buf_owner(*id) == smelt_edit::Owner::Lua)
            .count();
        (wins, bufs)
    };
    let anonymous_overlay = |app: &TestApp| {
        let named = app.ui_probe().named_overlay("mix").expect("named overlay");
        (1u32..64)
            .map(smelt_edit::OverlayId)
            .find(|id| {
                *id != named
                    && app
                        .ui_probe()
                        .overlay(*id)
                        .is_some_and(|overlay| overlay.owned_by == smelt_edit::Owner::Lua)
            })
            .expect("anonymous overlay")
    };
    let named = (
        app.ui_probe().named_overlay("mix"),
        app.ui_probe().named_win("mix.win"),
        app.ui_probe().named_buf("mix.buf"),
    );
    let declared = lua_resources(&app);
    let first_anonymous = anonymous_overlay(&app);

    for _ in 0..3 {
        app.reload_lua();
        app.render_silent();
        assert_eq!(lua_resources(&app), declared);
    }
    assert_eq!(
        (
            app.ui_probe().named_overlay("mix"),
            app.ui_probe().named_win("mix.win"),
            app.ui_probe().named_buf("mix.buf"),
        ),
        named
    );
    assert!(app.ui_probe().overlay(first_anonymous).is_none());
    assert_ne!(anonymous_overlay(&app), first_anonymous);
}

#[test]
fn reload_lua_retires_named_resources_not_declared_by_the_candidate() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
        local buffer = smelt.buf.new({ name = "retired.buf" })
        local window = smelt.win.new(buffer, { name = "retired.win" })
        smelt.overlay.new({
            name = "retired.overlay",
            anchor = "screen_at",
            corner = "nw",
            row = 0,
            col = 0,
            width = 20,
            height = 5,
            layout = smelt.ui.leaf(window),
        })
        smelt.paint.new(function() end, { name = "retired.paint" })
        "#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let overlay = app
        .ui_probe()
        .named_overlay("retired.overlay")
        .expect("committed named overlay");
    let paint = app
        .paint_registry_probe()
        .id_by_name("retired.paint")
        .expect("committed named paint");

    std::fs::write(&init, "-- resource declarations removed\n").unwrap();
    app.reload_lua();

    assert!(app.ui_probe().overlay(overlay).is_none());
    assert!(app.ui_probe().named_overlay("retired.overlay").is_none());
    assert!(app.ui_probe().named_win("retired.win").is_none());
    assert!(app.ui_probe().named_buf("retired.buf").is_none());
    assert!(!app.paint_registry_probe().contains(paint));
    assert!(app
        .paint_registry_probe()
        .id_by_name("retired.paint")
        .is_none());
}

#[test]
fn reload_lua_preserves_named_paint_slot() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
            local function painter(_slice, _ctx) end
            -- Only the paint registered with a name keeps its id; the
            -- unnamed one is new in each generation.
            smelt.paint.new(painter, { name = "probe.named" })
            smelt.paint.new(painter)
            "#,
    )
    .unwrap();

    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();

    let pre_named = app
        .paint_registry_probe()
        .id_by_name("probe.named")
        .expect("named pre id");
    // The anonymous slot has no name binding; locate it as the only
    // un-named PaintId currently registered.
    let pre_anon = find_anon_paint(&app);

    app.reload_lua();

    let post_named = app
        .paint_registry_probe()
        .id_by_name("probe.named")
        .expect("named post id");
    let post_anon = find_anon_paint(&app);
    assert_eq!(
        pre_named, post_named,
        "named paint slot must keep stable PaintId across reload"
    );
    assert_ne!(
        pre_anon, post_anon,
        "anonymous paint slot must allocate a fresh id on reload"
    );
    assert!(
        !app.paint_registry_probe().contains(pre_anon),
        "old anonymous PaintId must be removed"
    );
    assert!(app.paint_registry_probe().contains(post_named));
    assert!(app.paint_registry_probe().contains(post_anon));
}

#[test]
fn ready_and_unload_fire_once_per_generation_phase() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    let log = tmp.path().join("generation.log");
    let config = format!(
        r#"
            smelt.events.on("ready", function(ctx)
                if ctx.kind == "reload" then error("ready boom") end
            end)
            smelt.events.on({{ "ready", "unload" }}, function(ctx, event)
                if smelt.frontend.runs_session() then return end
                local line = event .. ":" .. ctx.kind .. (ctx.reason and (":" .. ctx.reason) or "") .. "\n"
                assert(smelt.fs.write({log:?}, (smelt.fs.read({log:?}) or "") .. line))
            end)
            "#
    );
    std::fs::write(&init, &config).unwrap();
    let events = || std::fs::read_to_string(&log).unwrap_or_default();

    let environment_guard = test_environment_guard();
    let mut app = TestApp::builder()
        .with_config_dir(tmp.path())
        .build_with_test_environment_guard(&environment_guard);
    // `TestApp` holds back the launch `ready` so storybook snapshots do not
    // receive interactive decoration such as the splash banner.
    app.fire_launch_ready();
    let mut expected = String::from("ready:launch\n");
    assert_eq!(events(), expected);

    // The candidate's own `unload` handler stays quiet for the generation
    // it replaces, and a failing `ready` handler leaves the next one running.
    app.reload_lua();
    expected.push_str("unload:reload\nready:reload\n");
    assert_eq!(events(), expected);
    assert!(app.lua_messages_contain("ready boom"));

    let target = tmp.path().join("project");
    std::fs::create_dir(&target).unwrap();
    app.set_lua_string_global("__cwd_target", target.to_string_lossy().into_owned())
        .unwrap();
    assert!(app.run_lua("smelt.session.switch_cwd(_G.__cwd_target)"));
    app.wait_for_workspace();
    expected.push_str("unload:cwd\nready:cwd\n");
    assert_eq!(events(), expected);

    // A replacement that fails to load leaves the generation and its
    // handlers in place.
    std::fs::write(
        &init,
        "smelt.events.on('unload', function() end); error('broken')",
    )
    .unwrap();
    app.reload_lua();
    assert!(app.tui.lua.failure().is_some());
    assert_eq!(events(), expected);

    let errors = app.shutdown_lua();
    assert!(errors.is_empty(), "{errors:?}");
    expected.push_str("unload:exit:quit\n");
    assert_eq!(events(), expected);
}

#[test]
fn reload_clears_every_lua_surface() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    // Populate every observable surface from user init.lua so the
    // reload-with-empty-init test below can assert each is empty.
    std::fs::write(
        &init,
        r#"
            -- LuaShared registries
            smelt.cmd.register("seed_cmd", function() end)
            smelt.keymap.set("n", "<C-o>", function() end)
            smelt.tools.register({
                name = "seed_tool",
                description = "",
                parameters = { type = "object", properties = {} },
                execute = function() return "" end,
            })
            smelt.settings.shell = "/bin/zsh -fc"
            smelt.provider.register("seed_provider", {
                type = "openai",
                api_base = "http://seed.invalid",
                models = { "seed-model" },
            })
            smelt.mcp.register("seed_mcp", {
                command = { "seed-mcp" },
                enabled = false,
            })
            smelt.engine.on_response(function() end)

            -- core::timers (Lua-side)
            smelt.timer.every(100000, function() end)

            -- in-flight task (cancel_and_clear path)
            smelt.spawn(function()
                smelt.sleep(100000)
            end)

            -- Anonymous + named UI resources
            local b1 = smelt.buf.new({ name = "seed.buf" })
            local w1 = smelt.win.new(b1, { name = "seed.win" })
            smelt.overlay.new({
                name = "seed.ov",
                anchor = "screen_at", corner = "nw",
                row = 0, col = 0, width = 30, height = 8,
                layout = smelt.ui.leaf(w1),
            })
            -- Anonymous overlay: closes with its generation.
            local b2 = smelt.buf.new()
            local w2 = smelt.win.new(b2, {})
            smelt.overlay.new({
                anchor = "screen_at", corner = "se",
                row = 0, col = 0, width = 20, height = 5,
                layout = smelt.ui.leaf(w2),
            })
            "#,
    )
    .unwrap();

    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    app.assert_no_handle_leak_across_reload();
    let ui = app.tui.lua.shared().clone();
    let shared = ui.core.clone();

    // Pre-reload: every surface has at least the seeded entry.
    assert!(shared.commands.lock().unwrap().contains("seed_cmd"));
    assert!(ui
        .keymaps()
        .effective("")
        .iter()
        .any(|row| row.chord == "<C-o>"));
    assert!(shared.tools.lock().unwrap().contains("seed_tool"));
    assert_eq!(app.session.core.config.settings.shell, "/bin/zsh -fc");
    assert!(shared.providers.lock().unwrap().contains("seed_provider"));
    assert!(shared.mcp_configs.lock().unwrap().contains("seed_mcp"));
    assert!(!shared.hooks.response.is_empty());
    let seeded_generation = app.lua_probe().id();
    assert!(app
        .core_probe()
        .timers
        .contains_generation(seeded_generation));
    assert!(!shared.tasks.lock().unwrap().is_empty());
    let anon_overlay = (1u32..)
        .map(smelt_edit::OverlayId)
        .find(|id| {
            Some(*id) != app.ui_probe().named_overlay("seed.ov")
                && app.ui_probe().overlay(*id).is_some()
        })
        .expect("anonymous overlay present");

    std::fs::write(&init, "").unwrap();
    {
        app.reload_lua();
    }

    // Post-reload: every user-registered surface and UI resource from the
    // dropped generation is gone: its handles from its registries, and its
    // declarations from the committed generation.
    let committed = app.lua_probe().shared().core.clone();
    assert!(
        !shared.commands.lock().unwrap().contains("seed_cmd"),
        "user command cleared"
    );
    assert!(
        !ui.keymaps()
            .effective("")
            .iter()
            .any(|row| row.chord == "<C-o>"),
        "user keymap cleared"
    );
    assert!(
        !shared.tools.lock().unwrap().contains("seed_tool"),
        "user tool cleared"
    );
    assert!(
        app.session.core.config.settings.shell.is_empty(),
        "shell setting reset"
    );
    assert!(
        !committed
            .providers
            .lock()
            .unwrap()
            .contains("seed_provider"),
        "provider registry cleared"
    );
    assert!(
        !committed.mcp_configs.lock().unwrap().contains("seed_mcp"),
        "MCP registry cleared"
    );
    assert!(shared.hooks.response.is_empty(), "response hooks cleared");
    assert!(
        !app.core_probe()
            .timers
            .contains_generation(seeded_generation),
        "timers cleared"
    );
    assert!(shared.tasks.lock().unwrap().is_empty(), "tasks cleared");
    assert!(
        shared.task_inbox.lock().unwrap().is_empty(),
        "task_inbox drained"
    );
    assert!(
        shared.resume_inbox.lock().unwrap().is_empty(),
        "resume_inbox drained"
    );
    assert!(
        app.ui_probe().named_overlay("seed.ov").is_none(),
        "stale named overlay retired"
    );
    assert!(
        app.ui_probe().named_win("seed.win").is_none(),
        "stale named window retired"
    );
    assert!(
        app.ui_probe().named_buf("seed.buf").is_none(),
        "stale named buffer retired"
    );
    assert!(
        app.ui_probe().overlay(anon_overlay).is_none(),
        "anonymous overlay closed"
    );
}

#[test]
fn lua_generation_swap_restores_toast_and_attachment_preview() {
    let environment_guard = test_environment_guard();
    let target = tempfile::TempDir::new().expect("create cwd tempdir");
    let mut app = TestApp::builder().build_with_test_environment_guard(&environment_guard);
    let mut png = Vec::new();
    image::RgbaImage::from_pixel(64, 32, image::Rgba([0, 128, 255, 255]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    app.insert_image_attachment(
        "[blue.png]".into(),
        protocol::image::data_url_from_bytes(&png, "image/png"),
    );
    app.press(KeyCode::Left);
    app.render_silent();
    let preview = |app: &TestApp| {
        app.ui_probe()
            .named_overlay("smelt.attachment_preview")
            .expect("attachment preview open")
    };
    let original = preview(&app);
    app.notify_application_error_sticky("kept".into());

    app.set_lua_string_global("__cwd_target", target.path().to_string_lossy().into_owned())
        .unwrap();
    assert!(app.run_lua("assert(smelt.session.switch_cwd(_G.__cwd_target))"));
    app.wait_for_workspace();
    app.render_silent();

    let notification = app.toast().expect("toast kept");
    assert_eq!(notification.summary, "kept");
    let toast = app.notification_win().unwrap();
    assert!(app.ui_probe().win(toast).is_some());
    assert!(app.ui_probe().overlay_for_leaf(toast).is_some());
    assert!(app.ui_probe().overlay(original).is_none());
    let after_cwd = preview(&app);

    app.reload_lua();
    app.render_silent();
    assert!(app.ui_probe().overlay(after_cwd).is_none());
    let shown = preview(&app);
    app.run_lua_result(r#"
        smelt.prompt.attachment_preview:remove()
        local image = smelt.prompt.attachments()[1]
        local pos = smelt.signal.get('prompt_attachment')
        assert(pos.key == image:key())
        local picture = image:fit(4, 2)
        local width, height = picture:size()
        assert(width == 4 and height == 1)
        local win = smelt.win.new(picture:buffer(), { surface = 'inert' })
        smelt.overlay.new({ name = 'custom.image', layout = smelt.ui.leaf(win), modal = false, border = false, width = width, height = height })
    "#).unwrap();
    app.render_silent();
    assert!(app.ui_probe().overlay(shown).is_none());
    assert!(app.ui_probe().named_overlay("custom.image").is_some());
    app.press(KeyCode::Right);
    app.render_silent();
    assert!(app
        .eval_lua::<bool>("return smelt.signal.get('prompt_attachment') == nil")
        .unwrap());
}

#[test]
fn reload_keeps_host_work_and_retires_lua_work() {
    let mut app = TestApp::builder().build();
    let host = app.session.core.busy.push_token("host work".into());
    assert!(app.run_lua(r#"_G.lua_busy = smelt.work.busy("lua work")"#));

    app.reload_lua();

    assert!(host.is_active());
    let labels: Vec<_> = app
        .session
        .core
        .busy
        .entries_snapshot()
        .into_iter()
        .map(|entry| entry.label)
        .collect();
    assert_eq!(labels, ["host work"]);
}

#[test]
fn scheduled_reload_waits_for_host_work_but_not_lua_work() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(&init, "_G.reload_version = 1\n").unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let host = app.session.core.busy.push_token("host work".into());
    assert!(app
        .run_session_lua(r#"_G.lua_busy = smelt.work.busy("lua work")"#)
        .is_ok());
    std::fs::write(&init, "_G.reload_version = 2\n").unwrap();

    assert!(app.run_lua("return smelt.reload()"));
    app.drain_idle_work();
    assert!(app.session.lifecycle.transition().is_some());
    assert_eq!(app.session.lua_int_global("reload_version"), Some(1));

    assert!(host.release());
    app.drain_idle_work();
    app.wait_for_workspace();
    assert!(app.session.lifecycle.transition().is_none());
    assert_eq!(app.session.lua_int_global("reload_version"), Some(2));
    assert!(!app.session.core.busy.is_busy());
}

#[test]
fn reload_lua_cancels_in_flight_tasks() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
            _G.__task_completed__ = false
            smelt.spawn(function()
                smelt.sleep(10000)  -- long sleep so the task is still parked
                _G.__task_completed__ = true
            end)
            "#,
    )
    .unwrap();

    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    // Sanity: task is parked but not complete.
    let completed: bool = app.eval_lua("return _G.__task_completed__").unwrap();
    assert!(!completed, "task shouldn't have completed yet");

    // Edit init.lua so reload doesn't re-spawn the task.
    std::fs::write(&init, "_G.__task_completed__ = false").unwrap();
    {
        app.reload_lua();
    }
    // Drive: cancelled tasks should be a no-op since we cleared them.
    let output_count = app.drive_lua_tasks_once();
    assert_eq!(output_count, 0, "no task outputs after reload cancellation");
    let completed: bool = app.eval_lua("return _G.__task_completed__").unwrap();
    assert!(!completed, "cancelled task must not have run to completion");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_reload_waits_for_open_dialog_and_slash_reload_closes_it() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
            smelt.cmd.register("open_modal", function()
                smelt.spawn(function()
                    local leaf = smelt.ui.text({ text = "hello" })
                    smelt.dialog.new({
                        title = "test",
                        max_height = "50%",
                        panels = { { leaf } },
                    }):wait()
                end)
            end)
            "#,
    )
    .unwrap();

    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    {
        app.run_lua_result("smelt.cmd.run('open_modal')").unwrap();
        app.drive_lua_tasks();
    }
    assert!(
        app.ui_probe().active_modal().is_some(),
        "modal should be open after /open_modal"
    );

    app.start_turn(1);
    app.exec_lua_entry("smelt.reload()").unwrap();
    assert!(app.lua_transition_pending());
    app.drain_idle_work();
    assert!(app.ui_probe().active_modal().is_some());

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id: 1,
            history: None,
            meta: None,
        },
    )));
    assert!(
        app.lua_transition_pending(),
        "open modal keeps reload deferred"
    );
    assert!(app.ui_probe().active_modal().is_some());

    app.press(KeyCode::Esc);
    app.drain_idle_work();
    app.wait_for_workspace();
    assert!(app.ui_probe().active_modal().is_none());
    assert!(
        !app.lua_transition_pending(),
        "closing the modal releases reload"
    );

    app.run_lua_result("smelt.cmd.run('open_modal')").unwrap();
    app.drive_lua_tasks();
    assert!(app.ui_probe().active_modal().is_some());

    // A reload requested from Lua, as the `smelt_reload` tool does, leaves
    // the user's dialog open and waits for it.
    app.exec_lua_entry("smelt.reload()").unwrap();
    app.drain_idle_work();
    assert!(
        app.ui_probe().active_modal().is_some(),
        "a Lua reload must not close the dialog"
    );
    assert!(app.lua_transition_pending());
    app.press(KeyCode::Esc);
    app.drain_idle_work();
    app.wait_for_workspace();
    assert!(!app.lua_transition_pending());

    // `/reload` is the user asking: while idle it closes the dialog first.
    app.run_lua_result("smelt.cmd.run('open_modal')").unwrap();
    app.drive_lua_tasks();
    assert!(app.ui_probe().active_modal().is_some());
    app.run_prompt_command("/reload");
    app.drive_lua_tasks();
    app.drain_idle_work();
    app.wait_for_workspace();
    assert!(
        app.ui_probe().active_modal().is_none(),
        "/reload must dismiss the dialog"
    );
    assert!(!app.lua_transition_pending());

    // Reload should have re-registered the command - reopen works.
    {
        app.run_lua_result("smelt.cmd.run('open_modal')").unwrap();
        app.drive_lua_tasks();
    }
    assert!(
        app.ui_probe().active_modal().is_some(),
        "command survived reload and reopens modal"
    );
}

#[test]
fn reload_lua_preserves_user_size_override() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
            local state = smelt.state.get("res")
            local function attach()
                local b = smelt.buf.new({ name = "res.buf" })
                local w = smelt.win.new(b, { name = "res.win" })
                smelt.overlay.new({
                    name = "res",
                    anchor = "screen_at", corner = "nw",
                    row = 0, col = 0, width = 30, height = 10,
                    resizable = true,
                    layout = smelt.ui.leaf(w),
                })
            end
            state.open = true
            attach()
            "#,
    )
    .unwrap();

    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let id = app.ui_probe().named_overlay("res").unwrap();
    // Simulate a user resize gesture.
    app.set_overlay_size_override(id, (50, 18));

    {
        app.reload_lua();
    }
    let id2 = app.ui_probe().named_overlay("res").expect("survives");
    assert_eq!(id, id2);
    let ov = app.ui_probe().overlay(id2).unwrap();
    assert_eq!(
        ov.size_override,
        Some((50, 18)),
        "user resize preserved across reload"
    );
}

#[test]
fn manual_reload_upgrades_in_flight_config_preparation_once() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(&init, "-- config\n").unwrap();
    let mut app = TestApp::builder()
        .with_cwd(tmp.path())
        .with_config_dir(tmp.path())
        .build();
    let generation = app.session.lua.id();
    std::fs::write(
        tmp.path().join("AGENTS.md"),
        "instructions for manual reload",
    )
    .unwrap();

    app.schedule_lua_config_reload();
    assert!(app.lua_transition_pending());
    assert!(!app.schedule_lua_reload(false));
    assert!(!app.schedule_lua_reload(false));
    app.wait_for_workspace();

    assert_eq!(app.session.lua.id(), generation.wrapping_add(1));
    assert!(app
        .session
        .core
        .prompt_inputs
        .instructions_text()
        .unwrap()
        .contains("instructions for manual reload"));
    assert!(!app.lua_transition_pending());
}

#[test]
fn manual_reload_waits_for_active_turn() {
    for entry in ["command", "keymap", "api"] {
        let tmp = tempfile::tempdir().unwrap();
        let init = tmp.path().join("init.lua");
        std::fs::write(&init, "_G.reload_version = 1\n").unwrap();
        let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
        app.start_turn(1);
        std::fs::write(&init, "_G.reload_version = 2\n").unwrap();

        app.schedule_lua_config_reload();
        for _ in 0..2 {
            match entry {
                "command" => {
                    app.type_text("/reload");
                    app.press(KeyCode::Enter);
                }
                "keymap" => app.press(KeyCode::F(5)),
                "api" => app.exec_lua_entry("smelt.reload()").unwrap(),
                _ => unreachable!(),
            }
            assert!(app.lua_transition_pending(), "{entry} must queue reload");
            app.session.drain_idle_work();
            assert!(app.agent_running());
            assert_eq!(app.session.lua_int_global("reload_version"), Some(1));
            assert!(app.state().queued_inputs.is_empty());
            let notice = app.toast().map(|notification| notification.summary);
            if entry == "api" {
                assert_eq!(notice, None, "smelt.reload() schedules silently");
            } else {
                assert!(notice.unwrap().contains("reloads after this turn"));
            }
        }

        app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
            TurnEvent::TurnComplete {
                turn_id: 1,
                history: None,
                meta: None,
            },
        )));
        app.wait_for_workspace();
        assert!(!app.lua_transition_pending());
        assert_eq!(app.session.lua_int_global("reload_version"), Some(2));
    }
}

#[test]
fn a_reload_now_replaces_the_config_before_the_next_request_of_the_turn() {
    use smelt_kernel::{PreparedRequestMessages, RequestDecision};

    for (config, version) in [("_G.version = 2", 2), ("error('broken')", 1)] {
        let tmp = tempfile::tempdir().unwrap();
        let init = tmp.path().join("init.lua");
        std::fs::write(&init, "_G.version = 1").unwrap();
        let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
        app.start_turn(1);
        std::fs::write(&init, config).unwrap();
        app.run_prompt_command("/reload now");
        app.session.drain_idle_work();
        assert_eq!(app.session.lua_int_global("version"), Some(1));

        let (reply, mut response) = tokio::sync::oneshot::channel();
        app.dispatch_host_call(engine::HostCall::PrepareRequest {
            turn_id: 1,
            messages: PreparedRequestMessages::model_only(Vec::new()),
            estimated_tokens: 0,
            reply,
        });
        app.wait_for_workspace();
        assert!(app.agent_running());
        assert!(!app.lua_transition_pending());
        assert_eq!(app.session.lua_int_global("version"), Some(version));
        let decision = response.try_recv().unwrap().decision;
        assert!(
            matches!(decision, RequestDecision::Continue),
            "{decision:?}"
        );
    }
}

#[test]
fn a_directory_change_that_joins_a_reload_now_waits_for_the_turn() {
    use smelt_kernel::{PreparedRequestMessages, RequestDecision};

    let (config, target) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let init = config.path().join("init.lua");
    std::fs::write(&init, "_G.version = 1").unwrap();
    let mut app = TestApp::builder().with_config_dir(config.path()).build();
    app.start_turn(1);
    std::fs::write(&init, "_G.version = 2").unwrap();
    app.run_prompt_command("/reload now");
    let (reply, mut response) = tokio::sync::oneshot::channel();
    app.dispatch_host_call(engine::HostCall::PrepareRequest {
        turn_id: 1,
        messages: PreparedRequestMessages::model_only(Vec::new()),
        estimated_tokens: 0,
        reply,
    });
    let target = target.path().canonicalize().unwrap();
    app.session.change_cwd(target.clone()).unwrap();
    app.session.drain_idle_work();
    let decision = response.try_recv().expect("the request goes on").decision;
    assert!(matches!(decision, RequestDecision::Continue));
    assert_ne!(app.session.core.env.cwd(), target);

    app.finish_turn();
    app.wait_for_workspace();
    assert_eq!(app.session.core.env.cwd(), target);
    assert_eq!(app.session.lua_int_global("version"), Some(2));
}

#[test]
fn scheduled_reload_runs_after_turn_is_idle() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(&init, "_G.reload_count = (_G.reload_count or 0) + 1\n").unwrap();

    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    assert_eq!(app.session.lua_int_global("reload_count"), Some(1));

    app.start_turn(1);
    assert!(app.run_lua("return smelt.reload()"));
    assert!(app.lua_transition_pending());
    assert_eq!(app.session.lua_int_global("reload_count"), Some(1));

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id: 1,
            history: None,
            meta: None,
        },
    )));

    app.wait_for_workspace();
    assert!(!app.lua_transition_pending());
    assert_eq!(
        app.session.lua_int_global("reload_count"),
        Some(1),
        "scheduled reload commits a fresh Lua global environment"
    );
}

#[test]
fn hot_reload_registers_mode_with_its_access_policy() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(&init, "-- initially empty\n").unwrap();

    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let review = AgentMode::parse("review").unwrap();
    assert!(!app.session.core.config.mode_cycle.contains(&review));

    std::fs::write(
        &init,
        r#"
        smelt.mode.register({ name = "review", after = "read", access = "read", above = "deny" })
        "#,
    )
    .unwrap();
    app.reload_lua();

    assert!(app.session.core.config.mode_cycle.contains(&review));
    let decide = |app: &mut TestApp, access: &str| {
        app.session
            .eval_lua::<String>(&format!(
                r#"return smelt.permissions.check({{
              tool = "smelt_reload", args = {{}}, access = "{access}",
              mode = smelt.mode.get("review"),
            }})"#
            ))
            .unwrap()
    };
    assert_eq!(decide(&mut app, "read"), "allow");
    assert_eq!(decide(&mut app, "write"), "deny");
}

#[test]
fn plan_mode_reload_registers_present_plan_when_already_in_plan() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(&init, "require(\"smelt.plugins.plan_mode\")\n").unwrap();
    let plan = AgentMode::parse("plan").unwrap();

    let mut app = TestApp::builder()
        .with_config_dir(tmp.path())
        .with_mode(plan.clone())
        .build();
    let generation = app.lua_probe().id();

    app.reload_lua();

    assert_eq!(app.lua_probe().id(), generation.wrapping_add(1));
    assert_eq!(app.session.core.config.mode, plan);
    let tools = app.lua_probe().tool_defs(protocol::Audience::INTERACTIVE);
    assert!(
        tools.iter().any(|t| t.name == "present_plan"),
        "present_plan should be present after reload while already in plan"
    );
}

#[test]
fn full_reload_stays_full_when_merged_with_auto_reload_or_cwd_change() {
    for follow_up in ["auto_reload", "cwd"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let start = root.join("start");
        let target = root.join("target");
        std::fs::create_dir(&start).unwrap();
        std::fs::create_dir(&target).unwrap();
        let mut app = TestApp::builder().with_cwd(&start).build();
        let generation = app.session.lua.id();
        let context_window = app.session.context_window_status();
        let project = if follow_up == "cwd" { &target } else { &start };
        std::fs::write(project.join("AGENTS.md"), "instructions after full reload").unwrap();

        assert!(app.schedule_lua_reload(false));
        match follow_up {
            "auto_reload" => app.schedule_lua_config_reload(),
            "cwd" => assert!(app.run_lua(&format!(
                "smelt.session.switch_cwd({})",
                serde_json::to_string(&target.to_string_lossy()).unwrap()
            ))),
            _ => unreachable!(),
        }
        app.wait_for_workspace();

        assert_eq!(
            app.session.lua.id(),
            generation.wrapping_add(1),
            "{follow_up}"
        );
        assert_eq!(app.core_probe().env.cwd(), *project, "{follow_up}");
        assert!(
            app.session
                .core
                .prompt_inputs
                .instructions_text()
                .unwrap()
                .contains("instructions after full reload"),
            "{follow_up}"
        );
        assert_eq!(
            app.session.context_window_status().desired_revision,
            context_window.desired_revision + 1,
            "{follow_up} must keep the context window refresh"
        );
    }
}

#[test]
fn launch_config_runs_under_the_candidate_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    let protected = tmp.path().join("protected.txt");
    let protected_lua = serde_json::to_string(&protected.to_string_lossy()).unwrap();
    std::fs::write(&protected, "preserved").unwrap();
    std::fs::write(
        &init,
        format!("assert(smelt.fs.write({protected_lua}, 'mutated'))"),
    )
    .unwrap();

    let app = TestApp::builder()
        .with_config_dir(tmp.path())
        .with_lua_launch_failure()
        .build();

    assert_eq!(std::fs::read_to_string(&protected).unwrap(), "preserved");
    let failure = app.tui.lua.failure().expect("launch failure");
    assert!(
        failure
            .message
            .contains("smelt.fs.write is unavailable while loading a Lua candidate"),
        "{}",
        failure.message
    );
}

#[test]
fn broken_launch_config_starts_bundled_runtime_and_recovers_on_reload() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
        smelt.cmd.register("broken_config_command", function() end)
        _G.partial_config = true
        error("broken launch config")
        "#,
    )
    .unwrap();

    let mut app = TestApp::builder()
        .with_config_dir(tmp.path())
        .with_lua_launch_failure()
        .build();

    let failure = app.tui.lua.failure().expect("launch failure");
    assert!(
        failure.message.starts_with("lua launch: "),
        "{}",
        failure.message
    );
    assert!(failure.message.contains("broken launch config"));
    let message = failure.message.clone();
    assert_eq!(app.toast().unwrap().summary, message);
    let commands = app.lua_probe().command_names_handle();
    assert!(commands.lock().unwrap().contains("theme"));
    assert!(!commands.lock().unwrap().contains("broken_config_command"));
    assert!(app.run_lua("assert(_G.partial_config == nil)"));
    let bundled = app.lua_probe().id();

    std::fs::write(
        &init,
        r#"smelt.cmd.register("fixed_config_command", function() end)"#,
    )
    .unwrap();
    app.reload_lua();

    assert!(app.tui.lua.failure().is_none());
    assert_eq!(app.lua_probe().id(), bundled.wrapping_add(1));
    assert!(app
        .lua_probe()
        .command_names_handle()
        .lock()
        .unwrap()
        .contains("fixed_config_command"));
}

#[test]
fn failed_candidate_theme_leaves_transcript_inline_options_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(&init, "smelt.theme.apply('catppuccin-mocha')").unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let committed = app.tui.transcript.inline_options().clone();
    assert!(!committed.file_icons.light);

    std::fs::write(
        &init,
        "smelt.theme.apply('catppuccin-latte'); error('reject candidate')",
    )
    .unwrap();
    app.reload_lua();

    assert!(app.tui.lua.failure().is_some());
    assert_eq!(app.tui.transcript.inline_options(), &committed);
    assert!(app.run_lua("assert(not smelt.theme.current().light)"));
}

#[test]
fn reload_tells_the_engine_when_the_resolved_mode_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"smelt.mode.register({ name = "review", after = "read" })"#,
    )
    .unwrap();
    let review = AgentMode::parse("review").unwrap();
    let mut app = TestApp::builder()
        .with_config_dir(tmp.path())
        .with_mode(review.clone())
        .build();
    assert_eq!(app.session.core.config.mode, review);
    app.drain_engine_sends();

    std::fs::write(&init, "-- review mode removed\n").unwrap();
    app.reload_lua();

    let mode = app.session.core.config.mode.clone();
    assert_ne!(mode, review);
    assert!(app.drain_engine_sends().iter().any(|command| matches!(
        command,
        protocol::UiCommand::SetMode { mode: sent } if *sent == mode
    )));
}

#[test]
fn reload_follows_a_cwd_renamed_during_preparation() {
    use crate::app::test_harness::test_environment_guard;

    let environment = test_environment_guard();
    let root = tempfile::tempdir().unwrap();
    let root_path = std::fs::canonicalize(root.path()).unwrap();
    let original = root_path.join("original");
    let renamed = root_path.join("renamed");
    std::fs::create_dir(&original).unwrap();
    std::env::set_current_dir(&original).unwrap();
    let mut app = TestApp::builder()
        .with_cwd(&original)
        .build_with_test_environment_guard(&environment);
    let generation = app.session.lua.id();
    assert!(app.schedule_lua_reload(false));
    let go_on = app.session.hold_transition();
    std::fs::rename(&original, &renamed).unwrap();
    go_on.send(()).unwrap();
    app.wait_for_workspace();

    assert_eq!(app.core_probe().env.cwd(), renamed);
    assert_eq!(app.session.lua.id(), generation.wrapping_add(1));
    assert!(app.session.lua.failure().is_none());
}

/// What a config declares, as the session observes it.
#[derive(Debug, PartialEq)]
struct ConfigSnapshot {
    commands: Vec<String>,
    keymaps: Vec<(String, String, Option<String>, Option<String>)>,
    tools: Vec<String>,
    theme: Vec<(&'static str, Option<smelt_core::style::Style>)>,
    windows: Vec<(bool, u16, bool)>,
    settings: smelt_core::config::ResolvedSettings,
    signals: String,
    state: Option<String>,
}

fn config_snapshot(app: &mut TestApp) -> ConfigSnapshot {
    const GROUPS: [&str; 6] = [
        "SmeltStatusBg",
        "SmeltSlug",
        "SmeltSeparator",
        "SmeltAccent",
        "Comment",
        "Normal",
    ];
    let shared = app.lua_probe().shared().core.clone();
    let mut commands: Vec<_> = shared
        .commands
        .lock()
        .unwrap()
        .names()
        .map(str::to_string)
        .collect();
    commands.sort();
    let keymaps = app
        .tui
        .lua
        .shared()
        .keymaps()
        .effective("")
        .iter()
        .map(|row| {
            (
                row.mode.to_string(),
                row.chord.to_string(),
                row.action.map(str::to_string),
                row.description.map(str::to_string),
            )
        })
        .collect();
    let mut tools: Vec<_> = shared
        .tools
        .lock()
        .unwrap()
        .names()
        .map(str::to_string)
        .collect();
    tools.sort();
    let theme = app.ui_probe().theme().clone();
    let windows = [crate::app::PROMPT_WIN, crate::app::TRANSCRIPT_WIN]
        .map(|id| {
            let window = app.ui_probe().win(id).unwrap();
            (
                window.config().prefix.is_some(),
                window.config().gutters.pad_left,
                window.config().hide_cursor,
            )
        })
        .to_vec();
    let signals = app
        .eval_lua(
            r#"
            local out = {}
            for _, name in ipairs({ "fx.count", "fx.old", "fx.flag" }) do
                local ok, value = pcall(smelt.signal.get, name)
                out[#out + 1] = name .. "=" .. tostring(ok and value)
            end
            return table.concat(out, ",")
            "#,
        )
        .unwrap();
    ConfigSnapshot {
        commands,
        keymaps,
        tools,
        theme: GROUPS.map(|group| (group, theme.lookup(group))).to_vec(),
        windows,
        settings: app.core_probe().config.settings.clone(),
        signals,
        state: app
            .eval_lua("return smelt.state.get('fx').carried")
            .unwrap(),
    }
}

/// For each example config, launching with it and reloading into it from
/// `PREVIOUS` end in the same session, except that `smelt.state` carries
/// over. A broken reload then changes nothing.
#[test]
fn reload_reaches_the_state_a_launch_with_the_same_config_reaches() {
    const PREVIOUS: &str = r#"
        smelt.state.get("fx").carried = "previous"
        smelt.cmd.register("old_cmd", function() end)
        smelt.keymap.set("n", "<C-y>", function() end, { description = "old" })
        smelt.tools.register({
            name = "old_tool", description = "old",
            parameters = { type = "object", properties = {} },
            execute = function() return "" end,
        })
        smelt.theme.set("SmeltSlug", { bg = 1 })
        smelt.prompt.win:configure({ pad_left = 3 })
        smelt.signal.new("fx.old", 1)
        smelt.signal.new("fx.count", 1)
        smelt.settings.vim = true
        smelt.events.on("ready", function() smelt.signal.set("fx.count", 2) end)
    "#;
    const FIXTURES: [&str; 4] = [
        "",
        r#"
        smelt.cmd.register("fx_cmd", function() end, { description = "fixture" })
        smelt.keymap.set("n", "<C-o>", function() end, { description = "fixture" })
        smelt.tools.register({
            name = "fx_tool", description = "fixture",
            parameters = { type = "object", properties = {} },
            execute = function() return "" end,
        })
        smelt.theme.set("SmeltStatusBg", { bg = 52 })
        "#,
        r#"
        smelt.theme.apply("base16-ocean-dark")
        smelt.prompt.win:configure({ prefix = "> ", pad_left = 7, hide_cursor = true })
        smelt.signal.new("fx.count", 9)
        "#,
        r#"
        smelt.settings.auto_continue = "off"
        smelt.signal.new("fx.flag", false)
        smelt.events.on("ready", function() smelt.signal.set("fx.flag", true) end)
        "#,
    ];
    let session = |app: &mut TestApp| {
        app.run_lua_result("smelt.theme.set_session({ tint = 115 })")
            .unwrap();
    };
    let launch = |config: &str, init: &std::path::Path| {
        std::fs::write(init, config).unwrap();
        let mut app = TestApp::builder()
            .with_config_dir(init.parent().unwrap())
            .build();
        app.fire_launch_ready();
        app
    };

    for fixture in FIXTURES {
        let tmp = tempfile::tempdir().unwrap();
        let init = tmp.path().join("init.lua");

        let mut launched = launch(fixture, &init);
        session(&mut launched);
        let mut expected = config_snapshot(&mut launched);
        assert_eq!(expected.state, None, "{fixture}");
        expected.state = Some("previous".into());

        let mut reloaded = launch(PREVIOUS, &init);
        session(&mut reloaded);
        assert_ne!(config_snapshot(&mut reloaded), expected, "{fixture}");
        std::fs::write(&init, fixture).unwrap();
        reloaded.reload_lua();
        assert!(reloaded.tui.lua.failure().is_none());
        assert_eq!(config_snapshot(&mut reloaded), expected, "{fixture}");

        std::fs::write(
            &init,
            format!("{PREVIOUS}\nsmelt.signal.new('fx.flag', 1)\nerror('broken')"),
        )
        .unwrap();
        reloaded.reload_lua();
        assert!(reloaded.tui.lua.failure().is_some());
        assert_eq!(config_snapshot(&mut reloaded), expected, "{fixture}");
    }
}

#[test]
fn reload_runs_the_work_the_retiring_generation_queued() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
        local ticks = smelt.state.get("ticks")
        ticks.n = ticks.n or 0
        smelt.cmd.register("tick", function() ticks.n = ticks.n + 1 end)
        "#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    app.exec_lua_entry(r#"for _ = 1, 200 do smelt.cmd.run("tick") end"#)
        .unwrap();
    app.reload_lua();
    let ticks: i64 = app.eval_lua("return smelt.state.get('ticks').n").unwrap();
    assert_eq!(ticks, 200);
}

#[test]
fn unknown_startup_model_keeps_the_user_config_and_reports_the_option() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"smelt.cmd.register("user_config_command", function() end)"#,
    )
    .unwrap();

    let mut app = TestApp::builder()
        .with_config_dir(tmp.path())
        .with_startup_model("bogus/model")
        .build();

    assert!(app.tui.lua.failure().is_none());
    let summary = app.toast().unwrap().summary.clone();
    assert!(
        summary.starts_with("command-line options ignored: ") && summary.contains("bogus/model"),
        "{summary}"
    );
    assert!(app
        .lua_probe()
        .command_names_handle()
        .lock()
        .unwrap()
        .contains("user_config_command"));
    assert_eq!(
        app.session
            .core
            .config
            .active_model()
            .map(|model| model.key.clone()),
        Some("test/test-model".to_string())
    );

    app.reload_lua();
    assert!(app.tui.lua.failure().is_none());
}

#[test]
fn module_bodies_read_and_set_signals_alike_at_launch_and_reload() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
        smelt.signal.new("probe_signal", "declared")
        _G.__read = smelt.signal.get("probe_signal")
        _G.__set_ok, _G.__set_error = pcall(smelt.signal.set, "probe_signal", "written")
        "#,
    )
    .unwrap();
    let check = |app: &mut TestApp| {
        assert!(app.run_lua(
            r#"
            assert(_G.__read == "declared", tostring(_G.__read))
            assert(_G.__set_ok == false)
            assert(tostring(_G.__set_error):find("unavailable while loading"), tostring(_G.__set_error))
            assert(smelt.signal.get("probe_signal") == "declared")
            "#
        ));
    };

    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    check(&mut app);
    assert!(app.run_lua(r#"smelt.signal.set("probe_signal", "live")"#));
    app.reload_lua();
    check(&mut app);
}

#[test]
fn unload_handlers_persist_state_for_the_next_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
        local probe = smelt.state.persistent("unload_probe")
        smelt.events.on("ready", function() _G.__unloads = probe:get("count") or 0 end)
        smelt.events.on("unload", function()
            if smelt.frontend.runs_session() then return end
            probe:update("count", function(n) return (n or 0) + 1 end)
        end)
        "#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    app.fire_launch_ready();
    assert_eq!(app.lua_int_global("__unloads"), Some(0));

    app.reload_lua();
    assert_eq!(app.lua_int_global("__unloads"), Some(1));
    app.reload_lua();
    assert_eq!(app.lua_int_global("__unloads"), Some(2));
}

#[test]
fn toasts_raised_across_a_reload_leave_the_new_generation_windows_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
        smelt.events.on("ready", function() smelt.notify.info("hello toast") end)
        smelt.events.on("unload", function() smelt.notify.info("goodbye toast") end)
        "#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    app.fire_launch_ready();
    assert!(app.screen_position("hello toast").is_some());

    std::fs::write(
        &init,
        r#"
        local win = smelt.win.new(smelt.buf.new({ name = "fresh.buf" }), { name = "fresh.win" })
        smelt.overlay.new({
            name = "fresh",
            anchor = "screen_at", corner = "nw",
            row = 0, col = 0, width = 20, height = 3,
            layout = smelt.ui.leaf(win),
        })
        "#,
    )
    .unwrap();
    app.reload_lua();

    assert!(app.tui.lua.failure().is_none());
    let fresh = app.ui_probe().named_win("fresh.win").expect("fresh window");
    assert!(app.tui.ui.win(fresh).is_some());
    let toast = app.notification_win().expect("toast");
    assert_ne!(toast, fresh);
    assert!(app.tui.ui.win(toast).is_some());
    assert!(app.screen_position("lua reloaded").is_some());
    assert!(app.screen_position("hello toast").is_none());
}

#[test]
fn a_loading_generation_releases_callbacks_of_the_overlays_it_closes() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(&init, "").unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let callbacks = |app: &TestApp| {
        app.lua_probe()
            .shared()
            .core
            .callbacks
            .lock()
            .unwrap()
            .len()
    };
    app.reload_lua();
    let baseline = callbacks(&app);

    std::fs::write(
        &init,
        r#"
        local win = smelt.win.new(smelt.buf.new(), {})
        win:key("x", function() end)
        smelt.overlay.new({
            anchor = "screen_at", corner = "nw",
            row = 0, col = 0, width = 10, height = 3,
            layout = smelt.ui.leaf(win),
        }):close()
        "#,
    )
    .unwrap();
    app.reload_lua();

    assert!(app.tui.lua.failure().is_none());
    assert_eq!(callbacks(&app), baseline);
}

#[test]
fn named_windows_in_anonymous_overlay_and_decoration_survive_reload_with_keymaps() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
        _G.hits = 0
        local function counting(name)
            local win = smelt.win.new(smelt.buf.new({ name = name .. ".buf" }), { name = name })
            win:key("x", function() _G.hits = _G.hits + 1 end)
            return win
        end
        _G.floating = counting("floating.win")
        smelt.overlay.new({
            anchor = "screen_at", corner = "nw",
            row = 0, col = 0, width = 20, height = 3,
            layout = smelt.ui.leaf(_G.floating),
        })
        _G.decorating = counting("decorating.win")
        smelt.transcript.win:decorate({ layout = smelt.ui.leaf(_G.decorating) })
        "#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let floating = app.ui_probe().named_win("floating.win").unwrap();
    let decorating = app.ui_probe().named_win("decorating.win").unwrap();
    let overlay = app.ui_probe().overlay_for_leaf(floating).unwrap();
    let decoration = app.ui_probe().decoration_for_leaf(decorating).unwrap();

    app.reload_lua();

    assert!(app.tui.lua.failure().is_none());
    let ui = app.ui_probe();
    assert_eq!(ui.named_win("floating.win"), Some(floating));
    assert_eq!(ui.named_win("decorating.win"), Some(decorating));
    let shown_in = ui
        .overlay_for_leaf(floating)
        .expect("shown by the new overlay");
    assert_ne!(shown_in, overlay);
    assert!(ui.overlay(overlay).is_none());
    let decorated_by = ui
        .decoration_for_leaf(decorating)
        .expect("shown by the new decoration");
    assert_ne!(decorated_by, decoration);
    assert!(ui.decoration(decoration).is_none());
    for win in ["floating", "decorating"] {
        app.run_lua_result(&format!("_G.{win}:focus()")).unwrap();
        app.type_char('x');
    }
    assert_eq!(app.eval_lua::<i64>("return _G.hits"), Ok(2));
}

#[test]
fn host_window_settings_outlast_reload_over_lua_configuration() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    let configure_prompt = "smelt.prompt.win:configure({ pad_left = 3 })\n";
    std::fs::write(
        &init,
        format!("smelt.settings.vim = true\n{configure_prompt}"),
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let windows = |app: &TestApp| {
        let ui = app.ui_probe();
        let prompt = ui.win(crate::app::PROMPT_WIN).unwrap();
        let transcript = ui.win(crate::app::TRANSCRIPT_WIN).unwrap();
        (
            prompt.vim_enabled(),
            transcript.vim_enabled(),
            prompt.config().gutters.pad_left,
        )
    };
    assert_eq!(windows(&app), (true, true, 3));

    app.reload_lua();
    assert_eq!(windows(&app), (true, true, 3));

    std::fs::write(&init, configure_prompt).unwrap();
    app.reload_lua();
    assert_eq!(windows(&app), (false, false, 3));

    std::fs::write(&init, "").unwrap();
    app.reload_lua();
    assert_eq!(windows(&app), (false, false, 1));
}

#[test]
fn prompt_types_in_insert_mode_whenever_vim_turns_on() {
    let tmp = tempfile::tempdir().unwrap();
    let init = tmp.path().join("init.lua");
    std::fs::write(
        &init,
        "smelt.prompt.win:configure({ vim_enabled = true })\n",
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    let vim = |app: &TestApp| {
        let win = app.ui_probe().win(crate::app::PROMPT_WIN).unwrap();
        (win.vim_enabled(), win.vim_mode())
    };
    assert_eq!(vim(&app), (true, VimMode::Insert));

    std::fs::write(&init, "").unwrap();
    app.reload_lua();
    assert!(!vim(&app).0);

    std::fs::write(&init, "smelt.settings.vim = true\n").unwrap();
    app.reload_lua();
    assert_eq!(vim(&app), (true, VimMode::Insert));
    app.press(KeyCode::Esc);
    app.reload_lua();
    assert_eq!(
        vim(&app),
        (true, VimMode::Normal),
        "a reload keeps the mode"
    );

    assert!(app.run_lua("smelt.settings.vim = false"));
    assert!(!vim(&app).0);
    assert!(app.run_lua("smelt.settings.vim = true"));
    assert_eq!(vim(&app), (true, VimMode::Insert));
}

#[test]
fn optional_goal_and_notebook_plugins_follow_config_reload() {
    let config = tempfile::tempdir().unwrap();
    let init = config.path().join("init.lua");
    std::fs::write(&init, "").unwrap();
    let mut app = TestApp::builder().with_config_dir(config.path()).build();
    let assert_tools = |app: &mut TestApp, enabled: bool| {
        assert!(app.run_session_lua(&format!(
            r#"
            local tools = {{}}
            for _, name in ipairs(smelt.tools.list()) do tools[name] = true end
            for _, name in ipairs({{
                'create_goal', 'get_goal', 'update_goal', 'set_goal_state', 'clear_goal', 'edit_notebook'
            }}) do
                assert((tools[name] == true) == {enabled}, name)
            end
            assert((package.loaded['smelt.goal.command'] ~= nil) == {enabled})
        "#
        )).is_ok());
    };
    assert_tools(&mut app, false);
    assert!(app
        .run_session_lua("assert(package.loaded['smelt.goal'] == nil)")
        .is_ok());
    std::fs::write(
        &init,
        "require('smelt.plugins.goal')\nrequire('smelt.plugins.notebook')\n",
    )
    .unwrap();
    app.reload_lua();
    assert_tools(&mut app, true);
    app.reload_lua();
    assert_tools(&mut app, true);
    std::fs::write(&init, "").unwrap();
    app.reload_lua();
    assert_tools(&mut app, false);
}
