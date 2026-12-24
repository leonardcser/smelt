//! Sessions that come to a terminal, leave it and run on without one.
use super::*;

/// A terminal with smelt in it.
struct Screen {
    master: File,
    parser: vt100::Parser,
    process: ChildProcessGroup,
}

impl Screen {
    fn open(mut cmd: Command) -> Self {
        cmd.env("TERM", "xterm-256color").env("NO_COLOR", "1");
        let (master, process) = spawn_in_pty(cmd);
        Self {
            master,
            parser: pty_terminal(),
            process,
        }
    }

    fn attach(home: &Path, session: &str) -> Self {
        let mut cmd = command(home);
        cmd.args(["--resume", session]);
        Self::open(cmd)
    }

    fn wait_for(&mut self, text: &str) {
        wait_screen(&mut self.master, &mut self.parser, text);
    }

    fn type_text(&mut self, text: &str) {
        self.master.write_all(text.as_bytes()).unwrap();
    }

    /// The exit status, once the process that the terminal runs ended.
    fn closed(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let mut output = Vec::new();
            drain_pty(&mut self.master, &mut output);
            self.parser.process(&output);
            if let Some(status) = self.process.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "the window did not close");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// A session that can outlive its terminals, until the test ends.
struct Owner(libc::pid_t);

impl Owner {
    fn of(rpc: &mut RpcPeer, session: &str) -> Self {
        let status = rpc.call("sessions/get", json!({"session":session})).0;
        Self(status["pid"].as_i64().unwrap() as libc::pid_t)
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        // It leads a group of its own, with everything it runs.
        unsafe { libc::kill(-self.0, libc::SIGKILL) };
    }
}

fn wait_window(rpc: &mut RpcPeer, session: &str, window: Option<u32>) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = rpc.call("sessions/get", json!({"session":session})).0;
        if status["window"] == json!(window) {
            return status;
        }
        assert!(Instant::now() < deadline, "{window:?}: {status}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_turn_goes_on_without_a_window_and_shows_in_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 3);
    cmd.arg("--control");
    let mut first = Screen::open(cmd);
    first.wait_for("test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    let _owner = Owner::of(&mut rpc, &session);
    let status = wait_window(&mut rpc, &session, Some(first.process.child.id()));

    first.type_text("hello\r");
    answer(request().0, "hi there");
    first.wait_for("hi there");

    // A restart keeps the window, and the session can still leave it.
    rpc.call(
        "sessions/subscribe",
        json!({"session":session,"events":true}),
    );
    first.type_text("/restart\r");
    while next(&rpc)["method"] != "sessions/closed" {}
    first.wait_for("hi there");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    assert_eq!(discover(&mut rpc), session);
    wait_window(&mut rpc, &session, Some(first.process.child.id()));
    first.type_text("go on\r");
    let (stream, _) = request();
    first.type_text("/detach\r");
    assert!(first.closed().success());
    assert!(first.parser.screen().contents().contains(&session));
    let detached = wait_window(&mut rpc, &session, None);
    assert_eq!(detached["pid"], status["pid"]);
    assert_eq!(detached["state"], "busy");
    answer(stream, "finished unseen");
    wait_turns(&mut rpc, &session, 2);

    let mut second = Screen::attach(home, &session);
    second.wait_for("finished unseen");
    wait_window(&mut rpc, &session, Some(second.process.child.id()));
    let mut third = Screen::attach(home, &session);
    third.wait_for("finished unseen");
    assert!(second.closed().success());

    third.type_text("still here\r");
    answer(request().0, "yes");
    third.wait_for("yes");
    third.type_text("/exit\r");
    assert!(third.closed().success());
    rpc.send(json!({"jsonrpc":"2.0","id":7,"method":"sessions/get","params":{"session":session}}));
    assert!(next(&rpc)["error"].is_object());
}

#[test]
fn a_crash_leaves_the_terminal_usable() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (mut cmd, _request) = model(home, "", 1);
    cmd.arg("--control");
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    let status = wait_window(&mut rpc, &session, Some(screen.process.child.id()));
    assert!(screen.parser.screen().alternate_screen());
    let pid = status["pid"].as_i64().unwrap() as libc::pid_t;
    unsafe { libc::kill(pid, libc::SIGKILL) };
    assert_eq!(screen.closed().code(), Some(128 + libc::SIGKILL));
    let shown = screen.parser.screen();
    assert!(!shown.alternate_screen() && !shown.hide_cursor() && !shown.bracketed_paste());
}

#[test]
fn an_unattended_session_denies_what_nobody_can_approve() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (mut cmd, request) = model(
        home,
        r#"
smelt.settings.unattended = true
smelt.tools.register({
  name = 'write_probe', description = 'Record a test side effect', access = 'write',
  parameters = {type='object', properties={}},
  execute = function() assert(smelt.fs.write('tool-executed', 'yes')) end,
})
"#,
        2,
    );
    cmd.args(["--mode", "read", "write something"]);
    let _owner = worker(cmd);
    let (stream, body) = request();
    let tools = body["tools"].to_string();
    assert!(!tools.contains("ask_user_question"), "{tools}");
    call_tool(stream, "write_probe", json!({}));
    let (_stream, body) = request();
    let result = body["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
    assert!(result.contains("nobody can answer"), "{result}");
    assert!(!home.join("tool-executed").exists());
}

#[test]
fn a_window_moves_to_an_agent_while_the_session_waits_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (mut cmd, request) = model(
        home,
        "require('smelt.plugins.delegate').setup({ model = 'test/test-model', idle_exit = 30 })",
        3,
    );
    cmd.args(["--control", "--mode", "read"]);
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let parent = discover(&mut rpc);
    let _owner = Owner::of(&mut rpc, &parent);
    let window = screen.process.child.id();

