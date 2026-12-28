//! Sessions of another machine, shown in a terminal of this one.
use super::windows::{wait_saved, Screen};
use super::*;
use std::os::unix::fs::PermissionsExt;

/// Two machines: a terminal on `here` and sessions on `there`, which `ssh`
/// reaches by the name `box` from both. That `ssh` is a script, which refuses
/// to run where the real one would be found.
struct Machines {
    here: Home,
    there: Home,
}

impl Machines {
    fn new() -> Self {
        let machines = Self {
            here: Home::new(),
            there: Home::new(),
        };
        let smelt = command(machines.there.path());
        let env = smelt.get_envs().map(|(name, value)| match value {
            Some(value) => format!("export {}='{}'\n", name.display(), value.display()),
            None => format!("unset {}\n", name.display()),
        });
        let bin = machines.here.path().join("bin");
        // Its login shell reads no profile, which could bring the real one back.
        let script = format!(
            r#"#!/bin/sh
case "$*" in *' box '*) ;; *) exit 1 ;; esac
[ -e '{offline}' ] && exit 1
{env}export PATH='{bin}':'{smelt}':"$PATH" SHELL='{bin}/shell'
[ "$(command -v ssh)" = '{bin}/ssh' ] || exit 1
case "$*" in *' control --stdio'*) echo $$ > '{connection}' ;; esac
cd '{there}'
for line; do :; done
exec /bin/sh -c "$line"
"#,
            offline = machines.offline().display(),
            env = env.collect::<String>(),
            bin = bin.display(),
            smelt = Path::new(smelt.get_program()).parent().unwrap().display(),
            connection = machines.connection().display(),
            there = machines.there.path().display(),
        );
        std::fs::create_dir(&bin).unwrap();
        let shell = "#!/bin/sh\nexec /bin/sh -c \"$2\"\n";
        for (name, script) in [("ssh", script.as_str()), ("shell", shell)] {
            let file = bin.join(name);
            std::fs::write(&file, script).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        machines.write_config(
            "early.lua",
            "smelt.builtins.disable({plugins={'title', 'predict'}})",
        );
        machines
    }

    /// Gives the machine with the terminal a config.
    fn configure_terminal(&self, lua: &str) {
        self.write_config("init.lua", lua);
    }

    fn write_config(&self, name: &str, lua: &str) {
        let config = self.here.path().join("config/smelt");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join(name), lua).unwrap();
    }

    /// While this file exists, `box` cannot be reached.
    fn offline(&self) -> std::path::PathBuf {
        self.here.path().join("offline")
    }

    /// Holds the process of the open connection.
    fn connection(&self) -> std::path::PathBuf {
        self.here.path().join("connection")
    }

    /// smelt on the machine with the terminal, where `ssh` reaches the other.
    fn local(&self, mut cmd: Command) -> Command {
        let bin = self.here.path().join("bin");
        let path = std::env::var("PATH").unwrap();
        cmd.env("PATH", format!("{}:{path}", bin.display()));
        cmd
    }

    fn smelt(&self, args: &[&str]) -> Command {
        let mut cmd = self.local(command(self.here.path()));
        cmd.args(["--host", "box"]).args(args);
        cmd
    }

    /// Runs `smelt session <args>` on the machine with the terminal and
    /// returns what it printed.
    fn session(&self, args: &[&str]) -> String {
        let mut cmd = self.local(command(self.here.path()));
        let output = cmd.arg("session").args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// Breaks the open connection, and every new one until the file
    /// [`Self::offline`] is gone. Requests are answered first, so only waits
    /// are left on it.
    fn disconnect(&self) {
        std::thread::sleep(Duration::from_millis(500));
        std::fs::write(self.offline(), "").unwrap();
        let pid = std::fs::read_to_string(self.connection()).unwrap();
        // SAFETY: only signals the process that the script became.
        unsafe { libc::kill(pid.trim().parse().unwrap(), libc::SIGKILL) };
    }
}

