//! Sessions that come to a terminal, leave it and run on without one.
use super::*;

/// A terminal with smelt in it.
pub(super) struct Screen {
    master: File,
    parser: vt100::Parser,
    process: ChildProcessGroup,
}

/// Whether the UI in the terminal was replaced by one that shows `session`,
/// as it is when the session restarts.
pub(super) fn resumes(ui: &ChildProcessGroup, session: &str) -> bool {
    let mut ps = Command::new("ps");
    ps.args(["-ww", "-o", "args=", "-p", &ui.id.to_string()]);
    let args = ps.output().unwrap().stdout;
    String::from_utf8_lossy(&args).contains(&format!("--resume {session}"))
}

impl Screen {
    pub(super) fn open(mut cmd: Command) -> Self {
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

    fn preview(home: &Path, session: &str) -> Self {
        let mut cmd = command(home);
        cmd.args(["--preview", "--resume", session]);
        Self::open(cmd)
    }

    pub(super) fn wait_for(&mut self, text: &str) {
        wait_screen(&mut self.master, &mut self.parser, text);
    }

    /// Waits until a preview tells which session it shows next.
    fn told_session(&mut self) -> String {
        let deadline = smelt_test_support::wait::deadline();
        let mut output = Vec::new();
        loop {
            drain_pty(&mut self.master, &mut output);
            let text = String::from_utf8_lossy(&output);
            let told = text.split_once("\x1b]7635;session;");
            if let Some((address, _)) = told.and_then(|(_, rest)| rest.split_once('\x07')) {
                let address = address.to_owned();
                self.parser.process(&output);
                return address;
            }
            assert!(Instant::now() < deadline, "{text}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Waits until the line with the cursor shows `text`.
    pub(super) fn wait_for_prompt(&mut self, text: &str) {
        let deadline = smelt_test_support::wait::deadline();
        loop {
            self.read();
            let screen = self.parser.screen();
            let row = usize::from(screen.cursor_position().0);
            let line = screen.rows(0, screen.size().1.get()).nth(row);
            if line.is_some_and(|line| line.contains(text)) {
                return;
            }
            assert!(Instant::now() < deadline, "{}", self.contents());
        }
    }

    /// Waits until the UI runs again in a new process, which shows `session`
    /// and `text`.
    pub(super) fn wait_restarted(&mut self, session: &str, text: &str) {
        let deadline = smelt_test_support::wait::deadline();
        while !resumes(&self.process, session) {
            assert!(Instant::now() < deadline, "{}", self.contents());
            self.read();
        }
        // The old process took its picture along when it left the full screen.
        self.wait_for(text);
    }

    /// Takes what smelt drew since the last look.
    pub(super) fn read(&mut self) {
        let mut output = Vec::new();
        drain_pty(&mut self.master, &mut output);
        self.parser.process(&output);
        std::thread::sleep(Duration::from_millis(10));
    }

    pub(super) fn contents(&self) -> String {
        self.parser.screen().contents()
    }

    pub(super) fn type_text(&mut self, text: &str) {
        self.master.write_all(text.as_bytes()).unwrap();
    }

    /// The exit status, once the process that the terminal runs ended.
    fn closed(&mut self) -> std::process::ExitStatus {
        let deadline = smelt_test_support::wait::deadline();
        loop {
            self.read();
            if let Some(status) = self.process.child.try_wait().unwrap() {
                // What it wrote last.
                self.read();
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "the window did not close:\n{}",
                self.contents()
            );
        }
    }
}

/// Waits until `window` is the latest UI that shows the session.
fn wait_window(rpc: &mut RpcPeer, session: &str, window: Option<&Screen>) -> Value {
    let window = window.map(|it| it.process.child.id());
    let deadline = smelt_test_support::wait::deadline();
    loop {
        let status = rpc.call("sessions/get", json!({"session":session})).0;
        if status["window"] == json!(window) {
            return status;
        }
        assert!(Instant::now() < deadline, "{window:?}: {status}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_other_pid(rpc: &mut RpcPeer, session: &str, pid: &Value) -> Value {
    let deadline = smelt_test_support::wait::deadline();
    let get =
        json!({"jsonrpc":"2.0","id":"pid","method":"sessions/get","params":{"session":session}});
    loop {
        rpc.send(get.clone());
        let now = &next(rpc)["result"]["pid"];
        if !now.is_null() && now != pid {
            return now.clone();
        }
        assert!(Instant::now() < deadline, "{now}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Waits until nothing of the session would be lost.
pub(super) fn wait_saved(rpc: &mut RpcPeer, session: &str) {
    let deadline = smelt_test_support::wait::deadline();
    while rpc.call("sessions/get", json!({"session":session})).0["unflushed"] != false {
        assert!(Instant::now() < deadline, "the session was not saved");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Ends the process of the session at once and returns its ID.
fn kill_session(rpc: &mut RpcPeer, session: &str) -> Value {
    let pid = rpc.call("sessions/get", json!({"session":session})).0["pid"].clone();
    // SAFETY: only signals the process of this session.
    unsafe { libc::kill(pid.as_i64().unwrap() as libc::pid_t, libc::SIGKILL) };
    pid
}

#[test]
fn a_turn_goes_on_without_a_window_and_shows_in_the_next_one() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 3);
    cmd.arg("--control");
    let mut first = Screen::open(cmd);
    first.wait_for("test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    let status = wait_window(&mut rpc, &session, Some(&first));

    first.type_text("hello\r");
    answer(request().0, "hi there");
    first.wait_for("hi there");

    // A restart keeps the window, and the session can still leave it.
    rpc.call(
        "sessions/subscribe",
        json!({"session":session,"events":true}),
    );
    first.type_text("/restart");
    first.wait_for("restart into the installed smelt");
    first.type_text("\r");
    first.wait_restarted(&session, "hi there");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    assert_eq!(discover(&mut rpc), session);
    wait_window(&mut rpc, &session, Some(&first));
    first.type_text("go on\r");
    let (stream, _) = request();
    first.type_text("/detach\r");
    assert!(first.closed().success());
    let left = first.contents();
    assert!(left.contains(&session), "{left}");
    let detached = wait_window(&mut rpc, &session, None);
    assert_eq!(detached["pid"], status["pid"]);
    assert_eq!(detached["state"], "busy");
    answer(stream, "finished unseen");
    wait_turns(&mut rpc, &session, 2);

    let mut second = Screen::attach(home, &session);
    second.wait_for("finished unseen");
    wait_window(&mut rpc, &session, Some(&second));
    let mut third = Screen::attach(home, &session);
    third.wait_for("finished unseen");
    wait_window(&mut rpc, &session, Some(&third));

    // Both show the session, which ends with the last of them.
    third.type_text("still here\r");
    second.wait_for("still here");
    answer(request().0, "yes to both");
    second.wait_for("yes to both");
    third.wait_for("yes to both");
    // Leaving a running turn would take a second exit.
    second.wait_for("● done");
    third.wait_for("● done");
    third.type_text("/exit\r");
    assert!(third.closed().success());
    // The session stays for the other window.
    wait_window(&mut rpc, &session, Some(&second));
    second.type_text("/exit\r");
    assert!(second.closed().success());
    wait_ended(&mut rpc, &session);
}

#[test]
fn a_window_names_and_reaches_the_message_of_a_turn_longer_than_it_loads_at_once() {
    let dir = Home::new();
    let home = dir.path();
    let _model = model(home, "", 1);
    let mut session = smelt_session::Session::new(1, home.to_owned());
    let mut transcript = smelt_transcript::content::transcript::Transcript::new();
    let question = "what does the harbor need";
    session
        .history
        .push(protocol::HistoryItem::user(protocol::Content::text(
            question,
        )));
    transcript.push_with_origin(
        smelt_core::Block::User {
            text: question.into(),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        },
        smelt_core::BlockOrigin::History(0),
    );
    // 6 MiB, more than one update brings. A window first gets the last 256 KiB.
    for part in 0..384 {
        let more = "more of it\n\n".repeat(1400);
        let text = format!("part {part} starts\n\n{more}part {part} ends");
        session.history.push(protocol::HistoryItem::assistant(
            protocol::AssistantStep::terminal(
                Some(protocol::Content::text(&text)),
                None,
                Vec::new(),
            ),
        ));
        transcript.push_with_origin(
            smelt_core::Block::Text {
                content: text.into(),
            },
            smelt_core::BlockOrigin::History(part + 1),
        );
    }
    commit_session_fixture(&home.join("state/smelt"), &session, &transcript.history);

    let mut screen = Screen::attach(home, &session.id);
    screen.wait_for("part 383 ends");
    screen.wait_for(&format!("↑ {question}"));
    screen.type_text("\x1b[<0;5;1M\x1b[<0;5;1m");
    screen.wait_for("part 0 starts");
    screen.type_text("\x1b[1;5F");
    screen.wait_for("part 383 ends");

    // The top of the scrollbar is the start of the whole transcript.
    let column = screen.parser.screen().size().1;
    screen.type_text(&format!("\x1b[<0;{column};1M\x1b[<0;{column};1m"));
    screen.wait_for("part 0 starts");
    screen.type_text("\x1b[1;5F");
    screen.wait_for("part 383 ends");
}

#[test]
fn a_session_that_crashed_runs_again_in_its_window() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 1);
    cmd.args(["--control", "--mode", "read"]);
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    screen.type_text("hello\r");
    answer(request().0, "hi there");
    screen.wait_for("hi there");
    let mode = json!({"session":session, "mode":"plan"});
    rpc.call("sessions/set_mode", mode);
    wait_saved(&mut rpc, &session);
    screen.type_text("a draft");
    let pid = kill_session(&mut rpc, &session);
    screen.wait_for("had stopped and starts again");
    wait_other_pid(&mut rpc, &session, &pid);
    // The old frame can still show both the answer and the draft.
    let status = wait_window(&mut rpc, &session, Some(&screen));
    screen.wait_for("hi there");
    screen.wait_for("a draft");
    assert_eq!(status["session"]["mode"], "plan", "{status}");

    // One that does not stay up leaves a usable terminal.
    kill_session(&mut rpc, &session);
    assert_eq!(screen.closed().code(), Some(1));
    let shown = screen.parser.screen();
    assert!(!shown.alternate_screen() && !shown.hide_cursor() && !shown.bracketed_paste());
    assert!(
        shown.contents().contains("stopped unexpectedly"),
        "{}",
        shown.contents()
    );
}

#[test]
fn a_restart_goes_on_with_the_running_turn_and_what_is_queued() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(
        home,
        r#"
if smelt.frontend.runs_session() then
  smelt.events.on('ready', function()
    smelt.fs.write('starts', (smelt.fs.read('starts') or '') .. 'x')
  end)
end
smelt.tools.register({
  name = 'slow_probe', description = 'Run until a restart waits for it', access = 'read',
  parameters = {type='object', properties={}},
  execute = function()
    repeat
      smelt.sleep(10)
      local restart = smelt.signal.get('restart')
    until restart and restart.waiting == 'before the next model request'
    return 'the probe ran'
  end,
})
"#,
        3,
    );
    cmd.arg("--control");
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    let send = |text| json!({"session":session, "text":text});
    let first = rpc.call("sessions/send", send("probe it")).0;
    call_tool(request().0, "slow_probe", json!({}));
    screen.wait_for("slow_probe");
    let second = rpc.call("sessions/send", send("the queued one")).0;
    screen.wait_for("the queued one");
    let waits = command(home)
        .args(["session", "wait", &session])
        .arg(second["submission"].as_str().unwrap())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    screen.type_text("/restart\r");
    screen.wait_for("restarts before the next model request");

    // The tool still ends in the process that started it. The next request
    // comes from another one.
    let (stream, body) = request();
    let messages = body["messages"].to_string();
    assert!(messages.contains("the probe ran"), "{messages}");
    assert!(!messages.contains("the queued one"), "{messages}");
    assert_eq!(std::fs::read_to_string(home.join("starts")).unwrap(), "xx");
    answer(stream, "probed after the restart");
    screen.wait_for("probed after the restart");
    let (stream, body) = request();
    assert!(body["messages"].to_string().contains("the queued one"));
    answer(stream, "both are done");
    screen.wait_for("both are done");
    // Whoever waited through the restart gets the answer too.
    let waited = waits.wait_with_output().unwrap();
    let waited = String::from_utf8(waited.stdout).unwrap();
    assert_eq!(waited.trim(), "both are done");

    let mut wait = |sent: &Value| {
        let submission = json!({"session":session, "submission":sent["submission"]});
        rpc.call("sessions/wait", submission).0
    };
    let (first, second) = (wait(&first), wait(&second));
    assert_eq!(first["text"], "probed after the restart");
    assert_eq!(second["text"], "both are done");
    let turns = rpc.call("sessions/turns", json!({"session":session})).0;
    let turns = turns["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2, "{turns:?}");
    assert!(turns.iter().all(|turn| turn["outcome"] == "complete"));
}

#[test]
fn a_window_shows_a_queued_message_until_the_session_sends_it() {
    let dir = Home::new();
    let home = dir.path();
    let (cmd, request) = model(home, "", 2);
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    screen.type_text("hello\r");
    let (stream, _) = request();
    screen.wait_for("working");
    screen.type_text("typed meanwhile\r");
    screen.wait_for("› typed meanwhile");
    screen.type_text("a draft");
    screen.wait_for("a draft");
    let shown = screen.contents();
    assert!(shown.contains("› typed meanwhile"), "{shown}");
    assert_eq!(shown.matches("typed meanwhile").count(), 1, "{shown}");

    answer(stream, "hi there");
    let (stream, body) = request();
    let messages = body["messages"].to_string();
    assert_eq!(messages.matches("typed meanwhile").count(), 1, "{messages}");
    answer(stream, "that one too");
    screen.wait_for("that one too");
    // With nothing left to do, Ctrl+C clears the draft and then quits.
    screen.wait_for("● done");
    screen.type_text("\x03");
    while screen.contents().contains("a draft") {
        screen.read();
    }
    std::thread::sleep(Duration::from_millis(600));
    screen.type_text("\x03");
    assert!(screen.closed().success());
}

#[test]
fn a_crash_leaves_the_turn_and_the_queue_to_the_user() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 3);
    cmd.arg("--control");
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    screen.type_text("hello\r");
    let _unanswered = request();
    screen.wait_for("working");
    screen.type_text("typed meanwhile\r");
    screen.wait_for("typed meanwhile");
    wait_saved(&mut rpc, &session);

    let pid = kill_session(&mut rpc, &session);
    screen.wait_for("had stopped and starts again");
    wait_other_pid(&mut rpc, &session, &pid);
    screen.wait_for("typed meanwhile");

    screen.type_text("\r");
    let (stream, body) = request();
    let messages = body["messages"].to_string();
    assert!(messages.contains("hello"), "{messages}");
    answer(stream, "hello again");
    screen.wait_for("hello again");
}

#[test]
fn an_unattended_session_denies_what_nobody_can_approve() {
    let dir = Home::new();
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
    let dir = Home::new();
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

#[test]
fn a_window_shows_the_background_commands_of_its_session() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(
        home,
        "smelt.transcript.header:add('state', function(ctx)
             local state = ctx.block.background_state
             return state and { text = 'command is ' .. state }
         end, { section = 'tail' })",
        3,
    );
    cmd.args(["--control", "--mode", "read"]);
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    screen.type_text("run it\r");
    let command = "echo job-$((40 + 2)); until [ -e finish ]; do sleep 0.1; done; echo finished";
    call_tool(
        request().0,
        "bash",
        json!({"description":"Wait for the file", "command":command, "run_mode":"background"}),
    );
    answer(request().0, "it runs");
    screen.wait_for("it runs");
    screen.wait_for("● done");
    screen.wait_for("1 proc");
    screen.wait_for("command is running");

    screen.type_text("/ps\r");
    screen.wait_for("1 running");
    screen.wait_for("job-42");
    screen.type_text("\x1b");
    screen.wait_for("command is running");

    std::fs::write(home.join("finish"), "").unwrap();
    answer(request().0, "it finished");
    screen.wait_for("it finished");
    screen.wait_for("command is completed");
}

#[test]
fn a_window_knows_how_long_its_session_waits_for_a_command() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(
        home,
        "smelt.statusline:add('wait', { signals = { 'work_foreground_elapsed_ms' }, render = function()
             local count = smelt.signal.get('work_foreground_count')
             local waited = smelt.signal.get('work_foreground_elapsed_ms')
             return count > 0 and waited > 500 and { text = count .. ' waits' } or nil
         end })",
        2,
    );
    cmd.args(["--control", "--mode", "read"]);
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    screen.type_text("run it\r");
    // It outlives the session, which the test kills.
    call_tool(request().0, "bash", json!({"command":"sleep 20"}));
    screen.wait_for("1 waits");
    screen.type_text("\x07");
    answer(request().0, "it goes on");
    screen.wait_for("it goes on");
    screen.wait_for("1 proc");
}

/// Waits until the statusline shows `mode` and the prompt bar `effort`.
fn wait_selection(screen: &mut Screen, mode: &str, effort: &str) {
    let deadline = smelt_test_support::wait::deadline();
    loop {
        let shown = screen.contents();
        let statusline = shown.lines().last().unwrap_or_default().to_owned();
        let bar = shown
            .lines()
            .any(|line| line.contains("─") && line.contains(&format!("test-model {effort} ")));
        if statusline.contains(&format!("{mode} ")) && bar {
            return;
        }
        assert!(Instant::now() < deadline, "{mode} {effort}:\n{shown}");
        screen.read();
    }
}

#[test]
fn a_window_shows_the_mode_and_effort_that_its_session_has_after_every_key() {
    const NEXT_MODE: &str = "\x1b[Z";
    const NEXT_EFFORT: &str = "\x14";
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 1);
    cmd.args(["--control", "--mode", "read", "--reasoning-effort", "low"]);
    cmd.args(["--reasoning-cycle", "low,medium,high"]);
    let mut screen = Screen::open(cmd);
    wait_selection(&mut screen, "read", "low");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    let mut check = |screen: &mut Screen, mode: &str, effort: &str| {
        wait_selection(screen, mode, effort);
        let deadline = smelt_test_support::wait::deadline();
        loop {
            let status = rpc.call("sessions/get", json!({"session":session})).0;
            if status["session"]["mode"] == mode && status["reasoning"] == effort {
                break;
            }
            assert!(Instant::now() < deadline, "{mode} {effort}: {status}");
        }
        // What the session says next changes nothing.
        for _ in 0..10 {
            screen.read();
        }
        wait_selection(screen, mode, effort);
    };
    screen.type_text(NEXT_EFFORT);
    check(&mut screen, "read", "medium");
    screen.type_text(NEXT_MODE);
    check(&mut screen, "plan", "medium");
    // Faster than the session answers.
    for _ in 0..10 {
        screen.type_text(NEXT_MODE);
        screen.type_text(NEXT_EFFORT);
        std::thread::sleep(Duration::from_millis(3));
    }
    check(&mut screen, "yolo", "high");

    screen.type_text("hello\r");
    let (stream, _) = request();
    screen.wait_for("working");
    screen.type_text(NEXT_MODE);
    screen.wait_for("read* ");
    answer(stream, "hi there");
    check(&mut screen, "read", "high");
}

#[test]
fn a_window_goes_on_after_a_command_of_the_session_that_changes_nothing() {
    let dir = Home::new();
    let home = dir.path();
    let (cmd, _request) = model(
        home,
        &format!(
            "smelt.cmd.register('nothing', function() assert(smelt.fs.write('{}', '')) end, {{ home = 'session' }})
             local drawn = 0
             smelt.statusline:add('turn', {{ signals = {{ 'cursor_pos' }}, render = function()
                 drawn = drawn + 1
                 local turn = smelt.engine.state().turn_active and 'a turn' or 'no turn'
                 return {{ text = turn .. ' in draw ' .. drawn .. '.' }}
             end }})",
            home.join("ran").display()
        ),
        0,
    );
    // The latest draw of the statusline, if it says that no turn runs.
    let idle_draw = |screen: &Screen| {
        let shown = screen.contents();
        let (_, draw) = shown.rsplit_once("no turn in draw ")?;
        draw.split('.').next()?.parse::<u32>().ok()
    };
    let mut screen = Screen::open(cmd);
    screen.wait_for("no turn");
    screen.type_text("/nothing\r");
    smelt_test_support::wait::until("the command to run", || home.join("ran").exists());
    screen.read();
    let before = idle_draw(&screen);
    // Moves the cursor, which draws the statusline again.
    let deadline = smelt_test_support::wait::deadline();
    while idle_draw(&screen).is_none_or(|draw| Some(draw) <= before) {
        assert!(Instant::now() < deadline, "{}", screen.contents());
        screen.type_text("a\x7f");
        screen.read();
    }
}

#[test]
fn the_first_hint_for_the_models_waits_for_the_session() {
    let dir = Home::new();
    let (cmd, _request) = model(dir.path(), "", 0);
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    screen.type_text("/model ");
    screen.wait_for("[");
    screen.wait_for("test/second-model");
}

/// Send the session answers that fill more than a terminal nobody reads
/// takes, as when its connection drops.
fn flood(rpc: &mut RpcPeer, session: &str, request: &impl Fn() -> (TcpStream, Value)) {
    for turn in 1..=3 {
        rpc.call("sessions/send", json!({"session":session, "text":"go on"}));
        let text: String = (0..600)
            .map(|line| format!("{} {}\n\n", turn * line, "word ".repeat(18)))
            .collect();
        answer(request().0, &format!("{text}end of {turn}"));
        wait_turns(rpc, session, turn);
    }
}

#[test]
fn a_terminal_that_stopped_taking_output_does_not_hold_up_the_session() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 60);
    cmd.arg("--control");
    let mut stalled = Screen::open(cmd);
    stalled.wait_for("test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    flood(&mut rpc, &session, &request);
    let mut other = Screen::attach(home, &session);
    other.wait_for("end of 3");
    // The connection is back.
    stalled.wait_for("end of 3");

    rpc.call("sessions/stop", json!({"session":session}));
    for mut screen in [stalled, other] {
        assert!(screen.closed().success());
        let shown = screen.parser.screen();
        assert!(!shown.alternate_screen() && !shown.hide_cursor() && !shown.bracketed_paste());
    }
}

