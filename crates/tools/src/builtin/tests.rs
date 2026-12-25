use crate::{Args, Context, Toolset};
use protocol::ToolOutcome;
use serde_json::{json, Value};
use smelt_kernel::{ToolCall, Tools};
use tempfile::TempDir;

fn args(value: Value) -> Args {
    serde_json::from_value(value).unwrap()
}

fn tool_call(name: &str, value: Value) -> ToolCall {
    ToolCall {
        invocation_id: protocol::InvocationId::new(1),
        call_id: "call".into(),
        name: name.into(),
        args: args(value),
        called_at_ms: 0,
        context: Default::default(),
        output: smelt_kernel::OutputSink::discard(),
    }
}

async fn call(tools: &Toolset, name: &str, value: Value) -> ToolOutcome {
    execute(tools, &tool_call(name, value)).await
}

async fn execute(tools: &Toolset, call: &ToolCall) -> ToolOutcome {
    tools.call(call).await.into_outcome()
}

fn toolset(dir: &TempDir) -> Toolset {
    Toolset::builtin(dir.path())
}

#[tokio::test]
async fn glob_lists_matches_relative_to_the_working_directory() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/a.rs"), "").unwrap();
    std::fs::write(dir.path().join("b.txt"), "").unwrap();
    let tools = toolset(&dir).with(super::Glob);

    let found = call(&tools, "glob", json!({ "pattern": "**/*.rs" })).await;
    assert_eq!(found.content, "src/a.rs");
    assert_eq!(found.metadata.unwrap()["display_count"]["value"], 1);

    let none = call(&tools, "glob", json!({ "pattern": "*.md" })).await;
    assert_eq!(none.content, "no matches found");
}

#[tokio::test]
async fn read_file_returns_raw_text_and_skips_an_unchanged_reread() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
    let tools = toolset(&dir);

    let first = call(&tools, "read_file", json!({ "file_path": "a.txt" })).await;
    assert_eq!(first.content, "one\ntwo\n");
    assert_eq!(first.display_content[0].name, "numbered");
    assert_eq!(*first.display_content[0].content, "   1\tone\n   2\ttwo");

    let again = call(&tools, "read_file", json!({ "file_path": "a.txt" })).await;
    assert!(again.content.starts_with("file unchanged since last read"));

    let window = call(
        &tools,
        "read_file",
        json!({ "file_path": "a.txt", "offset": 2, "limit": 1 }),
    )
    .await;
    assert_eq!(window.content, "[lines 2-2 of 2]\ntwo\n");
}

#[tokio::test]
async fn batch_edits_match_original_content_and_commit_together() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("a.txt");
    std::fs::write(&path, "α one two\r\n").unwrap();
    let tools = toolset(&dir);
    let read = call(&tools, "read_file", json!({"file_path":"a.txt"})).await;
    assert_eq!(read.content, "α one two\r\n");
    for second in ["missing", "one two", "o"] {
        let result = call(&tools, "edit_file", json!({"file_path":"a.txt", "edits":[
            {"old_string":"one", "new_string":"two"}, {"old_string":second, "new_string":"three"}
        ]})).await;
        assert!(result.is_error);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), read.content);
    }
    let result = call(
        &tools,
        "edit_file",
        json!({"file_path":"a.txt", "edits":[
            {"old_string":"two", "new_string":"three"}, {"old_string":"one", "new_string":"two"}
        ]}),
    )
    .await;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "α two three\r\n");
}

#[tokio::test]
async fn read_file_attaches_images_and_refuses_binary_files() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.png"), b"\x89PNG\r\n\x1a\nrest").unwrap();
    std::fs::write(dir.path().join("a.bin"), b"\x00\xff\x00").unwrap();
    let tools = toolset(&dir);

    let image = call(&tools, "read_file", json!({ "file_path": "a.png" })).await;
    assert!(!image.is_error);
    assert_eq!(image.attachments.len(), 1);
    assert_eq!(image.attachments[0].mime(), "image/png");

    let binary = call(&tools, "read_file", json!({ "file_path": "a.bin" })).await;
    assert!(binary.is_error);
    assert_eq!(binary.content, "cannot read binary file as text: a.bin");
}