    screen.type_text("ask an agent\r");
    let task = json!({"title":"Find marker", "task":"find the marker"});
    call_tool(request().0, "delegate", task);
    let (agent, _) = request();
    screen.type_text("/subagents\r");
    screen.wait_for("o attach");
    screen.type_text("o");
    let status = wait_window(&mut rpc, &parent, None);
    assert_eq!(status["state"], "busy");
    answer(agent, "the marker is 42");
    screen.wait_for("the marker is 42");
    let (stream, body) = request();
    assert!(body["messages"].to_string().contains("the marker is 42"));
    answer(stream, "the agent found it");
    wait_turns(&mut rpc, &parent, 1);

    let mut other = Screen::attach(home, &parent);
    other.wait_for("the agent found it");
    assert!(screen.process.child.try_wait().unwrap().is_none());
    assert_ne!(other.process.child.id(), window);
    for session in [&mut other, &mut screen] {
        session.type_text("/exit\r");
        assert!(session.closed().success());
    }
}

/// Let the session in a window draw until the terminal, which nobody reads any
/// more, as when its connection drops, takes nothing. The session waits for it
/// once, then goes on. Returns how many turns that took.
fn stall(rpc: &mut RpcPeer, session: &str, request: &impl Fn() -> (TcpStream, Value)) -> usize {
    let mut slowest = Duration::ZERO;
    let mut turn = 0;
    while slowest < Duration::from_secs(1) {
        turn += 1;
        let started = Instant::now();
        rpc.call("sessions/send", json!({"session":session, "text":"go on"}));
        let text: String = (0..200)
            .map(|line| format!("{} {}\n\n", turn * line, "word ".repeat(18)))
            .collect();
        answer(request().0, &format!("{text}end of {turn}"));
        wait_turns(rpc, session, turn);
        slowest = slowest.max(started.elapsed());
    }
    turn
}

#[test]
fn a_terminal_that_stopped_taking_output_does_not_hold_up_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 60);
    cmd.arg("--control");
    let mut stalled = Screen::open(cmd);
    stalled.wait_for("test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    let _owner = Owner::of(&mut rpc, &session);
    let turn = stall(&mut rpc, &session, &request);
    let started = Instant::now();
    rpc.call("sessions/get", json!({"session":session}));
    assert!(started.elapsed() < Duration::from_secs(1));
    let mut other = Screen::attach(home, &session);
    other.wait_for(&format!("end of {turn}"));
    // The connection is back.
    assert!(stalled.closed().success());
    assert!(!stalled.parser.screen().alternate_screen());
}