#[test]
fn a_terminal_shows_and_drives_a_session_of_another_machine() {
    let machines = Machines::new();
    let there = machines.there.path();
    let (_, request) = model(there, "", 5);
    // Looks belong to the machine with the terminal.
    machines.configure_terminal(
        "smelt.statusline:add('place', function() return { text = 'drawn here' } end)
         smelt.cmd.register('local', function()
             smelt.here.program.open({ 'sh', '-c', 'touch \"$HOME/ran\"' }, {
                 on_close = function() smelt.notify.info('closed here') end,
             })
         end)",
    );

    let mut screen = Screen::open(machines.smelt(&[]));
    screen.wait_for("test-model");
    screen.wait_for("drawn here");
    // Programs run there, unless they are meant for this machine.
    let ran = |home: &Path| home.join("ran").exists();
    screen.type_text("/local\r");
    screen.wait_for("closed here");
    assert!(ran(machines.here.path()) && !ran(there));
    screen.type_text("/shell touch \"$HOME/ran\"; exit $((1 + 2))\r");
    screen.wait_for("exit 3");
    assert!(ran(there));
    screen.type_text("q");
    // So does the editor.
    std::fs::write(there.join("notes.md"), "written there").unwrap();
    screen.type_text("/edit notes.md\r");
    screen.wait_for("written there");
    assert!(!screen.contents().contains("test-model"));
    screen.type_text("\x1bq");
    screen.wait_for("test-model");
    let mut rpc = RpcPeer::start(there, command(there).args(["control", "--stdio"]));
    let session = discover(&mut rpc);

    screen.type_text("first question\r");
    let (stream, body) = request();
    let messages = body["messages"].to_string();
    assert!(messages.contains("first question"), "{messages}");
    screen.wait_for("first question");
    let lines = (1..=200).map(|line| format!("line {line}  \n"));
    answer(stream, &lines.collect::<String>());
    screen.wait_for("line 200");

    // The connection breaks, and the session goes on.
    machines.disconnect();
    screen.wait_for("reconnecting");
    std::fs::remove_file(machines.offline()).unwrap();
    rpc.call(
        "sessions/send",
        json!({"session":session, "text":"meanwhile"}),
    );
    answer(request().0, "second answer");
    screen.wait_for("second answer");

    screen.type_text("cancel me\r");
    let (_stream, _) = request();
    screen.wait_for("cancel me");
    screen.type_text("\x03");
    let deadline = smelt_test_support::wait::deadline();
    while rpc.call("sessions/get", json!({"session":session})).0["state"] != "idle" {
        assert!(Instant::now() < deadline, "the turn still runs");
        std::thread::sleep(Duration::from_millis(20));
    }
    // Nothing was answered, so the message is back in the prompt.
    screen.wait_for_prompt("cancel me");
    screen.type_text(" or not\r");
    let (stream, body) = request();
    let messages = body["messages"].to_string();
    assert!(messages.contains("cancel me or not"), "{messages}");
    answer(stream, "third answer");
    screen.wait_for("third answer");

    // The terminal goes along when the session starts over, and so does a
    // message typed right after.
    screen.type_text("/clear\r");
    screen.type_text("fresh start\r");
    let (stream, body) = request();
    let messages = body["messages"].to_string();
    assert!(messages.contains("fresh start"), "{messages}");
    assert!(!messages.contains("first question"), "{messages}");
    answer(stream, "fourth answer");
    screen.wait_for("fourth answer");
}

#[test]
fn a_terminal_decides_for_a_session_of_another_machine() {
    let machines = Machines::new();
    let there = machines.there.path();
    let (_, request) = model(
        there,
        r#"require("smelt.plugins.goal")
smelt.cmd.register("where", function()
  smelt.notify.info("ran on " .. (smelt.frontend.runs_session() and "the session" or "the terminal"))
  smelt.session.set_title("named there")
end, { home = "session", description = "Tell where commands run" })
smelt.tools.register({
  name = "write_probe", description = "Record a test side effect", access = "write",
  parameters = { type = "object", properties = {} },
  execute = function() assert(smelt.fs.write("tool-executed", "yes")) end,
})"#,
        6,
    );
    machines.configure_terminal("require('smelt.plugins.goal')");
    std::fs::create_dir(there.join("work")).unwrap();
    let mut screen = Screen::open(machines.smelt(&["-C", "work"]));
    screen.wait_for("test-model");
    let mut rpc = RpcPeer::start(there, command(there).args(["control", "--stdio"]));
    let session = discover(&mut rpc);

    // An approval is shown here and its command runs there.
    screen.type_text("make a file\r");
    let made = there.join("work/tool-executed");
    call_tool(request().0, "write_probe", json!({}));
    screen.wait_for("allow once");
    assert!(!made.exists());
    std::thread::sleep(Duration::from_millis(600));
    screen.type_text("\r");
    let (stream, _) = request();
    assert!(made.exists());

    // So is a question of a tool.
    let options =
        json!([{"label":"Red","description":"warm"},{"label":"Blue","description":"cold"}]);
    let question =
        json!({"question":"Which color?","header":"Color","options":options,"multiSelect":false});
    call_tool(stream, "ask_user_question", json!({"questions":[question]}));
    screen.wait_for("Which color?");
    std::thread::sleep(Duration::from_millis(600));
    screen.type_text("2");
    let (stream, body) = request();
    assert!(body["messages"].to_string().contains("a: Blue"), "{body}");
    answer(stream, "painted");
    screen.wait_for("painted");

    screen.type_text("/whe");
    screen.wait_for("Tell where commands run");
    screen.type_text("re\r");
    screen.wait_for("ran on the session");
    // What a plugin of the session knows shows in the plugin of the terminal.
    screen.type_text("/goal keep it tidy\r");
    answer(request().0, "tidied");
    screen.wait_for("GOAL");
    assert_eq!(
        rpc.call("sessions/get", json!({"session":session})).0["session"]["title"],
        "named there"
    );
}

