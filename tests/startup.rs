#![cfg(unix)]

#[path = "support/quit_scaling.rs"]
mod quit_scaling;

use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::num::NonZeroU16;
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Outlasts the moment in which a dialog the agent opened ignores keys.
const DIALOG_KEY_GUARD: Duration = Duration::from_millis(600);

/// A process, everything it runs, and the sessions next to it.
struct ChildProcessGroup {
    child: Child,
    id: i32,
    /// Where processes of a terminal of its own meet.
    runtime: Option<std::path::PathBuf>,
}

impl ChildProcessGroup {
    /// `child` leads a process group.
    fn new(child: Child) -> Self {
        Self {
            id: child.id() as i32,
            child,
            runtime: None,
        }
    }

    /// The processes whose session this one shows, or nobody any more.
    fn sessions(&self) -> Vec<libc::pid_t> {
        let status = self.runtime.as_ref().map(|dir| dir.join("smelt/status"));
        let entries = status.and_then(|dir| std::fs::read_dir(dir).ok());
        let records = entries.into_iter().flatten().flatten().filter_map(|entry| {
            let record = std::fs::read(entry.path()).ok()?;
            serde_json::from_slice::<serde_json::Value>(&record).ok()
        });
        records
            .filter(|record| {
                let windows = record["report"]["windows"].as_array();
                windows
                    .is_none_or(|windows| windows.is_empty() || windows.contains(&self.id.into()))
            })
            .filter_map(|record| record["pid"].as_i64()?.try_into().ok())
            .filter(|pid| *pid != self.id)
            .collect()
    }
}

impl Drop for ChildProcessGroup {
    fn drop(&mut self) {
        let sessions = self.sessions();
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            unsafe {
                libc::kill(-self.id, libc::SIGKILL);
            }
        }
        let _ = self.child.wait();
        for pid in sessions {
            // It leads a group of its own.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

const PTY_ROWS: NonZeroU16 = NonZeroU16::new(24).unwrap();
const PTY_COLS: NonZeroU16 = NonZeroU16::new(100).unwrap();

/// A terminal emulator sized to match the PTY from [`open_pty`].
fn pty_terminal() -> vt100::Parser {
    vt100::Parser::new(PTY_ROWS, PTY_COLS, 0)
}

fn open_pty() -> (File, File) {
    let mut master = -1;
    let mut slave = -1;
    let mut size = libc::winsize {
        ws_row: PTY_ROWS.get(),
        ws_col: PTY_COLS.get(),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let result = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut size,
        )
    };
    assert_eq!(result, 0, "openpty: {}", std::io::Error::last_os_error());

    let flags = unsafe { libc::fcntl(master, libc::F_GETFL) };
    assert_ne!(flags, -1, "fcntl(F_GETFL)");
    assert_ne!(
        unsafe { libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK) },
        -1,
        "fcntl(F_SETFL)"
    );
    // A terminal closes only once nobody else holds it.
    for fd in [master, slave] {
        assert_ne!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            -1,
            "fcntl(F_SETFD)"
        );
    }

    unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) }
}

fn spawn_in_pty(mut command: Command) -> (File, ChildProcessGroup) {
    let env = |name: &str| {
        let value = command.get_envs().find(|(key, _)| *key == name);
        value
            .and_then(|(_, value)| value)
            .map(std::path::PathBuf::from)
    };
    // Sessions of other tests and of the user stay out of sight.
    let runtime = env("XDG_RUNTIME_DIR").or_else(|| env("HOME"));
    let runtime = runtime.expect("a test has a home of its own");
    std::fs::create_dir_all(&runtime).unwrap();
    command.env("XDG_RUNTIME_DIR", &runtime);
    let (master, slave) = open_pty();
    let stdin = slave.try_clone().expect("clone PTY slave for stdin");
    let stdout = slave.try_clone().expect("clone PTY slave for stdout");
    command
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(slave));
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let child = command.spawn().expect("launch smelt in a PTY");
    let mut process = ChildProcessGroup::new(child);
    process.runtime = Some(runtime);
    (master, process)
}

fn check_editor_handoff(prompt: bool, exit_code: i32) {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("example.txt"), "editor handoff fixture\n").unwrap();
    let ready = root.path().join("ready");
    let editor_ready = root.path().join("editor-ready");
    let received = root.path().join("received");
    let resumed = root.path().join("resumed");
    let expected = b"editor-input-0123456789";
    let editor = root.path().join("test editor.py");
    std::fs::write(
        &editor,
        format!(
            r#"#!/usr/bin/env python3
import os, pathlib, sys, termios, tty
assert sys.argv[1:-1] == ['argument with spaces', '', '$HOME;touch not-a-command'], sys.argv
old = termios.tcgetattr(0)
try:
    tty.setraw(0)
    pathlib.Path({:?}).write_text('ready')
    data = b''
    while len(data) < {}:
        data += os.read(0, 1)
        pathlib.Path({:?}).write_bytes(data)
    if {} == 0:
        pathlib.Path(sys.argv[-1]).write_text('edited prompt\n')
finally:
    termios.tcsetattr(0, termios.TCSANOW, old)
sys.exit({})
"#,
            editor_ready.to_str().unwrap(),
            expected.len(),
            received.to_str().unwrap(),
            exit_code,
            exit_code
        ),
    )
    .unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config = root.path().join("init.lua");
    std::fs::write(&config, format!(r#"
smelt.settings.editor.default = "external"
smelt.settings.autoupgrade = "off"
smelt.settings.auto_continue = "off"
smelt.settings.show_prediction = false
smelt.settings.vim = false
smelt.provider.register("local", {{ type = "openai-compatible", api_base = "http://127.0.0.1:9", api_key_env = "MOCK_KEY", models = {{ "test" }} }})
smelt.settings.defaults = {{ model = "local/test" }}
smelt.events.on("ready", function() smelt.fs.write({:?}, "ready") end)
smelt.keymap.set("", "<F6>", function() smelt.cmd.run("files") end)
smelt.keymap.set("", "<F7>", function() smelt.fs.write({:?}, smelt.prompt.text()) end)
"#, ready.to_str().unwrap(), resumed.to_str().unwrap())).unwrap();
    let mut command = isolated_smelt_command(root.path());
    command
        .current_dir(&workspace)
        .args(["--config", config.to_str().unwrap()])
        .env("TERM", "xterm-256color")
        .env("MOCK_KEY", "test")
        .env(
            "VISUAL",
            format!(
                "\"{}\" 'argument with spaces' '' '$HOME;touch not-a-command'",
                editor.display()
            ),
        );
    let (mut master, mut process) = spawn_in_pty(command);
    let mut captured = Vec::new();
    let mut terminal = pty_terminal();
    let deadline = smelt_test_support::wait::deadline();
    let (mut triggered, mut opened, mut requested_resume) = (false, false, false);
    let mut sent = 0;
    loop {
        let before = captured.len();
        drain_pty(&mut master, &mut captured);
        terminal.process(&captured[before..]);
        let screen = terminal.screen().contents();
        if ready.exists() && !triggered {
            master
                .write_all(if prompt { b"\x18\x05" } else { b"\x1b[17~" })
                .unwrap();
            triggered = true;
        }
        if !prompt && !opened && screen.contains("editor handoff fixture") {
            master.write_all(b"\r").unwrap();
            opened = true;
        }
        let bytes = std::fs::read(&received).unwrap_or_default();
        if editor_ready.exists() && bytes.len() == sent && sent < expected.len() {
            master.write_all(&expected[sent..sent + 1]).unwrap();
            sent += 1;
        }
        if bytes.len() == expected.len() && !requested_resume {
            assert_eq!(bytes, expected);
            master.write_all(b"\x1b[18~").unwrap();
            requested_resume = true;
        }
        // The resume keymap may still be writing the file, so wait for its
        // full content rather than its existence.
        let resumed_text = std::fs::read_to_string(&resumed).ok();
        if resumed_text.is_some() && (!prompt || resumed_text.as_deref() == Some("edited prompt\n"))
        {
            break;
        }
        assert!(
            process.child.try_wait().unwrap().is_none(),
            "smelt exited:\n{screen}"
        );
        assert!(
            Instant::now() < deadline,
            "editor lost input or did not return: sent {sent}, received {bytes:?}\n{screen}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn file_finder_editor_handoff_preserves_keyboard_input() {
    check_editor_handoff(false, 0);
}

#[test]
fn prompt_editor_handoff_preserves_keyboard_input() {
    check_editor_handoff(true, 0);
}

#[test]
fn failed_editor_handoff_restores_keyboard_input() {
    check_editor_handoff(false, 7);
}

#[test]
fn model_switch_loads_catalog_metadata_offline_in_terminal() {
    let root = tempfile::tempdir().unwrap();
    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    provider.set_nonblocking(true).unwrap();
    let config = root.path().join("init.lua");
    let report = root.path().join("catalog-report.tsv");
    let ready = root.path().join("ready");
    std::fs::write(
        &config,
        format!(
            r#"
smelt.settings.autoupgrade = "off"
smelt.settings.auto_continue = "off"
smelt.settings.show_prediction = false
smelt.settings.vim = false
smelt.provider.register("local", {{
  type = "anthropic-compatible", api_base = "http://{}", api_key_env = "MOCK_KEY",
  models = {{ "claude-haiku-4-5", "claude-sonnet-4-6" }},
}})
smelt.events.on("ready", function()
  smelt.model.set("local/claude-haiku-4-5")
  assert(smelt.fs.write({:?}, "ready"))
end)
smelt.keymap.set("", "<F4>", function()
  local cap = smelt.model.capabilities()
  local price = smelt.model.pricing()
  if not cap or not price then return end
  local path = {:?}
  assert(smelt.fs.write(path, (smelt.fs.read(path) or "") .. table.concat({{
    smelt.signal.get("model"), tostring(cap.max_tokens), tostring(price.input),
    price.source, tostring(cap.supports_image),
  }}, "\t") .. "\n"))
end)
smelt.keymap.set("", "<F5>", function() smelt.model.set("local/claude-sonnet-4-6") end)
"#,
            provider.local_addr().unwrap(),
            ready.to_str().unwrap(),
            report.to_str().unwrap()
        ),
    )
    .unwrap();
    let mut command = isolated_smelt_command(root.path());
    command
        .args(["--config", config.to_str().unwrap()])
        .env("TERM", "xterm-256color")
        .env("MOCK_KEY", "test")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("NO_PROXY", "127.0.0.1");
    let (mut master, mut process) = spawn_in_pty(command);
    let mut captured = Vec::new();
    let mut terminal = pty_terminal();
    let deadline = smelt_test_support::wait::deadline();
    let mut queried_at = None;
    let mut switched = false;
    loop {
        drain_provider_requests(&provider);
        let before = captured.len();
        drain_pty(&mut master, &mut captured);
        terminal.process(&captured[before..]);
        let screen = terminal.screen().contents();
        let recorded = std::fs::read_to_string(&report).unwrap_or_default();
        let haiku = recorded.contains("local/claude-haiku-4-5\t64000\t1.0\tmodels.dev\ttrue")
            || recorded.contains("local/claude-haiku-4-5\t64000\t1\tmodels.dev\ttrue");
        let sonnet = recorded.contains("local/claude-sonnet-4-6\t128000\t3.0\tmodels.dev\ttrue")
            || recorded.contains("local/claude-sonnet-4-6\t128000\t3\tmodels.dev\ttrue");
        if haiku && !switched {
            master.write_all(b"\x1b[15~").unwrap();
            switched = true;
        }
        if haiku && sonnet {
            assert!(switched);
            assert!(!screen.contains("Lua error"), "{screen}");
            break;
        }
        if ready.exists()
            && queried_at.is_none_or(|at: Instant| at.elapsed() >= Duration::from_millis(50))
        {
            master.write_all(b"\x1bOS").unwrap();
            queried_at = Some(Instant::now());
        }
        assert!(
            process.child.try_wait().unwrap().is_none(),
            "smelt exited:\n{screen}"
        );
        assert!(
            Instant::now() < deadline,
            "catalog did not follow model switch:\n{recorded}\n{screen}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn read_http_request(stream: &mut TcpStream) -> serde_json::Value {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set request read timeout");
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let mut content_length = None;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).expect("read request header"), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = Some(value.trim().parse::<u64>().expect("request content length"));
            }
        }
    }
    let content_length = content_length.unwrap_or(0);
    let mut body = Vec::new();
    let consumed = reader
        .take(content_length)
        .read_to_end(&mut body)
        .expect("read request body");
    assert_eq!(consumed as u64, content_length, "truncated request body");
    if body.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&body).expect("JSON request body")
    }
}

/// Whether messages sent to the provider ask it to summarize the conversation.
fn asks_for_summary(messages: &serde_json::Value) -> bool {
    messages
        .to_string()
        .contains(smelt_kernel::SUMMARY_TASK.lines().next().unwrap())
}

fn drain_provider_requests(listener: &TcpListener) -> bool {
    let mut model_request_seen = false;
    loop {
        let (mut stream, _) = match listener.accept() {
            Ok(connection) => connection,
            Err(error) if error.kind() == ErrorKind::WouldBlock => break,
            Err(error) => panic!("accept provider request: {error}"),
        };
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("set provider read timeout");
        let mut request = [0_u8; 16 * 1024];
        let read = stream.read(&mut request).unwrap_or(0);
        model_request_seen |= request[..read].starts_with(b"POST ");
        let body = r#"{"data":[]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
    }
    model_request_seen
}

#[test]
fn claude_code_backend_renders_streamed_answer_in_terminal() {
    check_claude_terminal("fragmented", None);
}

#[test]
fn claude_code_native_permission_dialog_accepts_and_denies() {
    check_claude_terminal("permission", Some(true));
    check_claude_terminal("permission", Some(false));
}

#[test]
fn claude_code_native_questions_use_shared_dialogs() {
    for scenario in [
        "question",
        "question-multi",
        "question-free",
        "question-cancel",
    ] {
        check_claude_terminal(scenario, None);
    }
}

#[test]
fn claude_code_native_cancellation_closes_pending_dialog() {
    check_claude_terminal("question-native-cancel", None);
    check_claude_terminal("permission-native-cancel", None);
}

#[test]
fn claude_code_native_plans_require_explicit_approval() {
    for scenario in [
        "plan",
        "plan-draft",
        "plan-apply",
        "plan-dismiss",
        "plan-file",
    ] {
        check_claude_terminal(scenario, None);
    }
}

