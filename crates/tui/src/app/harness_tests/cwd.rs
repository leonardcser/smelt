use super::*;

fn git(cwd: &std::path::Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_AUTHOR_NAME", "smelt test")
        .env("GIT_AUTHOR_EMAIL", "smelt-test@example.invalid")
        .env("GIT_COMMITTER_NAME", "smelt test")
        .env("GIT_COMMITTER_EMAIL", "smelt-test@example.invalid")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn worktree_repo() -> tempfile::TempDir {
    let repo = tempfile::TempDir::new().expect("create worktree repository");
    git(repo.path(), &["init", "-b", "main"]);
    std::fs::write(repo.path().join("README.md"), "fixture\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-m", "initial"]);
    repo
}

#[test]
fn relative_lua_cwd_change_resolves_from_runtime_cwd() {
    let environment_guard = test_environment_guard();
    let mut app = TestApp::builder().build_with_test_environment_guard(&environment_guard);
    let target = std::path::Path::new(app.cwd_str()).join("nested-project");
    std::fs::create_dir_all(&target).expect("create nested runtime cwd");
    let expected = std::fs::canonicalize(&target).expect("canonical nested runtime cwd");

    assert!(app.run_lua(
        r#"
        smelt.session.switch_cwd("nested-project")
        "#,
    ));
    assert!(app.cwd_change_pending());
    assert!(app.drain_idle_work());
    app.wait_for_workspace();

    assert_eq!(app.core_probe().env.cwd(), expected);
    assert_eq!(std::env::current_dir().unwrap(), expected);
    assert_eq!(
        std::env::var_os("PWD").as_deref(),
        Some(expected.as_os_str())
    );
}

#[test]
fn tilde_lua_cwd_change_resolves_from_runtime_home() {
    let environment_guard = test_environment_guard();
    let mut app = TestApp::builder().build_with_test_environment_guard(&environment_guard);
    let target = app.runtime_home().join("tilde-project");
    std::fs::create_dir_all(&target).expect("create tilde target cwd");
    let expected = std::fs::canonicalize(target).expect("canonical tilde target cwd");

    assert!(app.run_lua(
        r#"
        smelt.session.switch_cwd("~/tilde-project")
        "#,
    ));
    assert!(app.cwd_change_pending());
    assert!(app.drain_idle_work());
    app.wait_for_workspace();

    assert_eq!(app.core_probe().env.cwd(), expected);
    assert_eq!(std::env::current_dir().unwrap(), expected);
}

#[test]
fn workspace_commands_keep_grants_out_of_project_membership() {
    let guard = test_environment_guard();
    let mut app = TestApp::builder().build_with_test_environment_guard(&guard);
    let repo = worktree_repo();
    let root = repo.path().canonicalize().unwrap();
    let cwd = app.core_probe().env.cwd();
    for (command, members, grants) in [
        ("access add", 1, 1),
        ("workspace add", 2, 1),
        ("workspace remove", 1, 1),
        ("access remove", 1, 0),
    ] {
        app.type_text(&format!("/{command} {}", root.display()));
        app.press(KeyCode::Enter);
        let core = app.core_probe();
        assert_eq!(core.env.cwd(), cwd);
        assert_eq!(core.projects.iter().count(), members, "{command}");
        assert_eq!(core.permissions.directories().len(), grants, "{command}");
        assert_eq!(core.permissions.roots().contains(&root), members == 2);
    }
}

#[test]
fn workspace_and_worktree_pickers_accept_the_same_initials() {
    for command in ["workspace", "worktree"] {
        let mut app = TestApp::builder().with_vim(false).build();
        app.run_lua_result(
            r#"
            smelt.workspace.projects = function()
                return {{label='resume-picker', root='/target'}}
            end
            smelt.worktree.list = function()
                return {{name='resume-picker', path='/target'}}
            end
            smelt.session.switch_cwd = function(path) selected_path = path; return true end
        "#,
        )
        .unwrap();
        app.type_text(&format!("/{command}"));
        app.press(KeyCode::Enter);
        app.settle_lua();
        app.type_text("rp");
        app.settle_lua();
        let frame = app.render_to_frame();
        assert!(
            frame.text().contains("resume-picker"),
            "{command}: {}",
            frame.text()
        );
        app.press(KeyCode::Enter);
        app.settle_lua();
        app.run_lua_result("assert(selected_path == '/target')")
            .unwrap();
    }
}

#[test]
fn project_and_access_commands_find_directories_by_name_or_path() {
    let guard = test_environment_guard();
    let mut app = TestApp::builder().build_with_test_environment_guard(&guard);
    let home = app.runtime_home().canonicalize().unwrap();
    let backend = home.join("code/backend");
    std::fs::create_dir_all(backend.join(".git")).unwrap();
    std::fs::create_dir_all(home.join("code/output/logs")).unwrap();
    let open = |app: &mut TestApp, command: &str| {
        app.type_text(command);
        app.press(KeyCode::Enter);
        drive_lua_tasks(app);
        assert!(app.has_pickers(), "{command}");
    };

    open(&mut app, "/workspace add");
    app.type_text("bcknd");
    drive_lua_tasks(&mut app);
    app.press(KeyCode::Enter);
    drive_lua_tasks(&mut app);
    assert!(app.core_probe().permissions.roots().contains(&backend));

    open(&mut app, "/access read");
    app.type_text("~/code/out");
    app.press(KeyCode::Tab);
    drive_lua_tasks(&mut app);
    assert_eq!(app.prompt_source(), "~/code/output/");
    app.type_text("lg");
    app.press(KeyCode::Enter);
    drive_lua_tasks(&mut app);
    let grants = app.core_probe().permissions.directories();
    assert_eq!(
        grants.keys().collect::<Vec<_>>(),
        [&home.join("code/output/logs")]
    );
    assert_eq!(app.prompt_source(), "");
}