#[test]
fn a_terminal_reads_files_and_asks_aside_on_another_machine() {
    let machines = Machines::new();
    let there = machines.there.path();
    let (_, request) = model(there, "", 2);
    let work = there.join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join("harbor.md"), "the lighthouse blinks").unwrap();
    let mut screen = Screen::open(machines.smelt(&["-C", "work"]));
    screen.wait_for("test-model");

    screen.type_text("@harb");
    screen.wait_for("harbor.md");
    screen.type_text("\t\x03");
    screen.type_text("/search\r");
    screen.wait_for("type to search");
    screen.type_text("lighthouse");
    screen.wait_for("harbor.md:1:");
    screen.type_text("\x1b");
    screen.wait_for("test-model");

    let git = |args: &[&str]| {
        let output = Command::new("git").arg("-C").arg(&work).args(args).output();
        String::from_utf8(output.unwrap().stdout).unwrap()
    };
    git(&["init", "-q"]);
    screen.type_text("/diff\r");
    screen.wait_for("the lighthouse blinks");
    screen.type_text("s");
    let deadline = smelt_test_support::wait::deadline();
    // Without the lock that staging needs.
    while git(&["--no-optional-locks", "status", "--short"]) != "A  harbor.md\n" {
        assert!(Instant::now() < deadline, "{}", screen.contents());
        screen.read();
    }

    // Lines in a closed fold come once it opens, and one hunk is staged alone.
    git(&[
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "-qm",
        "harbor",
    ]);
    let log = |first: &str, last: &str| {
        let between: String = (0..900).map(|n| format!("entry {n}\n")).collect();
        std::fs::write(work.join("log.md"), format!("{first}\n{between}{last}\n")).unwrap();
    };
    log("calm", "dusk");
    git(&["add", "log.md"]);
    log("storm", "dawn");
    screen.type_text("r");
    screen.wait_for("894 unchanged lines");
    screen.wait_for("+ dawn");
    // In the patch, from the first hunk to the fold after it.
    screen.type_text("\x1bw}");
    screen.type_text("jjjjj\r");
    screen.wait_for("entry 12");
    screen.type_text("\r}");
    screen.wait_for("+ dawn");
    screen.type_text("s");
    let staged = || git(&["--no-optional-locks", "show", ":log.md"]);
    let deadline = smelt_test_support::wait::deadline();
    while !staged().ends_with("dawn\n") {
        assert!(Instant::now() < deadline, "{}", screen.contents());
        screen.read();
    }
    assert!(staged().starts_with("calm\n"));
    screen.type_text("q");
    screen.wait_for("test-model");

    screen.type_text("first question\r");
    answer(request().0, "first answer");
    screen.wait_for("first answer");

    // The answer shows while it arrives, and nobody waits for the rest of it
    // once its view is closed.
    screen.type_text("/btw why?\r");
    let (mut stream, body) = request();
    assert!(body["messages"].to_string().contains("first answer"));
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
    let part = stream_event(json!({"choices":[{"delta":{"content":"because it\n\nis"}}]}));
    stream
        .write_all((head.to_owned() + &part).as_bytes())
        .unwrap();
    screen.wait_for("because it");
    screen.type_text("\x1b");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    assert_eq!(stream.read(&mut [0]).unwrap(), 0);

    // A new session works in the same directory, also before it answers.
    screen.type_text("/new\r/diff\r");
    screen.wait_for("895 unchanged lines");
}

