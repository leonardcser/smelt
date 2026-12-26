use super::*;
use smelt_harness::session::commands::ExecEvent;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_escape_uses_cwd_captured_at_submission() {
    let environment_guard = test_environment_guard();
    let shell_cwd = tempfile::TempDir::new().expect("shell cwd");
    let later_cwd = tempfile::TempDir::new().expect("later cwd");
    let shell_cwd = std::fs::canonicalize(shell_cwd.path()).expect("canonical shell cwd");
    let later_cwd = std::fs::canonicalize(later_cwd.path()).expect("canonical later cwd");

    let mut app = TestApp::builder()
        .with_cwd(&shell_cwd)
        .build_with_test_environment_guard(&environment_guard);
    app.session.start_shell_escape("pwd");
    environment_guard
        .set_current_dir(&later_cwd)
        .expect("move process cwd after submission");

    let mut output = Vec::new();
    while let Some(event) = app.session.next_exec_event().await {
        match event {
            ExecEvent::Output(line) => output.push(line),
            ExecEvent::Done(final_output) => {
                assert_eq!(final_output, shell_cwd.to_string_lossy());
                break;
            }
        }
    }
    assert_eq!(output, vec![shell_cwd.to_string_lossy().into_owned()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_escape_preserves_unicode_and_replaces_invalid_utf8() {
    let mut app = TestApp::builder().build();
    app.session
        .start_shell_escape("printf 'besta\\314\\210tigt\\n\\377x\\n'");

    let mut output = Vec::new();
    while let Some(event) = app.session.next_exec_event().await {
        match event {
            ExecEvent::Output(line) => output.push(line),
            ExecEvent::Done(final_output) => {
                assert_eq!(final_output, "besta\u{308}tigt\n\u{fffd}x");
                break;
            }
        }
    }
    assert_eq!(output, vec!["besta\u{308}tigt", "\u{fffd}x"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finished_shell_escape_replaces_its_live_preview_with_the_final_output() {
    let mut test_app = TestApp::builder().build();
    let app = &mut test_app.session;
    app.start_shell_escape(
        "i=1; while [ $i -le 300 ]; do printf 'line-%03d\\n' $i; i=$((i + 1)); done",
    );
    while app.exec_is_running() {
        let event = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, app.next_exec_event())
            .await
            .expect("shell escape completes")
            .expect("terminal event");
        app.take_exec_event(event);
    }

    test_app.sync();
    let history = test_app.tui.transcript.history();
    let block = history
        .last_transcript_block_id()
        .and_then(|id| history.block(id))
        .expect("completed exec block");
    let Block::Exec { output, .. } = block else {
        panic!("last block is exec output");
    };
    let output = output.snapshot();
    assert!(output.contains("line-001"));
    assert!(output.contains("line-300"));
    assert!(!output.contains("live process output truncated"));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_a_shell_escape_kills_and_reaps_its_process_group() {
    use smelt_harness::session::Session;
    let mut app = TestApp::builder().build();
    app.session.start_shell_escape("echo $$; sleep 30 & wait");
    async fn next(app: &mut Session) -> ExecEvent {
        tokio::time::timeout(smelt_test_support::wait::WATCHDOG, app.next_exec_event())
            .await
            .expect("shell escape reports in time")
            .expect("shell escape reports its end")
    }
    let ExecEvent::Output(pid) = next(&mut app.session).await else {
        panic!("shell escape ended before printing its pid");
    };
    let pid: i32 = pid.trim().parse().unwrap();
    app.session.cancel_exec();
    while !matches!(next(&mut app.session).await, ExecEvent::Done(_)) {}
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}
