use super::*;

/// A fake `herdr` binary that appends each call's arguments to `calls`, then
/// runs until the `open` file exists, so the test decides when reports finish.
fn fake_herdr(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let calls = dir.join("calls");
    let bin = dir.join("herdr");
    std::fs::write(
        &bin,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nwhile [ ! -e '{}' ]; do sleep 0.01; done\n",
            calls.display(),
            dir.join("open").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin, calls)
}

/// Each call with its `--seq` number replaced by `N`, plus the numbers.
fn calls_and_seqs(path: &std::path::Path) -> (Vec<String>, Vec<u64>) {
    let mut seqs = Vec::new();
    let calls = std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| {
            let mut words: Vec<&str> = line.split(' ').collect();
            if let Some(at) = words.iter().position(|word| *word == "--seq") {
                seqs.push(words[at + 1].parse().unwrap());
                words[at + 1] = "N";
            }
            words.join(" ")
        })
        .collect();
    (calls, seqs)
}

fn calls(path: &std::path::Path) -> Vec<String> {
    calls_and_seqs(path).0
}

async fn wait_for_calls(app: &mut TestApp, path: &std::path::Path, count: usize) -> Vec<String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        app.feed_one(SourceEvent::LuaWakeup);
        app.settle_frame();
        let calls = calls(path);
        if calls.len() >= count {
            return calls;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "herdr calls: {calls:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn load_session(app: &mut TestApp) -> String {
    let session =
        smelt_core::session::Session::new(app.core_probe().env.pid(), app.core_probe().env.cwd());
    let id = session.id.clone();
    app.load_store_backed_session(
        crate::app::session_document::StoreBackedSessionDocument::new(
            session,
            crate::app::transcript::LoadedTranscript::full(
                smelt_transcript::content::transcript::Transcript::new(),
            ),
            crate::app::history::live_session_for_test(id.clone(), 0),
            smelt_store::StoreHead::default(),
        ),
    );
    id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn herdr_plugin_reports_status_and_resume_then_releases_the_pane() {
    let dir = tempfile::tempdir().unwrap();
    let (bin, log) = fake_herdr(dir.path());
    let mut app = TestApp::builder().build();
    // Stand in for the program `resume_argv` resolves from `PATH`.
    assert!(app.run_lua(&format!(
        r#"
        local resume_argv = smelt.session.resume_argv
        smelt.session.resume_argv = function()
          local argv = resume_argv()
          if argv then argv[1] = program end
          return argv
        end
        program = "smelt"
        smelt.os.setenv("HERDR_ENV", "1")
        smelt.os.setenv("HERDR_BIN_PATH", "{}")
        smelt.os.setenv("HERDR_PANE_ID", "pane-7")
        package.loaded["smelt.plugins.herdr"] = nil
        require("smelt.plugins.herdr")
        "#,
        bin.display()
    )));
    app.fire_launch_ready();
    let identity = "pane-7 --source smelt --agent smelt --seq N";
    let idle = format!("pane report-agent {identity} --state idle");
    assert_eq!(
        wait_for_calls(&mut app, &log, 1).await,
        std::slice::from_ref(&idle)
    );

    // The switch cancels the report still in flight, and its signals fire
    // before that report unwinds, as on a `--resume` launch. The new
    // session's report still goes out.
    let id = load_session(&mut app);
    app.tick_signals();
    assert_eq!(
        wait_for_calls(&mut app, &log, 2).await[1],
        format!("{idle} --agent-session-id {id} -- smelt --resume {id}")
    );
    std::fs::write(dir.path().join("open"), "").unwrap();

    // herdr rejects a resume command that starts with a path.
    assert!(app.run_lua(r#"program = "/opt/smelt/bin/smelt""#));
    load_session(&mut app);
    assert_eq!(wait_for_calls(&mut app, &log, 3).await[2], idle);

    let (errors, _) = app.shutdown_lua();
    assert!(errors.is_empty(), "shutdown errors: {errors:?}");
    let (calls, seqs) = calls_and_seqs(&log);
    assert_eq!(calls[3..], [format!("pane release-agent {identity}")]);
    assert!(seqs.is_sorted() && seqs.len() == 4, "{seqs:?}");
}