#[test]
fn workspace_path_completion_is_scoped_to_the_action() {
    let guard = test_environment_guard();
    let mut app = TestApp::builder().build_with_test_environment_guard(&guard);
    let home = app.runtime_home().canonicalize().unwrap();
    let target = home.join("code/back end");
    std::fs::create_dir_all(target.join(".git")).unwrap();
    std::fs::create_dir_all(home.join("code/backends")).unwrap();
    app.type_text("/workspace add bcknd");
    let frame = wait_for_frame(&mut app, "back end/");
    assert!(!frame.contains("backends/"), "{frame}");
    app.press(KeyCode::Tab);
    assert_eq!(
        app.prompt_source(),
        format!("/workspace add \"{}\"", target.display())
    );
    app.press(KeyCode::Enter);
    drive_lua_tasks(&mut app);
    app.type_text("/workspace remove back");
    wait_for_frame(&mut app, "back end");
    app.press(KeyCode::Tab);
    assert_eq!(
        app.prompt_source(),
        format!("/workspace remove \"{}\"", target.display())
    );
}

#[test]
fn directory_roots_set_where_projects_are_found() {
    let guard = test_environment_guard();
    let mut app = TestApp::builder().build_with_test_environment_guard(&guard);
    let home = app.runtime_home().canonicalize().unwrap();
    for dir in ["work/api", "oss/web", "elsewhere/app"] {
        std::fs::create_dir_all(home.join(dir).join(".git")).unwrap();
    }
    app.run_lua_result(
        r#"
        for _, bad in ipairs({ '~', 3, { 3 }, { home = '~' } }) do
            assert(not pcall(function() smelt.settings.directory_roots = bad end))
        end
        assert(smelt.settings.directory_roots[1] == '~')
        smelt.settings.directory_roots = { '~/work', '~/oss', '~/oss/../work' }
    "#,
    )
    .unwrap();
    app.type_text("/workspace add");
    app.press(KeyCode::Enter);
    drive_lua_tasks(&mut app);
    let frame = app.render_to_frame().text();
    assert_eq!(frame.matches("~/work/api/").count(), 1, "{frame}");
    assert_eq!(frame.matches("~/oss/web/").count(), 1, "{frame}");
    assert!(!frame.contains("elsewhere"), "{frame}");
}

#[test]
fn cwd_command_switches_the_working_directory() {
    let environment_guard = test_environment_guard();
    let target_dir = tempfile::TempDir::new().expect("create cwd command tempdir");
    let mut app = TestApp::builder().build_with_test_environment_guard(&environment_guard);
    let target = std::fs::canonicalize(target_dir.path()).expect("canonical target cwd");

    app.type_text(&format!("/cwd {}", target.display()));
    app.press(KeyCode::Enter);
    app.wait_for_workspace();

    assert_eq!(app.core_probe().env.cwd(), target);
}

#[test]
fn lua_switch_cwd_updates_runtime_state_and_engine_cwd() {
    let environment_guard = test_environment_guard();
    let target_dir = tempfile::TempDir::new().expect("create switch cwd tempdir");
    let mut app = TestApp::builder().build_with_test_environment_guard(&environment_guard);
    let target = std::fs::canonicalize(target_dir.path()).expect("canonical target cwd");
    let expected = target.to_string_lossy().into_owned();

    app.set_lua_string_global("__switch_cwd_target", expected.clone())
        .expect("set Lua target cwd");
    let _ = app.drain_engine_sends();

    assert!(app.run_lua(
        r#"
            local out = smelt.session.switch_cwd(_G.__switch_cwd_target)
            assert(out.cwd == _G.__switch_cwd_target)
            assert(smelt.os.cwd() ~= _G.__switch_cwd_target)
        "#,
    ));
    assert!(app.drain_idle_work());
    app.wait_for_workspace();

    assert_eq!(app.workspace_probe().cwd(), expected);
    assert_eq!(
        app.session_snapshot().cwd.as_deref(),
        Some(expected.as_str())
    );
    assert_eq!(app.core_probe().env.cwd(), target);
    assert_eq!(std::env::current_dir().expect("process cwd"), target);
    assert_eq!(std::env::var_os("PWD").as_deref(), Some(target.as_os_str()));
    assert_eq!(
        app.core_probe().signals.get::<String>("cwd").as_deref(),
        Some(expected.as_str())
    );
    assert!(app
        .conversation_probe()
        .pending_history_appends()
        .iter()
        .any(|pending| matches!(
            pending.item,
            protocol::HistoryItem::Note(protocol::HistoryNote::Context { ref text, .. })
                if text == &format!("Current working directory: {expected}.")
        )));
    assert!(app.drain_engine_sends().into_iter().any(|cmd| matches!(
        cmd,
        protocol::UiCommand::UpdateAgentProjectContext(context)
            if context.cwd.to_string_lossy() == expected
    )));

    let session_id = app.session_snapshot().id.clone();
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text(
        "persist cwd",
    )));
    app.save_session_and_flush();
    assert_eq!(
        crate::app::history::load_saved_session(&app.core_probe().sessions, &session_id)
            .expect("explicit cwd change persisted")
            .cwd
            .as_deref(),
        Some(expected.as_str())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enter_worktree_tool_changes_the_process_cwd() {
    let repo = worktree_repo();
    let environment_guard = test_environment_guard();

    let mut app = TestApp::builder()
        .with_cwd(repo.path())
        .build_with_test_environment_guard(&environment_guard);
    let mut settings = app.core_probe().config.settings.clone();
    settings.worktree_root = ".worktrees".into();
    app.set_settings_for_harness(settings);
    app.start_turn(42);
    let _ = app.drain_engine_sends();
    app.clear_actions();

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::ToolDispatch {
        invocation_id: protocol::InvocationId::new(96),
        request_id: 96,
        call_id: "enter-worktree".into(),
        tool_name: "enter_worktree".into(),
        args: std::collections::HashMap::from([(
            "name".into(),
            serde_json::Value::String("Tool Cwd".into()),
        )]),
    }));

    app.wait_for_tool_result("enter-worktree");
    let target = std::fs::canonicalize(repo.path().join(".worktrees/tool-cwd")).unwrap();
    let expected = target.to_string_lossy();
    assert_eq!(app.workspace_probe().cwd(), expected);
    assert_eq!(app.core_probe().env.cwd(), target);
    assert_eq!(std::env::current_dir().unwrap(), target);
    assert_eq!(std::env::var_os("PWD").as_deref(), Some(target.as_os_str()));
    assert_eq!(
        app.core_probe()
            .signals
            .get::<String>("cwd_root")
            .as_deref(),
        Some(expected.as_ref())
    );
    assert!(!app.cwd_change_pending());
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(command)
            if matches!(
                command.as_ref(),
                protocol::UiCommand::ToolResult {
                    request_id: 96,
                    call_id,
                    is_error: false,
                    metadata: Some(metadata),
                    ..
                } if call_id == "enter-worktree"
                    && metadata["path"] == expected.as_ref()
                    && metadata["cwd_committed"] == true
            )
    )));
}

