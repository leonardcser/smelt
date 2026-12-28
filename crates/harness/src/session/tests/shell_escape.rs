//! Shell commands that users run in a session.

use super::super::commands::{Exec, ExecEvent};
use super::super::Session;
use super::headless;
use smelt_transcript::transcript_model::Block;

async fn next(session: &mut Session) -> ExecEvent {
    smelt_test_support::wait::finish("the shell escape", Exec::next(&mut session.exec))
        .await
        .expect("the shell escape reports its end")
}

/// The lines that `script` prints while it runs, and its final output.
async fn run(session: &mut Session, script: &str) -> (Vec<String>, String) {
    session.start_shell_escape(script);
    let mut lines = Vec::new();
    loop {
        match next(session).await {
            ExecEvent::Output(line) => lines.push(line),
            ExecEvent::Done(output) => return (lines, output),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_escape_runs_in_the_directory_of_the_session() {
    let mut fixture = headless("");
    let cwd = std::fs::canonicalize(fixture.root.path().join("cwd")).unwrap();
    let cwd = cwd.to_str().unwrap().to_owned();
    let ran = run(&mut fixture.session, "pwd -P").await;
    assert_eq!(ran, (vec![cwd.clone()], cwd));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_escape_preserves_unicode_and_replaces_invalid_utf8() {
    let mut fixture = headless("");
    let script = "printf 'besta\\314\\210tigt\\n\\377x\\n'";
    let (lines, output) = run(&mut fixture.session, script).await;
    assert_eq!(lines, ["besta\u{308}tigt", "\u{fffd}x"]);
    assert_eq!(output, "besta\u{308}tigt\n\u{fffd}x");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finished_shell_escape_replaces_its_live_preview_with_the_final_output() {
    let mut fixture = headless("");
    let session = &mut fixture.session;
    session.start_shell_escape(
        "i=1; while [ $i -le 300 ]; do printf 'line-%03d\\n' $i; i=$((i + 1)); done",
    );
    while session.exec.is_some() {
        let event = next(session).await;
        session.handle_exec_event(event);
    }

    let history = session.conversation.records().history();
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
    let mut fixture = headless("");
    let session = &mut fixture.session;
    session.start_shell_escape("echo $$; sleep 30 & wait");
    let ExecEvent::Output(pid) = next(session).await else {
        panic!("shell escape ended before printing its pid");
    };
    let pid: i32 = pid.trim().parse().unwrap();
    session.exec.as_ref().unwrap().cancel();
    while !matches!(next(session).await, ExecEvent::Done(_)) {}
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}