#[tokio::test]
async fn write_file_replaces_only_a_file_the_model_has_read() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "old").unwrap();
    let tools = toolset(&dir);
    let write = json!({ "file_path": "a.txt", "content": "new" });

    let refused = call(&tools, "write_file", write.clone()).await;
    assert!(refused.is_error);

    call(&tools, "read_file", json!({ "file_path": "a.txt" })).await;
    let written = call(&tools, "write_file", write).await;
    assert_eq!(written.content, "wrote 3 bytes to a.txt");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "new"
    );

    let created = call(
        &tools,
        "write_file",
        json!({ "file_path": "new/b.txt", "content": "b" }),
    )
    .await;
    assert!(!created.is_error, "{}", created.content);
}

#[tokio::test]
async fn edit_file_refuses_a_file_changed_after_preparation() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("a.txt");
    std::fs::write(&path, "hello world").unwrap();
    let tools = toolset(&dir);
    let edit = args(json!({ "file_path": "a.txt", "old_string": "world", "new_string": "there" }));
    call(&tools, "read_file", json!({ "file_path": "a.txt" })).await;
    let tool = tools.get("edit_file").unwrap();

    let cx = Context::new(tools.env().clone());
    let prepared = tool.prepare(&edit, &cx).await.unwrap();
    assert_eq!(prepared["new_content"], "hello there");

    let stale = Context {
        prepared: Some(json!({ "revision": prepared["revision"].as_u64().unwrap() + 1 })),
        ..cx.clone()
    };
    assert!(tool.call(&edit, &stale).await.is_error);

    let cx = Context {
        prepared: Some(prepared),
        ..cx
    };
    let edited = tool.call(&edit, &cx).await;
    assert_eq!(edited.content, "edited a.txt");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello there");
}

#[tokio::test]
async fn grep_lists_matching_files_and_pages_content() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "needle one\nhay\nneedle two\n").unwrap();
    std::fs::write(dir.path().join("b.txt"), "hay\n").unwrap();
    let tools = toolset(&dir).with(super::Grep);

    let files = call(&tools, "grep", json!({ "pattern": "needle" })).await;
    assert_eq!(files.content, "a.txt", "{files:?}");
    assert_eq!(files.metadata.unwrap()["display_count"]["value"], 1);

    let lines = call(
        &tools,
        "grep",
        json!({ "pattern": "needle", "output_mode": "content", "offset": 1 }),
    )
    .await;
    assert!(lines.content.ends_with(":3:needle two"), "{lines:?}");
    assert!(!lines.content.contains("needle one"), "{lines:?}");
    assert_eq!(lines.metadata.unwrap()["display_count"]["value"], 2);

    let none = call(&tools, "grep", json!({ "pattern": "absent" })).await;
    assert_eq!(none.content, "no matches found");
    assert!(!none.is_error);
}

#[tokio::test]
async fn bash_runs_in_the_foreground_or_the_background() {
    let dir = TempDir::new().unwrap();
    let tools = toolset(&dir);

    let foreground = call(&tools, "bash", json!({ "command": "pwd" })).await;
    assert!(!foreground.is_error, "{foreground:?}");
    assert!(
        foreground.content.contains(&*dir.path().to_string_lossy()),
        "{foreground:?}"
    );

    let failed = call(&tools, "bash", json!({ "command": "echo oops; exit 3" })).await;
    assert!(failed.is_error);
    assert_eq!(failed.content, "oops\n\nprocess exited with code 3");

    let started = call(
        &tools,
        "bash",
        json!({ "command": "echo later", "run_mode": "background_no_followup" }),
    )
    .await;
    let metadata = started.metadata.unwrap();
    assert_eq!(metadata["background"], true);
    let path = metadata["output_path"].as_str().unwrap();
    assert!(started.content.contains(path));
    let mut output = String::new();
    for _ in 0..200 {
        output = call(&tools, "read_file", json!({ "file_path": path }))
            .await
            .content;
        if output.contains("process exited") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        output.contains("later") && output.contains("process exited with code 0"),
        "{output}"
    );

    let invalid = call(
        &tools,
        "bash",
        json!({ "command": "true", "run_mode": "detached" }),
    )
    .await;
    assert!(invalid.is_error && invalid.content.contains("run_mode"));

    let backgrounded = call(&tools, "bash", json!({ "command": "sleep 5 &" })).await;
    assert!(backgrounded.is_error && backgrounded.content.contains("run_mode"));
}