#[test]
fn enter_worktree_needs_full_access_only_for_an_external_root() {
    let repo = worktree_repo();
    let environment_guard = test_environment_guard();
    let mut app = TestApp::builder()
        .with_cwd(repo.path())
        .build_with_test_environment_guard(&environment_guard);
    app.start_turn(42);
    let _ = app.drain_engine_sends();

    let evaluate = |app: &mut TestApp, request_id: u64, root: &str| {
        let mut settings = app.core_probe().config.settings.clone();
        settings.worktree_root = root.into();
        app.set_settings_for_harness(settings);
        app.feed_one(SourceEvent::engine(
            protocol::EngineEvent::ToolEvaluationRequest {
                invocation_id: protocol::InvocationId::new(request_id),
                request_id,
                call_id: format!("enter-{request_id}"),
                tool_name: "enter_worktree".into(),
                args: std::collections::HashMap::from([("name".into(), "feature".into())]),
                mode: protocol::AgentMode::parse("write").unwrap(),
            },
        ));
        let evaluation = app.wait_for_tool_evaluation(request_id);
        (evaluation.decision, evaluation.metadata.access)
    };

    assert_eq!(
        evaluate(&mut app, 1, ".worktrees"),
        (protocol::Decision::Allow, protocol::Access::Write)
    );
    assert_eq!(
        // Temp dirs are "allow", so the external root must lie elsewhere.
        evaluate(&mut app, 2, "/smelt-external-worktrees"),
        (protocol::Decision::Ask, protocol::Access::Full)
    );
}

#[test]
fn switch_cwd_tool_commits_project_context_before_releasing_its_result() {
    let environment_guard = test_environment_guard();
    let target_dir = tempfile::TempDir::new().expect("create tool cwd tempdir");
    let target = std::fs::canonicalize(target_dir.path()).unwrap();
    let expected = target.to_string_lossy().into_owned();
    let smelt_dir = target.join(".smelt");
    std::fs::create_dir_all(&smelt_dir).unwrap();
    std::fs::write(target.join("AGENTS.md"), "target cwd instructions").unwrap();
    std::fs::write(
        smelt_dir.join("init.lua"),
        r#"
            smelt.agent.add_system_prompt("target cwd prompt fragment")
            smelt.tools.register({
                name = "target_cwd_probe",
                description = "target-only tool",
                parameters = { type = "object", properties = {} },
                execute = function() return "target" end,
            })
        "#,
    )
    .unwrap();

    let mut app = TestApp::builder().build_with_test_environment_guard(&environment_guard);
    app.mark_project_trusted(&target).unwrap();
    app.start_turn(42);
    let origin = app.workspace_probe().cwd().to_owned();
    let original_generation = app.lua_probe().id;
    let _ = app.drain_engine_sends();
    app.clear_actions();

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::ToolDispatch {
        invocation_id: protocol::InvocationId::new(91),
        request_id: 91,
        call_id: "switch-cwd".into(),
        tool_name: "switch_cwd".into(),
        args: std::collections::HashMap::from([(
            "path".into(),
            serde_json::Value::String(expected.clone()),
        )]),
    }));
    app.wait_for_tool_result("switch-cwd");

    assert_eq!(app.workspace_probe().cwd(), expected);
    assert_eq!(app.core_probe().env.cwd(), target);
    assert_eq!(std::env::current_dir().unwrap(), target);
    assert_eq!(std::env::var_os("PWD").as_deref(), Some(target.as_os_str()));
    assert_eq!(app.lua_probe().id, original_generation.wrapping_add(1));
    assert!(!app.cwd_change_pending());
    assert!(app
        .lua_probe()
        .tool_defs(smelt_core::lua::ToolVisibility::Interactive,)
        .iter()
        .any(|tool| tool.name == "target_cwd_probe"));

    assert!(app.core_probe().permissions.roots().contains(&target));

    let commands: Vec<_> = app
        .actions()
        .iter()
        .filter_map(|action| match action {
            Action::EngineSend(command) => Some(command.as_ref()),
            _ => None,
        })
        .collect();
    let context_index = commands
        .iter()
        .position(|command| {
            matches!(
                command,
                protocol::UiCommand::UpdateAgentProjectContext(context)
                    if context.cwd == target
                        && context.system_prompt.contains("target cwd instructions")
                        && context.system_prompt.contains("target cwd prompt fragment")
                        && context.tools.iter().any(|tool| tool.name == "target_cwd_probe")
            )
        })
        .expect("committed project context command");
    let result_index = commands
        .iter()
        .position(|command| {
            matches!(
                command,
                protocol::UiCommand::ToolResult {
                    request_id: 91,
                    call_id,
                    is_error: false,
                    metadata: Some(metadata),
                    ..
                } if call_id == "switch-cwd"
                    && metadata["cwd_committed"] == true
            )
        })
        .expect("successful switch_cwd tool result");
    assert!(context_index < result_index);

    let args = std::collections::HashMap::from([("path".into(), serde_json::json!(origin))]);
    let evaluation = super::dialogs::evaluate_tool(
        &mut app,
        92,
        "return-cwd",
        "switch_cwd",
        args.clone(),
        protocol::AgentMode::parse("write").unwrap(),
    );
    assert_eq!(evaluation.decision, protocol::Decision::Allow);
    assert_eq!(evaluation.metadata.access, protocol::Access::Write);
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::ToolDispatch {
        invocation_id: protocol::InvocationId::new(92),
        request_id: 92,
        call_id: "return-cwd".into(),
        tool_name: "switch_cwd".into(),
        args,
    }));
    app.wait_for_tool_result("return-cwd");
    assert_eq!(app.workspace_probe().cwd(), origin);
}