/// Close the terminal itself, as its window or a lost connection does.
fn close_terminal(screen: &mut Screen) {
    screen.master = File::open("/dev/null").unwrap();
    let deadline = smelt_test_support::wait::deadline();
    while screen.process.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the window did not close");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_ended(rpc: &mut RpcPeer, session: &str) {
    let deadline = smelt_test_support::wait::deadline();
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
fn a_preview_is_a_terminal_of_the_session_only_while_it_has_the_focus() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 2);
    cmd.arg("--control");
    let mut window = Screen::open(cmd);
    window.wait_for("test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    window.type_text("hello\r");
    answer(request().0, "hi there");
    window.wait_for("hi there");

    let mut preview = Screen::preview(home, &session);
    preview.wait_for("hi there");
    let status = wait_window(&mut rpc, &session, Some(&window));
    assert_eq!(status["focused"], true);

    // It can be used, also while no other terminal shows the session.
    window.type_text("/detach\r");
    assert!(window.closed().success());
    let status = wait_window(&mut rpc, &session, None);
    assert_eq!(status["focused"], false);
    preview.type_text("\x1b[I");
    let status = wait_window(&mut rpc, &session, Some(&preview));
    assert_eq!(status["focused"], true);
    preview.type_text("go on\r");
    answer(request().0, "from the preview");
    preview.wait_for("from the preview");
    preview.type_text("\x1b[O");
    wait_window(&mut rpc, &session, None);

    // Closing it leaves the session alone, which does not wait for it either.
    close_terminal(&mut preview);
    let mut preview = Screen::preview(home, &session);
    preview.wait_for("from the preview");
    let mut window = Screen::attach(home, &session);
    window.wait_for("from the preview");
    window.wait_for("● done");
    window.type_text("/exit\r");
    assert!(window.closed().success());
    preview.closed();
    wait_ended(&mut rpc, &session);

    // It starts nothing.
    let mut preview = Screen::preview(home, &session);
    assert!(!preview.closed().success());
    assert!(
        preview.contents().contains("does not run"),
        "{}",
        preview.contents()
    );
}