#[tokio::test]
async fn large_shell_failure_keeps_the_middle_in_a_readable_log() {
    let dir = TempDir::new().unwrap();
    let tools = toolset(&dir);
    let result = call(&tools, "bash", json!({
        "command": "echo start; i=0; while [ $i -lt 1000 ]; do echo line-$i-界; i=$((i+1)); done; exit 7"
    })).await;
    assert!(result.is_error);
    assert!(result.content.len() <= 8192);
    assert!(result.content.starts_with("start"));
    assert!(result.content.ends_with("process exited with code 7"));
    assert!(!result.content.contains("line-500-"));
    let path = result.metadata.unwrap()["output_path"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(result.content.contains(&path));
    let read = call(&tools, "read_file", json!({"file_path": path})).await;
    assert!(read.content.contains("line-500-界"));
    assert_eq!(read.content, *result.display_content[0].content);
    drop(tools);
    assert!(!std::path::Path::new(&path).exists());
}

#[tokio::test]
async fn stopped_job_preview_points_to_a_log_that_survives_job_removal() {
    let dir = TempDir::new().unwrap();
    let tools = toolset(&dir);
    let started = call(&tools, "bash", json!({
        "command": "i=0; while [ $i -lt 1000 ]; do echo output-line-$i; i=$((i+1)); done; sleep 30",
        "run_mode": "background_no_followup"
    })).await;
    let meta = started.metadata.unwrap();
    let id = meta["background_id"].as_str().unwrap();
    tokio::time::timeout(smelt_test_support::wait::WATCHDOG, async {
        while !tools
            .env()
            .jobs
            .snapshot_output(id)
            .unwrap()
            .text
            .contains("output-line-999")
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let stopped = call(&tools, "stop_process", json!({"id": id})).await;
    assert!(stopped.content.starts_with("process stopped"));
    assert!(stopped.content.len() <= 8192);
    let path = &stopped.metadata.unwrap()["output_path"];
    assert_eq!(path, &meta["output_path"]);
    let read = call(&tools, "read_file", json!({"file_path":path})).await;
    assert!(read.content.contains("output-line-500"));
}

#[tokio::test]
async fn bash_streams_its_output_to_the_call() {
    let dir = TempDir::new().unwrap();
    let tools = toolset(&dir);
    let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = std::sync::Arc::clone(&lines);
    let call = ToolCall {
        output: smelt_kernel::OutputSink::new(move |line| sink.lock().unwrap().push(line)),
        ..tool_call("bash", json!({ "command": "echo one; echo two" }))
    };

    let outcome = execute(&tools, &call).await;

    assert!(!outcome.is_error, "{outcome:?}");
    assert_eq!(*lines.lock().unwrap(), ["one", "two"]);
}

#[tokio::test]
async fn bash_stops_when_its_call_is_cancelled() {
    let dir = TempDir::new().unwrap();
    let tools = toolset(&dir);
    let call = tool_call("bash", json!({ "command": "sleep 30" }));
    let cancel = call.context.cancel.clone();

    let (outcome, ()) = tokio::join!(execute(&tools, &call), async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        cancel.cancel();
    });

    assert_eq!(outcome.content, "cancelled");
}

#[tokio::test]
async fn foreground_bash_offers_no_background_and_stops_at_its_timeout() {
    let dir = TempDir::new().unwrap();
    let tools = Toolset::new(crate::Env::new(dir.path())).with(super::Bash { background: false });
    let parameters = &tools.definitions()[0].function.parameters["properties"];
    assert!(parameters.get("run_mode").is_none(), "{parameters}");
    assert!(
        parameters.get("background_on_timeout").is_none(),
        "{parameters}"
    );

    let timed_out = call(
        &tools,
        "bash",
        json!({ "command": "sleep 5", "timeout_ms": 50, "run_mode": "background" }),
    )
    .await;

    assert!(timed_out.content.starts_with("timed out"), "{timed_out:?}");
    let metadata = timed_out.metadata.unwrap();
    assert_eq!(metadata["termination"], "stopped", "{metadata}");
    assert!(metadata.get("background").is_none(), "{metadata}");
}

#[tokio::test]
async fn a_described_tool_keeps_its_behavior_under_a_new_description() {
    use crate::Tool;
    let dir = TempDir::new().unwrap();
    let tools =
        Toolset::new(crate::Env::new(dir.path())).with(super::Bash::default().describe("Run it."));

    let definition = &tools.definitions()[0].function;
    assert_eq!(definition.name, "bash");
    assert_eq!(definition.description, "Run it.");
    assert!(definition.parameters["properties"]
        .get("run_mode")
        .is_some());
    let echoed = call(&tools, "bash", json!({ "command": "echo hi" })).await;
    assert_eq!(echoed.content.trim(), "hi");
}

#[tokio::test]
async fn file_tools_work_on_the_workspace_they_are_given() {
    let workspace = std::sync::Arc::new(
        crate::workspace::MemoryWorkspace::default()
            .with_file("/remote/src/a.rs", "fn a() {}\n")
            .with_file("/remote/notes.txt", "keep\n"),
    );
    let tools = Toolset::builtin_in(crate::Env::in_workspace("/remote", workspace.clone()))
        .with(super::Glob);

    let found = call(&tools, "glob", json!({ "pattern": "**/*.rs" })).await;
    assert_eq!(found.content, "src/a.rs");

    let read = call(&tools, "read_file", json!({ "file_path": "src/a.rs" })).await;
    assert_eq!(read.content, "fn a() {}\n");

    let edited = call(
        &tools,
        "edit_file",
        json!({ "file_path": "src/a.rs", "old_string": "a()", "new_string": "b()" }),
    )
    .await;
    assert!(!edited.is_error, "{}", edited.content);

    let written = call(
        &tools,
        "write_file",
        json!({ "file_path": "new.txt", "content": "made\n" }),
    )
    .await;
    assert!(!written.is_error, "{}", written.content);

    let unread = call(
        &tools,
        "write_file",
        json!({ "file_path": "notes.txt", "content": "lost\n" }),
    )
    .await;
    assert!(unread.is_error);

    let path = std::path::Path::new;
    assert_eq!(
        workspace.text(path("/remote/src/a.rs")).unwrap(),
        "fn b() {}\n"
    );
    assert_eq!(workspace.text(path("/remote/new.txt")).unwrap(), "made\n");
    assert_eq!(workspace.text(path("/remote/notes.txt")).unwrap(), "keep\n");
    assert!(!path("/remote").exists());
}

#[tokio::test]
async fn searches_leave_out_what_the_file_rules_skip() {
    use crate::file_rules::{FileRule, FileRules};
    let dir = tempfile::tempdir().unwrap();
    for path in [
        "src/a.rs",
        "src/a.snap",
        "docs/site/a.rs",
        "src/docs/site/a.rs",
        ".git/a.rs",
    ] {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "needle\n").unwrap();
    }
    // Path rules hold where the project is reached through a symlink.
    let links = tempfile::tempdir().unwrap();
    let mut cwd = dir.path().to_path_buf();
    if cfg!(unix) {
        cwd = links.path().join("project");
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path(), &cwd).unwrap();
    }
    let mut env = crate::Env::new(cwd);
    env.file_rules = std::sync::Arc::new(
        FileRules::version_control()
            .with(["*.snap", "docs/site/"].map(|p| (p.to_string(), Some(FileRule::Skip))))
            .unwrap(),
    );
    let tools = Toolset::new(env).with(super::Glob).with(super::Grep);
    let listed = async |tool: &str, args: serde_json::Value| {
        let outcome = call(&tools, tool, args).await;
        let mut paths: Vec<String> = outcome.content.lines().map(str::to_string).collect();
        paths.sort();
        paths
    };

    let visible = ["src/a.rs", "src/docs/site/a.rs"];
    assert_eq!(
        listed("glob", json!({ "pattern": "**/a.*" })).await,
        visible
    );
    assert_eq!(
        listed("glob", json!({ "pattern": ".git/*" })).await,
        [".git/a.rs"]
    );
    if std::process::Command::new("rg")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let all = json!({ "pattern": "needle", "include_ignored": true });
    assert_eq!(listed("grep", all).await, visible);
    let named = json!({ "pattern": "needle", "path": "docs/site" });
    assert_eq!(listed("grep", named).await, ["docs/site/a.rs"]);
}