#[test]
fn concurrent_model_tool_cannot_commit_a_cwd_change() {
    let environment_guard = test_environment_guard();
    let target_dir = tempfile::TempDir::new().expect("create concurrent tool cwd tempdir");
    let target = std::fs::canonicalize(target_dir.path()).unwrap();
    let mut app = TestApp::builder().build_with_test_environment_guard(&environment_guard);
    let original_cwd = app.workspace_probe().cwd().to_owned();
    let original_process_cwd = std::env::current_dir().unwrap();
    assert!(app.run_lua(
        r#"
            smelt.tools.register({
                name = "concurrent_cwd_probe",
                description = "attempt a concurrent cwd transition",
                parameters = {
                    type = "object",
                    properties = { path = { type = "string" } },
                    required = { "path" },
                },
                execute = function(args)
                    return smelt.session.switch_cwd(args.path)
                end,
            })
        "#,
    ));
    app.start_turn(42);
    let _ = app.drain_engine_sends();
    app.clear_actions();

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::ToolDispatch {
        invocation_id: protocol::InvocationId::new(93),
        request_id: 93,
        call_id: "concurrent-cwd".into(),
        tool_name: "concurrent_cwd_probe".into(),
        args: std::collections::HashMap::from([(
            "path".into(),
            serde_json::Value::String(target.to_string_lossy().into_owned()),
        )]),
    }));

    assert_eq!(app.workspace_probe().cwd(), original_cwd);
    assert_eq!(std::env::current_dir().unwrap(), original_process_cwd);
    assert!(!app.cwd_change_pending());
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(command)
            if matches!(
                command.as_ref(),
                protocol::UiCommand::ToolResult {
                    request_id: 93,
                    call_id,
                    content,
                    is_error: true,
                    metadata: None,
                    ..
                } if call_id == "concurrent-cwd"
                    && content == "cwd-changing model tools must use sequential execution"
            )
    )));
}

#[test]
fn cancelled_sequential_tool_discards_its_pending_cwd_change() {
    let environment_guard = test_environment_guard();
    let target_dir = tempfile::TempDir::new().expect("create cancelled tool cwd tempdir");
    let target = std::fs::canonicalize(target_dir.path()).unwrap();
    let mut app = TestApp::builder().build_with_test_environment_guard(&environment_guard);
    let original_cwd = app.workspace_probe().cwd().to_owned();
    assert!(app.run_lua(
        r#"
            smelt.tools.register({
                name = "cancelled_cwd_probe",
                description = "request a cwd transition before sleeping",
                execution_mode = "sequential",
                parameters = {
                    type = "object",
                    properties = { path = { type = "string" } },
                    required = { "path" },
                },
                execute = function(args)
                    smelt.session.switch_cwd(args.path)
                    smelt.sleep(60000)
                    return "unexpected completion"
                end,
            })
        "#,
    ));
    app.start_turn(42);

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::ToolDispatch {
        invocation_id: protocol::InvocationId::new(94),
        request_id: 94,
        call_id: "cancelled-cwd".into(),
        tool_name: "cancelled_cwd_probe".into(),
        args: std::collections::HashMap::from([(
            "path".into(),
            serde_json::Value::String(target.to_string_lossy().into_owned()),
        )]),
    }));
    assert!(app.cwd_change_pending());

    app.discard_turn(crate::app::TurnEnd::Cancelled);
    assert_eq!(app.workspace_probe().cwd(), original_cwd);
    assert!(!app.cwd_change_pending());
    app.drain_idle_work();
    assert_eq!(app.workspace_probe().cwd(), original_cwd);
}