#[test]
fn a_preview_takes_a_message_before_its_session_starts() {
    let dir = Home::new();
    let home = dir.path();
    let (_, request) = model(home, "", 2);
    let start = smelt_control::Start {
        key: Some("next".into()),
        model: Some("test/test-model".into()),
        ..Default::default()
    };
    let session = start.keyed_session().unwrap();
    let mut cmd = command(home);
    cmd.args(["--preview", "--session-id", &session]);
    let mut preview = Screen::open(cmd);
    preview.wait_for("test-model");
    preview.type_text("\x1b[Ihello\r");
    preview.wait_for("hello");

    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let started = rpc.call("sessions/start", json!(start)).0;
    assert_eq!(started["session"], json!(session));
    let (stream, body) = request();
    assert!(body["messages"].to_string().contains("hello"));
    answer(stream, "hi there");
    preview.wait_for("hi there");

    // Its user goes on in another session, and the program around it hears which.
    preview.type_text("/clear\r");
    let next = preview.told_session();
    assert_ne!(next, session);
    preview.type_text("again\r");
    let (stream, _) = request();
    answer(stream, "over here");
    preview.wait_for("over here");
    rpc.call("sessions/stop", json!({"session":next}));
}

#[test]
fn a_session_finishes_its_turn_after_its_terminal_closed_and_then_ends() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 2);
    cmd.arg("--control");
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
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
fn quitting_before_a_new_session_runs_ends_the_one_that_the_user_left() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 1);
    cmd.arg("--control");
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    screen.type_text("hello\r");
    // Its turn would go on without its window.
    let _unanswered = request();
    screen.wait_for("working");
    screen.type_text("/clear\r\x03");
    assert!(screen.closed().success());
    wait_ended(&mut rpc, &session);
}