#[test]
fn a_preview_by_session_id_reads_the_repository_on_another_machine() {
    let machines = Machines::new();
    let there = machines.there.path();
    let _model = model(there, "", 0);
    let work = there.join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join("harbor.md"), "the lighthouse blinks").unwrap();
    let git = Command::new("git").args(["init", "-q"]).arg(&work).status();
    assert!(git.unwrap().success());
    let address = machines.session(&["start", "--host", "box", "-C", "work"]);

    let mut cmd = machines.local(command(machines.here.path()));
    cmd.args(["--preview", "--session-id", &address]);
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    screen.type_text("/diff\r");
    screen.wait_for("the lighthouse blinks");
}

/// The result of the last tool call in a model request.
fn tool_result(body: &Value) -> String {
    let last = &body["messages"].as_array().unwrap().last().unwrap()["content"];
    last.as_str().unwrap_or_default().to_owned()
}

#[test]
fn a_shell_uses_the_sessions_of_another_machine_by_their_addresses() {
    let machines = Machines::new();
    let there = machines.there.path();
    let (_, request) = model(there, "", 3);
    std::fs::create_dir(there.join("work")).unwrap();

    let start = [
        "start",
        "--host",
        "box",
        "-C",
        "work",
        "--model",
        "test/test-model",
        "first task",
    ];
    let address = machines.session(&start);
    let (stream, body) = request();
    assert!(body["messages"].to_string().contains("first task"));
    answer(stream, "first answer");
    let id = address.strip_prefix("box/").expect("an address").to_owned();

    let listed: Value =
        serde_json::from_str(&machines.session(&["list", "--host", "box", "--json"])).unwrap();
    assert_eq!(listed["sessions"][0]["session"]["id"], address);
    let cwd = listed["sessions"][0]["workspace"]["cwd"].as_str().unwrap();
    assert!(cwd.ends_with("/work"), "{cwd}");
    let here: Value = serde_json::from_str(&machines.session(&["list", "--json"])).unwrap();
    assert_eq!(here["sessions"], json!([]));

    // A wait goes on when the connection breaks meanwhile.
    let short = format!("box/{}", &id[..12]);
    std::thread::scope(|scope| {
        let sent = scope.spawn(|| machines.session(&["send", "--wait", &short, "second task"]));
        let (stream, body) = request();
        assert!(body["messages"].to_string().contains("first answer"));
        machines.disconnect();
        answer(stream, "second answer");
        std::thread::sleep(Duration::from_millis(500));
        assert!(!sent.is_finished());
        std::fs::remove_file(machines.offline()).unwrap();
        assert_eq!(sent.join().unwrap(), "second answer");
    });
    // `ssh box` works on the other machine too.
    assert_eq!(
        machines.session(&["last", &format!("box/{address}")]),
        "second answer"
    );

    let mut watch = machines.local(command(machines.here.path()));
    watch.args(["session", "watch", &address, "--events"]);
    let mut watch = watch
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let mut events = BufReader::new(watch.stdout.take().unwrap()).lines();
    let _watch = ChildProcessGroup::new(watch);

    // The address also opens it in the terminal.
    let mut cmd = machines.local(command(machines.here.path()));
    cmd.args(["--resume", &short]);
    let mut screen = Screen::open(cmd);
    screen.wait_for("second answer");
    screen.type_text("third task\r");
    answer(request().0, "third answer");
    screen.wait_for("third answer");
    let mut ended = events.by_ref().map(Result::unwrap);
    assert!(ended.any(|event| event.contains("turn")));
}