#[test]
fn direct_cwd_request_is_not_committed_by_unrelated_tool_completion() {
    let environment_guard = test_environment_guard();
    let target_dir = tempfile::TempDir::new().expect("create deferred cwd tempdir");
    let target = std::fs::canonicalize(target_dir.path()).unwrap();
    let expected = target.to_string_lossy().into_owned();
    let expected_lua = serde_json::to_string(&expected).unwrap();
    let marker = target.join("candidate-context.txt");
    let marker_lua = serde_json::to_string(&marker.to_string_lossy()).unwrap();
    std::fs::write(&marker, "target project").unwrap();
    let smelt_dir = target.join(".smelt");
    std::fs::create_dir_all(smelt_dir.join("commands")).unwrap();
    std::fs::write(
        smelt_dir.join("commands/target-context.md"),
        "---\ndescription: Target cwd skill\nagent_skill: true\n---\n\nTarget cwd content.",
    )
    .unwrap();
    std::fs::write(
        smelt_dir.join("init.lua"),
        format!(
            r#"
            assert(smelt.os.cwd() == {expected_lua})
            assert(smelt.trust.status() == "trusted")
            assert(smelt.fs.read("candidate-context.txt") == "target project")
            assert(smelt.path.canonical("candidate-context.txt") == {marker_lua})
            local skill = smelt.skills.content("target-context")
            assert(skill and skill:find("Target cwd content", 1, true))
            smelt.cmd.register("deferred_cwd_project", function() end)
            "#
        ),
    )
    .unwrap();
    let mut app = TestApp::builder().build_with_test_environment_guard(&environment_guard);
    app.mark_project_trusted(&target).unwrap();
    let original_cwd = app.workspace_probe().cwd().to_owned();
    let original_generation = app.lua_probe().id;
    app.set_lua_string_global("__deferred_cwd_target", expected.clone())
        .unwrap();
    let _ = app.drain_engine_sends();
    app.start_turn(42);

    assert!(app.run_lua(
        r#"
            local out = smelt.session.switch_cwd(_G.__deferred_cwd_target)
            assert(out.cwd == _G.__deferred_cwd_target)
            assert(smelt.os.cwd() ~= _G.__deferred_cwd_target)
        "#,
    ));
    assert_eq!(app.workspace_probe().cwd(), original_cwd);
    assert_eq!(app.lua_probe().id, original_generation);
    assert!(app.cwd_change_pending());
    assert!(!app
        .drain_engine_sends()
        .into_iter()
        .any(|cmd| matches!(cmd, protocol::UiCommand::UpdateAgentProjectContext(_))));

    app.complete_lua_tool(
        smelt_core::lua::ToolInvocationContext {
            invocation_id: protocol::InvocationId::new(99),
            request_id: 99,
            execution_mode: protocol::ToolExecutionMode::Concurrent,
        },
        "unrelated-tool".into(),
        "unrelated result".into(),
        false,
        None,
    );
    assert_eq!(app.workspace_probe().cwd(), original_cwd);
    assert_eq!(app.lua_probe().id, original_generation);
    assert!(app.cwd_change_pending());
    let commands = app.drain_engine_sends();
    assert!(!commands
        .iter()
        .any(|cmd| matches!(cmd, protocol::UiCommand::UpdateAgentProjectContext(_))));
    assert!(commands.iter().any(|cmd| matches!(
        cmd,
        protocol::UiCommand::ToolResult {
            request_id: 99,
            call_id,
            content,
            is_error: false,
            ..
        } if call_id == "unrelated-tool" && content == "unrelated result"
    )));

    app.discard_turn(crate::app::TurnEnd::Complete);
    assert!(app.drain_idle_work());
    app.wait_for_workspace();

    assert_eq!(app.workspace_probe().cwd(), expected);
    assert_eq!(app.core_probe().env.cwd(), target);
    assert_eq!(std::env::current_dir().unwrap(), target);
    assert_eq!(std::env::var_os("PWD").as_deref(), Some(target.as_os_str()));
    assert_eq!(app.lua_probe().id, original_generation.wrapping_add(1));
    assert!(!app.cwd_change_pending());
    assert!(app
        .lua_probe()
        .command_names_handle()
        .lock()
        .unwrap()
        .contains("deferred_cwd_project"));
    assert!(app.drain_engine_sends().into_iter().any(|cmd| matches!(
        cmd,
        protocol::UiCommand::UpdateAgentProjectContext(context)
            if context.cwd.to_string_lossy() == expected
    )));
}