#[test]
fn a_session_that_ends_while_its_terminal_is_stalled_leaves_it_usable() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 60);
    cmd.arg("--control");
    let mut stalled = Screen::open(cmd);
    stalled.wait_for("test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    let _owner = Owner::of(&mut rpc, &session);
    stall(&mut rpc, &session, &request);
    rpc.call("sessions/stop", json!({"session":session}));
    assert!(stalled.closed().success());
    let shown = stalled.parser.screen();
    assert!(!shown.alternate_screen() && !shown.hide_cursor() && !shown.bracketed_paste());
}

/// Close the terminal itself, as its window or a lost connection does.
fn close_terminal(screen: &mut Screen) {
    screen.master = File::open("/dev/null").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while screen.process.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the window did not close");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_ended(rpc: &mut RpcPeer, session: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let get =
        json!({"jsonrpc":"2.0","id":"ended","method":"sessions/get","params":{"session":session}});
    loop {
        rpc.send(get.clone());
        if next(rpc)["error"].is_object() {
            return;
        }
        assert!(Instant::now() < deadline, "the session did not end");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_session_finishes_its_turn_after_its_terminal_closed_and_then_ends() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 2);
    cmd.arg("--control");
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    let _owner = Owner::of(&mut rpc, &session);
    screen.type_text("hello\r");
    let (stream, _) = request();
    close_terminal(&mut screen);
    let status = wait_window(&mut rpc, &session, None);
    assert_eq!(status["state"], "busy");
    answer(stream, "finished unseen");
    wait_ended(&mut rpc, &session);

    let mut again = Screen::attach(home, &session);
    again.wait_for("finished unseen");
    again.type_text("/exit\r");
    assert!(again.closed().success());
}

#[test]
fn a_session_that_needs_its_user_ends_with_its_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 1);
    cmd.args(["--control", "--mode", "read"]);
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    let _owner = Owner::of(&mut rpc, &session);
    screen.type_text("write it\r");
    let (stream, _) = request();
    close_terminal(&mut screen);
    wait_window(&mut rpc, &session, None);
    // It asks only once nobody can answer any more.
    call_tool(
        stream,
        "write_file",
        json!({"file_path": home.join("new"), "content": "x"}),
    );
    wait_ended(&mut rpc, &session);
    assert!(!home.join("new").exists());
}

#[test]
fn leaving_a_running_turn_takes_a_second_exit() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (cmd, request) = model(home, "", 1);
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    screen.type_text("hello\r");
    let _stream = request();
    screen.type_text("/exit\r");
    screen.wait_for("/detach keeps it running");
    screen.type_text("/exit\r");
    assert!(screen.closed().success());
}

#[test]
fn a_closing_terminal_lets_the_session_end_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (cmd, _request) = model(
        home,
        "smelt.events.on('unload', function(ctx) smelt.state.persistent('test'):set('ended', ctx.reason) end)",
        1,
    );
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    // The shell and the kernel both send it.
    for _ in 0..3 {
        unsafe { libc::kill(screen.process.id, libc::SIGHUP) };
        std::thread::sleep(Duration::from_millis(1));
    }
    screen.closed();
    let saved = home.join("state/smelt/plugins/test.json");
    assert!(std::fs::read_to_string(saved)
        .unwrap()
        .contains("terminated"));
}

#[test]
fn a_prompt_can_be_piped_to_a_session_in_a_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (cmd, request) = model(home, "", 2);
    let mut shell = Command::new("sh");
    shell
        .args([
            "-c",
            r#"printf 'from a pipe' | "$0" "$@" --prompt-file /dev/stdin"#,
        ])
        .arg(cmd.get_program())
        .args(cmd.get_args())
        .current_dir(cmd.get_current_dir().unwrap_or(home));
    for (name, value) in cmd.get_envs() {
        match value {
            Some(value) => shell.env(name, value),
            None => shell.env_remove(name),
        };
    }
    let mut screen = Screen::open(shell);
    let (stream, body) = request();
    assert!(body["messages"].to_string().contains("from a pipe"));
    answer(stream, "got it");
    screen.wait_for("got it");
    screen.type_text("typed\r");
    let (stream, body) = request();
    assert!(body["messages"].to_string().contains("typed"));
    answer(stream, "that too");
    screen.wait_for("that too");
}