#[test]
fn peers_message_each_other_across_machines_and_projects() {
    let machines = Machines::new();
    let (here, there) = (machines.here.path(), machines.there.path());
    let (_, elsewhere) = model(there, "require('smelt.plugins.peers')", 1);
    let (cmd, request) = model(
        here,
        r#"require('smelt.plugins.peers').setup({ hosts = {'box', 'gone'}, name = 'laptop' })
smelt.tools.register({
  name = "search_there", description = "Search the other machine", access = "read",
  parameters = { type = "object", properties = {} },
  execute = function() return smelt.json.encode(assert(smelt.sessions.search("anyone", { host = "box" }))) end,
})"#,
        8,
    );
    for project in [here.join("work"), there.join("play")] {
        std::fs::create_dir(project).unwrap();
    }
    let _peer = worker({
        let mut peer = command(there);
        peer.args(["-C", "play", "--model", "test/test-model"]);
        peer
    });
    let mut rpc = RpcPeer::start(there, command(there).args(["control", "--stdio"]));
    let peer = discover(&mut rpc);
    let mut cmd = machines.local(cmd);
    cmd.args(["-C", "work", "--mode", "write"]);
    let mut screen = Screen::open(cmd);
    screen.wait_for("test-model");
    screen.type_text("ask your peer\r");
    call_tool(request().0, "list_peers", json!({}));
    let (stream, body) = request();
    let listing: Value = serde_json::from_str(&tool_result(&body)).unwrap();
    assert_eq!(listing["peers"][0]["project"], "play", "{listing}");
    assert_eq!(listing["peers"][0]["same_project"], false, "{listing}");
    let found = listing["peers"][0]["id"].as_str().unwrap();
    assert!(format!("box/{peer}").starts_with(found), "{listing}");
    assert!(listing["unreachable"]["gone"].is_string(), "{listing}");

    let message = json!({"to":found, "message":"is anyone there?"});
    call_tool(stream, "send_peer_message", message);
    let (received, body) = elsewhere();
    let sender = format!("laptop/{}", listing["self"].as_str().unwrap());
    let note = body["messages"].to_string();
    assert!(
        note.contains(&sender) && note.contains("is anyone there?"),
        "{note}"
    );
    answer(received, "I am, anyone else?");
    wait_saved(&mut rpc, &peer);
    let (stream, body) = request();
    assert!(tool_result(&body).contains("Message queued for box/"));
    let remote = rpc.call("sessions/list", json!({})).0;
    let activity = &remote["sessions"][0]["session"]["peers"][0];
    let id = activity["id"].as_str().unwrap();
    assert!(smelt_session::is_session_id(id));
    assert!(id.starts_with(listing["self"].as_str().unwrap()));
    assert_eq!(activity["received"], 1);
    call_tool(stream, "search_there", json!({}));
    let (stream, body) = request();
    let matches: Value = serde_json::from_str(&tool_result(&body)).unwrap();
    assert_eq!(matches[0]["id"], format!("box/{peer}"), "{matches}");
    answer(stream, "asked");
    screen.wait_for("asked");
}