#[test]
fn failed_switch_cwd_tool_reports_error_without_publishing_partial_context() {
    let environment_guard = test_environment_guard();
    let target_dir = tempfile::TempDir::new().expect("create failed tool cwd tempdir");
    let smelt_dir = target_dir.path().join(".smelt");
    std::fs::create_dir_all(&smelt_dir).unwrap();
    std::fs::write(smelt_dir.join("init.lua"), "this is invalid target Lua @@@").unwrap();

    let mut app = TestApp::builder().build_with_test_environment_guard(&environment_guard);
    app.mark_project_trusted(target_dir.path()).unwrap();
    app.start_turn(42);
    let target = std::fs::canonicalize(target_dir.path()).unwrap();
    let original_cwd = app.workspace_probe().cwd().to_owned();
    let original_runtime_cwd = app.core_probe().env.cwd();
    let original_process_cwd = std::env::current_dir().unwrap();
    let original_generation = app.lua_probe().id;
    let original_roots = app.core_probe().permissions.roots().to_vec();
    let _ = app.drain_engine_sends();
    app.clear_actions();

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::ToolDispatch {
        invocation_id: protocol::InvocationId::new(92),
        request_id: 92,
        call_id: "failed-switch-cwd".into(),
        tool_name: "switch_cwd".into(),
        args: std::collections::HashMap::from([(
            "path".into(),
            serde_json::Value::String(target.to_string_lossy().into_owned()),
        )]),
    }));
    app.wait_for_tool_result("failed-switch-cwd");

    assert_eq!(app.workspace_probe().cwd(), original_cwd);
    assert_eq!(app.core_probe().env.cwd(), original_runtime_cwd);
    assert_eq!(std::env::current_dir().unwrap(), original_process_cwd);
    assert_eq!(app.lua_probe().id, original_generation);
    assert!(!app.cwd_change_pending());
    assert_eq!(app.core_probe().permissions.roots(), original_roots);

    let commands: Vec<_> = app
        .actions()
        .iter()
        .filter_map(|action| match action {
            Action::EngineSend(command) => Some(command.as_ref()),
            _ => None,
        })
        .collect();
    assert!(!commands
        .iter()
        .any(|command| matches!(command, protocol::UiCommand::UpdateAgentProjectContext(_))));
    assert!(commands.iter().any(|command| matches!(
        command,
        protocol::UiCommand::ToolResult {
            request_id: 92,
            call_id,
            content,
            is_error: true,
            metadata: Some(metadata),
            ..
        } if call_id == "failed-switch-cwd"
            && content.starts_with("cwd change:")
            && content.contains("Original tool result:\ncwd:")
            && metadata["cwd_committed"] == false
            && metadata["cwd_error"].as_str().is_some_and(|error| error.starts_with("cwd change:"))
    )));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_worktree_cwd_commit_preserves_creation_result_metadata() {
    let repo = worktree_repo();
    let environment_guard = test_environment_guard();

    let mut app = TestApp::builder()
        .with_cwd(repo.path())
        .build_with_test_environment_guard(&environment_guard);
    let mut settings = app.core_probe().config.settings.clone();
    settings.worktree_root = ".worktrees".into();
    app.set_settings_for_harness(settings);
    let original_cwd = app.workspace_probe().cwd().to_owned();
    let original_process_cwd = std::env::current_dir().unwrap();
    let invalid_init = "this is invalid target Lua @@@";
    let project_config = repo.path().join(".smelt");
    std::fs::create_dir_all(&project_config).unwrap();
    std::fs::write(project_config.join("init.lua"), invalid_init).unwrap();
    git(repo.path(), &["add", ".smelt/init.lua"]);
    git(repo.path(), &["commit", "-m", "add target config"]);

    let target = repo.path().join(".worktrees").join("broken-context");
    std::fs::create_dir_all(target.join(".smelt")).unwrap();
    std::fs::write(target.join(".smelt/init.lua"), invalid_init).unwrap();
    app.mark_project_trusted(&target).unwrap();
    std::fs::remove_dir_all(&target).unwrap();

    app.start_turn(42);
    let _ = app.drain_engine_sends();
    app.clear_actions();
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::ToolDispatch {
        invocation_id: protocol::InvocationId::new(95),
        request_id: 95,
        call_id: "enter-broken-worktree".into(),
        tool_name: "enter_worktree".into(),
        args: std::collections::HashMap::from([(
            "name".into(),
            serde_json::Value::String("broken-context".into()),
        )]),
    }));
    app.wait_for_tool_result("enter-broken-worktree");

    assert_eq!(app.workspace_probe().cwd(), original_cwd);
    assert_eq!(std::env::current_dir().unwrap(), original_process_cwd);
    assert!(
        target.is_dir(),
        "worktree creation side effect should remain"
    );
    assert!(!app.cwd_change_pending());
    assert!(!app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(command)
            if matches!(command.as_ref(), protocol::UiCommand::UpdateAgentProjectContext(_))
    )));

    let result = app
        .actions()
        .iter()
        .find_map(|action| match action {
            Action::EngineSend(command) => match command.as_ref() {
                protocol::UiCommand::ToolResult {
                    request_id: 95,
                    call_id,
                    content,
                    is_error,
                    metadata,
                    ..
                } if call_id == "enter-broken-worktree" => {
                    Some((content, *is_error, metadata.as_ref()))
                }
                _ => None,
            },
            _ => None,
        })
        .expect("failed enter_worktree result");
    assert!(result.1);
    assert!(result.0.starts_with("cwd change:"), "{}", result.0);
    assert!(
        result
            .0
            .contains("Original tool result:\nentered managed worktree broken-context"),
        "{}",
        result.0
    );
    let metadata = result
        .2
        .expect("worktree metadata should survive cwd failure");
    assert_eq!(metadata["name"], "broken-context");
    assert_eq!(metadata["branch"], "broken-context");
    assert_eq!(metadata["base"], "main");
    assert_eq!(metadata["path"], target.to_string_lossy().as_ref());
    assert_eq!(metadata["created"], true);
    assert_eq!(metadata["cwd_committed"], false);
    assert!(metadata["cwd_error"]
        .as_str()
        .is_some_and(|error| error.starts_with("cwd change:")));
}

#[test]
fn cwd_change_replaces_workspace_but_preserves_application_notification() {
    let environment_guard = test_environment_guard();
    let first_target = tempfile::TempDir::new().expect("create first cwd tempdir");
    let second_target = tempfile::TempDir::new().expect("create second cwd tempdir");
    let mut app = TestApp::builder().build_with_test_environment_guard(&environment_guard);

    app.notify_workspace_error_sticky("old workspace failure".into());
    app.set_lua_string_global(
        "__first_cwd_target",
        first_target.path().to_string_lossy().into_owned(),
    )
    .unwrap();
    assert!(app.run_lua("assert(smelt.session.switch_cwd(_G.__first_cwd_target))"));
    assert!(app.drain_idle_work());
    app.wait_for_workspace();
    assert!(app.toast().is_none());

    app.notify_application_error_sticky("application failure".into());
    app.set_lua_string_global(
        "__second_cwd_target",
        second_target.path().to_string_lossy().into_owned(),
    )
    .unwrap();
    assert!(app.run_lua("assert(smelt.session.switch_cwd(_G.__second_cwd_target))"));
    assert!(app.drain_idle_work());
    app.wait_for_workspace();
    assert!(app.toast().is_some_and(|notification| {
        notification.scope == "application" && notification.summary == "application failure"
    }));
}