fn check_claude_terminal(scenario: &str, approve: Option<bool>) {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let fixture = root.path().join("claude");
    std::fs::write(&fixture, include_str!("fixtures/claude_code.py")).unwrap();
    std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o700)).unwrap();
    let config = root.path().join("init.lua");
    std::fs::write(
        &config,
        r#"
smelt.settings.autoupgrade = "off"
smelt.settings.auto_continue = "off"
smelt.settings.auto_reload = false
smelt.settings.show_prediction = false
if smelt.frontend.shows_ui() then
  smelt.timer.every(10, function()
    assert(smelt.fs.write("dialog-state", smelt.dialog.current() and "open" or "closed"))
  end)
end
smelt.tools.register({ name = "fixture_dialog_state", access = "read", execute = function() return smelt.fs.read("dialog-state") end })
"#,
    )
    .unwrap();
    let log = root.path().join("claude.jsonl");
    let mut command = Command::new(env!("CARGO_BIN_EXE_smelt"));
    command
        .args([
            "--type",
            "claude-code",
            "--model",
            "sonnet",
            "--ephemeral",
            "hello",
        ])
        .arg("--config")
        .arg(config)
        .env("SMELT_CLAUDE_CODE_EXECUTABLE", fixture)
        .env("SMELT_CLAUDE_FIXTURE", scenario)
        .env("SMELT_CLAUDE_FIXTURE_LOG", &log)
        .env("HOME", root.path())
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_STATE_HOME", root.path().join("state"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("TERM", "xterm-256color")
        .current_dir(root.path());
    if scenario == "plan-file" {
        command.args(["--mode", "plan"]);
    }
    let (mut master, mut process) = spawn_in_pty(command);
    let mut captured = Vec::new();
    let mut terminal = pty_terminal();
    let mut decision_sent = false;
    let deadline = smelt_test_support::wait::deadline();
    loop {
        let previous = captured.len();
        drain_pty(&mut master, &mut captured);
        terminal.process(&captured[previous..]);
        let screen = terminal.screen().contents();
        if let Some(approve) = approve {
            if !decision_sent && screen.contains("allow once") && screen.contains("deny") {
                assert!(screen.contains("runs without the sandbox"), "{screen}");
                assert!(screen.contains("fixture-native-tool"), "{screen}");
                std::thread::sleep(DIALOG_KEY_GUARD);
                master
                    .write_all(if approve { b"\r" } else { b"\x1b[B\r" })
                    .unwrap();
                decision_sent = true;
            }
        }
        if !decision_sent
            && scenario.starts_with("question")
            && scenario != "question-native-cancel"
            && screen.contains("Choose fixture features")
            && screen.contains("First feature")
            && screen.contains("Second feature")
            && (scenario != "question-multi" || screen.contains("done"))
        {
            let keys: &[u8] = match scenario {
                "question-multi" => {
                    assert!(screen.contains("[ ] Alpha"), "{screen}");
                    b"\r\x1b[B\r\x1b[B\r"
                }
                "question-free" => b"\tcustom feature\r",
                "question-cancel" => b"\x1b",
                _ => b"1",
            };
            std::thread::sleep(DIALOG_KEY_GUARD);
            master.write_all(keys).unwrap();
            decision_sent = true;
        }
        if !decision_sent
            && scenario.starts_with("plan")
            && screen.contains("save draft")
            && screen.contains("approve and apply")
        {
            assert!(screen.contains("Fixture plan"), "{screen}");
            assert!(
                screen.contains("Implement the selected fixture features"),
                "{screen}"
            );
            std::thread::sleep(DIALOG_KEY_GUARD);
            master
                .write_all(match scenario {
                    "plan-draft" => b"1",
                    "plan-apply" => b"3",
                    "plan-dismiss" => b"\x1b",
                    _ => b"2",
                })
                .unwrap();
            decision_sent = true;
        }
        if screen.contains("fixture answer café 🌱")
            || ((approve == Some(false) || scenario == "question-cancel")
                && screen.contains("interrupted"))
        {
            if scenario.ends_with("native-cancel") {
                assert!(
                    !screen.contains("First feature") && !screen.contains("allow once"),
                    "Cancelled dialog remains open: {screen}"
                );
                let calls = std::fs::read_to_string(&log).unwrap();
                assert!(!calls
                    .lines()
                    .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                    .any(|call| call["response"]["request_id"] == "interaction"));
            } else if scenario.starts_with("question") || scenario.starts_with("plan") {
                assert!(decision_sent, "Native interaction did not prompt: {screen}");
                if scenario != "question-cancel" {
                    let response = logged_reply(&log, "interaction", deadline);
                    let response = &response["response"]["response"];
                    let allowed = !matches!(scenario, "plan-draft" | "plan-dismiss");
                    assert_eq!(response["behavior"], if allowed { "allow" } else { "deny" });
                    if scenario.starts_with("question") {
                        assert_eq!(
                            response["updatedInput"]["answers"]["Choose fixture features"],
                            match scenario {
                                "question-multi" => "Alpha, Beta",
                                "question-free" => "custom feature",
                                _ => "Alpha",
                            }
                        );
                    }
                }
            }
            if let Some(approve) = approve {
                assert!(decision_sent, "Native permission did not prompt");
                let reply = logged_reply(&log, "permission", deadline);
                assert_eq!(
                    reply["response"]["response"]["hookSpecificOutput"]["permissionDecision"],
                    if approve { "allow" } else { "deny" }
                );
            }
            if approve != Some(false) && scenario != "question-cancel" {
                assert_eq!(
                    screen.matches("fixture answer café 🌱").count(),
                    1,
                    "{screen}"
                );
            }
            assert!(!screen.contains('\u{fffd}'), "{screen}");
            let calls = std::fs::read_to_string(&log).unwrap();
            for launch in calls
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .filter(|call| call.get("argv").is_some())
            {
                assert!(
                    launch["argv"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|arg| arg == "--no-session-persistence"),
                    "Ephemeral turn persisted a native session: {launch}"
                );
            }
            let artifacts = root.path().join("state/smelt/artifacts");
            assert!(std::fs::read_dir(&artifacts)
                .into_iter()
                .flatten()
                .all(|dir| !dir
                    .unwrap()
                    .path()
                    .join("claude-code-session.json")
                    .exists()));
            master.write_all(b"\x03").unwrap();
            break;
        }
        assert!(
            process.child.try_wait().unwrap().is_none(),
            "smelt exited:\n{screen}"
        );
        assert!(
            Instant::now() < deadline,
            "Claude Code answer was not rendered:\n{screen}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn queued_turn_preserves_previous_assistant_answer() {
    for ephemeral in [false, true] {
        check_queued_answer(false, ephemeral);
    }
}

#[test]
fn promoted_queued_turn_preserves_previous_assistant_answer() {
    for ephemeral in [false, true] {
        check_queued_answer(true, ephemeral);
    }
}

/// The terminal shows a session of another process, which alone has the image.
#[test]
fn sent_image_opens_full_screen_in_terminal() {
    const LABEL: &str = "[red shot.png]";
    const RED_PIXEL: &[u8] = b"\x89PNG\x0d\x0a\x1a\x0a\x00\x00\x00\x0dIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90wS\xde\x00\x00\x00\x0cIDATx\x9cc8!'\x07\x00\x02\xb6\x01\x054\xa6u\xaa\x00\x00\x00\x00IEND\xaeB`\x82";
    let root = tempfile::tempdir().unwrap();
    let picture = root.path().join("red shot.png");
    std::fs::write(&picture, RED_PIXEL).unwrap();
    // Nobody answers there. The message is saved all the same.
    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let config = root.path().join("init.lua");
    std::fs::write(
        &config,
        format!(
            r#"
smelt.settings.autoupgrade = "off"
smelt.provider.register("local", {{
  type = "openai-compatible", api_base = "http://{}", models = {{ "test-model" }},
}})
smelt.events.on("ready", function() smelt.model.set("local/test-model") end)
"#,
            provider.local_addr().unwrap()
        ),
    )
    .unwrap();
    let mut command = isolated_smelt_command(root.path());
    command
        .args(["--config", config.to_str().unwrap()])
        .env("TERM", "xterm-256color");
    let (mut master, mut process) = spawn_in_pty(command);
    let mut captured = Vec::new();
    let mut terminal = pty_terminal();
    let mut wait_for = |what: &str, found: &dyn Fn(&vt100::Screen) -> Option<(usize, usize)>| {
        let deadline = smelt_test_support::wait::deadline();
        loop {
            let previous_len = captured.len();
            drain_pty(&mut master, &mut captured);
            terminal.process(&captured[previous_len..]);
            assert!(process.child.try_wait().unwrap().is_none(), "smelt exited");
            if let Some(at) = found(terminal.screen()) {
                return (master.try_clone().unwrap(), at);
            }
            let screen = terminal.screen().contents();
            assert!(Instant::now() < deadline, "no {what}:\n{screen}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let position = |screen: &vt100::Screen, text: &str| {
        let screen = screen.contents();
        let mut rows = screen.lines().enumerate();
        rows.find_map(|(row, line)| Some((row, line[..line.find(text)?].chars().count())))
    };
    let (mut keys, _) = wait_for("model", &|screen| position(screen, "local/test-model"));
    write!(keys, "\x1b[200~{}\x1b[201~", picture.display()).unwrap();
    let (mut keys, (prompt_row, _)) = wait_for("attachment", &|screen| position(screen, LABEL));
    keys.write_all(b" what is this\r").unwrap();
    let (mut keys, (row, column)) = wait_for("sent message", &|screen| {
        position(screen, LABEL).filter(|(row, _)| *row + 2 < prompt_row)
    });
    let (row, column) = (row + 1, column + 3);
    write!(keys, "\x1b[<0;{column};{row}M\x1b[<0;{column};{row}m\r").unwrap();
    wait_for("open image", &|screen| {
        position(screen, "red shot.png · 100%").and_then(|_| position(screen, "▀▀▀▀"))
    });
}

fn check_queued_answer(promote: bool, ephemeral: bool) {
    let root = tempfile::tempdir().unwrap();
    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    provider.set_nonblocking(true).unwrap();
    let config = root.path().join("init.lua");
    std::fs::write(
        &config,
        format!(
            r#"
smelt.settings.autoupgrade = "off"
smelt.settings.auto_continue = "off"
smelt.settings.auto_reload = false
smelt.settings.show_prediction = false
smelt.settings.vim = false
smelt.provider.register("local", {{
  type = "openai-compatible", api_base = "http://{}", models = {{ "test-model" }},
}})
smelt.events.on("ready", function() smelt.model.set("local/test-model") end)
smelt.keymap.set("", "<F4>", function()
  smelt.spawn(function() smelt.engine.ask({{ system = "test barrier", question = "QUEUE_BARRIER" }}) end)
end)
"#,
            provider.local_addr().unwrap()
        ),
    )
    .unwrap();
    let mut command = isolated_smelt_command(root.path());
    command
        .args(["--config", config.to_str().unwrap()])
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1");
    if ephemeral {
        command.arg("--ephemeral");
    }
    let (mut master, mut process) = spawn_in_pty(command);
    let mut captured = Vec::new();
    let mut terminal = pty_terminal();
    let deadline = smelt_test_support::wait::deadline();
    let mut submitted = false;
    let mut queued = false;
    let mut first_stream = None;
    let mut main_requests = Vec::new();
    let mut barriers = 0;
    let finish = stream_event(serde_json::json!({
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
    })) + "data: [DONE]\n\n";
    loop {
        while let Ok((mut stream, _)) = provider.accept() {
            let body = read_http_request(&mut stream);
            let main = body["tools"]
                .as_array()
                .is_some_and(|tools| !tools.is_empty());
            let barrier = body["messages"].to_string().contains("QUEUE_BARRIER");
            let content = if main {
                main_requests.push(body);
                match main_requests.len() {
                    1 => "FIRST_ANSWER",
                    2 => "SECOND_ANSWER",
                    _ => panic!("unexpected third turn"),
                }
            } else {
                "test session"
            };
            let chunk = stream_event(serde_json::json!({
                "choices": [{"index": 0, "delta": {"role": "assistant", "content": content}}],
            }));
            write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{:x}\r\n{chunk}\r\n", chunk.len()).unwrap();
            if main && main_requests.len() == 1 {
                first_stream = Some(stream);
            } else {
                write!(stream, "{:x}\r\n{finish}\r\n0\r\n\r\n", finish.len()).unwrap();
            }
            if barrier {
                barriers += 1;
                // This auxiliary request is dispatched after the queued input on the engine channel.
                if let Some(mut stream) = first_stream.take() {
                    write!(stream, "{:x}\r\n{finish}\r\n0\r\n\r\n", finish.len()).unwrap();
                }
            }
        }
        let previous_len = captured.len();
        drain_pty(&mut master, &mut captured);
        terminal.process(&captured[previous_len..]);
        assert!(process.child.try_wait().unwrap().is_none(), "smelt exited");
        let screen = terminal.screen().contents();
        if !submitted && screen.contains("local/test-model") {
            master.write_all(b"first request\r").unwrap();
            submitted = true;
        }
        if !queued && screen.contains("FIRST_ANSWER") {
            master.write_all(b"second request\r").unwrap();
            if promote {
                master.write_all(b"\r").unwrap();
            }
            master.write_all(b"\x1bOS").unwrap();
            queued = true;
        }
        if screen.contains("SECOND_ANSWER") {
            assert!(queued);
            assert_eq!(barriers, 1);
            assert_eq!(main_requests.len(), 2);
            let expected = vec![
                ("user", "first request"),
                ("assistant", "FIRST_ANSWER"),
                ("user", "second request"),
            ];
            let mut previous_position = None;
            for text in expected
                .iter()
                .map(|(_, text)| *text)
                .chain(["SECOND_ANSWER"])
            {
                let position = screen
                    .find(text)
                    .unwrap_or_else(|| panic!("missing {text}:\n{screen}"));
                assert!(
                    previous_position.is_none_or(|previous| previous < position),
                    "{screen}"
                );
                previous_position = Some(position);
            }
            let conversation: Vec<_> = main_requests[1]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .skip_while(|message| message["content"] != "first request")
                .map(|message| {
                    (
                        message["role"].as_str().unwrap(),
                        message["content"].as_str().unwrap(),
                    )
                })
                .collect();
            assert_eq!(conversation, expected);
            break;
        }
        assert!(Instant::now() < deadline, "queued turn stalled:\n{screen}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn interactive_rewind_keeps_terminal_actions_responsive_with_large_stored_history() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("init.lua");
    std::fs::write(
        &config,
        r#"
smelt.settings.autoupgrade = "off"
smelt.settings.auto_continue = "off"
smelt.settings.auto_reload = false
smelt.settings.show_prediction = false
smelt.settings.vim = false
smelt.provider.register("probe", {
  type = "openai-compatible", api_base = "http://127.0.0.1:9/v1",
  models = { "test-model" },
})
"#,
    )
    .unwrap();
    let mut session = smelt_session::Session::new(1, root.path().to_owned());
    let mut transcript = smelt_transcript::content::transcript::Transcript::new();
    for turn in 0..1_024 {
        let text = format!("rewind fixture {turn}");
        let index = session.history.len();
        session
            .history
            .push(protocol::HistoryItem::user(protocol::Content::text(&text)));
        transcript.push_with_origin(
            smelt_core::Block::User {
                text,
                image_labels: Vec::new(),
                command: false,
                sent_at_ms: None,
            },
            smelt_core::BlockOrigin::History(index),
        );
        let output = "large stored assistant output\n".repeat(512);
        let index = session.history.len();
        session.history.push(protocol::HistoryItem::assistant(
            protocol::AssistantStep::terminal(
                Some(protocol::Content::text(&output)),
                None,
                Vec::new(),
            ),
        ));
        transcript.push_with_origin(
            smelt_core::Block::Text {
                content: output.into(),
            },
            smelt_core::BlockOrigin::History(index),
        );
    }
    let id = session.id.clone();
    let state_root = root.path().join("state/smelt");
    commit_session_fixture(&state_root, &session, &transcript.history);
    drop(session);
    let mut command = Command::new(env!("CARGO_BIN_EXE_smelt"));
    command
        .args(["--config", config.to_str().unwrap(), "--resume", &id])
        .current_dir(root.path())
        .env("HOME", root.path())
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_STATE_HOME", root.path().join("state"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("TERM", "xterm-256color");
    let (mut master, mut process) = spawn_in_pty(command);
    let mut captured = Vec::new();
    let mut terminal = pty_terminal();
    let startup_deadline = smelt_test_support::wait::deadline();
    loop {
        let previous_len = captured.len();
        drain_pty(&mut master, &mut captured);
        terminal.process(&captured[previous_len..]);
        assert!(process.child.try_wait().unwrap().is_none(), "smelt exited");
        if terminal
            .screen()
            .contents()
            .contains("large stored assistant output")
        {
            break;
        }
        assert!(
            Instant::now() < startup_deadline,
            "resume stalled: {}",
            terminal.screen().contents()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    master.write_all(b"\x1b").unwrap();
    std::thread::sleep(Duration::from_millis(50));
    master.write_all(b"\x1b").unwrap();
    std::thread::sleep(Duration::from_millis(50));
    master.write_all(b"\x1b[24~").unwrap();
    let input_deadline = smelt_test_support::wait::deadline();
    loop {
        let previous_len = captured.len();
        drain_pty(&mut master, &mut captured);
        terminal.process(&captured[previous_len..]);
        if terminal.screen().contents().contains("─ inspector ") {
            break;
        }
        assert!(
            Instant::now() < input_deadline,
            "Escape-Escape blocked F12: {}",
            terminal.screen().contents()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    master.write_all(b"\x1b[24~").unwrap();
    let dialog_deadline = smelt_test_support::wait::deadline();
    loop {
        let previous_len = captured.len();
        drain_pty(&mut master, &mut captured);
        terminal.process(&captured[previous_len..]);
        if terminal
            .screen()
            .contents()
            .contains("now · keep every turn")
        {
            break;
        }
        assert!(
            Instant::now() < dialog_deadline,
            "rewind dialog did not open: {}",
            terminal.screen().contents()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    // The newest page contains 128 user turns, an older-page action and current.
    for _ in 0..129 {
        master.write_all(b"\x1b[A").unwrap();
    }
    master.write_all(b"\r").unwrap();
    let page_deadline = smelt_test_support::wait::deadline();
    loop {
        let previous_len = captured.len();
        drain_pty(&mut master, &mut captured);
        terminal.process(&captured[previous_len..]);
        if terminal.screen().contents().contains("newer turns") {
            break;
        }
        assert!(
            Instant::now() < page_deadline,
            "older rewind page did not open: {}",
            terminal.screen().contents()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    // Skip current and the newer-page action, then select a real stored prefix.
    master.write_all(b"\x1b[A\x1b[A\r\x1b[24~").unwrap();
    let input_deadline = smelt_test_support::wait::deadline();
    loop {
        let previous_len = captured.len();
        drain_pty(&mut master, &mut captured);
        terminal.process(&captured[previous_len..]);
        if terminal.screen().contents().contains("─ inspector ") {
            break;
        }
        assert!(
            Instant::now() < input_deadline,
            "stored selection blocked F12: {}",
            terminal.screen().contents()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    master.write_all(b"\x1b[24~").unwrap();
    let rewind_deadline = smelt_test_support::wait::deadline();
    loop {
        let previous_len = captured.len();
        drain_pty(&mut master, &mut captured);
        terminal.process(&captured[previous_len..]);
        if terminal.screen().contents().contains("rewind fixture 895") {
            break;
        }
        assert!(
            Instant::now() < rewind_deadline,
            "stored selection did not restore input: {}",
            terminal.screen().contents()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_worktree_tool_keeps_typing_responsive_during_checkout() {
    interactive_tool_keeps_typing_responsive(ToolProbe::Worktree).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_cwd_tool_keeps_typing_responsive_during_git_discovery() {
    interactive_tool_keeps_typing_responsive(ToolProbe::Cwd).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_notebook_preview_keeps_typing_responsive_during_file_read() {
    interactive_tool_keeps_typing_responsive(ToolProbe::Notebook).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_request_refreshes_external_git_changes_and_worktree_permissions() {
    interactive_tool_keeps_typing_responsive(ToolProbe::Project).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolProbe {
    Worktree,
    Cwd,
    Notebook,
    Project,
}

/// Block the preview's open without replacing the file the model read.
/// A conflicting open downgrades the requested lease, but waits for us to
/// close the descriptor. Poll the lease instead of delivering SIGIO.
#[cfg(target_os = "linux")]
fn slow_notebook_read(target: &Path, started: &Path, release: &Path) {
    use std::os::fd::AsRawFd;
    let file = File::options().write(true).open(target).unwrap();
    let fd = file.as_raw_fd();
    assert_eq!(
        unsafe { libc::fcntl(fd, libc::F_SETLEASE, libc::F_WRLCK) },
        0
    );
    assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETOWN, 0) }, 0);
    let (started, release) = (started.to_path_buf(), release.to_path_buf());
    std::thread::spawn(move || {
        let deadline = smelt_test_support::wait::deadline();
        while unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLEASE) } == libc::F_WRLCK {
            if Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::write(started, "ready").unwrap();
        while !release.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    });
}

async fn interactive_tool_keeps_typing_responsive(probe: ToolProbe) {
    use std::os::unix::fs::PermissionsExt;
    let create_worktree = probe == ToolProbe::Worktree;
    let notebook = probe == ToolProbe::Notebook;
    let refresh_project = probe == ToolProbe::Project;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let home = tempfile::tempdir().unwrap();
    let repo = home.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("git"))
        .find(|path| path.is_file())
        .expect("git executable");
    let run_git = |cwd: &Path, args: &[&str]| {
        let output = Command::new(&git)
            .current_dir(cwd)
            .args(args)
            .env("GIT_AUTHOR_NAME", "smelt test")
            .env("GIT_AUTHOR_EMAIL", "smelt-test@example.invalid")
            .env("GIT_COMMITTER_NAME", "smelt test")
            .env("GIT_COMMITTER_EMAIL", "smelt-test@example.invalid")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run_git(&repo, &["init", "-b", "main"]);
    std::fs::write(repo.join("hello.txt"), "hello\n").unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "fixture"]);
    let active = if refresh_project {
        run_git(
            &repo,
            &["worktree", "add", ".worktrees/start", "-b", "start"],
        );
        repo.join(".worktrees/start")
    } else {
        repo.clone()
    };
    let target = if create_worktree {
        repo.join(".worktrees/latency-probe")
    } else if refresh_project {
        repo.join(".worktrees/other/hello.txt")
    } else if notebook {
        repo.join("probe.ipynb")
    } else {
        let target = repo.join("nested");
        std::fs::create_dir(&target).unwrap();
        run_git(&target, &["init", "-b", "main"]);
        target
    };
    let started = home.path().join("operation-started");
    let release = home.path().join("operation-release");
    let completed = home.path().join("operation-completed");
    let notebook_content = serde_json::json!({
        "nbformat": 4, "nbformat_minor": 5, "metadata": {},
        "cells": [{ "cell_type": "code", "id": "probe-cell", "metadata": {},
            "source": ["PROBE_OLD\n"], "execution_count": null, "outputs": [] }]
    })
    .to_string();
    if notebook {
        std::fs::write(&target, &notebook_content).unwrap();
    }
    let wait = "touch \"$SMELT_PROBE_STARTED\"\nwhile [ ! -f \"$SMELT_PROBE_RELEASE\" ]; do sleep 0.01; done\n";
    let wrappers = home.path().join("bin");
    std::fs::create_dir(&wrappers).unwrap();
    let script = if create_worktree {
        let hook = repo.join(".git/hooks/post-checkout");
        std::fs::write(&hook, format!("#!/bin/sh\n{wait}")).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        None
    } else if notebook || refresh_project {
        None
    } else {
        Some(format!("#!/bin/sh\nif [ \"$PWD\" = \"$SMELT_PROBE_TARGET\" ] && [ ! -f \"$SMELT_PROBE_STARTED\" ]; then\n{wait}fi\nexec \"$SMELT_PROBE_GIT\" \"$@\"\n"))
    };
    if let Some(script) = script {
        let path = wrappers.join("git");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let tool = if create_worktree {
        "enter_worktree"
    } else if notebook {
        "edit_notebook"
    } else if refresh_project {
        "read_file"
    } else {
        "switch_cwd"
    };
    let args = if create_worktree {
        serde_json::json!({ "name": "latency-probe" })
    } else if notebook {
        serde_json::json!({ "notebook_path": target, "cell_number": 0, "new_source": "PROBE_NEW\n" })
    } else if refresh_project {
        serde_json::json!({ "file_path": target })
    } else {
        serde_json::json!({ "path": target })
    };
    let provider = MockServer::start().await;
    let provider_git = git.clone();
    let provider_cwd = active.clone();
    let provider_target = target.clone();
    #[cfg(target_os = "linux")]
    let (provider_started, provider_release) = (started.clone(), release.clone());
    Mock::given(method("POST"))
        .respond_with(move |request: &Request| {
            if request.url.path().ends_with("/count_tokens") {
                return ResponseTemplate::new(200).set_body_json(serde_json::json!({ "input_tokens": 10 }));
            }
            let request: serde_json::Value = request.body_json().unwrap();
            let results = request["messages"].to_string().matches("\"tool_result\"").count();
            let has_tools = request["tools"].as_array().is_some_and(|tools| !tools.is_empty());
            // The notebook probe reads the notebook first, as a model must before editing it.
            let (tool, args, call_id) = if notebook && results == 0 {
                ("read_file", serde_json::json!({ "file_path": provider_target }), "call_read")
            } else {
                (tool, args.clone(), "call_probe")
            };
            let call_tool = has_tools && results < if notebook { 2 } else { 1 };
            #[cfg(target_os = "linux")]
            if notebook && call_id == "call_probe" && call_tool {
                slow_notebook_read(&provider_target, &provider_started, &provider_release);
            }
            let mut events = vec![serde_json::json!({
                "type": "message_start", "message": {
                    "id": "msg_probe", "type": "message", "role": "assistant", "model": "test-model",
                    "content": [], "stop_reason": null, "stop_sequence": null,
                    "usage": { "input_tokens": 10, "output_tokens": 0 }
                }
            })];
            let reason = if call_tool {
                if refresh_project {
                    let output = Command::new(&provider_git).current_dir(&provider_cwd).args(["checkout", "-b", "probe-after-tool"]).output().unwrap();
                    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
                }
                events.push(serde_json::json!({ "type": "content_block_start", "index": 0,
                    "content_block": { "type": "tool_use", "id": call_id, "name": tool, "input": {} } }));
                events.push(serde_json::json!({ "type": "content_block_delta", "index": 0,
                    "delta": { "type": "input_json_delta", "partial_json": args.to_string() } }));
                "tool_use"
            } else {
                events.push(serde_json::json!({ "type": "content_block_start", "index": 0,
                    "content_block": { "type": "text", "text": "done" } }));
                "end_turn"
            };
            events.extend([
                serde_json::json!({ "type": "content_block_stop", "index": 0 }),
                serde_json::json!({ "type": "message_delta", "delta": { "stop_reason": reason }, "usage": { "output_tokens": 1 } }),
                serde_json::json!({ "type": "message_stop" }),
            ]);
            let body: String = events.into_iter().map(|event| format!("data: {event}\n\n")).collect();
            let response = ResponseTemplate::new(200).insert_header("content-type", "text/event-stream").set_body_string(body);
            if refresh_project { response.set_delay(Duration::from_millis(200)) } else { response }
        })
        .mount(&provider).await;
    let notebook_setup = if notebook {
        "require('smelt.plugins.notebook')\nlocal check = smelt.permissions.check\nsmelt.permissions.check = function(call) if call.tool == 'edit_notebook' then return 'ask' end return check(call) end\n".to_string()
    } else {
        String::new()
    };
    let project_setup = if refresh_project {
        let command = format!(
            "'{}' -C '{}' checkout -b probe-new && '{}' -C '{}' worktree add '{}' -b other",
            git.display(),
            active.display(),
            git.display(),
            active.display(),
            target.parent().unwrap().display()
        );
        format!("smelt.events.on('ready', function() assert(os.execute({})); assert(smelt.fs.write({}, 'ready')) end)\n",
            serde_json::to_string(&command).unwrap(), serde_json::to_string(&started.to_string_lossy()).unwrap())
    } else {
        String::new()
    };
    let config = home.path().join("init.lua");
    std::fs::write(&config, format!(r#"
{notebook_setup}
{project_setup}
smelt.settings.autoupgrade = "off"
smelt.settings.auto_continue = "off"
smelt.settings.auto_reload = false
smelt.settings.show_prediction = false
smelt.settings.vim = false
smelt.settings.worktree_root = ".worktrees"
smelt.events.on("turn_end", function()
  if not smelt.frontend.shows_ui() then return end
  local path = {}
  local text = smelt.os.cwd() .. "\n" .. smelt.prompt.text()
  if {refresh_project} then text = text .. "\n" .. (smelt.signal.get("branch") or "") end
  assert(smelt.fs.write(path .. ".tmp", text))
  assert(smelt.fs.rename(path .. ".tmp", path))
end)
smelt.provider.register("probe", {{ type = "anthropic", api_base = "{}", api_key_env = "SMELT_PROBE_KEY", models = {{ "test-model" }} }})
"#, serde_json::to_string(&completed.to_string_lossy()).unwrap(), provider.uri())).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_smelt"));
    command
        .args([
            "--config",
            config.to_str().unwrap(),
            "--ephemeral",
            "--mode",
            if notebook { "write" } else { "yolo" },
            "-m",
            "probe/test-model",
        ])
        .current_dir(&active)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("XDG_STATE_HOME", home.path().join("state"))
        .env("XDG_CACHE_HOME", home.path().join("cache"))
        .env("TERM", "xterm-256color")
        .env("SMELT_PROBE_KEY", "test-only")
        .env("SMELT_PROBE_STARTED", &started)
        .env("SMELT_PROBE_RELEASE", &release)
        .env("SMELT_PROBE_TARGET", &target)
        .env("SMELT_PROBE_GIT", &git)
        .env(
            "PATH",
            std::env::join_paths(
                std::iter::once(wrappers)
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap(),
        );
    if !refresh_project {
        command.arg("perform probe");
    }
    let (mut master, mut process) = spawn_in_pty(command);
    let deadline = smelt_test_support::wait::deadline();
    let mut captured = Vec::new();
    let mut terminal = pty_terminal();
    let mut typed = false;
    let mut denied = false;
    loop {
        let previous_len = captured.len();
        drain_pty(&mut master, &mut captured);
        terminal.process(&captured[previous_len..]);
        assert!(
            process.child.try_wait().unwrap().is_none(),
            "smelt exited: {}",
            String::from_utf8_lossy(&captured)
        );
        if !typed && started.exists() {
            if refresh_project {
                master.write_all(b"perform probe\r").unwrap();
            }
            master.write_all(b"FREEZEPROBE").unwrap();
            typed = true;
        }
        if typed && !release.exists() && terminal.screen().contents().contains("FREEZEPROBE") {
            // The slow operation cannot finish before typing is visibly rendered.
            std::fs::write(&release, "ready").unwrap();
        }
        if notebook
            && !denied
            && terminal.screen().contents().contains("PROBE_NEW")
            && terminal.screen().contents().contains("allow once")
        {
            tokio::time::sleep(DIALOG_KEY_GUARD).await;
            master.write_all(b"\x1b[B\r").unwrap();
            denied = true;
        }
        if completed.exists() {
            assert!(
                release.exists(),
                "turn completed without rendering input during slow work"
            );
            assert_eq!(
                std::fs::read_to_string(&completed).unwrap(),
                format!(
                    "{}\nFREEZEPROBE{}",
                    if notebook || refresh_project {
                        &active
                    } else {
                        &target
                    }
                    .display(),
                    if refresh_project {
                        "\nprobe-after-tool"
                    } else {
                        ""
                    }
                )
            );
            let requests = provider.received_requests().await.unwrap();
            let tool_results: Vec<_> = requests
                .iter()
                .filter_map(|request| request.body_json::<serde_json::Value>().ok())
                .flat_map(|body| body["messages"].as_array().cloned().unwrap_or_default())
                .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
                .filter(|block| block["type"] == "tool_result")
                .collect();
            assert!(
                !notebook || denied,
                "notebook preview was not shown: {}\ntool results: {tool_results:?}",
                terminal.screen().contents()
            );
            if refresh_project {
                let first: serde_json::Value = requests
                    .iter()
                    .filter(|request| request.url.path().ends_with("/messages"))
                    .filter_map(|request| request.body_json::<serde_json::Value>().ok())
                    .find(|body| {
                        body["tools"]
                            .as_array()
                            .is_some_and(|tools| !tools.is_empty())
                    })
                    .expect("provider tool-capable request");
                assert!(
                    first["messages"].to_string().contains("branch probe-new"),
                    "first request used stale Git context: {}",
                    first["messages"]
                );
                assert!(
                    requests
                        .iter()
                        .filter(|request| request.url.path().ends_with("/messages"))
                        .filter_map(|request| request.body_json::<serde_json::Value>().ok())
                        .any(|body| body["messages"]
                            .to_string()
                            .contains("branch probe-after-tool")),
                    "follow-up request used stale Git context"
                );
            }
            assert!(
                notebook
                    || requests.iter().any(|request| {
                        let Ok(body) = request.body_json::<serde_json::Value>() else {
                            return false;
                        };
                        body["messages"].as_array().is_some_and(|messages| {
                            messages.iter().any(|message| {
                                message["content"].as_array().is_some_and(|blocks| {
                                    blocks.iter().any(|block| {
                                        block["type"] == "tool_result"
                                            && block["tool_use_id"] == "call_probe"
                                            && (notebook || block["is_error"] != true)
                                    })
                                })
                            })
                        })
                    }),
                "successful tool result was not released after cwd commit"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "tool {tool} stalled (typed={typed}, released={}): {}",
            release.exists(),
            terminal.screen().contents()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[test]
fn interactive_startup_renders_and_queues_prompt_while_mcp_discovery_is_stalled() {
    let home = tempfile::tempdir().expect("temporary home");
    let provider = TcpListener::bind("127.0.0.1:0").expect("bind test provider");
    provider
        .set_nonblocking(true)
        .expect("make test provider nonblocking");
    let config = home.path().join("init.lua");
    std::fs::write(
        &config,
        format!(
            r#"
smelt.settings.autoupgrade = "off"

smelt.provider.register("local", {{
  type = "openai-compatible",
  api_base = "http://{}/v1",
  models = {{ "test-model" }},
}})

smelt.mcp.register("stalled", {{
  type = "local",
  command = {{ "sh", "-c", "sleep 30" }},
  timeout_ms = 30000,
}})
"#,
            provider.local_addr().unwrap()
        ),
    )
    .expect("write init.lua");

    for name in ["state", "cache", "data"] {
        std::fs::create_dir(home.path().join(name)).expect("create XDG directory");
    }

    let mut command = Command::new(env!("CARGO_BIN_EXE_smelt"));
    command
        .args([
            "--config",
            config.to_str().unwrap(),
            "--ephemeral",
            "wait for MCP tools",
        ])
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("XDG_STATE_HOME", home.path().join("state"))
        .env("XDG_CACHE_HOME", home.path().join("cache"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1");
    let (mut master, mut process) = spawn_in_pty(command);
    let deadline = smelt_test_support::wait::deadline();
    let mut captured = Vec::new();
    let mut rendered_at = None;

    while Instant::now() < deadline {
        drain_pty(&mut master, &mut captured);

        assert!(
            !drain_provider_requests(&provider),
            "initial prompt reached the model before MCP discovery settled:\n{}",
            String::from_utf8_lossy(&captured)
        );
        let alternate_screen = contains(&captured, b"\x1b[?1049h");
        let rendered_model = contains(&captured, b"local/test-model");
        if alternate_screen && rendered_model {
            let first_render = rendered_at.get_or_insert_with(Instant::now);
            if first_render.elapsed() >= Duration::from_secs(1) {
                return;
            }
        }
        if let Some(status) = process.child.try_wait().expect("inspect smelt process") {
            panic!(
                "smelt exited before rendering ({status}):\n{}",
                String::from_utf8_lossy(&captured)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    panic!(
        "smelt did not render before stalled MCP discovery timed out:\n{}",
        String::from_utf8_lossy(&captured)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_reload_refreshes_server_context_window() {
    interactive_reload_context_window("openai-compatible").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_reload_refreshes_compatible_server_context_window() {
    interactive_reload_context_window("anthropic-compatible").await;
}

async fn interactive_reload_context_window(provider_type: &str) {
    use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};
    use std::sync::Arc;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let home = tempfile::tempdir().expect("temporary home");
    let provider = MockServer::start().await;
    let context_window = Arc::new(AtomicU32::new(32_768));
    let response_status = Arc::new(AtomicU16::new(200));
    let primary_status = Arc::new(AtomicU16::new(404));
    let server_primary_status = Arc::clone(&primary_status);
    Mock::given(method("GET"))
        .and(path("/v1/models/test-model"))
        .respond_with(move |_: &Request| {
            ResponseTemplate::new(server_primary_status.load(Ordering::SeqCst))
        })
        .mount(&provider)
        .await;
    let server_context_window = Arc::clone(&context_window);
    let server_response_status = Arc::clone(&response_status);
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(move |_: &Request| {
            ResponseTemplate::new(server_response_status.load(Ordering::SeqCst)).set_body_json(
                serde_json::json!({
                    "data": [{
                        "id": "test-model",
                        "max_model_len": server_context_window.load(Ordering::SeqCst),
                    }],
                }),
            )
        })
        .mount(&provider)
        .await;

    let config = home.path().join("init.lua");
    std::fs::write(
        &config,
        format!(
            r#"
smelt.settings.autoupgrade = "off"
smelt.settings.auto_reload = false
smelt.settings.show_prediction = false
smelt.provider.register("local", {{
  type = "{provider_type}",
  api_base = "{}/v1",
  models = {{ "test-model" }},
}})
smelt.cmd.register("context-probe", function()
  assert(smelt.fs.write("context-window", smelt.json.encode({{
    window = smelt.session.status().context.window,
    session_id = smelt.session.id(),
    controller = smelt.model.status().context_window,
  }})))
end)
"#,
            provider.uri()
        ),
    )
    .expect("write init.lua");
    let mut command = Command::new(env!("CARGO_BIN_EXE_smelt"));
    command
        .args(["--config", config.to_str().unwrap(), "--ephemeral"])
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("XDG_STATE_HOME", home.path().join("state"))
        .env("XDG_CACHE_HOME", home.path().join("cache"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1");
    let (mut master, mut process) = spawn_in_pty(command);
    let mut captured = Vec::new();
    let mut session_id = None;
    let mut observed_revision = 0;

    for (index, (primary, status, expected)) in [
        (404, 200, 32_768),
        (404, 200, 131_072),
        (404, 503, 131_072),
        (503, 200, 16_384),
    ]
    .into_iter()
    .enumerate()
    {
        primary_status.store(primary, Ordering::SeqCst);
        response_status.store(status, Ordering::SeqCst);
        context_window.store(expected, Ordering::SeqCst);
        if index > 0 {
            master.write_all(b"/reload\r").expect("reload in place");
        }
        let deadline = smelt_test_support::wait::deadline();
        let mut last_probe = None;
        loop {
            drain_pty(&mut master, &mut captured);
            assert!(process.child.try_wait().unwrap().is_none(), "smelt exited");
            let probe = std::fs::read(home.path().join("context-window"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
            if let Some(probe) = probe {
                let controller = &probe["controller"];
                if let Some(revision) = controller["observed_revision"].as_u64() {
                    if probe["window"] == expected
                        && revision > observed_revision
                        && controller["desired_revision"] == revision
                    {
                        let id = probe["session_id"].as_str().expect("session id");
                        assert_eq!(session_id.get_or_insert_with(|| id.to_owned()), id);
                        if status == 200 {
                            assert_eq!(controller["status"], "ready");
                            assert!(controller["error"].is_null());
                        } else {
                            assert_eq!(controller["status"], "degraded");
                            assert!(controller["error"].as_str().unwrap().contains("503"));
                        }
                        if index > 0 {
                            assert_eq!(revision, observed_revision + 1);
                        }
                        observed_revision = revision;
                        break;
                    }
                }
            }
            assert!(
                Instant::now() < deadline,
                "context window did not become {expected} after {index} reloads; probe: {:?}; requests: {}; terminal:\n{}",
                std::fs::read_to_string(home.path().join("context-window")),
                provider.received_requests().await.unwrap().len(),
                String::from_utf8_lossy(&captured[captured.len().saturating_sub(4096)..])
            );
            if contains(&captured, b"local/test-model")
                && last_probe
                    .is_none_or(|last: Instant| last.elapsed() >= Duration::from_millis(100))
            {
                master
                    .write_all(b"/context-probe\r")
                    .expect("read live context window");
                last_probe = Some(Instant::now());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let requests = provider.received_requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.url.path() == "/v1/models")
                .count(),
            index + 1,
            "each reload should fetch the context window exactly once"
        );
        let requests_per_refresh = if provider_type == "anthropic-compatible" {
            2
        } else {
            1
        };
        assert_eq!(requests.len(), (index + 1) * requests_per_refresh);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_first_message_rewind_can_resubmit() {
    interactive_first_message_recovery(FirstMessageRecovery::Rewind).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_first_message_rewind_before_dispatch_can_resubmit() {
    interactive_first_message_recovery(FirstMessageRecovery::RewindBeforeDispatch).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_first_response_cancel_can_resubmit() {
    interactive_first_message_recovery(FirstMessageRecovery::CancelStreaming).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_completed_response_can_submit_follow_up() {
    interactive_first_message_recovery(FirstMessageRecovery::Complete).await;
}

#[derive(Clone, Copy, Debug)]
enum FirstMessageRecovery {
    Rewind,
    RewindBeforeDispatch,
    CancelStreaming,
    Complete,
}

async fn interactive_first_message_recovery(recovery: FirstMessageRecovery) {
    for vim in [false, true] {
        interactive_first_message_recovery_in_mode(recovery, vim).await;
    }
}

async fn interactive_first_message_recovery_in_mode(recovery: FirstMessageRecovery, vim: bool) {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let before_dispatch = matches!(recovery, FirstMessageRecovery::RewindBeforeDispatch);
    let complete = matches!(recovery, FirstMessageRecovery::Complete);
    let streaming = matches!(recovery, FirstMessageRecovery::CancelStreaming) || complete;
    let home = tempfile::tempdir().expect("temporary home");
    let provider = MockServer::start().await;
    let stream_provider = TcpListener::bind("127.0.0.1:0").unwrap();
    stream_provider.set_nonblocking(true).unwrap();
    let mut streams = Vec::new();
    let response = if complete {
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Starting\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
    } else if streaming {
        ResponseTemplate::new(307).insert_header(
            "location",
            format!("http://{}/", stream_provider.local_addr().unwrap()),
        )
    } else {
        ResponseTemplate::new(200).set_delay(Duration::from_secs(30))
    };
    Mock::given(method("POST"))
        .respond_with(response)
        .mount(&provider)
        .await;
    let config = home.path().join("init.lua");
    std::fs::write(
        &config,
        format!(
            r#"
smelt.settings.autoupgrade = "off"
smelt.settings.auto_continue = "off"
smelt.settings.auto_reload = false
smelt.settings.show_prediction = false
smelt.settings.vim = {vim}
local cleared = false
smelt.events.on("prompt_submit", function(ev) cleared = ev.empty end)
smelt.prompt.win:on("text_changed", function(ev)
  if smelt.frontend.shows_ui() and cleared and ev.text == "first request" then
    assert(smelt.fs.write("prompt-restored", "ready"))
  end
end)
smelt.events.on("stream_delta", function()
  assert(smelt.fs.write("output-started", "ready"))
end)
smelt.events.on("turn_end", function(ev)
  if not ev.error_kind then
    assert(smelt.fs.write("turn-ended", "ready"))
  end
end)
smelt.provider.register("local", {{
  type = "openai-compatible",
  api_base = "{}",
  models = {{ "test-model" }},
}})
"#,
            provider.uri()
        ),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_smelt"));
    command
        .args(["--config", config.to_str().unwrap()])
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("XDG_STATE_HOME", home.path().join("state"))
        .env("XDG_CACHE_HOME", home.path().join("cache"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1");
    let (mut master, mut process) = spawn_in_pty(command);
    let deadline = smelt_test_support::wait::deadline();
    let mut captured = Vec::new();
    let mut submitted = false;
    let mut rewind_sent = false;
    let mut resubmitted = false;
    loop {
        drain_pty(&mut master, &mut captured);
        assert!(process.child.try_wait().unwrap().is_none(), "smelt exited");
        while let Ok((mut stream, _)) = stream_provider.accept() {
            read_http_request(&mut stream);
            let chunk =
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Starting\"}}]}\n\n";
            write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{chunk}\r\n", chunk.len()).unwrap();
            // Leave the response open so Escape interrupts a live stream.
            streams.push(stream);
        }
        if !submitted && contains(&captured, b"local/test-model") {
            if before_dispatch {
                master.write_all(b"first request\r\x1b\x1b").unwrap();
                rewind_sent = true;
            } else {
                master.write_all(b"first request\r").unwrap();
            }
            submitted = true;
        }
        let requests = provider.received_requests().await.unwrap();
        let bodies: Vec<serde_json::Value> = requests
            .iter()
            .filter_map(|request| request.body_json().ok())
            .filter(|body: &serde_json::Value| {
                body["tools"]
                    .as_array()
                    .is_some_and(|tools| !tools.is_empty())
            })
            .collect();
        assert!(
            resubmitted || bodies.len() <= 1,
            "unexpected request before resubmission (rewind_sent={rewind_sent}, output_started={}, interrupted={}, requests={}): {}",
            home.path().join("output-started").exists(),
            home.path().join("turn-ended").exists(),
            bodies.len(),
            String::from_utf8_lossy(&captured[captured.len().saturating_sub(5000)..])
        );
        if bodies.len() == 1 && !rewind_sent {
            if complete {
                rewind_sent = home.path().join("turn-ended").exists();
            } else if !streaming || home.path().join("output-started").exists() {
                master.write_all(b"\x1b\x1b").unwrap();
                rewind_sent = true;
            }
        }
        if !resubmitted
            && rewind_sent
            && home
                .path()
                .join(if streaming {
                    "turn-ended"
                } else {
                    "prompt-restored"
                })
                .exists()
        {
            if streaming {
                master.write_all(b"first request").unwrap();
            }
            master.write_all(b" edited\r").unwrap();
            resubmitted = true;
        }
        if resubmitted
            && bodies.last().is_some_and(|body| {
                body["messages"]
                    .to_string()
                    .contains("first request edited")
            })
        {
            assert!(bodies.len() <= 2);
            if !before_dispatch {
                assert_eq!(bodies.len(), 2);
            }
            let messages = &bodies.last().unwrap()["messages"];
            assert_eq!(
                messages.to_string().matches("first request").count(),
                if streaming { 2 } else { 1 }
            );
            return;
        }
        assert!(
            Instant::now() < deadline,
            "message recovery failed ({recovery:?}, vim={vim}, requests: {}, rewind_sent={rewind_sent}, resubmitted={resubmitted}, last_has_edited={}, output_started={}, turn_ended={}): {}",
            bodies.len(),
            bodies.last().is_some_and(|body| body["messages"].to_string().contains("first request edited")),
            home.path().join("output-started").exists(),
            home.path().join("turn-ended").exists(),
            String::from_utf8_lossy(&captured[captured.len().saturating_sub(5000)..])
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// Real HTTP 429 with retry-after through a wall-clock retry. The pause, cancel and
// queue contracts around it are covered on a fake clock in `harness_tests::error_queue`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_quota_reset_resumes_original_work_before_queued_input() {
    interactive_quota_resume(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_quota_recovery_preserves_command_overrides() {
    interactive_quota_resume(true).await;
}

async fn interactive_quota_resume(command_resume: bool) {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    fn main_request(request: &Request) -> Option<serde_json::Value> {
        request
            .body_json::<serde_json::Value>()
            .ok()
            .filter(|body| {
                body["tools"]
                    .as_array()
                    .is_some_and(|tools| !tools.is_empty())
            })
    }

    let home = tempfile::tempdir().expect("temporary home");
    let provider = MockServer::start().await;
    let attempts = AtomicUsize::new(0);
    let quota_attempts = 1;
    let resumed_at = Arc::new(AtomicU64::new(0));
    let resumed_at_response = Arc::clone(&resumed_at);
    Mock::given(method("POST"))
        .respond_with(move |request: &Request| {
            let main = main_request(request).is_some();
            let attempt = if main {
                attempts.fetch_add(1, Ordering::SeqCst)
            } else {
                0
            };
            if main && attempt < quota_attempts {
                return ResponseTemplate::new(429)
                    .set_body_json(serde_json::json!({"error": {"code": "insufficient_quota"}}))
                    .insert_header("retry-after", "2");
            }
            if main && attempt == quota_attempts {
                resumed_at_response.store(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_millis() as u64,
                    Ordering::SeqCst,
                );
            }
            let content = if main {
                "completed requested work"
            } else {
                "test session"
            };
            let chunk = serde_json::json!({
                "id": "chatcmpl-quota", "object": "chat.completion.chunk",
                "choices": [{ "index": 0, "delta": { "role": "assistant", "content": content } }],
            });
            let finish = serde_json::json!({
                "id": "chatcmpl-quota", "object": "chat.completion.chunk",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
            });
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(format!(
                    "data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n"
                ))
        })
        .mount(&provider)
        .await;
    let config = home.path().join("init.lua");
    std::fs::write(
        &config,
        format!(
            r#"
smelt.settings.autoupgrade = "off"
-- Runtime edits must not reset the quota fixture's in-flight callback state.
smelt.settings.auto_reload = false
smelt.settings.auto_continue = "always"
if smelt.frontend.shows_ui() then
  local first_turn
  first_turn = smelt.events.on("turn_start", function()
    first_turn:remove()
    smelt.prompt.submit("queued follow-up")
  end)
end
if smelt.frontend.runs_session() then
  local started_background = false
  local completed = 0
  smelt.events.on("turn_end", function(ev)
    if not ev.cancelled then smelt.settings.auto_continue = "off" end
    if not ev.cancelled and not ev.error_kind then
      completed = completed + 1
      if completed == 2 then assert(smelt.fs.write("follow-up-ended", "ready")) end
    end
    if ev.error_kind == "quota" and ev.retry_at_ms then
      assert(smelt.fs.write("quota-deadline", tostring(ev.retry_at_ms)))
    end
    if ev.error_kind == "quota" and not started_background then
      started_background = true
      smelt.spawn(function() smelt.process.spawn_bg("sleep 0.1") end)
    end
  end)
end
smelt.provider.register("local", {{
  type = "openai-compatible",
  api_base = "{}",
  models = {{ "test-model", "command-model" }},
}})
smelt.events.on("ready", function() smelt.model.set("local/test-model") end)
smelt.cmd.register("quota-command", function()
  smelt.engine.submit_command({{
    name = "quota-command",
    body = "original request",
    overrides = {{ model = "local/command-model", temperature = 0.3 }},
  }})
end)
"#,
            provider.uri()
        ),
    )
    .expect("write init.lua");
    let mut command = Command::new(env!("CARGO_BIN_EXE_smelt"));
    command
        .args(["--config", config.to_str().unwrap(), "--ephemeral"])
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("XDG_STATE_HOME", home.path().join("state"))
        .env("XDG_CACHE_HOME", home.path().join("cache"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1");
    if !command_resume {
        command.arg("original request");
    }
    let (mut master, mut process) = spawn_in_pty(command);
    let deadline = smelt_test_support::wait::deadline();
    let mut captured = Vec::new();
    let mut command_submitted = false;
    let follow_up_ended = home.path().join("follow-up-ended");
    loop {
        drain_pty(&mut master, &mut captured);
        assert!(process.child.try_wait().unwrap().is_none(), "smelt exited");
        let requests = provider.received_requests().await.unwrap();
        let bodies: Vec<_> = requests.iter().filter_map(main_request).collect();
        let posts = bodies.len();
        if command_resume && !command_submitted && contains(&captured, b"local/test-model") {
            master
                .write_all(b"/quota-command\r")
                .expect("submit scoped command");
            command_submitted = true;
        }
        assert!(
            posts <= quota_attempts + 2,
            "unexpected automatic turn after quota error"
        );
        if command_resume {
            for body in bodies.iter().take(quota_attempts + 1) {
                assert_eq!(
                    body["model"], "command-model",
                    "retry lost command model override"
                );
                assert_eq!(
                    body["temperature"], 0.3,
                    "retry lost command sampling override"
                );
            }
        }
        if posts > quota_attempts {
            let reset: u64 = std::fs::read_to_string(home.path().join("quota-deadline"))
                .expect("quota error published a reset deadline")
                .parse()
                .unwrap();
            let resumed_at = resumed_at.load(Ordering::SeqCst);
            assert!(resumed_at >= reset, "retried before the provider reset");
            let messages = bodies[quota_attempts]["messages"].to_string();
            assert_eq!(messages.matches("original request").count(), 1);
            assert_eq!(
                messages.matches("finished successfully").count(),
                1,
                "background result must reach the resumed request exactly once"
            );
            assert!(
                !messages.contains("queued follow-up"),
                "retry consumed the next turn"
            );
        }
        if posts == quota_attempts + 2 {
            let messages = bodies[quota_attempts + 1]["messages"].to_string();
            assert_eq!(messages.matches("queued follow-up").count(), 1);
            assert!(
                messages.contains("completed requested work"),
                "queue ran before resumed work finished"
            );
        }
        if posts == quota_attempts + 2
            && follow_up_ended.exists()
            && contains(&captured, b"finished successfully")
        {
            assert!(
                contains(&captured, b"queued follow-up"),
                "queued input was not rendered"
            );
            assert!(
                contains(&captured, b"quota exceeded") && contains(&captured, b"resuming at"),
                "quiet quota status was not rendered"
            );
            return;
        }
        assert!(
            Instant::now() < deadline,
            "quota resume did not settle (main requests: {posts}): {}",
            String::from_utf8_lossy(&captured[captured.len().saturating_sub(2000)..])
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[test]
fn interactive_startup_applies_dynamic_lua_flags_before_the_first_frame() {
    let root = tempfile::tempdir().expect("temporary runtime root");
    let config_dir = root.path().join("config/smelt");
    let ready_marker = root.path().join("ready-kind");
    std::fs::create_dir_all(&config_dir).expect("create config directory");
    for name in ["home", "state", "cache", "data"] {
        std::fs::create_dir(root.path().join(name)).expect("create XDG directory");
    }
    std::fs::write(
        config_dir.join("early.lua"),
        r#"
smelt.cli.register_flag({
  name = "startup-model",
  kind = "string",
})
"#,
    )
    .expect("write early.lua");
    let ready_path = serde_json::to_string(ready_marker.to_str().unwrap()).unwrap();
    std::fs::write(
        config_dir.join("init.lua"),
        format!(
            r#"
smelt.settings.autoupgrade = "off"
local model = assert(smelt.cli.get("startup-model"))
smelt.provider.register("dynamic", {{
  type = "openai-compatible",
  api_base = "http://127.0.0.1:9/v1",
  models = {{ model }},
}})
smelt.events.on("ready", function(ctx)
  local ok, err = smelt.fs.write({ready_path}, ctx.kind)
  assert(ok, err)
end)
"#
        ),
    )
    .expect("write init.lua");

    let mut command = Command::new(env!("CARGO_BIN_EXE_smelt"));
    command
        .args(["--startup-model", "selected-model", "--ephemeral"])
        .current_dir(root.path())
        .env("HOME", root.path().join("home"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_STATE_HOME", root.path().join("state"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1");
    let (mut master, mut process) = spawn_in_pty(command);
    let deadline = smelt_test_support::wait::deadline();
    let mut captured = Vec::new();

    loop {
        drain_pty(&mut master, &mut captured);
        let selected_model_rendered = contains(&captured, b"dynamic/selected-model");
        let ready_kind = std::fs::read_to_string(&ready_marker).ok();
        if selected_model_rendered && ready_kind.as_deref() == Some("launch") {
            break;
        }
        if let Some(status) = process.child.try_wait().expect("inspect smelt process") {
            panic!(
                "smelt exited before dynamic startup completed ({status}):\n{}",
                String::from_utf8_lossy(&captured)
            );
        }
        assert!(
            Instant::now() < deadline,
            "dynamic Lua flag was not applied before the first frame:\n{}",
            String::from_utf8_lossy(&captured)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn the_first_frame_of_a_new_session_shows_no_work() {
    let root = tempfile::tempdir().expect("temporary runtime root");
    let config_dir = root.path().join("config/smelt");
    std::fs::create_dir_all(&config_dir).expect("create config directory");
    std::fs::write(
        config_dir.join("init.lua"),
        r#"
smelt.settings.autoupgrade = "off"
smelt.provider.register("local", {
  type = "openai-compatible",
  api_base = "http://127.0.0.1:9/v1",
  models = { "test-model" },
})
"#,
    )
    .expect("write init.lua");

    let mut command = isolated_smelt_command(root.path());
    command.env("TERM", "xterm-256color");
    let (mut master, _process) = spawn_in_pty(command);
    let deadline = smelt_test_support::wait::deadline();
    let mut captured = Vec::new();
    // The bar above the prompt draws its work indicator left of the model.
    while !contains(&captured, b"local/test-model") {
        assert!(
            Instant::now() < deadline,
            "no frame shows the model:\n{}",
            String::from_utf8_lossy(&captured)
        );
        std::thread::sleep(Duration::from_millis(10));
        drain_pty(&mut master, &mut captured);
    }
    assert!(
        !contains(&captured, "●".as_bytes()),
        "an idle session shows a work indicator:\n{}",
        String::from_utf8_lossy(&captured)
    );
}

/// Runs `command` in a terminal until it exits successfully.
fn run_in_pty_until_exit(command: Command) {
    let (mut master, mut process) = spawn_in_pty(command);
    let deadline = smelt_test_support::wait::deadline();
    let mut captured = Vec::new();
    loop {
        drain_pty(&mut master, &mut captured);
        if let Some(status) = process.child.try_wait().unwrap() {
            assert!(
                status.success(),
                "smelt exited with {status}: {}",
                String::from_utf8_lossy(&captured)
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "restart timed out: {}",
            String::from_utf8_lossy(&captured)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn interactive_restart_keeps_explicit_flags_and_current_selections() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("profile");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        config.join("early.lua"),
        r#"
smelt.cli.register_flag({ name = "theme", long = "ui-theme", kind = "string", default = "new" })
"#,
    )
    .unwrap();
    std::fs::write(
        config.join("init.lua"),
        r#"
smelt.settings.autoupgrade = "off"
smelt.settings.vim = true
if not smelt.frontend.runs_session() then return end
smelt.events.on("ready", function()
  if not smelt.fs.read("started") then
    assert(smelt.fs.write("started", "yes"))
    smelt.mode.set("write")
    smelt.restart()
    return
  end
  assert(smelt.fs.write("restarted", table.concat({
    smelt.signal.get("mode"), smelt.signal.get("model"),
    tostring(smelt.signal.get("settings_vim")), smelt.cli.get("theme"), tostring(_G.snippet),
  }, ":")))
  smelt.quit()
end)
"#,
    )
    .unwrap();
    let mut command = isolated_smelt_command(root.path());
    command.env("TERM", "xterm-256color").args([
        "--config",
        "profile",
        "--lua",
        "_G.snippet = 42",
        "--ui-theme=old",
        "--api-base=http://127.0.0.1:9/v1",
        "-m",
        "local",
        "--mode=read",
        "--set=vim=true",
        "--set",
        "vim=false",
    ]);
    run_in_pty_until_exit(command);
    assert_eq!(
        std::fs::read_to_string(root.path().join("restarted")).unwrap(),
        "write:@direct/local:false:old:42"
    );
}

#[test]
fn interactive_restart_keeps_unsent_text_and_runs_servers_again() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("profile");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        config.join("init.lua"),
        r#"
smelt.settings.autoupgrade = "off"
local function starts() return select(2, (smelt.fs.read("starts") or ""):gsub("\n", "")) end
local function wait_for_starts(n)
  while starts() < n do smelt.sleep(10) end
end
if smelt.frontend.runs_session() then return end
smelt.events.on("session_started", function()
  smelt.spawn(function()
    local jobs = smelt.process.list()
    local at_start = table.concat({ #jobs, jobs[1] and jobs[1].id or "", smelt.prompt.text() }, ":")
    if not smelt.fs.read("starts") then
      smelt.prompt.set_text("stashed")
      smelt.prompt.stash()
      smelt.prompt.set_text("draft é")
      smelt.process.spawn_bg("echo up >> starts; exec sleep 60", { notify_on_completion = false })
      wait_for_starts(1)
      smelt.fs.write("before", smelt.process.list()[1].id)
      smelt.restart()
      return
    end
    wait_for_starts(2)
    smelt.prompt.set_text("")
    smelt.prompt.unstash()
    smelt.fs.write("after", at_start .. ":" .. smelt.prompt.text())
    smelt.quit()
  end)
end)
"#,
    )
    .unwrap();
    let mut command = isolated_smelt_command(root.path());
    command.env("TERM", "xterm-256color").args([
        "--config",
        "profile",
        "--api-base=http://127.0.0.1:9/v1",
        "-m",
        "local",
    ]);
    run_in_pty_until_exit(command);
    let read = |name: &str| std::fs::read_to_string(root.path().join(name)).unwrap();
    assert_eq!(
        read("after"),
        format!("1:{}:draft é:stashed", read("before"))
    );
}

#[test]
fn resumed_session_loads_project_lua_in_generation_zero() {
    let root = tempfile::tempdir().expect("temporary runtime root");
    let home = root.path().join("home");
    let config_home = root.path().join("config");
    let state_home = root.path().join("state");
    let cache_home = root.path().join("cache");
    let data_home = root.path().join("data");
    let initial_cwd = root.path().join("initial");
    let restored_cwd = root.path().join("restored");
    let ready = ["ui", "session"].map(|half| root.path().join(half));
    for path in [
        &home,
        &config_home,
        &state_home,
        &cache_home,
        &data_home,
        &initial_cwd,
        &restored_cwd,
        &config_home.join("smelt"),
        &restored_cwd.join(".smelt"),
    ] {
        std::fs::create_dir_all(path).expect("create startup runtime directory");
    }

    std::fs::write(
        config_home.join("smelt/init.lua"),
        r#"
smelt.settings.autoupgrade = "off"
smelt.provider.register("local", {
  type = "openai-compatible",
  api_base = "http://127.0.0.1:9/v1",
  models = { "test-model" },
})
"#,
    )
    .expect("write global config");
    let ready_dir = serde_json::to_string(root.path().to_str().unwrap()).unwrap();
    std::fs::write(
        restored_cwd.join(".smelt/init.lua"),
        format!(
            r#"
smelt.events.on("ready", function(ctx)
  local half = smelt.frontend.runs_session() and "session" or "ui"
  local path = {ready_dir} .. "/" .. half
  local ok, err = smelt.fs.write(path, (smelt.fs.read(path) or "") .. ctx.kind .. "\n")
  assert(ok, err)
end)
"#
        ),
    )
    .expect("write restored project config");
    smelt_core::trust::TrustStore::new(state_home.join("smelt"))
        .mark_trusted(&restored_cwd)
        .expect("trust restored project");

    let session_id = "a100000000000000000000000000000000000000000000000000000000000001";
    let transcript_marker = "canonical resume startup marker";
    let mut session = smelt_session::Session::new(1, restored_cwd.clone());
    session.id = session_id.to_string();
    session
        .history
        .push(protocol::HistoryItem::user(protocol::Content::text(
            transcript_marker,
        )));
    let state_root = state_home.join("smelt");
    let mut transcript = smelt_transcript::content::transcript::Transcript::new();
    transcript.push(smelt_core::Block::Text {
        content: transcript_marker.into(),
    });
    commit_session_fixture(&state_root, &session, &transcript.history);

    let mut command = Command::new(env!("CARGO_BIN_EXE_smelt"));
    command
        .args(["--resume", session_id])
        .current_dir(&initial_cwd)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_STATE_HOME", &state_home)
        .env("XDG_CACHE_HOME", &cache_home)
        .env("XDG_DATA_HOME", &data_home)
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1");
    let (mut master, mut process) = spawn_in_pty(command);
    let deadline = smelt_test_support::wait::deadline();
    let mut captured = Vec::new();

    loop {
        drain_pty(&mut master, &mut captured);
        let mut terminal = pty_terminal();
        terminal.process(&captured);
        let session_rendered = terminal.screen().contents().contains(transcript_marker);
        if session_rendered && ready.iter().all(|path| path.exists()) {
            break;
        }
        if let Some(status) = process.child.try_wait().expect("inspect smelt process") {
            panic!(
                "smelt exited before canonical resume completed ({status}):\n{}",
                String::from_utf8_lossy(&captured)
            );
        }
        assert!(
            Instant::now() < deadline,
            "canonical resume did not finish ({:?}):\n{}",
            ready.each_ref().map(|path| path.exists()),
            String::from_utf8_lossy(&captured)
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    for path in ready {
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "launch\n",
            "restored project Lua must load once in generation zero: {path:?}"
        );
    }
    #[cfg(target_os = "linux")]
    assert_eq!(
        std::fs::read_link(format!("/proc/{}/cwd", process.child.id())).expect("process cwd"),
        restored_cwd
    );
}

#[test]
fn program_resume_tracks_each_panes_session_and_only_clears_on_user_quit() {
    use sha2::{Digest, Sha256};

    const OSC: &str = "\x1b]7577;";
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config/smelt");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("init.lua"),
        r#"
smelt.settings.autoupgrade = "off"
smelt.provider.register("local", {
  type = "openai-compatible",
  api_base = "http://127.0.0.1:9/v1",
  models = { "test-model" },
})
"#,
    )
    .unwrap();
    let state = root.path().join("state");
    let cwd = root.path().canonicalize().unwrap();
    let mut session = smelt_session::Session::new(1, cwd.clone());
    session
        .history
        .push(protocol::HistoryItem::user(protocol::Content::text(
            "resume fixture",
        )));
    let mut transcript = smelt_transcript::content::transcript::Transcript::new();
    transcript.push(smelt_core::Block::Text {
        content: "resume fixture".into(),
    });
    // `smelt` on `PATH` runs this binary, so the report names it plainly.
    let bin_dir = std::path::Path::new(env!("CARGO_BIN_EXE_smelt"))
        .parent()
        .unwrap();
    let path = std::env::join_paths(std::iter::once(bin_dir.to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    let panes = [
        ("a", "YWFh", "YQ==", "test-pty-token-0123456789", None),
        (
            "b",
            "YmJi",
            "Yg==",
            "test-pty-token-9876543210",
            Some(libc::SIGTERM),
        ),
        (
            "c",
            "Y2Nj",
            "Yw==",
            "test-pty-token-5678901234",
            Some(libc::SIGHUP),
        ),
    ]
    .map(
        |(hex_digit, encoded_triplet, encoded_tail, token, signal)| {
            session.id = hex_digit.repeat(64);
            commit_session_fixture(&state.join("smelt"), &session, &transcript.history);
            let mut command = Command::new(env!("CARGO_BIN_EXE_smelt"));
            command
                .args(["--resume", &session.id])
                .current_dir(&cwd)
                .env("HOME", root.path().join("home"))
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_STATE_HOME", &state)
                .env("XDG_CACHE_HOME", root.path().join("cache"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("TERM", "xterm-256color")
                .env("PATH", &path)
                .env("OSC7577_TOKEN", token);
            let (master, process) = spawn_in_pty(command);
            let expected_argv = format!(
                "c21lbHQ=,LS1yZXN1bWU=,{}{encoded_tail}",
                encoded_triplet.repeat(21)
            );
            (master, process, expected_argv, token, signal)
        },
    );

    let panes = panes.map(|(mut master, mut process, expected_argv, token, signal)| {
        let deadline = smelt_test_support::wait::deadline();
        let mut output = Vec::new();
        loop {
            drain_pty(&mut master, &mut output);
            let text = String::from_utf8_lossy(&output);
            if text
                .split_once(OSC)
                .is_some_and(|(_, after)| after.contains("\x1b\\"))
            {
                break;
            }
            assert!(process.child.try_wait().unwrap().is_none(), "{text}");
            assert!(
                Instant::now() < deadline,
                "no program resume report: {text}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        (master, process, output, expected_argv, token, signal)
    });

    for (mut master, mut process, mut output, expected_argv, token, signal) in panes {
        let pid = process.child.id();
        match signal {
            None => master.write_all(b"/quit\r").unwrap(),
            Some(signal) => assert_eq!(unsafe { libc::kill(pid as i32, signal) }, 0),
        }
        let deadline = smelt_test_support::wait::deadline();
        loop {
            drain_pty(&mut master, &mut output);
            if let Some(status) = process.child.try_wait().unwrap() {
                assert!(status.success(), "smelt exited with {status}");
                drain_pty(&mut master, &mut output);
                break;
            }
            assert!(Instant::now() < deadline, "smelt did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }

        let text = String::from_utf8_lossy(&output);
        assert!(!text.contains(token));
        let reports: Vec<_> = text
            .split(OSC)
            .skip(1)
            .map(|rest| {
                let (payload, _) = rest.split_once("\x1b\\").unwrap();
                let (body, mac) = payload.rsplit_once(":mac=").unwrap();
                let computed = Sha256::digest(format!("{body}:{token}"));
                let computed: String = computed.iter().map(|byte| format!("{byte:02x}")).collect();
                assert_eq!(mac, computed);
                assert!(body.starts_with(&format!("pid={pid}:time=")));
                body
            })
            .collect();
        assert_eq!(reports.len(), if signal.is_none() { 2 } else { 1 });
        assert!(reports[0].contains(&format!(":argv={expected_argv}:cwd=")));
        if signal.is_none() {
            assert!(reports[1].ends_with(":clear=1"));
        }
    }
}

/// Each evaluation of the config fails with its own random token, so an
/// evaluation in a second, fresh Lua state shows as a second message.
#[test]
fn each_part_evaluates_a_config_with_an_error_once() {
    let root = tempfile::tempdir().expect("temporary runtime root");
    let config_dir = root.path().join(".config/smelt");
    std::fs::create_dir_all(&config_dir).expect("create config directory");
    for name in ["state", "cache", "data"] {
        std::fs::create_dir(root.path().join(name)).expect("create XDG directory");
    }
    std::fs::write(
        config_dir.join("init.lua"),
        "local part = smelt.frontend.shows_ui() and 'ui' or 'session'\n\
         error('<' .. part .. '-' .. math.random(1, 1 << 40) .. '>', 0)\n",
    )
    .expect("write init.lua");

    let mut command = Command::new(env!("CARGO_BIN_EXE_smelt"));
    command
        .arg("--ephemeral")
        .current_dir(root.path())
        .env("HOME", root.path())
        .env("XDG_CONFIG_HOME", root.path().join(".config"))
        .env("XDG_STATE_HOME", root.path().join("state"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1");
    let (mut master, mut process) = spawn_in_pty(command);
    let mut input = master.try_clone().unwrap();
    let mut captured = Vec::new();
    let mut terminal = pty_terminal();
    let deadline = smelt_test_support::wait::deadline();
    let mut wait_for = |shows: &dyn Fn(&str) -> bool| loop {
        let before = captured.len();
        drain_pty(&mut master, &mut captured);
        terminal.process(&captured[before..]);
        let screen = terminal.screen().contents();
        if shows(&screen) {
            return screen;
        }
        if let Some(status) = process.child.try_wait().expect("inspect smelt process") {
            panic!("smelt exited before it showed the config error ({status}):\n{screen}");
        }
        assert!(
            Instant::now() < deadline,
            "smelt did not show the config error:\n{screen}"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    wait_for(&|screen| screen.contains("lua launch"));
    // Leave time for a second evaluation, such as a reload.
    std::thread::sleep(Duration::from_secs(1));
    input.write_all(b"/messages\r").unwrap();
    let screen = wait_for(&|screen| {
        screen.contains("─ messages ") && screen.contains("<ui-") && screen.contains("<session-")
    });
    // The rows, and the whole text of the selected one.
    let evaluations = |part: &str| {
        let of_part = screen.split('<').filter(|text| text.starts_with(part));
        let texts = of_part.filter_map(|text| text.split_once('>'));
        texts
            .map(|(text, _)| text)
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    };
    assert_eq!((evaluations("ui"), evaluations("session")), (1, 1));
}

#[test]
fn graceful_interactive_exit_fires_unload_once() {
    let root = tempfile::tempdir().expect("temporary runtime root");
    let config_dir = root.path().join("config/smelt");
    let shutdown_marker = root.path().join("shutdown-calls");
    std::fs::create_dir_all(&config_dir).expect("create config directory");
    for name in ["home", "state", "cache", "data"] {
        std::fs::create_dir(root.path().join(name)).expect("create XDG directory");
    }
    let marker_path = serde_json::to_string(shutdown_marker.to_str().unwrap()).unwrap();
    std::fs::write(
        config_dir.join("init.lua"),
        format!(
            r#"
smelt.settings.autoupgrade = "off"
smelt.events.on("unload", function(ctx)
  if ctx.kind ~= "exit" then return end
  local previous = smelt.fs.read({marker_path}) or ""
  local call = tostring(smelt.session.id() ~= "") .. ":" .. tostring(smelt.session.resume_argv()) .. "\n"
  local ok, err = smelt.fs.write({marker_path}, previous .. call)
  assert(ok, err)
end)
"#
        ),
    )
    .expect("write init.lua");

    let mut command = Command::new(env!("CARGO_BIN_EXE_smelt"));
    command
        .arg("--ephemeral")
        .current_dir(root.path())
        .env("HOME", root.path().join("home"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_STATE_HOME", root.path().join("state"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1");
    let (mut master, mut process) = spawn_in_pty(command);
    let deadline = smelt_test_support::wait::deadline();
    let mut captured = Vec::new();

    loop {
        drain_pty(&mut master, &mut captured);
        if contains(&captured, b"\x1b[?1049h") && contains(&captured, b"commands") {
            break;
        }
        if let Some(status) = process.child.try_wait().expect("inspect smelt process") {
            panic!(
                "smelt exited before its first frame ({status}):\n{}",
                String::from_utf8_lossy(&captured)
            );
        }
        assert!(
            Instant::now() < deadline,
            "smelt did not render before graceful-exit test timeout:\n{}",
            String::from_utf8_lossy(&captured)
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    master.write_all(b"\x03\x03").expect("send Ctrl-C to smelt");
    let exit_deadline = smelt_test_support::wait::deadline();
    let status = loop {
        drain_pty(&mut master, &mut captured);
        if let Some(status) = process.child.try_wait().expect("inspect smelt shutdown") {
            break status;
        }
        assert!(
            Instant::now() < exit_deadline,
            "smelt did not exit gracefully:\n{}",
            String::from_utf8_lossy(&captured)
        );
        std::thread::sleep(Duration::from_millis(10));
    };

    assert!(status.success(), "smelt exited with {status}");
    assert!(
        contains(&captured, b"\x1b[?1049l"),
        "smelt did not restore the terminal:\n{}",
        String::from_utf8_lossy(&captured)
    );
    assert_eq!(
        std::fs::read_to_string(shutdown_marker).expect("shutdown marker"),
        "true:nil\n",
        "exit-time unload must fire exactly once and read the final session"
    );
}

#[derive(Clone, Copy)]
struct LifecycleSample {
    first_frame: Option<Duration>,
    ready: Duration,
    shutdown: Duration,
    terminal_restored: Option<Duration>,
    peak_rss_kib: u64,
}

/// The fixture's logged copy of smelt's reply to control request `request_id`.
/// smelt can render the outcome of a reply (a denied turn shows
/// "interrupted") before the fixture reads and logs it, so wait for it.
fn logged_reply(log: &Path, request_id: &str, deadline: Instant) -> serde_json::Value {
    loop {
        let calls = std::fs::read_to_string(log).unwrap_or_default();
        if let Some(reply) = calls
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|call| call["response"]["request_id"] == request_id)
        {
            return reply;
        }
        assert!(
            Instant::now() < deadline,
            "the fixture never logged a reply to {request_id}:\n{calls}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn drain_pty(master: &mut File, captured: &mut Vec<u8>) {
    // Ends smelt's color queries, whichever colors they ask for.
    const STATUS_QUERY: &[u8] = b"\x1b[5n";
    const DARK_BACKGROUND_RESPONSE: &[u8] = b"\x1b]11;rgb:0000/0000/0000\x1b\\\x1b[0n";

    let mut buffer = [0_u8; 64 * 1024];
    loop {
        match master.read(&mut buffer) {
            Ok(0) => return,
            Ok(read) => {
                let output = &buffer[..read];
                let previous_len = captured.len();
                captured.extend_from_slice(output);
                let query_start = previous_len.saturating_sub(STATUS_QUERY.len().saturating_sub(1));
                // A real terminal answers this probe immediately. Search across
                // read boundaries so the harness cannot accidentally trigger
                // background detection's 100 ms fallback.
                if contains(&captured[query_start..], STATUS_QUERY) {
                    master
                        .write_all(DARK_BACKGROUND_RESPONSE)
                        .expect("answer terminal background query");
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => return,
            Err(error) if error.raw_os_error() == Some(libc::EIO) => return,
            Err(error) => panic!("read smelt PTY: {error}"),
        }
    }
}

#[cfg(target_os = "linux")]
fn process_rss_kib(pid: u32) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    status
        .lines()
        .find_map(|line| {
            line.strip_prefix("VmRSS:")?
                .split_ascii_whitespace()
                .next()?
                .parse()
                .ok()
        })
        .unwrap_or(0)
}

#[cfg(not(target_os = "linux"))]
fn process_rss_kib(_pid: u32) -> u64 {
    0
}

/// Report the lifecycle of one `case` through the shared bench records.
fn record_lifecycle(case: &str, samples: &[LifecycleSample]) {
    use smelt_test_support::bench;

    let record = |metric, durations: Vec<Duration>| {
        if !durations.is_empty() {
            bench::record_durations("lifecycle", case, metric, &durations);
        }
    };
    record(
        "first_frame",
        samples.iter().filter_map(|s| s.first_frame).collect(),
    );
    record("ready", samples.iter().map(|s| s.ready).collect());
    record("shutdown", samples.iter().map(|s| s.shutdown).collect());
    record(
        "terminal_restored",
        samples.iter().filter_map(|s| s.terminal_restored).collect(),
    );
    let peak_rss: Vec<_> = samples
        .iter()
        .map(|sample| sample.peak_rss_kib as f64 / 1024.0)
        .collect();
    bench::record("lifecycle", case, "peak_rss", "MiB", &peak_rss);
}

fn copy_fixture_directory(source: &Path, destination: &Path) {
    std::fs::create_dir_all(destination).expect("create benchmark fixture destination");
    for entry in std::fs::read_dir(source).expect("read benchmark fixture directory") {
        let entry = entry.expect("read benchmark fixture entry");
        let file_type = entry.file_type().expect("read benchmark fixture file type");
        let target = destination.join(entry.file_name());
        if file_type.is_dir() {
            copy_fixture_directory(&entry.path(), &target);
        } else {
            assert!(
                file_type.is_file(),
                "benchmark fixtures cannot contain symlinks"
            );
            std::fs::copy(entry.path(), target).expect("copy benchmark fixture file");
        }
    }
}

struct LifecycleBenchmark<'a> {
    binary: &'a Path,
    fixture: Option<&'a Path>,
    session_id: Option<&'a str>,
    config: &'a Path,
    first_frame_marker: &'a [u8],
    ready_marker: &'a [u8],
    timeout: Duration,
}

impl LifecycleBenchmark<'_> {
    fn run_sample(&self, root: &Path) -> LifecycleSample {
        let state_home = root.join("state");
        for name in ["home", "config", "cache", "data"] {
            std::fs::create_dir_all(root.join(name)).expect("create benchmark runtime directory");
        }
        if let Some(fixture) = self.fixture {
            copy_fixture_directory(fixture, &state_home.join("smelt"));
        }

        let mut command = Command::new(self.binary);
        command.args([
            "--config",
            self.config.to_str().expect("UTF-8 benchmark config path"),
        ]);
        if std::env::var_os("SMELT_LIFECYCLE_BENCH_PROFILE").is_some() {
            command.arg("--bench");
        }
        if let Some(session_id) = self.session_id {
            command.args(["--resume", session_id]);
        }
        command
            .current_dir(root)
            .env("HOME", root.join("home"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_STATE_HOME", &state_home)
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("TERM", "xterm-256color")
            .env("NO_COLOR", "1");
        let started = Instant::now();
        let (mut master, mut process) = spawn_in_pty(command);
        let mut captured = Vec::new();
        let mut first_frame = None;
        let mut peak_rss_kib = 0;
        let ready = loop {
            drain_pty(&mut master, &mut captured);
            if first_frame.is_none() && contains(&captured, self.first_frame_marker) {
                first_frame = Some(started.elapsed());
            }
            if contains(&captured, self.ready_marker) {
                break started.elapsed();
            }
            peak_rss_kib = peak_rss_kib.max(process_rss_kib(process.child.id()));
            if let Some(status) = process.child.try_wait().expect("inspect smelt process") {
                panic!(
                    "smelt exited before lifecycle ready marker ({status}):\n{}",
                    String::from_utf8_lossy(&captured)
                );
            }
            assert!(
                started.elapsed() < self.timeout,
                "smelt lifecycle ready marker was not rendered within {:?}:\n{}",
                self.timeout,
                String::from_utf8_lossy(&captured)
            );
            std::thread::sleep(Duration::from_millis(1));
        };

        let settle_until = Instant::now() + Duration::from_millis(250);
        while Instant::now() < settle_until {
            drain_pty(&mut master, &mut captured);
            peak_rss_kib = peak_rss_kib.max(process_rss_kib(process.child.id()));
            assert!(
                process
                    .child
                    .try_wait()
                    .expect("inspect smelt process")
                    .is_none(),
                "smelt exited while lifecycle benchmark was settling"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        let quit_offset = captured.len();
        let quit_started = Instant::now();
        let mut terminal_restored = None;
        master.write_all(b"\x03\x03").expect("send Ctrl-C to smelt");
        let status = loop {
            drain_pty(&mut master, &mut captured);
            if terminal_restored.is_none() && contains(&captured[quit_offset..], b"\x1b[?1049l") {
                terminal_restored = Some(quit_started.elapsed());
            }
            peak_rss_kib = peak_rss_kib.max(process_rss_kib(process.child.id()));
            if let Some(status) = process.child.try_wait().expect("inspect smelt shutdown") {
                break status;
            }
            assert!(
                quit_started.elapsed() < self.timeout,
                "smelt did not shut down within {:?}",
                self.timeout
            );
            std::thread::sleep(Duration::from_millis(1));
        };
        let shutdown = quit_started.elapsed();
        assert!(
            status.success(),
            "smelt lifecycle benchmark exited {status}"
        );
        drain_pty(&mut master, &mut captured);
        if terminal_restored.is_none() && contains(&captured[quit_offset..], b"\x1b[?1049l") {
            terminal_restored = Some(shutdown);
        }
        if let Some(capture_dir) = std::env::var_os("SMELT_LIFECYCLE_BENCH_CAPTURE_DIR") {
            let capture_dir = std::path::PathBuf::from(capture_dir);
            std::fs::create_dir_all(&capture_dir).expect("create lifecycle capture directory");
            let run = root
                .file_name()
                .and_then(|name| name.to_str())
                .expect("lifecycle run directory requires a UTF-8 name");
            std::fs::write(capture_dir.join(format!("{run}.terminal.bin")), &captured)
                .expect("write lifecycle terminal capture");
        }

        LifecycleSample {
            first_frame,
            ready,
            shutdown,
            terminal_restored,
            peak_rss_kib,
        }
    }
}

#[test]
#[ignore = "manual PTY lifecycle benchmark; see docs/benchmarks.md"]
fn interactive_lifecycle_benchmark_suite() {
    let target = std::env::var_os("SMELT_LIFECYCLE_BENCH_TARGET")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_BIN_EXE_smelt")));
    assert!(target.is_file(), "benchmark target must be a smelt binary");
    let fixture = std::env::var_os("SMELT_LIFECYCLE_BENCH_FIXTURE").map(std::path::PathBuf::from);
    let session_id = fixture.as_ref().map(|_| {
        std::env::var("SMELT_LIFECYCLE_BENCH_SESSION_ID")
            .expect("SMELT_LIFECYCLE_BENCH_SESSION_ID must identify a session in the fixture")
    });
    let fixture_database =
        fixture
            .as_ref()
            .zip(session_id.as_deref())
            .map(|(fixture, session_id)| {
                let store = smelt_store::Store::new(fixture);
                store
                    .reader(session_id)
                    .expect("open benchmark session fixture");
                store.database_path()
            });
    let fixture_database_before = fixture_database
        .as_ref()
        .map(|database| std::fs::read(database).expect("read benchmark fixture"));
    let ready_marker = std::env::var("SMELT_LIFECYCLE_BENCH_READY_TEXT")
        .expect("SMELT_LIFECYCLE_BENCH_READY_TEXT must identify loaded transcript content");
    assert!(
        !ready_marker.is_empty(),
        "SMELT_LIFECYCLE_BENCH_READY_TEXT must not be empty"
    );
    let first_frame_marker = std::env::var("SMELT_LIFECYCLE_BENCH_FIRST_FRAME_TEXT")
        .unwrap_or_else(|_| "local/test-model".to_string());
    assert!(
        !first_frame_marker.is_empty(),
        "SMELT_LIFECYCLE_BENCH_FIRST_FRAME_TEXT must not be empty"
    );
    let runs = std::env::var("SMELT_LIFECYCLE_BENCH_RUNS")
        .ok()
        .and_then(|runs| runs.parse::<usize>().ok())
        .unwrap_or(10)
        .max(1);
    let timeout = Duration::from_secs(
        std::env::var("SMELT_LIFECYCLE_BENCH_TIMEOUT_SECS")
            .ok()
            .and_then(|seconds| seconds.parse::<u64>().ok())
            .unwrap_or(30),
    );

    let root = tempfile::tempdir().expect("create lifecycle benchmark root");
    let config = root.path().join("init.lua");
    std::fs::write(
        &config,
        r#"smelt.settings.autoupgrade = "off"
smelt.provider.register("local", {
  type = "openai-compatible",
  api_base = "http://127.0.0.1:9/v1",
  models = { "test-model" },
})
"#,
    )
    .expect("write lifecycle benchmark config");
    let benchmark = LifecycleBenchmark {
        binary: &target,
        fixture: fixture.as_deref(),
        session_id: session_id.as_deref(),
        config: &config,
        first_frame_marker: first_frame_marker.as_bytes(),
        ready_marker: ready_marker.as_bytes(),
        timeout,
    };

    let warm_cache = std::env::var_os("SMELT_LIFECYCLE_BENCH_WARM_CACHE").is_some();
    assert!(
        !warm_cache || fixture.is_none(),
        "warm-cache runs require a fresh session"
    );
    let mut samples = Vec::with_capacity(runs);
    for run in 1..=runs {
        let run_root = root.path().join(format!("run-{run:03}"));
        if warm_cache {
            benchmark.run_sample(&run_root);
        }
        let sample = benchmark.run_sample(&run_root);
        std::fs::remove_dir_all(run_root).expect("remove lifecycle benchmark run directory");
        samples.push(sample);
    }

    record_lifecycle(session_id.as_deref().unwrap_or("fresh"), &samples);
    if let (Some(database), Some(before)) = (&fixture_database, fixture_database_before) {
        assert_eq!(
            std::fs::read(database).expect("reread benchmark fixture"),
            before,
            "lifecycle benchmark must not mutate its source fixture"
        );
    }
}

/// What a headless run prints that loaded its config and then refused the
/// message of [`run_headless_config`].
const HEADLESS_CONFIG_LOADED: &str = "error: \"/config-loaded\" requires interactive mode\n";

/// Runs headless with `source` in its config, without a request to a model.
fn run_headless_config(source: &str) -> std::process::Output {
    let home = tempfile::tempdir().expect("temporary headless home");
    let config = home.path().join("init.lua");
    std::fs::write(
        &config,
        format!(
            r#"smelt.provider.register("test", {{
  type = "openai-compatible",
  api_base = "http://127.0.0.1:9/v1",
  api_key_env = "SMELT_HEADLESS_TEST_KEY",
  models = {{ "test-model" }},
}})
{source}
"#
        ),
    )
    .expect("write headless config");
    isolated_smelt_command(home.path())
        .env("SMELT_HEADLESS_TEST_KEY", "test-only")
        .args([
            "--headless",
            "--color",
            "never",
            "--model",
            "test/test-model",
            "--config",
        ])
        .arg(config)
        .arg("/config-loaded")
        .stdin(Stdio::null())
        .output()
        .expect("run headless CLI")
}

#[derive(Clone, Copy)]
enum StreamEnding {
    Eof,
    NetworkFailure,
    NetworkFailures { first: usize, count: usize },
    Cancel,
    CancelDuringRetry,
}

struct StreamingTrial {
    status: std::process::ExitStatus,
    events: Vec<serde_json::Value>,
    requests: usize,
    request_bodies: Vec<serde_json::Value>,
    tool_effect: Option<String>,
    stdout: String,
    stderr: String,
}

fn run_headless_stream(bodies: &[String], ending: StreamEnding) -> StreamingTrial {
    run_headless_stream_with_model(bodies, ending, "\"test-model\"")
}

fn run_headless_stream_with_model(
    bodies: &[String],
    ending: StreamEnding,
    model: &str,
) -> StreamingTrial {
    run_headless_stream_with_options(bodies, ending, model, "json", "openai-compatible")
}

fn run_headless_stream_with_options(
    bodies: &[String],
    ending: StreamEnding,
    model: &str,
    format: &str,
    provider_type: &str,
) -> StreamingTrial {
    run_headless_stream_with_launch(
        bodies,
        ending,
        model,
        format,
        provider_type,
        |_, command| {
            command.arg("exercise the stream");
        },
    )
}

fn run_headless_stream_with_launch(
    bodies: &[String],
    ending: StreamEnding,
    model: &str,
    format: &str,
    provider_type: &str,
    launch: impl FnOnce(&Path, &mut Command),
) -> StreamingTrial {
    let home = tempfile::tempdir().unwrap();
    run_headless_stream_in(
        home.path(),
        bodies,
        ending,
        &format!("models = {{ {model} }}"),
        format,
        provider_type,
        launch,
    )
}

/// Runs headless against a scripted provider, with state under `home`.
fn run_headless_stream_in(
    home: &Path,
    bodies: &[String],
    ending: StreamEnding,
    provider_fields: &str,
    format: &str,
    provider_type: &str,
    launch: impl FnOnce(&Path, &mut Command),
) -> StreamingTrial {
    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    provider.set_nonblocking(true).unwrap();
    let config = home.join("init.lua");
    std::fs::write(
        &config,
        format!(
            r#"
smelt.settings.autoupgrade = "off"
smelt.settings.auto_continue = "off"
smelt.provider.register("test", {{
  type = "{provider_type}",
  api_base = "http://{}/v1",
  api_key_env = "SMELT_STREAM_TEST_KEY",
  {provider_fields},
}})
smelt.tools.register({{
  name = "stream_probe",
  description = "Record a test side effect",
  access = "read",
  parameters = {{ type = "object", properties = {{ value = {{ type = "string" }} }} }},
  execute = function(args)
    local recorded = smelt.fs.read("tool-executed") or ""
    assert(smelt.fs.write("tool-executed", recorded .. (args.value or "missing")))
    return {{ content = "recorded" }}
  end,
}})
"#,
            provider.local_addr().unwrap()
        ),
    )
    .unwrap();
    let stdout = home.join("events.jsonl");
    let stderr = home.join("stderr");
    let mut command = isolated_smelt_command(home);
    if matches!(ending, StreamEnding::CancelDuringRetry) {
        // The cancel must land inside the first backoff wait.
        command.env("SMELT_RETRY_BASE_DELAY_MS", "30000");
    }
    command
        .env("SMELT_STREAM_TEST_KEY", "test-only")
        .args([
            "--headless",
            "--format",
            format,
            "--color",
            "never",
            "--model",
            "test/test-model",
            "--config",
        ])
        .arg(config)
        .stdin(Stdio::null())
        .stdout(File::create(&stdout).unwrap())
        .stderr(File::create(&stderr).unwrap())
        .process_group(0);
    launch(home, &mut command);
    let child = command.spawn().unwrap();
    let mut process = ChildProcessGroup::new(child);
    let deadline = smelt_test_support::wait::deadline();
    let mut requests = 0;
    let mut request_bodies = Vec::new();
    let mut held_streams = Vec::new();
    let mut cancelled = false;
    let status = loop {
        if let Some(status) = process.child.try_wait().unwrap() {
            break status;
        }
        while let Ok((mut stream, _)) = provider.accept() {
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            // The response is written a byte at a time; without TCP_NODELAY
            // Nagle holds each byte until the client's delayed ACK arrives.
            stream.set_nodelay(true).unwrap();
            let Some(request_body) = read_chat_request(&mut stream) else {
                continue;
            };
            request_bodies.push(serde_json::from_slice(&request_body).unwrap());
            let body = &bodies[requests.min(bodies.len() - 1)];
            requests += 1;
            assert!(requests <= bodies.len() + 5, "unexpected retries");
            let network_failure = match ending {
                StreamEnding::NetworkFailures { first, count } => {
                    (first..first + count).contains(&requests)
                }
                StreamEnding::NetworkFailure
                | StreamEnding::Cancel
                | StreamEnding::CancelDuringRetry => requests >= bodies.len(),
                StreamEnding::Eof => false,
            };
            if !network_failure {
                write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len()).unwrap();
                // Small writes exercise arbitrary transport boundaries; decoder tests
                // separately check every split, including mid-codepoint UTF-8.
                for byte in body.as_bytes() {
                    if stream.write_all(&[*byte]).is_err() {
                        break;
                    }
                }
            } else {
                let _ = write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{:x}\r\n{body}\r\n", body.len());
                if matches!(ending, StreamEnding::Cancel) {
                    held_streams.push(stream);
                }
                // Dropping a chunked response without its zero chunk is a transport error.
            }
        }
        if !cancelled && {
            let events = std::fs::read_to_string(&stdout).unwrap();
            match ending {
                // Text mode buffers stdout. The next request proves the tool step finished.
                StreamEnding::Cancel if format == "text" => !held_streams.is_empty(),
                StreamEnding::Cancel => {
                    events.contains("TextDelta") || events.contains("EngineAskDelta")
                }
                StreamEnding::CancelDuringRetry => events.contains("Retrying"),
                _ => false,
            }
        } {
            assert_eq!(unsafe { libc::kill(process.id, libc::SIGINT) }, 0);
            cancelled = true;
        }
        assert!(
            Instant::now() < deadline,
            "headless stream timed out after {requests} requests; events: {}; stderr: {}",
            std::fs::read_to_string(&stdout).unwrap(),
            std::fs::read_to_string(&stderr).unwrap()
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = std::fs::read_to_string(stdout).unwrap();
    let events = if format == "json" {
        stdout
            .lines()
            .map(|line| serde_json::from_str(line).expect("structured CLI event"))
            .collect()
    } else {
        Vec::new()
    };
    StreamingTrial {
        status,
        events,
        requests,
        request_bodies,
        tool_effect: std::fs::read_to_string(home.join("tool-executed")).ok(),
        stdout,
        stderr: std::fs::read_to_string(stderr).unwrap(),
    }
}

/// Reads one request to the scripted provider. Answers a model list request
/// itself; returns a chat request's body.
fn read_chat_request(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut reader = BufReader::new(&mut *stream);
    let mut line = String::new();
    // Model discovery can be cancelled after connecting but before sending a request.
    if reader.read_line(&mut line).unwrap() == 0 {
        return None;
    }
    let post = line.starts_with("POST ");
    let mut length = 0;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse::<u64>().unwrap();
            }
        }
    }
    let mut body = Vec::new();
    reader.take(length).read_to_end(&mut body).unwrap();
    if post {
        return Some(body);
    }
    let models = r#"{"data":[{"id":"test-model","context_window":100000}]}"#;
    // Discovery may also be cancelled after the request was sent, closing the
    // connection before this answer.
    let _ = write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{models}", models.len());
    None
}

fn stream_event(value: serde_json::Value) -> String {
    format!("data: {value}\n\n")
}

fn isolated_smelt_command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_smelt"));
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("SMELT_RETRY_BASE_DELAY_MS", "10")
        .current_dir(home);
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    command
}

#[test]
fn models_lists_configured_keys_and_capabilities() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("init.lua");
    std::fs::write(
        &config,
        r#"
smelt.provider.register("probe", {
  type = "openai-compatible", api_base = "http://127.0.0.1:9/v1",
  models = { "second", { name = "first", supports_reasoning = true, supported_reasoning_efforts = { "low", "high" } } },
})
"#,
    )
    .unwrap();
    let run = |args: &[&str]| {
        let output = isolated_smelt_command(home.path())
            .env("PATH", home.path())
            .arg("--config")
            .arg(&config)
            .arg("models")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(run(&[]), "probe/first\nprobe/second\n");
    let models: serde_json::Value = serde_json::from_str(&run(&["--json"])).unwrap();
    assert_eq!(models[0]["key"], "probe/first");
    assert_eq!(
        models[0]["capabilities"]["reasoning_efforts"],
        serde_json::json!(["low", "high"])
    );
}

fn run_prompt_file_cli(home: &Path, args: &[&str]) -> std::process::Output {
    isolated_smelt_command(home)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run prompt-file CLI")
}

#[test]
fn prompt_file_cli_rejects_conflicting_or_missing_inputs() {
    let home = tempfile::tempdir().unwrap();
    for args in [
        vec!["--headless", "--prompt-file", "prompt.txt", "message"],
        vec!["--headless", "message", "--prompt-file", "prompt.txt"],
        vec!["--headless", "--prompt-file"],
        vec!["--prompt-file", "prompt.txt", "auth"],
    ] {
        let output = run_prompt_file_cli(home.path(), &args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
    }
    for args in [&["--headless"][..], &["--headless", " \n\t"]] {
        let output = run_prompt_file_cli(home.path(), args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(String::from_utf8(output.stderr)
            .unwrap()
            .contains("--headless requires a non-empty message or --prompt-file"));
    }
}

#[test]
fn prompt_file_cli_read_failures_do_not_fall_back_to_prompt_text() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join("directory")).unwrap();
    std::fs::write(home.path().join("invalid.txt"), b"private prompt text\xff").unwrap();
    for path in ["missing.txt", "directory", "invalid.txt", "-"] {
        let output = run_prompt_file_cli(home.path(), &["--headless", "--prompt-file", path]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("failed to read prompt file"), "{stderr}");
        assert!(stderr.contains(path), "{stderr}");
        assert!(!stderr.contains("private prompt text"), "{stderr}");
    }
}

#[test]
fn prompt_file_preserves_large_multiline_utf8_input() {
    let prompt = format!(
        "  --not-a-flag 'quotes' $HOME 界\r\nembedded\0NUL\n{}\n\n",
        "x".repeat(150_000)
    );
    let body = format!(
        "{}{}",
        stream_event(serde_json::json!({"choices": [{"delta": {"content": "done"}}]})),
        stream_finish()
    );
    let trial = run_headless_stream_with_launch(
        &[body],
        StreamEnding::Eof,
        "\"test-model\"",
        "json",
        "openai-compatible",
        |home, command| {
            std::fs::write(home.join("prompt.txt"), &prompt).unwrap();
            command.args(["--prompt-file", "prompt.txt"]);
        },
    );
    assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
    assert_eq!(trial.requests, 1);
    assert!(
        trial.request_bodies[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "user" && message["content"] == prompt),
        "{}",
        trial.request_bodies[0]["messages"]
    );
}

#[test]
fn headless_refuses_a_shell_command_without_asking_the_model() {
    let trial = run_headless_stream_with_launch(
        &[],
        StreamEnding::Eof,
        "\"test-model\"",
        "text",
        "openai-compatible",
        |home, command| {
            let path = home.join("prompt 界.txt");
            std::fs::write(&path, "!printf file-shell\n").unwrap();
            command.arg("--prompt-file").arg(path);
        },
    );
    assert_eq!(trial.status.code(), Some(1), "{}", trial.stderr);
    assert_eq!(trial.requests, 0);
    assert!(trial.stdout.is_empty(), "{}", trial.stdout);
    assert_eq!(
        trial.stderr,
        "error: \"!printf file-shell\" requires interactive mode\n"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_file_interactive_auto_submits_without_consuming_terminal_input() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let home = tempfile::tempdir().unwrap();
    let provider = MockServer::start().await;
    let response = stream_event(
        serde_json::json!({"choices": [{"delta": {"content": "File prompt completed."}}]}),
    ) + &stream_finish();
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(response),
        )
        .mount(&provider)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"data": [{"id": "test-model", "context_window": 100000}]}),
        ))
        .mount(&provider)
        .await;
    let config = home.path().join("init.lua");
    std::fs::write(
        &config,
        format!(
            r#"
smelt.settings.autoupgrade = "off"
smelt.settings.auto_continue = "off"
smelt.settings.show_prediction = false
smelt.provider.register("test", {{
  type = "openai-compatible", api_base = "{}",
  models = {{ {{ name = "test-model", context_window = 100000 }} }},
}})
"#,
            provider.uri()
        ),
    )
    .unwrap();
    let prompt = "Read this initial message.\nThen answer in 界.";
    std::fs::write(home.path().join("prompt.txt"), prompt).unwrap();
    let mut command = isolated_smelt_command(home.path());
    command
        .arg("--config")
        .arg(config)
        .args(["--model", "test/test-model", "--prompt-file", "prompt.txt"])
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1");
    let (mut master, mut process) = spawn_in_pty(command);
    let deadline = smelt_test_support::wait::deadline();
    let mut captured = Vec::new();
    let mut consumed = 0;
    let mut terminal = pty_terminal();
    loop {
        drain_pty(&mut master, &mut captured);
        terminal.process(&captured[consumed..]);
        consumed = captured.len();
        assert!(process.child.try_wait().unwrap().is_none(), "smelt exited");
        if terminal
            .screen()
            .contents()
            .contains("File prompt completed.")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "file prompt did not auto-submit:\n{}",
            terminal.screen().contents()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let requests = provider.received_requests().await.unwrap();
    assert!(requests
        .iter()
        .filter(|request| request.method == "POST")
        .filter_map(|request| request.body_json::<serde_json::Value>().ok())
        .any(|body| body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "user" && message["content"] == prompt)));
    master.write_all(b"terminal input still works").unwrap();
    loop {
        drain_pty(&mut master, &mut captured);
        terminal.process(&captured[consumed..]);
        consumed = captured.len();
        if terminal
            .screen()
            .contents()
            .contains("terminal input still works")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "terminal input was not available:\n{}",
            terminal.screen().contents()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn init_prompt_file_repo(home: &Path) -> std::path::PathBuf {
    let repo = home.join("repo");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(repo.join("hello.txt"), "hello\n").unwrap();
    for args in [
        vec!["init", "-b", "main"],
        vec!["add", "hello.txt"],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "fixture",
        ],
    ] {
        let output = Command::new("git")
            .current_dir(&repo)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    repo
}

#[test]
fn prompt_file_read_failure_does_not_create_worktree_or_branch() {
    let home = tempfile::tempdir().unwrap();
    let repo = init_prompt_file_repo(home.path());
    std::fs::write(repo.join("invalid.txt"), b"private prompt text\xff").unwrap();
    for path in ["missing.txt", "invalid.txt"] {
        for inline in [false, true] {
            let mut command = isolated_smelt_command(home.path());
            command
                .current_dir(&repo)
                .args(["--headless", "--worktree", "probe"]);
            if inline {
                command.arg(format!("--prompt-file={path}"));
            } else {
                command.args(["--prompt-file", path]);
            }
            let output = command.stdin(Stdio::null()).output().unwrap();
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(stderr.contains("failed to read prompt file"), "{stderr}");
            assert!(
                !repo.join(".worktrees").exists(),
                "failed startup created a worktree"
            );
            let branch = Command::new("git")
                .current_dir(&repo)
                .args(["show-ref", "--verify", "--quiet", "refs/heads/probe"])
                .output()
                .unwrap();
            assert_eq!(
                branch.status.code(),
                Some(1),
                "failed startup created a branch: {branch:?}"
            );
        }
    }
}

#[test]
fn prompt_file_read_error_preserves_cli_error_and_help_precedence() {
    let home = tempfile::tempdir().unwrap();
    let repo = init_prompt_file_repo(home.path());
    for (args, code) in [
        (
            vec![
                "--worktree",
                "probe",
                "--prompt-file",
                "missing.txt",
                "message",
            ],
            2,
        ),
        (vec!["--worktree", "probe", "--prompt-file"], 2),
        (vec!["--worktree", "probe", "--prompt-file", "--help"], 2),
        (
            vec!["--worktree", "probe", "--prompt-file=missing.txt", "--help"],
            0,
        ),
    ] {
        let output = isolated_smelt_command(home.path())
            .current_dir(&repo)
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{args:?}: {output:?}");
        assert!(
            !repo.join(".worktrees").exists(),
            "failed startup created a worktree"
        );
    }
}

#[test]
fn prompt_file_non_unicode_paths_work_with_both_option_forms() {
    use std::os::unix::ffi::OsStrExt;

    let answer =
        stream_event(serde_json::json!({"choices": [{"delta": {"content": "file-path-ok"}}]}))
            + &stream_finish();
    for inline in [false, true] {
        let trial = run_headless_stream_with_launch(
            std::slice::from_ref(&answer),
            StreamEnding::Eof,
            "\"test-model\"",
            "text",
            "openai-compatible",
            |home, command| {
                let path = home.join(std::ffi::OsStr::from_bytes(b"prompt-\xff.txt"));
                std::fs::write(&path, "Read this file.").unwrap();
                if inline {
                    let mut arg = std::ffi::OsString::from("--prompt-file=");
                    arg.push(path);
                    command.arg(arg);
                } else {
                    command.arg("--prompt-file").arg(path);
                }
            },
        );
        assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
        assert_eq!(trial.stdout, "file-path-ok\n");
    }
}

#[test]
fn prompt_file_relative_path_survives_startup_worktree_change() {
    let body = format!(
        "{}{}",
        stream_event(serde_json::json!({"choices": [{"delta": {"content": "done"}}]})),
        stream_finish()
    );
    let prompt = "Read the prompt from the launch directory.";
    let trial = run_headless_stream_with_launch(
        &[body],
        StreamEnding::Eof,
        "\"test-model\"",
        "json",
        "openai-compatible",
        |home, command| {
            let repo = init_prompt_file_repo(home);
            std::fs::write(repo.join("prompt.txt"), prompt).unwrap();
            command
                .current_dir(repo)
                .args(["--worktree", "probe", "--prompt-file", "prompt.txt"]);
        },
    );
    assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
    let messages = &trial.request_bodies[0]["messages"];
    assert!(
        messages.to_string().contains(".worktrees/probe"),
        "{messages}"
    );
    assert!(
        messages
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "user" && message["content"] == prompt),
        "{messages}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn prompt_file_cleanup_does_not_kill_smelt() {
    use std::os::unix::process::ExitStatusExt;

    // A per-test random marker keeps pkill from matching unrelated processes.
    let unique = tempfile::tempdir().unwrap();
    let marker = format!(
        "smelt_cleanup_{}",
        unique.path().file_name().unwrap().to_string_lossy()
    );
    let prompt = format!("Clean up the process for {marker}.");
    let bash = stream_event(serde_json::json!({
        "choices": [{"delta": {"tool_calls": [{
            "index": 0, "id": "cleanup", "type": "function",
            "function": {"name": "bash", "arguments": serde_json::json!({
                "command": format!("pkill -9 -f {marker}"),
                "description": "Isolated cleanup regression"
            }).to_string()}
        }]}}]
    })) + &stream_finish_reason("tool_calls");
    let done = stream_event(
        serde_json::json!({"choices": [{"delta": {"content": "Cleanup completed."}}]}),
    ) + &stream_finish();
    let bodies = [bash, done];
    for file_backed in [false, true] {
        let trial = run_headless_stream_with_launch(
            &bodies,
            StreamEnding::Eof,
            "\"test-model\"",
            "json",
            "openai-compatible",
            |home, command| {
                command.args(["--mode", "yolo"]);
                if file_backed {
                    std::fs::write(home.join("prompt.txt"), &prompt).unwrap();
                    command.args(["--prompt-file", "prompt.txt"]);
                } else {
                    command.arg(&prompt);
                }
            },
        );
        if !file_backed {
            assert_eq!(
                trial.status.signal(),
                Some(libc::SIGKILL),
                "{}",
                trial.stderr
            );
            assert_eq!(trial.requests, 1);
            continue;
        }
        assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
        assert_eq!(trial.requests, 2);
        assert!(trial.stdout.contains("Cleanup completed."));
        assert!(trial
            .events
            .iter()
            .any(|event| event.get("ToolFinished").is_some()));
        let messages = trial.request_bodies[1]["messages"].as_array().unwrap();
        assert!(messages
            .iter()
            .any(|message| message["role"] == "user" && message["content"] == prompt));
        assert!(messages
            .iter()
            .any(|message| message["role"] == "tool" && message["tool_call_id"] == "cleanup"));
    }
}

#[test]
fn headless_search_tools_report_paths_relative_to_cwd() {
    let work = tempfile::tempdir().unwrap();
    let work = std::fs::canonicalize(work.path()).unwrap();
    let src = work.join("src");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("notes.txt"), "needle-marker\n").unwrap();
    let call = |id: &str, name: &str, arguments: serde_json::Value| {
        stream_event(serde_json::json!({
            "choices": [{"delta": {"tool_calls": [{
                "index": 0, "id": id, "type": "function",
                "function": {"name": name, "arguments": arguments.to_string()}
            }]}}]
        })) + &stream_finish_reason("tool_calls")
    };
    let bodies = [
        call(
            "grep",
            "grep",
            serde_json::json!({
                "pattern": "needle-marker", "path": src, "output_mode": "content", "-n": true
            }),
        ),
        call(
            "glob",
            "glob",
            serde_json::json!({"pattern": "src/*.txt", "path": work}),
        ),
        stream_event(serde_json::json!({"choices": [{"delta": {"content": "Found it."}}]}))
            + &stream_finish(),
    ];
    let trial = run_headless_stream_with_launch(
        &bodies,
        StreamEnding::Eof,
        "\"test-model\"",
        "json",
        "openai-compatible",
        |home, command| {
            let config = home.join("init.lua");
            let mut lua = std::fs::read_to_string(&config).unwrap();
            lua.push_str("require('smelt.plugins.grep')\nrequire('smelt.plugins.glob')\n");
            std::fs::write(config, lua).unwrap();
            command
                .current_dir(&work)
                .args(["--mode", "yolo"])
                .arg("Find the needle.");
        },
    );
    assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
    let result = |request: usize, id: &str| {
        trial.request_bodies[request]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["tool_call_id"] == id)
            .and_then(|message| message["content"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    assert_eq!(result(1, "grep"), "src/notes.txt:1:needle-marker");
    assert_eq!(result(2, "glob"), "src/notes.txt");
}

fn stream_content() -> String {
    stream_event(
        serde_json::json!({"choices": [{"delta": {"content": "partial 界", "reasoning_content": "thinking"}}]}),
    )
}

fn stream_finish() -> String {
    stream_finish_reason("stop")
}

fn stream_finish_reason(reason: &str) -> String {
    stream_event(serde_json::json!({"choices": [{"delta": {}, "finish_reason": reason}]}))
}

fn stream_tool(arguments: &str, start: bool) -> String {
    let mut tool = serde_json::json!({"index": 0, "function": {"arguments": arguments}});
    if start {
        tool["id"] = serde_json::json!("probe-1");
        tool["function"]["name"] = serde_json::json!("stream_probe");
    }
    stream_event(serde_json::json!({"choices": [{"delta": {"tool_calls": [tool]}}]}))
}

fn stream_event_count(trial: &StreamingTrial, name: &str) -> usize {
    trial
        .events
        .iter()
        .filter(|event| event.as_str() == Some(name) || event.get(name).is_some())
        .count()
}

fn assert_stream_failure(trial: &StreamingTrial, cause: &str) {
    assert_stream_failure_attempts(trial, cause, 1);
}

fn assert_stream_failure_attempts(trial: &StreamingTrial, cause: &str, attempts: usize) {
    assert_eq!(trial.status.code(), Some(3), "{}", trial.stderr);
    assert_eq!(trial.requests, attempts, "unexpected retry count");
    assert!(trial.tool_effect.is_none());
    let error = trial
        .events
        .iter()
        .find_map(|ev| ev.get("TurnError"))
        .expect("TurnError");
    assert!(
        error["message"].as_str().unwrap().contains(cause),
        "{error}"
    );
    assert!(!error.to_string().contains("sensitive-fixture"));
    assert!(!error.to_string().contains("partial 界"));
    assert!(!trial.stderr.contains("sensitive-fixture"));
    assert!(!trial
        .events
        .iter()
        .any(|ev| ev.get("TurnComplete").is_some() || ev.get("ToolStarted").is_some()));
    assert!(!trial
        .events
        .iter()
        .filter_map(|ev| ev.get("HistoryAppended"))
        .any(|ev| ev.to_string().contains("\"kind\":\"assistant\"")));
}

fn assert_output_limit(trial: &StreamingTrial, requests: usize) {
    assert_eq!(trial.status.code(), Some(3), "{:?}", trial.events);
    assert_eq!(
        trial.requests, requests,
        "output-limited response was continued"
    );
    let error = trial
        .events
        .iter()
        .find_map(|ev| ev.get("TurnError"))
        .expect("TurnError");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("output token limit"), "{error}");
    assert!(message.contains("incomplete"), "{error}");
}

fn last_stream_assistant(trial: &StreamingTrial) -> &serde_json::Value {
    trial
        .events
        .iter()
        .rev()
        .filter_map(|ev| ev.get("HistoryAppended"))
        .filter_map(|ev| ev["delta"]["items"].as_array())
        .flat_map(|items| items.iter().rev())
        .find(|item| item["kind"] == "assistant")
        .expect("committed assistant history")
}

#[test]
fn headless_stream_malformed_then_valid_retries_unchanged_request() {
    let invalid = format!(
        "{}{}{}{}",
        stream_content(),
        stream_tool("{\"sensitive-fixture\":", true),
        stream_finish_reason("tool_calls"),
        stream_event(
            serde_json::json!({"choices": [], "usage": {"prompt_tokens": 7, "completion_tokens": 4}})
        )
    );
    let valid = format!(
        "{}{}{}",
        stream_event(serde_json::json!({"choices": [{"delta": {"content": "recovered"}}]})),
        stream_finish(),
        stream_event(
            serde_json::json!({"choices": [], "usage": {"prompt_tokens": 3, "completion_tokens": 2}})
        )
    );
    let trial = run_headless_stream(&[invalid, valid], StreamEnding::Eof);
    assert_eq!(trial.status.code(), Some(0), "{:?}", trial.events);
    assert_eq!(trial.requests, 2);
    assert_eq!(trial.request_bodies[0], trial.request_bodies[1]);
    assert!(trial.tool_effect.is_none());
    assert_eq!(last_stream_assistant(&trial)["content"], "recovered");
    let usage: Vec<_> = trial
        .events
        .iter()
        .filter_map(|event| event.get("TokenUsage"))
        .collect();
    assert_eq!(usage.len(), 2);
    assert_eq!(
        usage
            .iter()
            .map(|event| event["usage"]["prompt_tokens"].as_u64().unwrap())
            .sum::<u64>(),
        10
    );
    assert_eq!(
        usage
            .iter()
            .map(|event| event["usage"]["completion_tokens"].as_u64().unwrap())
            .sum::<u64>(),
        6
    );
    assert!(trial
        .events
        .iter()
        .any(|event| event.as_str() == Some("ResponseDraftRejected")));
}

#[test]
fn headless_stream_malformed_retry_exhaustion_counts_usage_once() {
    let body = format!(
        "{}{}{}{}{}",
        stream_content(),
        stream_tool("{\"sensitive-fixture\":", true),
        stream_finish_reason("length"),
        stream_event(
            serde_json::json!({"choices": [], "usage": {"prompt_tokens": 7, "completion_tokens": 4}})
        ),
        stream_event(
            serde_json::json!({"choices": [], "usage": {"prompt_tokens": 7, "completion_tokens": 4}})
        )
    );
    let trial = run_headless_stream(&[body], StreamEnding::Eof);
    assert_eq!(trial.status.code(), Some(3));
    assert_eq!(trial.requests, 3);
    assert!(trial
        .request_bodies
        .windows(2)
        .all(|pair| pair[0] == pair[1]));
    assert!(trial.tool_effect.is_none());
    let usage: Vec<_> = trial
        .events
        .iter()
        .filter_map(|event| event.get("TokenUsage"))
        .collect();
    assert_eq!(usage.len(), 3);
    assert_eq!(
        usage
            .iter()
            .map(|event| event["usage"]["prompt_tokens"].as_u64().unwrap())
            .sum::<u64>(),
        21
    );
    assert_eq!(
        usage
            .iter()
            .map(|event| event["usage"]["completion_tokens"].as_u64().unwrap())
            .sum::<u64>(),
        12
    );
    assert_eq!(
        trial
            .events
            .iter()
            .filter(|event| event.as_str() == Some("ResponseDraftRejected"))
            .count(),
        3
    );
    assert!(!trial
        .events
        .iter()
        .any(|event| event.get("ToolStarted").is_some()));
    let error = trial
        .events
        .iter()
        .find_map(|event| event.get("TurnError"))
        .unwrap();
    assert!(error["message"]
        .as_str()
        .unwrap()
        .contains("malformed response"));
    assert!(!error.to_string().contains("sensitive-fixture"));
    assert!(!trial.stderr.contains("sensitive-fixture"));
}

#[test]
fn headless_stream_mixed_batch_executes_only_after_valid_recovery() {
    let invalid_batch = stream_event(serde_json::json!({"choices": [{"delta": {"tool_calls": [
        {"index": 0, "id": "valid-call", "function": {"name": "stream_probe", "arguments": "{\"value\":\"must-not-run\"}"}},
        {"index": 1, "id": "invalid-call", "function": {"name": "stream_probe", "arguments": "[1,2]"}}
    ]}}]}));
    let valid = format!(
        "{}{}",
        stream_tool("{\"value\":\"recovered\"}", true),
        stream_finish_reason("tool_calls")
    );
    let final_answer = format!(
        "{}{}",
        stream_event(serde_json::json!({"choices": [{"delta": {"content": "done"}}]})),
        stream_finish()
    );
    let trial = run_headless_stream(
        &[
            format!(
                "{}{}{}",
                stream_content(),
                invalid_batch,
                stream_finish_reason("tool_calls")
            ),
            valid,
            final_answer,
        ],
        StreamEnding::Eof,
    );
    assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
    assert_eq!(trial.requests, 3);
    assert_eq!(trial.request_bodies[0], trial.request_bodies[1]);
    assert_eq!(trial.tool_effect.as_deref(), Some("recovered"));
    assert!(!trial.request_bodies[2]["messages"]
        .to_string()
        .contains("must-not-run"));
    let assistants: Vec<_> = trial
        .events
        .iter()
        .filter_map(|event| event.get("HistoryAppended"))
        .flat_map(|event| event["delta"]["items"].as_array().unwrap())
        .filter(|item| item["kind"] == "assistant")
        .collect();
    assert!(assistants
        .iter()
        .all(|item| item.get("reasoning").is_none()));
    assert!(!assistants
        .iter()
        .any(|item| item["content"] == "partial 界"));
}

#[test]
fn headless_compacts_before_next_request_using_reported_context() {
    let tool = format!(
        "{}{}{}",
        stream_tool("{\"value\":\"recorded\"}", true),
        stream_finish_reason("tool_calls"),
        stream_event(
            serde_json::json!({"choices": [], "usage": {"prompt_tokens": 90000, "completion_tokens": 2}})
        )
    );
    let answer = |content: &str| {
        format!(
            "{}{}",
            stream_event(serde_json::json!({"choices": [{"delta": {"content": content}}]})),
            stream_finish()
        )
    };
    let bodies = [tool, answer("# Goal\nContinue the test"), answer("done")];
    for model in [
        r#"{ name = "test-model", context_window = 100000 }"#,
        r#""test-model""#,
    ] {
        let trial = run_headless_stream_with_model(&bodies, StreamEnding::Eof, model);
        assert_eq!(trial.status.code(), Some(0), "{:?}", trial.events);
        assert_eq!(
            trial.requests,
            3,
            "compaction was not invoked: usage={:?}, stderr={}",
            trial
                .events
                .iter()
                .filter_map(|event| event.get("TokenUsage"))
                .collect::<Vec<_>>(),
            trial.stderr
        );
        let summarizer = &trial.request_bodies[1];
        assert!(asks_for_summary(
            summarizer["messages"].as_array().unwrap().last().unwrap()
        ));
        assert_eq!(summarizer["tools"], trial.request_bodies[0]["tools"]);
        let resumed = &trial.request_bodies[2]["messages"];
        assert!(resumed.to_string().contains("# Goal\\nContinue the test"));
        assert!(resumed.to_string().contains("probe-1"));
        assert_eq!(trial.tool_effect.as_deref(), Some("recorded"));
        assert_eq!(last_stream_assistant(&trial)["content"], "done");
    }
}

#[test]
fn headless_compaction_retry_rejects_only_the_auxiliary_draft() {
    let tool = format!(
        "{}{}{}",
        stream_tool("{\"value\":\"recorded\"}", true),
        stream_finish_reason("tool_calls"),
        stream_event(
            serde_json::json!({"choices": [], "usage": {"prompt_tokens": 90000, "completion_tokens": 2}})
        ),
    );
    let malformed = format!(
        "{}{}{}",
        stream_event(serde_json::json!({"choices": [{"delta": {"content": "rejected summary"}}]})),
        stream_tool("[1,2]", true),
        stream_finish_reason("tool_calls"),
    );
    let answer = |content: &str| {
        format!(
            "{}{}",
            stream_event(serde_json::json!({"choices": [{"delta": {"content": content}}]})),
            stream_finish(),
        )
    };
    let trial = run_headless_stream_with_model(
        &[
            tool,
            malformed,
            answer("# Goal\nContinue safely"),
            answer("done"),
        ],
        StreamEnding::Eof,
        r#"{ name = "test-model", context_window = 100000 }"#,
    );
    assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
    assert_eq!(trial.requests, 4);
    assert_eq!(trial.request_bodies[1], trial.request_bodies[2]);
    assert_eq!(trial.tool_effect.as_deref(), Some("recorded"));
    let rejection = trial
        .events
        .iter()
        .find_map(|event| event.get("EngineAskDraftRejected"))
        .expect("auxiliary retry must identify its rejected draft");
    let id = &rejection["id"];
    assert!(trial
        .events
        .iter()
        .filter_map(|event| event.get("EngineAskDelta"))
        .any(|event| &event["id"] == id && event["delta"] == "rejected summary"));
    assert!(!trial
        .events
        .iter()
        .any(|event| event.as_str() == Some("ResponseDraftRejected")));
    assert!(!trial.request_bodies[3]
        .to_string()
        .contains("rejected summary"));
    assert_eq!(last_stream_assistant(&trial)["content"], "done");
}

#[test]
fn headless_cancellation_during_compaction_stops_requests() {
    let tool = format!(
        "{}{}{}",
        stream_tool("{\"value\":\"recorded\"}", true),
        stream_finish_reason("tool_calls"),
        stream_event(
            serde_json::json!({"choices": [], "usage": {"prompt_tokens": 90000, "completion_tokens": 2}})
        )
    );
    let summary =
        stream_event(serde_json::json!({"choices": [{"delta": {"content": "draft summary"}}]}));
    let trial = run_headless_stream_with_model(
        &[tool, summary],
        StreamEnding::Cancel,
        r#"{ name = "test-model", context_window = 100000 }"#,
    );
    assert_eq!(trial.status.code(), Some(130), "{}", trial.stderr);
    assert_eq!(trial.requests, 2);
    assert_eq!(trial.tool_effect.as_deref(), Some("recorded"));
    assert!(trial
        .events
        .iter()
        .any(|event| event.get("EngineAskDelta").is_some()));
}

#[test]
fn headless_text_prints_only_the_final_answer_after_tools_and_retries() {
    let tool = format!(
        "{}{}{}",
        stream_event(serde_json::json!({"choices": [{"delta": {"content": "Checking 界\n"}}]})),
        stream_tool("{\"value\":\"recorded\"}", true),
        stream_finish_reason("tool_calls"),
    );
    let malformed = format!(
        "{}{}{}",
        stream_content(),
        stream_tool("{\"sensitive-fixture\":", true),
        stream_finish_reason("length")
    );
    let recovered = format!(
        "{}{}",
        stream_event(serde_json::json!({"choices": [{"delta": {"content": "recovered"}}]})),
        stream_finish(),
    );
    let trial = run_headless_stream_with_options(
        &[tool, malformed, recovered],
        StreamEnding::Eof,
        "\"test-model\"",
        "text",
        "openai-compatible",
    );
    assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
    assert_eq!(trial.requests, 3);
    assert_eq!(trial.stdout, "recovered\n");
    assert_eq!(trial.request_bodies[1], trial.request_bodies[2]);
    assert_eq!(trial.tool_effect.as_deref(), Some("recorded"));
    assert!(!trial.stderr.contains("sensitive-fixture"));
}

#[test]
fn headless_stream_responses_terminal_arguments_reject_entire_draft_batch() {
    let completed = |input_tokens, output_tokens| {
        stream_event(
            serde_json::json!({"type": "response.completed", "response": {
                "usage": {"input_tokens": input_tokens, "output_tokens": output_tokens}
            }}),
        )
    };
    let call = |id, draft, terminal| {
        [
            serde_json::json!({"type": "response.output_item.added", "item": {
                "type": "function_call", "id": id, "call_id": id, "name": "stream_probe"
            }}),
            serde_json::json!({"type": "response.function_call_arguments.done", "item_id": id, "arguments": draft}),
            serde_json::json!({"type": "response.output_item.done", "item": {
                "type": "function_call", "id": id, "call_id": id, "name": "stream_probe", "arguments": terminal
            }}),
        ].into_iter().map(stream_event).collect::<String>()
    };
    let malformed = format!(
        "{}{}{}{}",
        stream_event(
            serde_json::json!({"type": "response.output_text.delta", "delta": "rejected draft"})
        ),
        call(
            "valid-call",
            r#"{"value":"must-not-run"}"#,
            r#"{"value":"must-not-run"}"#
        ),
        call("invalid-call", r#"{"value":"must-not-run"}"#, "[1,2]"),
        completed(7, 4),
    );
    let recovered = format!(
        "{}{}",
        call("recovered-call", r#"{"value":"#, r#"{"value":"recovered"}"#),
        completed(3, 2),
    );
    let answer = format!(
        "{}{}",
        stream_event(serde_json::json!({"type": "response.output_text.delta", "delta": "done"})),
        completed(2, 1),
    );
    let trial = run_headless_stream_with_options(
        &[malformed, recovered, answer],
        StreamEnding::Eof,
        "\"test-model\"",
        "json",
        "openai",
    );
    assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
    assert_eq!(trial.tool_effect.as_deref(), Some("recovered"));
    assert_eq!(trial.requests, 3);
    assert_eq!(trial.request_bodies[0], trial.request_bodies[1]);
    assert_eq!(last_stream_assistant(&trial)["content"], "done");
    assert_eq!(
        trial
            .events
            .iter()
            .filter(|event| event.as_str() == Some("ResponseDraftRejected"))
            .count(),
        1
    );
    let usage: Vec<_> = trial
        .events
        .iter()
        .filter_map(|event| event.get("TokenUsage"))
        .collect();
    assert_eq!(usage.len(), 3);
    assert_eq!(
        usage
            .iter()
            .map(|event| event["usage"]["prompt_tokens"].as_u64().unwrap())
            .sum::<u64>(),
        12
    );
    assert_eq!(
        usage
            .iter()
            .map(|event| event["usage"]["completion_tokens"].as_u64().unwrap())
            .sum::<u64>(),
        7
    );
}

#[test]
fn headless_stream_anthropic_empty_tool_input_is_accepted() {
    let tool = [
        serde_json::json!({"type": "message_start", "message": {"usage": {"input_tokens": 7}}}),
        serde_json::json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "probe-1", "name": "stream_probe", "input": {}}}),
        serde_json::json!({"type": "content_block_stop", "index": 0}),
        serde_json::json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 2}}),
        serde_json::json!({"type": "message_stop"}),
    ].into_iter().map(stream_event).collect::<String>();
    let answer = [
        serde_json::json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "done"}}),
        serde_json::json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 1}}),
        serde_json::json!({"type": "message_stop"}),
    ].into_iter().map(stream_event).collect::<String>();
    let trial = run_headless_stream_with_options(
        &[tool, answer],
        StreamEnding::Eof,
        "\"test-model\"",
        "json",
        "anthropic-compatible",
    );
    assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
    assert_eq!(trial.requests, 2);
    assert_eq!(trial.tool_effect.as_deref(), Some("missing"));
    assert_eq!(last_stream_assistant(&trial)["content"], "done");
    assert!(!trial
        .events
        .iter()
        .any(|event| event == "ResponseDraftRejected"));
}

#[test]
fn headless_recovers_from_context_limit_with_compaction() {
    let tool = format!(
        "{}{}",
        stream_tool("{\"value\":\"recorded\"}", true),
        stream_finish_reason("tool_calls")
    );
    let context_error = stream_event(
        serde_json::json!({"error": {"code": "context_length_exceeded", "message": "private-provider-detail"}}),
    );
    let answer = |content: &str| {
        format!(
            "{}{}",
            stream_event(serde_json::json!({"choices": [{"delta": {"content": content}}]})),
            stream_finish()
        )
    };
    let trial = run_headless_stream_with_model(
        &[
            tool,
            context_error,
            answer("# Goal\nResume safely"),
            answer("done"),
        ],
        StreamEnding::Eof,
        r#"{ name = "test-model", context_window = 100000 }"#,
    );
    assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
    assert_eq!(trial.requests, 4);
    assert!(asks_for_summary(&trial.request_bodies[2]["messages"]));
    assert!(trial.request_bodies[3]["messages"]
        .to_string()
        .contains("# Goal\\nResume safely"));
    assert_eq!(trial.tool_effect.as_deref(), Some("recorded"));
    assert_eq!(last_stream_assistant(&trial)["content"], "done");
    assert!(!trial
        .events
        .iter()
        .any(|event| event.get("TurnError").is_some()));
}

#[test]
fn headless_compaction_quota_failure_aborts_without_looping() {
    let tool = format!(
        "{}{}{}",
        stream_tool("{\"value\":\"recorded\"}", true),
        stream_finish_reason("tool_calls"),
        stream_event(
            serde_json::json!({"choices": [], "usage": {"prompt_tokens": 90000, "completion_tokens": 2}})
        )
    );
    let quota = stream_event(serde_json::json!({"error": {"code": "insufficient_quota"}}));
    let trial = run_headless_stream_with_model(
        &[tool, quota],
        StreamEnding::Eof,
        r#"{ name = "test-model", context_window = 100000 }"#,
    );
    assert_eq!(trial.status.code(), Some(3), "{}", trial.stderr);
    assert_eq!(trial.requests, 2);
    let error = trial
        .events
        .iter()
        .find_map(|event| event.get("TurnError"))
        .expect("terminal error");
    assert!(error["message"].as_str().unwrap().contains("quota"));
}

#[test]
fn headless_stream_unusable_response_exhaustion_is_an_error() {
    for delta in [
        serde_json::json!({"reasoning_content": "sensitive-fixture"}),
        serde_json::json!({}),
        serde_json::json!({"content": " \n\t", "reasoning_content": "thinking"}),
    ] {
        let body = format!(
            "{}{}data: [DONE]\n\n",
            stream_event(serde_json::json!({"choices": [{"delta": delta}]})),
            stream_finish(),
        );
        let trial = run_headless_stream(&[body], StreamEnding::Eof);
        assert_stream_failure_attempts(&trial, "no answer or tool calls after 3 attempts", 3);
        assert!(trial
            .request_bodies
            .windows(2)
            .all(|pair| pair[0] == pair[1]));
        assert_eq!(
            trial
                .events
                .iter()
                .filter(|ev| ev.as_str() == Some("ResponseDraftRejected"))
                .count(),
            3
        );
        assert!(!trial
            .events
            .iter()
            .any(|ev| ev.as_str() == Some("ResponseDraftAccepted")));
    }
}

#[test]
fn headless_stream_unusable_initial_response_recovers() {
    let unusable = format!(
        "{}{}",
        stream_event(
            serde_json::json!({"choices": [{"delta": {"reasoning_content": "rejected-plan"}}]})
        ),
        stream_finish()
    );
    let answer = format!(
        "{}{}",
        stream_event(serde_json::json!({"choices": [{"delta": {"content": "done"}}]})),
        stream_finish()
    );
    let trial = run_headless_stream(&[unusable, answer], StreamEnding::Eof);
    assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
    assert_eq!(trial.requests, 2);
    assert_eq!(trial.request_bodies[0], trial.request_bodies[1]);
    assert_eq!(last_stream_assistant(&trial)["content"], "done");
    assert!(trial.tool_effect.is_none());
}

#[test]
fn headless_stream_valid_tool_arguments_preserve_special_token_literals() {
    let value = "literal <|endoftext|> and <|im_end|>";
    let arguments = serde_json::json!({"value": value}).to_string();
    let tool = format!(
        "{}{}",
        stream_tool(&arguments, true),
        stream_finish_reason("tool_calls")
    );
    let answer = format!(
        "{}{}",
        stream_event(serde_json::json!({"choices": [{"delta": {"content": "done"}}]})),
        stream_finish()
    );
    let trial = run_headless_stream(&[tool, answer], StreamEnding::Eof);
    assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
    assert_eq!(trial.requests, 2);
    assert_eq!(trial.tool_effect.as_deref(), Some(value));
    assert_eq!(last_stream_assistant(&trial)["content"], "done");
    assert!(!trial
        .events
        .iter()
        .any(|event| event == "ResponseDraftRejected"));
}

#[test]
fn headless_stream_unusable_response_recovers_without_replaying_tools() {
    let tool = format!(
        "{}{}",
        stream_tool("{\"value\":\"recorded\"}", true),
        stream_finish_reason("tool_calls")
    );
    let unusable = format!(
        "{}{}{}",
        stream_event(
            serde_json::json!({"choices": [{"delta": {"reasoning_content": "rejected-plan"}}]})
        ),
        stream_finish(),
        stream_event(
            serde_json::json!({"choices": [], "usage": {"prompt_tokens": 7, "completion_tokens": 4}})
        ),
    );
    let valid = format!(
        "{}{}",
        stream_event(serde_json::json!({"choices": [{"delta": {"content": "done"}}]})),
        stream_finish()
    );
    let trial = run_headless_stream(
        &[tool, unusable.clone(), unusable, valid],
        StreamEnding::Eof,
    );
    assert_eq!(trial.status.code(), Some(0), "{:?}", trial.events);
    assert_eq!(trial.requests, 4);
    assert_eq!(trial.tool_effect.as_deref(), Some("recorded"));
    assert_eq!(trial.request_bodies[1], trial.request_bodies[2]);
    assert_eq!(trial.request_bodies[2], trial.request_bodies[3]);
    assert!(!trial.request_bodies[3]["messages"]
        .to_string()
        .contains("rejected-plan"));
    assert_eq!(last_stream_assistant(&trial)["content"], "done");
    assert_eq!(
        trial
            .events
            .iter()
            .filter(|ev| ev.as_str() == Some("ResponseDraftRejected"))
            .count(),
        2
    );
    assert_eq!(
        trial
            .events
            .iter()
            .filter_map(|ev| ev.get("TokenUsage"))
            .count(),
        2
    );
}

#[test]
fn headless_stream_unusable_response_after_tool_exhaustion_is_an_error() {
    let tool = format!(
        "{}{}",
        stream_tool("{\"value\":\"recorded\"}", true),
        stream_finish_reason("tool_calls")
    );
    let trial = run_headless_stream(&[tool, stream_finish()], StreamEnding::Eof);
    assert_eq!(trial.status.code(), Some(3));
    assert_eq!(trial.requests, 4);
    assert_eq!(trial.tool_effect.as_deref(), Some("recorded"));
    assert_eq!(
        last_stream_assistant(&trial)["invocations"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(trial
        .events
        .iter()
        .filter_map(|ev| ev.get("TurnError"))
        .any(|ev| ev["message"]
            .as_str()
            .unwrap()
            .contains("no answer or tool calls")));
}

#[test]
fn headless_text_keeps_stdout_empty_on_output_limit() {
    let body = format!("{}{}", stream_content(), stream_finish_reason("length"));
    let trial = run_headless_stream_with_options(
        &[body],
        StreamEnding::Eof,
        "\"test-model\"",
        "text",
        "openai-compatible",
    );
    assert_eq!(trial.status.code(), Some(3), "{}", trial.stderr);
    assert!(trial.stdout.is_empty());
}

#[test]
fn headless_stream_output_limit_is_incomplete() {
    for delta in [
        serde_json::json!({"reasoning_content": "thinking"}),
        serde_json::json!({"content": "partial answer"}),
        serde_json::json!({}),
    ] {
        let body = format!(
            "{}{}data: [DONE]\n\n",
            stream_event(serde_json::json!({"choices": [{"delta": delta}]})),
            stream_finish_reason("length"),
        );
        let trial = run_headless_stream(&[body], StreamEnding::Eof);
        assert_output_limit(&trial, 1);
        assert!(trial.tool_effect.is_none());
        let assistant = last_stream_assistant(&trial);
        assert_eq!(assistant["content"], delta["content"]);
        assert_eq!(assistant["reasoning"], delta["reasoning_content"]);
        assert!(assistant.get("invocations").is_none());
    }
}

#[test]
fn headless_stream_output_limit_keeps_partial_text_without_running_tools() {
    let body = format!(
        "{}{}{}data: [DONE]\n\n",
        stream_content(),
        stream_tool("{\"value\":\"recorded\"}", true),
        stream_finish_reason("length"),
    );
    let trial = run_headless_stream(&[body], StreamEnding::Eof);
    assert_output_limit(&trial, 1);
    assert!(trial.tool_effect.is_none());
    assert!(!trial
        .events
        .iter()
        .any(|ev| ev.get("ToolStarted").is_some()));
    let assistant = last_stream_assistant(&trial);
    assert_eq!(assistant["content"], "partial 界");
    assert_eq!(assistant["reasoning"], "thinking");
    assert!(assistant.get("invocations").is_none());
}

#[test]
fn headless_stream_empty_output_limit_after_tool_is_not_retried() {
    let tool = format!(
        "{}{}",
        stream_tool("{\"value\":\"recorded\"}", true),
        stream_finish()
    );
    let trial = run_headless_stream(&[tool, stream_finish_reason("length")], StreamEnding::Eof);
    assert_eq!(trial.tool_effect.as_deref(), Some("recorded"));
    assert_output_limit(&trial, 2);
    let assistant = last_stream_assistant(&trial);
    assert!(assistant.get("content").is_none());
    assert!(assistant.get("reasoning").is_none());
    assert!(assistant.get("invocations").is_none());
}

#[test]
fn headless_stream_sends_extra_body_with_explicit_sampling_settings() {
    let response = format!(
        "{}{}data: [DONE]\n\n",
        stream_event(serde_json::json!({"choices": [{"delta": {"content": "done"}}]})),
        stream_finish()
    );
    let home = tempfile::tempdir().unwrap();
    let trial = run_headless_stream_in(
        home.path(),
        &[response],
        StreamEnding::Eof,
        r#"extra_body = {
            temperature = 0.7, seed = 42, repetition_penalty = 1.2,
            provider = { only = { "a", "b" }, allow_fallbacks = false },
            chat_template_kwargs = { enable_thinking = true, mode = "fast" },
        },
        models = { {
            name = "test-model", temperature = 0,
            extra_body = {
                chat_template_kwargs = { enable_thinking = false },
                seed = smelt.json.null, provider = { only = { "relace" } },
                custom_params = { keep = 0, omit = smelt.json.null },
                repetition_penalty = smelt.json.null, repeat_penalty = 1.1, min_p = 0.05,
            },
        } }"#,
        "json",
        "openai-compatible",
        |_, command| {
            command.arg("exercise the stream");
        },
    );
    assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
    let body = &trial.request_bodies[0];
    assert_eq!(
        body["provider"],
        serde_json::json!({"only": ["relace"], "allow_fallbacks": false})
    );
    assert_eq!(body["temperature"], 0.0);
    assert!(body.get("seed").is_none());
    assert_eq!(body["custom_params"], serde_json::json!({"keep": 0}));
    assert_eq!(
        body["chat_template_kwargs"],
        serde_json::json!({"enable_thinking": false, "mode": "fast"})
    );
    assert_eq!(body["repeat_penalty"], 1.1);
    assert_eq!(body["min_p"], 0.05);
    assert!(body.get("repetition_penalty").is_none());
}

#[test]
fn headless_stream_thinking_disabled_replays_only_received_reasoning_fields() {
    for empty_reasoning in [false, true] {
        let reasoning = if empty_reasoning {
            stream_event(serde_json::json!({"choices": [{"delta": {"reasoning_content": ""}}]}))
        } else {
            String::new()
        };
        let tool = format!(
            "{reasoning}{}{}data: [DONE]\n\n",
            stream_tool("{\"value\":\"recorded\"}", true),
            stream_finish_reason("tool_calls")
        );
        let final_response = format!(
            "{}{}data: [DONE]\n\n",
            stream_event(serde_json::json!({"choices": [{"delta": {"content": "done"}}]})),
            stream_finish()
        );
        let trial = run_headless_stream_with_model(
            &[tool, final_response],
            StreamEnding::Eof,
            r#"{ name = "test-model", supports_reasoning = true, thinking_token_budget = 8192, max_tokens = 32768, extra_body = { chat_template_kwargs = { enable_thinking = false } } }"#,
        );
        assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
        assert_eq!(trial.requests, 2);
        assert_eq!(trial.tool_effect.as_deref(), Some("recorded"));
        for body in &trial.request_bodies {
            assert_eq!(body["reasoning_effort"], "none");
            assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
            assert_eq!(body["thinking_token_budget"], 8192);
            assert_eq!(body["max_tokens"], 32768);
        }
        let assistant = trial.request_bodies[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "assistant")
            .unwrap();
        if empty_reasoning {
            assert_eq!(assistant["reasoning_content"], "");
        } else {
            assert!(assistant.get("reasoning_content").is_none());
        }
    }
}

#[test]
fn headless_stream_replays_reasoning_across_multiple_tool_continuations() {
    for field in [
        "reasoning_content",
        "reasoning",
        "reasoning_text",
        "unsupported_reasoning",
    ] {
        let reasoning = |text: &str| {
            let mut delta = serde_json::json!({});
            delta[field] = serde_json::json!(text);
            stream_event(serde_json::json!({"choices": [{"delta": delta}]}))
        };
        let first = format!(
            "{}{}{}data: [DONE]\n\n",
            reasoning("first thought"),
            stream_tool("{\"value\":\"first\"}", true),
            stream_finish_reason("tool_calls")
        );
        let second = format!(
            "{}{}{}data: [DONE]\n\n",
            reasoning("second thought"),
            stream_tool("{\"value\":\"second\"}", true).replace("probe-1", "probe-2"),
            stream_finish_reason("tool_calls")
        );
        let final_response = format!(
            "{}{}data: [DONE]\n\n",
            stream_event(serde_json::json!({"choices": [{"delta": {"content": "done"}}]})),
            stream_finish()
        );
        let trial = run_headless_stream(&[first, second, final_response], StreamEnding::Eof);
        assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
        assert_eq!(trial.requests, 3);
        assert_eq!(trial.tool_effect.as_deref(), Some("firstsecond"));
        for (index, body) in trial.request_bodies.iter().enumerate() {
            let messages = body["messages"].as_array().unwrap();
            let assistants: Vec<_> = messages
                .iter()
                .filter(|message| message["role"] == "assistant")
                .collect();
            assert_eq!(assistants.len(), index);
            for (step, assistant) in assistants.iter().enumerate() {
                let expected = if step == 0 {
                    "first thought"
                } else {
                    "second thought"
                };
                if field == "unsupported_reasoning" {
                    assert!(assistant.get(field).is_none());
                    assert_eq!(assistant.as_object().unwrap().len(), 2);
                } else {
                    assert_eq!(assistant[field], expected);
                    assert_eq!(assistant.as_object().unwrap().len(), 3);
                }
                assert_eq!(
                    assistant["tool_calls"][0]["id"],
                    format!("probe-{}", step + 1)
                );
                assert!(messages.iter().any(|message| message["role"] == "tool"
                    && message["tool_call_id"] == assistant["tool_calls"][0]["id"]));
            }
            assert!(!body.to_string().contains("reasoning_details"));
            assert!(!body.to_string().contains("tool_metadata"));
            assert!(!body.to_string().contains("endpoint_sha256"));
        }
    }
}

#[test]
fn headless_responses_upstream_errors_share_retry_policy() {
    use serde_json::json;

    for (code, retry) in [
        ("server_error", true),
        ("rate_limit_exceeded", true),
        ("invalid_prompt", false),
        ("unknown_error", false),
    ] {
        let payload = json!({"code": code, "resets_at": 0, "message": "sensitive-fixture"});
        for error in [
            json!({"type": "error", "error": payload}),
            json!({"type": "response.failed", "response": {"error": payload}}),
        ] {
            let failed = stream_event(
                json!({"type": "response.output_text.delta", "delta": "rejected-answer"}),
            ) + &stream_event(error);
            let answer =
                stream_event(json!({"type": "response.output_text.delta", "delta": "recovered"}))
                    + &stream_event(
                        json!({"type": "response.completed", "response": {"usage": {}}}),
                    );
            let trial = run_headless_stream_with_options(
                &[failed, answer],
                StreamEnding::Eof,
                "\"test-model\"",
                "json",
                "openai",
            );
            if !retry {
                assert_stream_failure(&trial, "upstream error event");
                continue;
            }
            assert_eq!(trial.status.code(), Some(0), "{:?}", trial.events);
            assert_eq!(trial.requests, 2);
            assert_eq!(trial.request_bodies[0], trial.request_bodies[1]);
            assert_eq!(last_stream_assistant(&trial)["content"], "recovered");
            assert!(trial
                .events
                .iter()
                .any(|event| *event == "ResponseDraftRejected"));
            assert!(!trial.stdout.contains("sensitive-fixture"));
            assert!(!trial.stderr.contains("sensitive-fixture"));
            assert!(!trial
                .events
                .iter()
                .any(|event| event.get("TurnError").is_some()));
        }
    }
}

#[test]
fn headless_responses_output_limit_and_filter_are_not_retried() {
    for reason in ["max_output_tokens", "content_filter"] {
        let body = stream_event(
            serde_json::json!({"type": "response.output_text.delta", "delta": "partial answer"}),
        ) + &stream_event(
            serde_json::json!({"type": "response.incomplete", "response": {
                "incomplete_details": {"reason": reason}, "usage": {"input_tokens": 7, "output_tokens": 2}
            }}),
        );
        let trial = run_headless_stream_with_options(
            &[body],
            StreamEnding::Eof,
            "\"test-model\"",
            "json",
            "openai",
        );
        if reason == "max_output_tokens" {
            assert_output_limit(&trial, 1);
            assert_eq!(last_stream_assistant(&trial)["content"], "partial answer");
            let usage = trial
                .events
                .iter()
                .find_map(|event| event.get("TokenUsage"))
                .unwrap();
            assert_eq!(usage["usage"]["prompt_tokens"], 7);
            assert_eq!(usage["usage"]["completion_tokens"], 2);
        } else {
            assert_stream_failure(&trial, reason);
        }
    }
}

#[test]
fn headless_responses_output_limit_validates_tools_before_execution() {
    for (arguments, valid) in [(r#"{"value":"recorded"}"#, true), ("{", false)] {
        let body = [
            serde_json::json!({"type": "response.output_item.done", "item": {
                "type": "function_call", "id": "probe", "call_id": "probe", "name": "stream_probe", "arguments": arguments
            }}),
            serde_json::json!({"type": "response.incomplete", "response": {
                "incomplete_details": {"reason": "max_output_tokens"}, "usage": {"input_tokens": 7, "output_tokens": 2}
            }}),
        ].into_iter().map(stream_event).collect::<String>();
        let trial = run_headless_stream_with_options(
            &[body],
            StreamEnding::Eof,
            "\"test-model\"",
            "json",
            "openai",
        );
        assert!(trial.tool_effect.is_none());
        assert!(!trial
            .events
            .iter()
            .any(|ev| ev.get("ToolStarted").is_some()));
        if valid {
            assert_output_limit(&trial, 1);
            assert!(last_stream_assistant(&trial).get("invocations").is_none());
        } else {
            assert_stream_failure_attempts(&trial, "tool-call arguments", 3);
        }
    }
}

#[test]
fn headless_stream_upstream_error() {
    for (error, cause) in [
        (
            stream_event(
                serde_json::json!({"error": {"message": "sensitive-fixture", "code": "invalid_request_error"}}),
            ),
            "upstream error event",
        ),
        (
            "event: error\ndata: sensitive-fixture\n\n".into(),
            "upstream error event",
        ),
        ("event: error\ndata:\n\n".into(), "upstream error event"),
        (
            stream_event(
                serde_json::json!({"error": {"message": "sensitive-fixture", "code": "insufficient_quota"}}),
            ),
            "API quota exceeded",
        ),
    ] {
        assert_stream_failure(
            &run_headless_stream(
                &[format!("{}{}{error}", stream_content(), stream_finish())],
                StreamEnding::Eof,
            ),
            cause,
        );
    }
}

#[test]
fn headless_stream_rate_limit_without_reset_backs_off_and_retries() {
    let error = stream_event(
        serde_json::json!({"error": {"message": "sensitive-fixture", "code": "rate_limit_exceeded"}}),
    );
    let response = format!("{}{}{error}", stream_content(), stream_finish());
    assert_stream_failure_attempts(
        &run_headless_stream(&[response], StreamEnding::Eof),
        "rate limited",
        6,
    );
}

#[test]
fn headless_stream_eof_without_finish_reason() {
    assert_stream_failure(
        &run_headless_stream(&[stream_content()], StreamEnding::Eof),
        "without finish_reason",
    );
}

#[test]
fn headless_stream_done_without_finish_reason() {
    let trial = run_headless_stream(
        &[format!("{}data: [DONE]\n\n", stream_content())],
        StreamEnding::Eof,
    );
    assert_stream_failure(&trial, "without finish_reason");
    let error = trial
        .events
        .iter()
        .find_map(|ev| ev.get("TurnError"))
        .unwrap();
    assert!(error["message"].as_str().unwrap().contains("done=true"));
}

#[test]
fn headless_stream_malformed_json() {
    assert_stream_failure(
        &run_headless_stream(
            &[format!(
                "{}{}data: {{sensitive-fixture}}\n\n",
                stream_content(),
                stream_finish()
            )],
            StreamEnding::Eof,
        ),
        "malformed JSON",
    );
}

#[test]
fn headless_stream_eof_during_event_recovers() {
    for tail in ["data: {\"sensitive-fixture\":", "data: {\"ok\":true}\n"] {
        let valid = stream_content() + &stream_finish();
        let trial = run_headless_stream(&[valid.clone() + tail, valid], StreamEnding::Eof);
        assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
        assert_eq!(trial.requests, 2);
        assert_eq!(trial.request_bodies[0], trial.request_bodies[1]);
        assert_eq!(last_stream_assistant(&trial)["content"], "partial 界");
    }
}

#[test]
fn headless_responses_stream_interruption_recovers_without_executing_drafts() {
    use serde_json::json;

    let draft = [
        json!({"type": "response.reasoning_summary_text.delta", "item_id": "reasoning-1", "summary_index": 0, "delta": "rejected-plan"}),
        json!({"type": "response.output_text.delta", "delta": "rejected-answer"}),
        json!({"type": "response.output_item.added", "item": {
            "type": "function_call", "id": "draft-1", "call_id": "draft-1", "name": "stream_probe", "arguments": ""
        }}),
        json!({"type": "response.function_call_arguments.delta", "item_id": "draft-1", "delta": "{\"value\":\"rejected-effect\"}"}),
        json!({"type": "response.output_item.done", "item": {
            "type": "function_call", "id": "draft-1", "call_id": "draft-1", "name": "stream_probe", "arguments": "{\"value\":\"rejected-effect\"}"
        }}),
    ].into_iter().map(stream_event).collect::<String>();
    let answer = [
        json!({"type": "response.output_text.delta", "delta": "recovered 界"}),
        json!({"type": "response.completed", "response": {"usage": {"input_tokens": 7, "output_tokens": 2}}}),
    ].into_iter().map(stream_event).collect::<String>();

    // Both an abruptly closed HTTP body and a clean EOF before response.completed
    // must restart the request, not accept or execute the streamed draft.
    for (ending, tail) in [
        (StreamEnding::NetworkFailures { first: 1, count: 2 }, ""),
        (StreamEnding::Eof, ""),
        (StreamEnding::Eof, "data: {\"sensitive-fixture\":"),
    ] {
        let failed = draft.clone() + tail;
        let trial = run_headless_stream_with_options(
            &[failed.clone(), failed, answer.clone()],
            ending,
            "\"test-model\"",
            "json",
            "openai",
        );
        assert_eq!(trial.status.code(), Some(0), "{:?}", trial.events);
        assert_eq!(trial.requests, 3);
        assert!(trial
            .request_bodies
            .windows(2)
            .all(|pair| pair[0] == pair[1]));
        assert!(trial.tool_effect.is_none());
        let assistant = last_stream_assistant(&trial);
        assert_eq!(assistant["content"], "recovered 界");
        assert!(!assistant.to_string().contains("rejected-"));
        assert_eq!(stream_event_count(&trial, "ResponseDraftRejected"), 2);
        assert_eq!(stream_event_count(&trial, "Retrying"), 2);
        assert_eq!(stream_event_count(&trial, "TokenUsage"), 1);
        assert!(!trial
            .events
            .iter()
            .any(|event| event.get("TurnError").is_some() || event.get("ToolStarted").is_some()));
    }
}

#[test]
fn headless_stream_network_interruption_exhausts_retry_budget() {
    let trial = run_headless_stream(&[stream_content()], StreamEnding::NetworkFailure);
    assert_stream_failure_attempts(&trial, "SSE network read failed", 6);
    assert!(trial
        .request_bodies
        .windows(2)
        .all(|pair| pair[0] == pair[1]));
    assert_eq!(stream_event_count(&trial, "ResponseDraftRejected"), 6);
    assert_eq!(stream_event_count(&trial, "Retrying"), 5);
}

#[test]
fn headless_stream_cancellation_during_network_retry() {
    let trial = run_headless_stream(&[stream_content()], StreamEnding::CancelDuringRetry);
    assert_eq!(trial.status.code(), Some(130), "{}", trial.stderr);
    assert_eq!(trial.requests, 1);
    assert!(trial.tool_effect.is_none());
    assert!(trial
        .events
        .iter()
        .any(|event| event.get("Retrying").is_some()));
    assert!(!trial
        .events
        .iter()
        .any(|event| event.get("TurnError").is_some()));
}

#[test]
fn headless_text_keeps_stdout_empty_when_cancelled_after_a_tool() {
    let progress = format!(
        "{}{}{}",
        stream_content(),
        stream_tool("{\"value\":\"recorded\"}", true),
        stream_finish_reason("tool_calls"),
    );
    let trial = run_headless_stream_with_options(
        &[progress, stream_content()],
        StreamEnding::Cancel,
        "\"test-model\"",
        "text",
        "openai-compatible",
    );
    assert_eq!(trial.status.code(), Some(130), "{}", trial.stderr);
    assert_eq!(trial.tool_effect.as_deref(), Some("recorded"));
    assert!(trial.stdout.is_empty());
}

#[test]
fn headless_stream_cancellation() {
    let trial = run_headless_stream(
        &[format!("{}data: {{", stream_content())],
        StreamEnding::Cancel,
    );
    assert_eq!(trial.status.code(), Some(130), "{}", trial.stderr);
    assert_eq!(trial.requests, 1);
    assert!(trial.tool_effect.is_none());
    assert!(!trial.events.iter().any(|ev| ev.get("TurnError").is_some()));
}

#[test]
fn headless_stream_incomplete_tool_is_not_executed() {
    for finish in [false, true] {
        let body = format!(
            "{}{}data: [DONE]\n\n",
            stream_tool("{\"value\":", true),
            if finish {
                stream_finish()
            } else {
                String::new()
            }
        );
        assert_stream_failure_attempts(
            &run_headless_stream(&[body], StreamEnding::Eof),
            if finish {
                "tool-call arguments"
            } else {
                "without finish_reason"
            },
            if finish { 3 } else { 1 },
        );
    }
}

#[test]
fn headless_stream_tool_finish_does_not_execute_before_stream_validation() {
    let tool = format!(
        "{}{}",
        stream_tool("{\"value\":\"recorded\"}", true),
        stream_finish()
    );
    for tail in [
        "data: {\"error\":{\"message\":\"sensitive-fixture\"}}\n\n",
        "data: {sensitive-fixture}\n\n",
        "data: {",
    ] {
        let trial = run_headless_stream(
            &[format!("{tool}{tail}"), stream_content() + &stream_finish()],
            StreamEnding::Eof,
        );
        if tail.ends_with("\n\n") {
            assert_stream_failure(
                &trial,
                if tail.contains("error") {
                    "upstream error event"
                } else {
                    "malformed JSON"
                },
            );
        } else {
            assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
            assert_eq!(trial.requests, 2);
            assert!(trial.tool_effect.is_none());
        }
        assert!(trial
            .events
            .iter()
            .any(|ev| ev.get("ToolCallDraftFinished").is_some()));
        assert!(!trial
            .events
            .iter()
            .any(|ev| ev.get("ToolStarted").is_some()));
        assert!(trial.tool_effect.is_none());
    }
}

#[test]
fn headless_stream_failure_after_tool_effect_does_not_replay() {
    let tool = format!(
        "{}{}",
        stream_tool("{\"value\":\"recorded\"}", true),
        stream_finish()
    );
    let answer =
        stream_event(serde_json::json!({"choices": [{"delta": {"content": "recovered"}}]}))
            + &stream_finish();
    let trial = run_headless_stream(
        &[tool, stream_content(), answer],
        StreamEnding::NetworkFailures { first: 2, count: 1 },
    );
    assert_eq!(trial.status.code(), Some(0), "{}", trial.stderr);
    assert_eq!(trial.requests, 3);
    assert_eq!(trial.request_bodies[1], trial.request_bodies[2]);
    assert_eq!(trial.tool_effect.as_deref(), Some("recorded"));
    assert_eq!(last_stream_assistant(&trial)["content"], "recovered");
    assert_eq!(
        trial
            .events
            .iter()
            .filter(|ev| ev.get("ToolStarted").is_some())
            .count(),
        1
    );
    assert!(!trial.events.iter().any(|ev| ev.get("TurnError").is_some()));
}

#[test]
fn headless_config_may_set_up_the_ui_that_a_running_session_lacks() {
    let output = run_headless_config(
        r#"
assert(not smelt.frontend.is_interactive())
smelt.ui.configure("diff", { width = 60 })
smelt.events.on("ready", function()
  local ok, err = pcall(smelt.dialog.new, {})
  assert(not ok and tostring(err):find("smelt.dialog.new", 1, true), tostring(err))
end)
assert(type(smelt.build.display) == "string")
assert(smelt.api_version == "1")
assert(type(smelt.permissions.check) == "function")
assert(type(smelt.engine.on_prepare_request) == "function")
assert(type(smelt.model.list) == "function")
assert(type(smelt.text.width) == "function")
local ok, err = pcall(smelt.engine.ask, { system = "test" })
assert(not ok and tostring(err):find("smelt.spawn", 1, true), tostring(err))
"#,
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        HEADLESS_CONFIG_LOADED
    );
}

#[test]
fn headless_resume_continues_saved_history_with_one_cwd_note() {
    let home = tempfile::tempdir().unwrap();
    let answer = |text: &str| {
        stream_event(serde_json::json!({"choices": [{"delta": {"content": text}}]}))
            + &stream_finish()
    };
    let run = |body: String, args: Vec<String>| {
        run_headless_stream_in(
            home.path(),
            &[body],
            StreamEnding::Eof,
            r#"models = { "test-model" }"#,
            "json",
            "openai-compatible",
            |_, command| {
                command.args(args);
            },
        )
    };
    let first = run(answer("first answer"), vec!["first question".into()]);
    assert_eq!(first.status.code(), Some(0), "{}", first.stderr);
    let id = first
        .events
        .iter()
        .find_map(|event| event["Session"]["id"].as_str())
        .expect("session id event")
        .to_owned();

    let second = run(
        answer("second answer"),
        vec!["--resume".into(), id, "second question".into()],
    );
    assert_eq!(second.status.code(), Some(0), "{}", second.stderr);
    let turn_id = |trial: &StreamingTrial| {
        trial
            .events
            .iter()
            .find_map(|event| event["HistoryUpdated"]["turn_id"].as_u64())
            .expect("history update event")
    };
    assert_eq!(turn_id(&second), turn_id(&first) + 1);
    let request = serde_json::to_string(&second.request_bodies[0]["messages"]).unwrap();
    let order: Vec<usize> = ["first question", "first answer", "second question"]
        .iter()
        .map(|text| {
            request
                .find(text)
                .unwrap_or_else(|| panic!("{text} in {request}"))
        })
        .collect();
    assert!(order.is_sorted(), "{request}");
    assert_eq!(
        request.matches("Current working directory").count(),
        1,
        "{request}"
    );
}

#[test]
fn headless_prints_notices_raised_while_config_loads() {
    let output = run_headless_config(r#"smelt.notify.warn("config notice")"#);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("warning: config notice"), "{stderr}");
    assert!(stderr.ends_with(HEADLESS_CONFIG_LOADED), "{stderr}");
}

#[path = "support/control.rs"]
mod control;

/// A newline-delimited RPC process driven as an external client.
struct RpcPeer {
    process: ChildProcessGroup,
    stdin: Option<std::process::ChildStdin>,
    messages: std::sync::mpsc::Receiver<serde_json::Value>,
    next_id: u64,
}

impl RpcPeer {
    fn acp(home: &Path, config: &Path) -> Self {
        Self::start(
            home,
            isolated_smelt_command(home)
                .env("SMELT_STREAM_TEST_KEY", "test-only")
                .args(["--acp", "--model", "test/test-model", "--config"])
                .arg(config),
        )
    }

    fn start(home: &Path, command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(File::create(home.join("stderr")).unwrap())
            .process_group(0)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, messages) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines() {
                let line = line.unwrap();
                let message =
                    serde_json::from_str(&line).unwrap_or_else(|error| panic!("{error}: {line}"));
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        Self {
            process: ChildProcessGroup::new(child),
            stdin,
            messages,
            next_id: 0,
        }
    }

    fn send(&mut self, message: serde_json::Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    /// Calls `method` and returns its result, with every message smelt sent
    /// meanwhile. Allows each tool call smelt asks about for the session.
    fn call(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> (serde_json::Value, Vec<serde_json::Value>) {
        self.next_id += 1;
        let id = self.next_id;
        self.send(
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        );
        let mut seen = Vec::new();
        loop {
            let message = self
                .messages
                .recv_timeout(smelt_test_support::wait::WATCHDOG)
                .unwrap_or_else(|_| panic!("no answer to {method}; saw {seen:?}"));
            if message["id"] == id && message.get("method").is_none() {
                let result = message
                    .get("result")
                    .unwrap_or_else(|| panic!("{method} failed: {message}"));
                return (result.clone(), seen);
            }
            if message["method"] == "session/request_permission" {
                self.send(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {"outcome": {"outcome": "selected", "optionId": "allow_always"}},
                }));
            }
            seen.push(message);
        }
    }

    /// Closes smelt's input, as an editor does when it is done, and waits
    /// for smelt to exit.
    fn finish(mut self) -> std::process::ExitStatus {
        self.stdin = None;
        let deadline = smelt_test_support::wait::deadline();
        loop {
            if let Some(status) = self.process.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "smelt RPC process did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Session updates of `kind` among `messages`.
fn acp_updates<'a>(
    messages: &'a [serde_json::Value],
    kind: &'a str,
) -> impl Iterator<Item = &'a serde_json::Value> {
    messages
        .iter()
        .map(|message| &message["params"]["update"])
        .filter(move |update| update["sessionUpdate"] == kind)
}

fn acp_text(messages: &[serde_json::Value], kind: &str) -> String {
    acp_updates(messages, kind)
        .filter_map(|update| update["content"]["text"].as_str())
        .collect()
}

#[test]
fn acp_session_asks_approval_once_and_loads_back() {
    let home = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(home.path()).unwrap();
    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = provider.local_addr().unwrap();
    let probe = |id: &str, value: &str| {
        stream_event(serde_json::json!({
            "choices": [{"delta": {"tool_calls": [{
                "index": 0, "id": id, "type": "function",
                "function": {"name": "write_probe", "arguments": serde_json::json!({"value": value}).to_string()}
            }]}}]
        })) + &stream_finish_reason("tool_calls")
    };
    let done = stream_event(serde_json::json!({"choices": [{"delta": {"content": "Done."}}]}))
        + &stream_finish();
    let bodies = [
        probe("probe", "approved"),
        done.clone(),
        probe("again", "remembered"),
        done,
    ];
    std::thread::spawn(move || {
        let mut answered = 0;
        for stream in provider.incoming() {
            let mut stream = stream.unwrap();
            if read_chat_request(&mut stream).is_none() {
                continue;
            }
            let body = &bodies[answered.min(bodies.len() - 1)];
            answered += 1;
            let _ = write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
        }
    });
    let config = cwd.join("profile");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        config.join("early.lua"),
        "smelt.builtins.disable({plugins={'title', 'predict'}})",
    )
    .unwrap();
    std::fs::write(
        config.join("init.lua"),
        format!(
            r#"
smelt.settings.autoupgrade = "off"
smelt.settings.auto_continue = "off"
smelt.provider.register("test", {{
  type = "openai-compatible",
  api_base = "http://{address}/v1",
  api_key_env = "SMELT_STREAM_TEST_KEY",
  models = {{ "test-model" }},
}})
smelt.tools.register({{
  name = "write_probe",
  description = "Record a test side effect",
  access = "write",
  parameters = {{ type = "object", properties = {{ value = {{ type = "string" }} }} }},
  execute = function(args)
    assert(smelt.fs.write("tool-executed", args.value))
    return {{ content = "recorded" }}
  end,
}})
"#
        ),
    )
    .unwrap();

    let mut acp = RpcPeer::acp(&cwd, &config);
    writeln!(acp.stdin.as_mut().unwrap(), "not json").unwrap();
    let (initialized, seen) = acp.call("initialize", serde_json::json!({"protocolVersion": 1}));
    assert_eq!(seen[0]["error"]["code"], -32700, "{seen:?}");
    assert_eq!(initialized["protocolVersion"], 1);
    assert_eq!(initialized["agentCapabilities"]["loadSession"], true);
    let (session, _) = acp.call(
        "session/new",
        serde_json::json!({"cwd": cwd, "mcpServers": []}),
    );
    let id = session["sessionId"].as_str().unwrap().to_owned();
    let (prompted, seen) = acp.call(
        "session/prompt",
        serde_json::json!({"sessionId": id, "prompt": [{"type": "text", "text": "Record it."}]}),
    );
    assert_eq!(prompted["stopReason"], "end_turn");
    let asked = seen
        .iter()
        .find(|message| message["method"] == "session/request_permission")
        .unwrap_or_else(|| panic!("no permission request: {seen:?}"));
    assert_eq!(asked["params"]["sessionId"], id.as_str());
    assert_eq!(asked["params"]["toolCall"]["toolCallId"], "probe");
    assert!(acp_updates(&seen, "tool_call_update")
        .any(|update| update["toolCallId"] == "probe" && update["status"] == "completed"));
    assert_eq!(acp_text(&seen, "agent_message_chunk"), "Done.");
    assert_eq!(
        std::fs::read_to_string(cwd.join("tool-executed")).unwrap(),
        "approved"
    );
    // A failed load and a list must leave both the conversation and its
    // approval active. The replay below checks the persisted history too.
    acp.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 100, "method": "session/load",
        "params": {"sessionId": "missing", "cwd": cwd, "mcpServers": []},
    }));
    let (_, seen) = acp.call("session/list", serde_json::json!({"cwd": cwd}));
    assert!(
        seen.iter()
            .any(|message| message["id"] == 100 && message["error"].is_object()),
        "{seen:?}"
    );
    let (prompted, seen) = acp.call(
        "session/prompt",
        serde_json::json!({"sessionId": id, "prompt": [{"type": "text", "text": "Again."}]}),
    );
    assert_eq!(prompted["stopReason"], "end_turn");
    assert!(
        seen.iter()
            .all(|message| message["method"] != "session/request_permission"),
        "always allowed: {seen:?}"
    );
    assert_eq!(
        std::fs::read_to_string(cwd.join("tool-executed")).unwrap(),
        "remembered"
    );
    let status = acp.finish();
    let stderr = std::fs::read_to_string(cwd.join("stderr")).unwrap();
    assert!(status.success(), "{stderr}");

    let mut acp = RpcPeer::acp(&cwd, &config);
    acp.call("initialize", serde_json::json!({"protocolVersion": 1}));
    let (listed, _) = acp.call("session/list", serde_json::json!({"cwd": cwd}));
    let listed = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["sessionId"] == id.as_str())
        .expect("listed session");
    assert_eq!(listed["title"], "Record it.");
    let (_, replayed) = acp.call(
        "session/load",
        serde_json::json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
    );
    let asked = acp_text(&replayed, "user_message_chunk");
    let first = asked.find("Record it.").expect(&asked);
    assert!(asked[first..].contains("Again."), "{asked}");
    let calls: Vec<_> = acp_updates(&replayed, "tool_call")
        .map(|update| (update["toolCallId"].as_str(), update["status"].as_str()))
        .collect();
    assert_eq!(
        calls,
        [
            (Some("probe"), Some("completed")),
            (Some("again"), Some("completed"))
        ]
    );
    assert_eq!(acp_text(&replayed, "agent_message_chunk"), "Done.Done.");
    assert!(acp.finish().success());
}

#[test]
fn headless_settings_load_before_the_message() {
    let output = run_headless_config(
        r#"
smelt.settings.autoupgrade = "off"
smelt.settings.fast_mode = true
assert(smelt.settings.autoupgrade == "off")
assert(smelt.settings.fast_mode == true)
"#,
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        HEADLESS_CONFIG_LOADED
    );
}

#[test]
fn headless_config_errors_end_the_run_before_the_message() {
    for (source, problem) in [
        (
            "error('invalid headless config')",
            "init.lua:7: invalid headless config",
        ),
        (
            "smelt.settings.unknown_setting = true",
            "init.lua:7: smelt.settings.unknown_setting: unknown setting",
        ),
        (
            "\nsmelt.settings.fast_mode = 'true'",
            "init.lua:8: smelt.settings.fast_mode: expected a boolean, got string",
        ),
    ] {
        let output = run_headless_config(source);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with("error: ") && stderr.trim_end().ends_with(problem),
            "{stderr}"
        );
    }
}

/// Saves `session` with `transcript` as a fresh stored session.
fn commit_session_fixture(
    state_root: &std::path::Path,
    session: &smelt_session::Session,
    transcript: &smelt_transcript::transcript_model::BlockHistory,
) {
    let mut commit = smelt_session::full_commit(session).expect("build session fixture");
    commit.transcript = Some(smelt_store::TranscriptRecordChanges::replace_from(
        0,
        transcript.stored_rows().expect("encode transcript fixture"),
    ));
    smelt_store::Store::new(state_root)
        .writer(&session.id)
        .expect("own session fixture")
        .commit(&smelt_session::store_identity(session), &commit)
        .expect("commit session fixture");
}