#[test]
fn subagents_finds_a_remote_child_started_by_the_cli() {
    let machines = Machines::new();
    let here = machines.here.path();
    let (cmd, _request) = model(here, "", 1);
    let (_, elsewhere) = model(machines.there.path(), "", 1);
    let mut screen = Screen::open(machines.local(cmd));
    screen.wait_for("test-model");
    let mut rpc = RpcPeer::start(here, command(here).args(["control", "--stdio"]));
    let parent = discover(&mut rpc);
    let output = machines
        .local(command(here))
        .env("SMELT_SESSION_ID", parent)
        .args([
            "session",
            "start",
            "--host",
            "box",
            "--model",
            "test/test-model",
            "inspect remote project",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let (stream, _) = elsewhere();
    screen.type_text("/subagents\r");
    screen.wait_for("1 running");
    answer(stream, "remote child report");
    screen.wait_for("remote child report");
}

#[test]
fn an_agent_works_on_another_machine_and_its_terminal_moves_there() {
    let machines = Machines::new();
    let (here, there) = (machines.here.path(), machines.there.path());
    let (_, elsewhere) = model(there, "", 3);
    let (cmd, request) = model(
        here,
        "require('smelt.plugins.delegate').setup({ hosts = {'box'}, model = 'test/test-model', idle_exit = 60 })",
        5,
    );
    // The agent there starts with the model of that machine.
    std::fs::write(
        there.join("config/smelt/init.lua"),
        std::fs::read_to_string(there.join("config/smelt/init.lua")).unwrap()
            + "smelt.settings.defaults.model = 'test/test-model'\n",
    )
    .unwrap();
    std::fs::create_dir(there.join("work")).unwrap();
    let mut screen = Screen::open(machines.local(cmd));
    screen.wait_for("test-model");

    screen.type_text("use the other machine\r");
    let (stream, body) = request();
    assert!(body["tools"]
        .to_string()
        .contains("Machine that a new agent"));
    let task = json!({"title":"Elsewhere", "task":"look around", "host":"laptop"});
    call_tool(stream, "delegate", task);
    let (stream, body) = request();
    let refused = tool_result(&body);
    assert!(refused.contains("may not work on 'laptop'"), "{refused}");
    let task = json!({"title":"Elsewhere", "task":"look around", "host":"box", "cwd":"work"});
    call_tool(stream, "delegate", task);
    let (agent, body) = elsewhere();
    let messages = body["messages"].to_string();
    assert!(messages.contains("look around"), "{messages}");
    answer(agent, "nothing here");
    let (stream, body) = request();
    let report = tool_result(&body);
    assert!(
        report.starts_with("Agent box/") && report.contains("nothing here"),
        "{report}"
    );
    let agent = report.split_whitespace().nth(1).unwrap().to_owned();

    // It keeps its context, and the wait for it survives a lost connection.
    let follow = json!({"title":"Again", "task":"look again", "agent":agent});
    call_tool(stream, "delegate", follow);
    let (held, body) = elsewhere();
    assert!(body["messages"].to_string().contains("nothing here"));
    machines.disconnect();
    answer(held, "still nothing");
    std::fs::remove_file(machines.offline()).unwrap();
    let (stream, body) = request();
    let report = tool_result(&body);
    assert!(report.contains("still nothing"), "{report}");
    call_tool(stream, "check_agents", json!({}));
    let (stream, body) = request();
    let rows: Value = serde_json::from_str(&tool_result(&body)).unwrap();
    assert_eq!(rows[0]["agent"], agent.as_str(), "{rows}");
    assert_eq!(rows[0]["status"], "completed", "{rows}");
    answer(stream, "all done");
    screen.wait_for("all done");

    // Its transcript shows here, and the terminal can go there.
    screen.type_text("/subagents\r");
    screen.wait_for("1 done");
    screen.wait_for("> look again");
    screen.type_text("o");
    screen.wait_restarted(&agent, "still nothing");
    screen.type_text("from the terminal\r");
    let (stream, body) = elsewhere();
    assert!(body["messages"].to_string().contains("from the terminal"));
    answer(stream, "heard you");
    screen.wait_for("heard you");
    // The session it left goes on.
    let listed: Value = serde_json::from_str(&machines.session(&["list", "--json"])).unwrap();
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1, "{listed}");
}

#[test]
fn a_machine_shares_its_sessions_for_messages_only() {
    let machines = Machines::new();
    let (here, there) = (machines.here.path(), machines.there.path());
    let (cmd, request) = model(here, "", 1);
    let _session = worker(cmd);
    let share = || {
        let mut cmd = machines.local(command(here));
        spawn_owner(cmd.args(["control", "--share", "box", "--as", "laptop"]))
    };
    let first = share();

    let mut cmd = machines.local(command(there));
    let mut rpc = RpcPeer::start(there, cmd.args(["control", "--stdio"]));
    let mut ask = |method: &str, params: Value| {
        rpc.send(json!({"jsonrpc":"2.0", "id":1, "method":method, "params":params}));
        next(&rpc)
    };
    let mut session = || {
        let deadline = smelt_test_support::wait::deadline();
        loop {
            let answer = ask("sessions/list", json!({"host":"@laptop"}));
            if let Some(id) = answer["result"]["sessions"][0]["session"]["id"].as_str() {
                break id.to_owned();
            }
            assert!(Instant::now() < deadline, "{answer}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let id = session();
    // Another one waits until the name is free.
    let second = share();
    std::thread::sleep(Duration::from_millis(500));
    drop(first);
    assert_eq!(session(), id);

    let message = json!({"host":"@laptop", "session":id, "from":"box/agent", "text":"please pull"});
    let answer = ask("sessions/message", message);
    assert_eq!(answer["result"]["accepted"], true, "{answer}");
    let (_stream, body) = request();
    let told = body["messages"].to_string();
    assert!(told.contains("please pull") && told.contains("box/agent"));

    let found = ask(
        "sessions/find",
        json!({"host":"@laptop", "session":&id[..12]}),
    );
    assert_eq!(found["result"]["session"], id, "{found}");
    let answer = ask("sessions/get", json!({"host":"@laptop", "session":id}));
    let error = answer["error"]["message"].as_str().unwrap();
    assert!(error.contains("only lists"), "{error}");

    drop(second);
    smelt_test_support::wait::until("the machine to be gone", || {
        let answer = ask("sessions/list", json!({"host":"@laptop"}));
        answer["error"]["message"] == "@laptop is not connected to this machine now"
    });
}