#[test]
fn a_session_that_needs_its_user_ends_with_its_terminal() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 1);
    cmd.args(["--control", "--mode", "read"]);
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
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
fn exit_then_ctrl_c_leaves_a_running_turn() {
    let dir = Home::new();
    let home = dir.path();
    let (cmd, request) = model(home, "", 1);
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    screen.type_text("hello\r");
    let _stream = request();
    screen.wait_for("working");
    screen.type_text("/exit\r");
    screen.wait_for("/detach keeps it running · ctrl+c again to quit");
    screen.type_text("\x03");
    assert!(screen.closed().success());
}

#[test]
fn a_closing_terminal_lets_the_session_end_in_order() {
    let dir = Home::new();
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
    let dir = Home::new();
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

#[test]
fn late_answers_of_the_terminal_do_not_reach_the_shell() {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let home = Home::new();
    let (mut cmd, _) = model(home.path(), "", 1);
    cmd.env("TERM", "tmux-256color")
        .env("TMUX", "elsewhere,1,0");
    let (mut master, mut process) = spawn_in_pty(cmd);
    // The shell that gets the terminal back.
    // SAFETY: `master` is a terminal, and nobody else asks for a name.
    let name = unsafe { std::ffi::CStr::from_ptr(libc::ptsname(master.as_raw_fd())) };
    let shell = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(name.to_str().unwrap());
    let mut shell = shell.unwrap();

    let mut output = Vec::new();
    // tmux holds its answers behind those of its own terminal.
    let mut read = |master: &mut File| {
        let mut buffer = [0; 4096];
        while let Ok(read @ 1..) = master.read(&mut buffer) {
            output.extend_from_slice(&buffer[..read]);
        }
        std::thread::sleep(Duration::from_millis(10));
        contains(&output, b"\x1b[16t") && contains(&output, b"test-model")
    };
    let deadline = smelt_test_support::wait::deadline();
    while !read(&mut master) {
        assert!(Instant::now() < deadline, "smelt did not start");
    }
    master.write_all(b"/exit\r").unwrap();
    // Far less than smelt waits for them.
    for _ in 0..20 {
        read(&mut master);
    }
    assert!(process.child.try_wait().unwrap().is_none());
    let answers = b"\x1b]11;rgb:0000/0000/0000\x07\x1b[0n\x1b[6;32;16t\x1b[0n";
    master.write_all(answers).unwrap();
    let deadline = smelt_test_support::wait::deadline();
    while process.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "smelt waits on");
        read(&mut master);
    }

    // SAFETY: `modes` is written before it is read.
    unsafe {
        let mut modes = std::mem::zeroed();
        libc::tcgetattr(shell.as_raw_fd(), &mut modes);
        libc::cfmakeraw(&mut modes);
        libc::tcsetattr(shell.as_raw_fd(), libc::TCSANOW, &modes);
    }
    let mut typed = [0; 64];
    let read = shell.read(&mut typed).unwrap_or(0);
    assert_eq!(String::from_utf8_lossy(&typed[..read]), "");
}