#[test]
fn failed_cwd_candidate_preserves_the_complete_project_context() {
    let environment_guard = test_environment_guard();
    let target_dir = tempfile::TempDir::new().expect("create failed cwd tempdir");
    let smelt_dir = target_dir.path().join(".smelt");
    std::fs::create_dir_all(&smelt_dir).unwrap();
    let init = smelt_dir.join("init.lua");
    std::fs::write(&init, "this is invalid target Lua @@@").unwrap();
    let mut app = TestApp::builder().build_with_test_environment_guard(&environment_guard);
    app.mark_project_trusted(target_dir.path()).unwrap();
    let original_cwd = app.workspace_probe().cwd().to_owned();
    let original_runtime_cwd = app.core_probe().env.cwd();
    let original_process_cwd = std::env::current_dir().unwrap();
    let original_generation = app.lua_probe().id;
    let target = std::fs::canonicalize(target_dir.path()).unwrap();
    let expected = target.to_string_lossy().into_owned();
    app.set_lua_string_global("__failed_cwd_target", expected.clone())
        .unwrap();

    assert!(app.run_lua("assert(smelt.session.switch_cwd(_G.__failed_cwd_target))"));
    assert!(app.drain_idle_work());
    app.wait_for_workspace();
    assert_eq!(app.workspace_probe().cwd(), original_cwd);
    assert_eq!(app.core_probe().env.cwd(), original_runtime_cwd);
    assert_eq!(app.lua_probe().id, original_generation);
    assert_eq!(std::env::current_dir().unwrap(), original_process_cwd);
    assert!(app
        .toast()
        .is_some_and(|notification| { notification.operation.as_deref() == Some("cwd_change") }));

    std::fs::write(
        &init,
        r#"smelt.cmd.register("recovered_cwd_project", function() end)"#,
    )
    .unwrap();
    app.mark_project_trusted(target_dir.path()).unwrap();
    assert!(app.run_lua("assert(smelt.session.switch_cwd(_G.__failed_cwd_target))"));
    assert!(app.drain_idle_work());
    app.wait_for_workspace();
    assert_eq!(app.workspace_probe().cwd(), expected);
    assert_eq!(app.core_probe().env.cwd(), target);
    assert_eq!(std::env::current_dir().unwrap(), target);
    assert_eq!(std::env::var_os("PWD").as_deref(), Some(target.as_os_str()));
    assert_eq!(app.lua_probe().id, original_generation.wrapping_add(1));
    assert!(!app.toast().is_some_and(|notification| {
        notification.summary.starts_with("cwd change:")
            || notification.summary.starts_with("session cwd unavailable:")
    }));
    assert!(app
        .lua_probe()
        .command_names_handle()
        .lock()
        .unwrap()
        .contains("recovered_cwd_project"));
}

