use super::*;

/// Lua helpers: the files `/files` and `/search` list, sorted.
const LISTED: &str = r#"
  function files(opts)
    local out = {}
    opts = opts or {}
    opts.include_dirs = opts.include_dirs or false
    for _, item in ipairs(smelt.files.search("", opts).items) do out[#out + 1] = item.path end
    table.sort(out)
    return table.concat(out, " ")
  end
  function expect(want, opts)
    local got = files(opts)
    assert(got == want, got)
  end
"#;

fn project(paths: &[&str]) -> (tempfile::TempDir, TestApp) {
    let dir = tempfile::tempdir().unwrap();
    for path in paths {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "needle\n").unwrap();
    }
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    app.set_terminal_size(120, 30);
    app.run_lua_result(LISTED).unwrap();
    (dir, app)
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let run = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .status();
    assert!(run.unwrap().success());
}

#[test]
fn file_rules_apply_to_searches_as_soon_as_they_change() {
    let (_dir, mut app) = project(&[
        "a.rs",
        "a.snap",
        "target/a.o",
        "docs/site/a.html",
        "node_modules/pkg/a.js",
    ]);
    app.run_lua_result(
        r#"
        expect("a.rs a.snap docs/site/a.html")
        local rules = smelt.files.rules({
          ["*.snap"] = "skip",
          ["docs/site"] = "skip",
          ["target"] = false,
          ["node_modules/pkg"] = "show",
        })
        expect("a.rs node_modules/pkg/a.js target/a.o")
        assert(rules["*.snap"] == "skip" and rules["target/"] == nil)
        assert(smelt.files.rules()["docs/site"] == "skip")

        smelt.files.rules({ ["*.snap"] = false })
        expect("a.rs a.snap node_modules/pkg/a.js target/a.o")

        for _, bad in ipairs({ { ["a["] = "skip" }, { ["../x"] = "skip" }, { x = "hide" }, { x = true } }) do
          assert(not pcall(smelt.files.rules, bad))
        end
        assert(not pcall(smelt.files.rules, { x = "show" }, { agent = true }))
        "#,
    )
    .unwrap();
}

#[test]
fn recent_picks_stay_first_when_rules_change() {
    let (_dir, mut app) = project(&["a.rs", "b.rs", "c.snap"]);
    app.run_lua_result(
        r#"
        local function first() return smelt.files.search("", { include_dirs = false }).items[1].path end
        assert(first() == "a.rs")
        assert(smelt.files.accept({ path = "b.rs" }))
        assert(first() == "b.rs")
        smelt.files.rules({ ["*.snap"] = "skip" })
        assert(first() == "b.rs", first())
        "#,
    )
    .unwrap();
}

#[test]
fn file_rules_show_what_git_ignores_but_not_in_git_searches() {
    let (dir, mut app) = project(&["a.rs", "a.snap", "src/.env", "out/docs/a.md", "out/a.o"]);
    std::fs::write(dir.path().join(".gitignore"), ".env\nout/\n").unwrap();
    git(dir.path(), &["init", "-q"]);
    git(dir.path(), &["add", "a.rs", "a.snap"]);
    app.run_lua_result(
        r#"
        expect(".gitignore a.rs a.snap")
        smelt.files.rules({ [".env"] = "show", ["out/docs"] = "show", ["*.snap"] = "skip" })
        expect(".gitignore a.rs out/docs/a.md src/.env")
        smelt.files.filter(function() return false end)
        expect("")
        expect("a.rs a.snap", { source = "git" })
        "#,
    )
    .unwrap();
}

#[test]
fn file_filters_judge_each_path_once_until_they_change() {
    let (_dir, mut app) = project(&["a.rs", "b.rs", "old/a.rs", "old/deep/b.rs", "old.rs"]);
    app.run_lua_result(
        r#"
        seen = {}
        local old = smelt.files.filter(function(file)
          assert(file.root == smelt.os.cwd(), file.root)
          seen[#seen + 1] = file.kind .. ":" .. file.path
          if file.path == "old" then return false end
        end)
        expect("a.rs b.rs old.rs")
        assert(table.concat(seen, " ") == "file:a.rs file:b.rs dir:old file:old.rs", table.concat(seen, " "))
        expect("a.rs b.rs old.rs")
        assert(#seen == 4)

        local b = smelt.files.filter(function(file) return not file.path:find("b%.rs$") end)
        expect("a.rs old.rs")
        old:remove()
        expect("a.rs old.rs old/a.rs")
        b:remove()
        expect("a.rs b.rs old.rs old/a.rs old/deep/b.rs")
        "#,
    )
    .unwrap();
}

#[test]
fn a_failing_file_filter_hides_nothing_and_reports_once() {
    let (_dir, mut app) = project(&["a.rs", "b.rs"]);
    app.run_lua_result(
        r#"
        smelt.files.filter(function(file)
          smelt.files.search("", {})
          error("broken filter")
        end)
        expect("a.rs b.rs")
        local reports = 0
        for _, message in ipairs(smelt.messages.list()) do
          if message.full:find("broken filter", 1, true) then reports = reports + 1 end
        end
        assert(reports == 1, reports)
        "#,
    )
    .unwrap();
}

#[test]
fn file_finder_and_content_search_list_what_rules_and_filters_leave() {
    let (_dir, mut app) = project(&["keep.rs", "skipped.snap", "hidden.rs"]);
    app.run_lua_result(
        r#"
        smelt.files.rules({ ["*.snap"] = "skip" })
        smelt.files.filter(function(file) return file.path ~= "hidden.rs" end)
        "#,
    )
    .unwrap();
    for command in [
        "smelt.cmd.run('files')",
        "smelt.cmd.run('search', {'needle'})",
    ] {
        app.run_lua_result(command).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let frame = loop {
            app.feed_one(SourceEvent::LuaWakeup);
            app.advance_animation(100);
            let frame = app.render_to_frame().text();
            if frame.contains("keep.rs") && frame.contains("needle") {
                break frame;
            }
            assert!(std::time::Instant::now() < deadline, "{frame}");
        };
        assert!(!frame.contains("skipped.snap"), "{frame}");
        assert!(!frame.contains("hidden.rs"), "{frame}");
        app.press(KeyCode::Esc);
    }
}

#[test]
fn agent_searches_follow_their_own_rules() {
    let (_dir, mut app) = project(&["a.rs", "a.snap", "target/a.o", ".git/a"]);
    app.run_lua_result(
        r#"
        require("smelt.plugins.glob")
        smelt.files.rules({ ["*.rs"] = "skip" })
        smelt.files.rules({ ["*.snap"] = "skip" }, { agent = true })
        "#,
    )
    .unwrap();
    app.start_turn(42);
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::ToolDispatch {
        invocation_id: protocol::InvocationId::new(96),
        request_id: 96,
        call_id: "glob".into(),
        tool_name: "glob".into(),
        args: std::collections::HashMap::from([("pattern".into(), "**/a*".into())]),
    }));
    app.wait_for_tool_result("glob");
    let listed = app.actions().iter().find_map(|action| match action {
        Action::EngineSend(command) => match command.as_ref() {
            protocol::UiCommand::ToolResult {
                outcome: protocol::ToolOutcome { content, .. },
                ..
            } => Some(content.clone()),
            _ => None,
        },
        _ => None,
    });
    let listed = listed.unwrap();
    let mut paths: Vec<_> = listed.lines().collect();
    paths.sort();
    assert_eq!(paths, ["a.rs", "target/a.o"]);
}