#[test]
fn cwd_changed_reports_its_cause_and_roots() {
    fn wait_for_event(app: &mut TestApp) -> Vec<String> {
        app.wait_for_workspace();
        app.settle_lua();
        app.eval_lua(
            "(function()
               assert(#changes == 1)
               local e = changes[1]
               return { e.cause, e.cwd, e.root, e.previous_root }
             end)()",
        )
        .unwrap()
    }

    let environment_guard = test_environment_guard();
    let projects_dir = tempfile::TempDir::new().expect("create projects tempdir");
    let projects = std::fs::canonicalize(projects_dir.path()).unwrap();
    let [moved, resumed, renamed] = ["moved", "resumed", "renamed"].map(|name| projects.join(name));
    std::fs::create_dir(&moved).unwrap();
    std::fs::create_dir(&resumed).unwrap();
    let mut app = TestApp::builder()
        .with_init_source(
            r#"
            changes = {}
            smelt.events.on("cwd_changed", function(event) changes[#changes + 1] = event end)
            "#,
        )
        .build_with_test_environment_guard(&environment_guard);
    let start = app.core_probe().signals.get::<String>("cwd_root").unwrap();
    let path = |path: &std::path::Path| path.to_string_lossy().into_owned();

    app.set_lua_string_global("__target", path(&moved)).unwrap();
    assert!(app.run_lua("assert(smelt.session.switch_cwd(_G.__target))"));
    assert_eq!(
        wait_for_event(&mut app),
        ["move".into(), path(&moved), path(&moved), start]
    );

    let session = smelt_session::Session::new(app.core_probe().env.pid(), resumed.clone());
    app.load_session(session);
    assert_eq!(
        wait_for_event(&mut app),
        [
            "restore".into(),
            path(&resumed),
            path(&resumed),
            path(&moved)
        ]
    );

    std::fs::rename(&resumed, &renamed).unwrap();
    assert!(app.schedule_lua_reload());
    assert_eq!(
        wait_for_event(&mut app),
        [
            "rename".into(),
            path(&renamed),
            path(&renamed),
            path(&resumed)
        ]
    );
}

#[test]
fn loading_session_restores_persisted_cwd() {
    let environment_guard = test_environment_guard();
    let target_dir = tempfile::TempDir::new().expect("create resumed cwd tempdir");
    let mut app = TestApp::builder().build_with_test_environment_guard(&environment_guard);
    let target = std::fs::canonicalize(target_dir.path()).expect("canonical target cwd");
    let expected = target.to_string_lossy().into_owned();
    let _ = app.drain_engine_sends();

    let mut session = smelt_session::Session::new(app.core_probe().env.pid(), target.clone());
    session
        .history
        .push(protocol::HistoryItem::user(protocol::Content::text(
            "hello",
        )));

    app.load_session(session);
    assert!(app.drain_idle_work());
    app.wait_for_workspace();

    assert_eq!(app.workspace_probe().cwd(), expected);
    assert_eq!(
        app.session_snapshot().cwd.as_deref(),
        Some(expected.as_str())
    );
    assert_eq!(app.core_probe().env.cwd(), target);
    assert_eq!(std::env::current_dir().expect("process cwd"), target);
    assert_eq!(std::env::var_os("PWD").as_deref(), Some(target.as_os_str()));
    assert_eq!(
        app.core_probe().signals.get::<String>("cwd").as_deref(),
        Some(expected.as_str())
    );
    assert!(!app.conversation_probe().has_live_session());
    assert!(app.drain_engine_sends().into_iter().any(|cmd| matches!(
        cmd,
        protocol::UiCommand::UpdateAgentProjectContext(context)
            if context.cwd.to_string_lossy() == expected
    )));

    let display_target_dir = tempfile::TempDir::new().expect("create display-only cwd tempdir");
    let display_target =
        std::fs::canonicalize(display_target_dir.path()).expect("canonical display-only cwd");
    let display_expected = display_target.to_string_lossy().into_owned();
    let display_session =
        smelt_session::Session::new(app.core_probe().env.pid(), display_target.clone());
    let display_session_id = display_session.id.clone();
    let transcript = smelt_transcript::content::transcript::Transcript::new();

    app.load_store_backed_session(
        crate::app::session_document::StoreBackedSessionDocument::new(
            display_session,
            crate::app::transcript::LoadedTranscript::full(transcript),
            crate::app::history::live_session_for_test(display_session_id.clone(), 0),
            smelt_store::StoreHead::default(),
        ),
    );
    assert!(app.drain_idle_work());
    app.wait_for_workspace();

    assert_eq!(app.workspace_probe().cwd(), display_expected);
    assert_eq!(
        app.session_snapshot().cwd.as_deref(),
        Some(display_expected.as_str())
    );
    assert_eq!(app.core_probe().env.cwd(), display_target);
    assert_eq!(std::env::current_dir().unwrap(), display_target);
    assert_eq!(
        std::env::var_os("PWD").as_deref(),
        Some(display_target.as_os_str())
    );
    assert_eq!(
        app.conversation_probe()
            .live_session()
            .map(|live| live.id()),
        Some(display_session_id.as_str())
    );
    assert!(app.drain_engine_sends().into_iter().any(|cmd| matches!(
        cmd,
        protocol::UiCommand::UpdateAgentProjectContext(context)
            if context.cwd.to_string_lossy() == display_expected
    )));

    let missing_dir = tempfile::TempDir::new().expect("create missing cwd tempdir");
    let missing_path = missing_dir.path().join("gone");
    std::fs::create_dir(&missing_path).expect("create missing cwd before deletion");
    let missing_path = std::fs::canonicalize(&missing_path).expect("canonical missing cwd");
    drop(missing_dir);
    let fallback = app.workspace_probe().cwd().to_owned();
    let fallback_path = app.core_probe().env.cwd();
    let missing_cwd = missing_path.to_string_lossy().into_owned();
    let missing_session =
        smelt_session::Session::new(app.core_probe().env.pid(), missing_path.clone());

    app.load_session(missing_session);

    assert_eq!(app.workspace_probe().cwd(), fallback);
    assert_eq!(
        app.session_snapshot().cwd.as_deref(),
        Some(missing_cwd.as_str()),
        "runtime fallback must not rewrite canonical session metadata"
    );
    assert_eq!(app.core_probe().env.cwd(), fallback_path);
    assert_eq!(std::env::current_dir().unwrap(), fallback_path);
    assert_eq!(
        std::env::var_os("PWD").as_deref(),
        Some(fallback_path.as_os_str())
    );
    assert!(app.toast().is_some_and(|notification| {
        notification
            .summary
            .contains("working directory unavailable")
            && notification.summary.contains(&missing_cwd)
            && notification.kind == smelt_core::messages::MessageKind::Error
            && notification.operation.as_deref() == Some("cwd_change")
    }));

    app.type_text("stay out of the fallback");
    app.press(KeyCode::Enter);
    assert!(!app.agent_running());
    assert_eq!(app.state().prompt_text, "stay out of the fallback");

    app.set_lua_string_global("__fallback_cwd", fallback)
        .unwrap();
    assert!(app.run_lua("assert(smelt.session.switch_cwd(_G.__fallback_cwd))"));
    assert!(app.drain_idle_work());
    app.wait_for_workspace();
    assert!(app.toast().is_none());
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.agent_running());
}

#[test]
fn a_replaced_cwd_change_reports_no_error() {
    let environment_guard = test_environment_guard();
    let first = tempfile::TempDir::new().expect("create first cwd tempdir");
    let second = tempfile::TempDir::new().expect("create second cwd tempdir");
    let target = std::fs::canonicalize(second.path()).expect("canonical target cwd");
    let mut app = TestApp::builder().build_with_test_environment_guard(&environment_guard);

    app.tui.change_cwd(first.path().to_path_buf()).unwrap();
    app.tui.change_cwd(second.path().to_path_buf()).unwrap();
    assert!(app.toast().is_none());

    assert!(app.drain_idle_work());
    app.wait_for_workspace();
    assert_eq!(app.core_probe().env.cwd(), target);
    assert!(app.toast().is_none());
}

#[cfg(unix)]
#[test]
fn deleted_cwd_holds_turns_until_a_switch_succeeds() {
    use std::os::unix::fs::MetadataExt;

    let environment_guard = test_environment_guard();
    let repo = worktree_repo();
    let base = std::fs::canonicalize(repo.path()).unwrap();
    let worktree = base.join(".worktrees/gone");
    git(
        &base,
        &["worktree", "add", worktree.to_str().unwrap(), "-b", "gone"],
    );
    let broken = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(broken.path().join(".smelt")).unwrap();
    std::fs::write(broken.path().join(".smelt/init.lua"), "invalid Lua @@@").unwrap();

    let mut app = TestApp::builder().build_with_test_environment_guard(&environment_guard);
    app.mark_project_trusted(broken.path()).unwrap();
    let switch_to = |app: &mut TestApp, path: &std::path::Path| {
        app.set_lua_string_global("__target", path.to_string_lossy().into_owned())
            .unwrap();
        assert!(app.run_lua("assert(smelt.session.switch_cwd(_G.__target))"));
        assert!(app.drain_idle_work());
        app.wait_for_workspace();
    };
    switch_to(&mut app, &worktree);
    assert_eq!(std::env::current_dir().unwrap(), worktree);
    let deleted = std::fs::metadata(".").unwrap().ino();
    std::fs::remove_dir_all(&worktree).unwrap();

    app.type_text("keep this");
    app.press(KeyCode::Enter);
    assert!(!app.agent_running());
    assert_eq!(app.state().prompt_text, "keep this");
    let error = app
        .toast()
        .expect("unavailable cwd is reported")
        .summary
        .clone();
    assert!(error.contains(worktree.to_str().unwrap()), "{error}");
    assert!(
        error.ends_with(&format!("switch with /cwd {}", base.display())),
        "{error}"
    );

    switch_to(&mut app, broken.path());
    assert_eq!(app.core_probe().env.cwd(), worktree);
    assert_eq!(std::fs::metadata(".").unwrap().ino(), deleted);

    switch_to(&mut app, &base);
    assert_eq!(app.core_probe().env.cwd(), base);
    assert_eq!(std::env::current_dir().unwrap(), base);
    assert!(app.toast().is_none());
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.agent_running());
}
