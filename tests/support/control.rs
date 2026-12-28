use super::*;
use serde_json::{json, Value};

#[path = "viewer.rs"]
mod viewer;
#[path = "windows.rs"]
mod windows;

fn next(peer: &RpcPeer) -> Value {
    peer.messages
        .recv_timeout(smelt_test_support::wait::WATCHDOG)
        .expect("expected control response")
}

/// A machine of its own for a test. The sessions that still run in it end with
/// it, as they would stay for a while.
struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let status = self.path().join("smelt/status");
        for entry in std::fs::read_dir(status).into_iter().flatten().flatten() {
            let path = entry.path();
            let pid = path
                .file_stem()
                .and_then(|name| name.to_str()?.parse().ok());
            let Some(pid) = pid.filter(|_| path.extension().is_some_and(|ext| ext == "lock"))
            else {
                continue;
            };
            // Each process holds its lock as long as it runs.
            let runs = File::open(&path).is_ok_and(|lock| lock.try_lock().is_err());
            if runs {
                // SAFETY: only signals a smelt that this test started.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }
}

fn command(home: &Path) -> Command {
    let mut cmd = isolated_smelt_command(home);
    cmd.env("XDG_RUNTIME_DIR", home)
        .env("TEST_KEY", "test-only");
    cmd
}

fn model(home: &Path, extra: &str, count: usize) -> (Command, impl Fn() -> (TcpStream, Value)) {
    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = provider.local_addr().unwrap();
    let config = home.join("config/smelt");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("early.lua"),
        "smelt.builtins.disable({plugins={'title', 'predict'}})",
    )
    .unwrap();
    std::fs::write(config.join("init.lua"), format!(r#"
smelt.settings.autoupgrade = 'off'
smelt.settings.auto_continue = 'off'
smelt.settings.show_prediction = false
{extra}
smelt.provider.register('test', {{type='openai-compatible', api_base='http://{address}/v1', api_key_env='TEST_KEY', models={{'test-model', {{name='second-model', supports_reasoning=true, supported_reasoning_efforts={{'low','high'}}}}}}}})
"#)).unwrap();
    let (requests, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut pending = count;
        for stream in provider.incoming() {
            let mut stream = stream.unwrap();
            let Some(body) = read_chat_request(&mut stream) else {
                continue;
            };
            pending -= 1;
            if requests
                .send((stream, serde_json::from_slice::<Value>(&body).unwrap()))
                .is_err()
                || pending == 0
            {
                break;
            }
        }
    });
    let mut cmd = command(home);
    cmd.args(["--model", "test/test-model"]);
    std::fs::write(home.join("init.lua"), "must stay literal").unwrap();
    (cmd, move || {
        received
            .recv_timeout(smelt_test_support::wait::WATCHDOG)
            .expect("model request")
    })
}

fn respond(mut stream: TcpStream, content_type: &str, body: &str) {
    write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).unwrap();
}

fn answer(stream: TcpStream, text: &str) {
    let body = stream_event(json!({"choices":[{"delta":{"content":text}}]})) + &stream_finish();
    respond(stream, "text/event-stream", &body);
}

fn call_tool(stream: TcpStream, name: &str, args: Value) {
    call_tools(stream, [(name, args)]);
}

fn call_tools<const N: usize>(stream: TcpStream, calls: [(&str, Value); N]) {
    static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let calls: Vec<_> = calls
        .into_iter()
        .enumerate()
        .map(|(index, (name, args))| {
            let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            json!({
                "index":index, "id":format!("{name}-{call}"), "type":"function",
                "function":{"name":name, "arguments":args.to_string()}
            })
        })
        .collect();
    let body = stream_event(json!({"choices":[{"delta":{"tool_calls":calls}}]}))
        + &stream_finish_reason("tool_calls");
    respond(stream, "text/event-stream", &body);
}

fn worker(mut cmd: Command) -> ChildProcessGroup {
    spawn_owner(cmd.args(["--detached", "--control"]))
}

fn spawn_owner(cmd: &mut Command) -> ChildProcessGroup {
    let child = cmd.process_group(0).spawn().unwrap();
    ChildProcessGroup::new(child)
}

#[test]
fn ephemeral_headless_session_is_visible_only_while_running() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 1);
    let parent = "a".repeat(64);
    let mut owner = spawn_owner(cmd.env("SMELT_SESSION_ID", &parent).args([
        "--headless",
        "--ephemeral",
        "hello",
    ]));
    let (stream, _) = request();
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    subscribe(&mut rpc, json!({}));
    let update = next(&rpc);
    let live = &update["params"]["sessions"][0];
    assert_eq!(live["pid"], owner.child.id(), "{update}");
    assert_eq!(live["session"]["headless"], true);
    assert_eq!(live["session"]["started_by"], parent);
    assert_eq!(live["attachable"], false);
    answer(stream, "done");
    assert!(owner.child.wait().unwrap().success());
    while listed(&next(&rpc)).is_some() {}
    assert!(!home
        .join(format!("smelt/status/{}.json", owner.child.id()))
        .exists());
}

#[test]
fn saved_headless_children_report_their_finished_turn_without_a_submission() {
    for outcome in ["complete", "failed"] {
        let dir = Home::new();
        let home = dir.path();
        let (mut cmd, request) = model(home, "", 1);
        let mut owner = spawn_owner(
            cmd.env("SMELT_SESSION_ID", "a".repeat(64))
                .args(["--headless", "hello"]),
        );
        let (mut stream, _) = request();
        let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
        let live = rpc.call("sessions/list", json!({})).0;
        let session = &live["sessions"][0]["session"]["id"];
        if outcome == "complete" {
            answer(stream, "done");
        } else {
            write!(
                stream,
                "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            drop(stream);
        }
        assert_eq!(owner.child.wait().unwrap().success(), outcome == "complete");
        let turns = rpc.call("sessions/turns", json!({"session":session})).0;
        assert_eq!(turns["turns"][0]["outcome"], outcome, "{turns}");
    }
}

#[test]
fn discover_child_by_pid_and_reconcile_missed_turns() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 2);
    let other = worker(command(home));
    let owner = spawn_owner(cmd.args(["--detached", "--control", "--", "--help"]));
    let start = || RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let mut rpc = start();
    let subscription = subscribe(&mut rpc, json!({}));
    let session = loop {
        let update = next(&rpc);
        let sessions = update["params"]["sessions"].as_array().unwrap();
        if !sessions.iter().any(|s| s["pid"] == other.child.id()) {
            continue;
        }
        if let Some(row) = sessions.iter().find(|s| s["pid"] == owner.child.id()) {
            break row["session"]["id"].as_str().unwrap().to_owned();
        }
    };
    rpc.call("sessions/unsubscribe", subscription);
    let (first, body) = request();
    assert!(body["messages"].to_string().contains("--help"));
    let live = rpc.call("sessions/get", json!({"session":session})).0;
    assert_eq!(live["pid"], owner.child.id());
    let turn = live["activity"]["turn"].as_u64().unwrap();
    let job = rpc
        .call("sessions/send", json!({"session":session, "text":"second"}))
        .0;
    assert!(rpc.finish().success());
    answer(first, "first answer");
    let (second, _) = request();
    let mut rpc = start();
    let activity = rpc.call("sessions/get", json!({"session":session})).0["activity"].clone();
    assert_eq!(activity["last_finished_turn"], turn);
    let detail = rpc
        .call("sessions/turn", json!({"session":session, "turn":turn}))
        .0;
    assert_eq!(detail["text"], "first answer");
    assert_eq!(detail["finished_at_ms"], activity["last_finished_at_ms"]);
    assert!(detail["finished_at_ms"].as_u64().unwrap() > 0);
    assert_eq!(detail["outcome"], "complete");
    let cli = |args: &[&str]| {
        let out = command(home)
            .args(["session", "get", &session, "turns"])
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    assert_eq!(cli(&[&turn.to_string()]), detail);
    let running = activity["turn"].as_u64().unwrap();
    rpc.send(json!({"jsonrpc":"2.0", "id":471, "method":"sessions/turn", "params":{"session":session, "turn":running}}));
    assert_eq!(next(&rpc)["error"]["data"]["kind"], "turn_running");
    answer(second, "next answer");
    rpc.call(
        "sessions/wait",
        json!({"session":session, "submission":job["submission"]}),
    );
    let page = rpc
        .call("sessions/turns", json!({"session":session, "limit":1}))
        .0;
    assert_eq!(page["more"], true);
    assert_eq!(page["turns"][0]["turn"], turn);
    let next = cli(&["--after", &turn.to_string(), "--limit", "1"]);
    assert_eq!(next["turns"][0]["turn"], running);
    assert_eq!(next["more"], false);
    assert!(rpc.finish().success());
}

#[test]
fn watching_ends_once_nothing_reads_it() {
    let home = Home::new();
    let mut watch = command(home.path())
        .args(["session", "watch"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(watch.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert_eq!(line, "{\"sessions\":[],\"incompatible\":[]}\n");
    drop(output);
    let deadline = smelt_test_support::wait::deadline();
    while watch.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = watch.kill();
            panic!("the watch outlived its reader");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn commands_respect_target_frontend_and_change_the_next_request() {
    for terminal in [false, true] {
        let dir = Home::new();
        let home = dir.path();
        let (mut cmd, request) = model(
            home,
            r#"
local checked = 0
smelt.mode.register({name='audit', access='read', above='deny'})
smelt.cmd.register('private', function() error('private') end, {headless=true})
local function restricted()
  assert(not pcall(smelt.cmd.run, 'private'))
  if smelt.frontend.is_interactive() then
    assert(not pcall(smelt.cmd.ex, 'private'))
    assert(not pcall(smelt.cmd.cancel_shell, 1))
  end
  assert(not pcall(smelt.permissions.allow, {tool='bash'}, 'full'))
  checked = checked + 1
end
local lifecycle = ''
smelt.events.on('cmd_pre', function(name)
  if name == 'words' then restricted(); lifecycle = lifecycle .. 'pre' end
end)
smelt.events.on('cmd_post', function(name)
  if name == 'words' then restricted(); lifecycle = lifecycle .. 'post' end
end)
smelt.events.on('probe:restricted', restricted)
local removed = smelt.events.on('probe:restricted', function() checked = -100 end)
assert(removed:remove())
smelt.signal.new('probe:value', 'initial')
assert(smelt.signal.get('probe:value') == 'initial')
smelt.signal.on('probe:value', restricted)
smelt.cmd.register('nested', function(ctx)
  assert(ctx.source == 'control' and ctx.args[1] == 'one word')
  restricted()
end, {headless=true, control=true})
smelt.cmd.register('words', function(ctx)
  assert(lifecycle == 'pre' or lifecycle == 'prerunpostpre', lifecycle)
  lifecycle = lifecycle .. 'run'
  assert(ctx.source == 'control' and ctx.name == 'words' and ctx.text == nil)
  assert(ctx.flags.count == 3 and ctx.flags.json == true)
  assert(ctx.flags.clean and ctx.flags.config == 'file name')
  assert(#ctx.args == 2 and ctx.args[1] == '' and ctx.args[2] == 'é "hello"')
  assert(#ctx.rest == 1 and ctx.rest[1] == '-file')
end, {headless=true, control=true, spec={args='ARGS', rest='REST', flags={{name='count',kind='integer'}, {name='json',kind='boolean'}, {name='config',kind='string'}, {name='clean',kind='boolean'}}}})
smelt.cmd.register('terminal-probe', function() assert(smelt.frontend.is_interactive()) end, {control=true})
smelt.cmd.register('check', function(ctx)
  assert(ctx.source == 'control' and ctx.args[1] == 'two words' and ctx.args[2] == 'three')
  assert(lifecycle == 'prerunpostprerunpost', lifecycle)
  assert(checked == 4)
  checked = 0
  ctx.source = 'terminal'
  smelt.cmd.run('nested', {'one word'})
  smelt.spawn(function() smelt.sleep(1); restricted() end)
  smelt.timer.after(1, restricted)
  smelt.events.emit('probe:restricted')
  smelt.signal.set('probe:value', 'updated')
  smelt.sleep(1)
  restricted()
  for i=1,100 do if checked == 6 then break end; smelt.sleep(2) end
  assert(checked == 6, 'restricted callbacks: '..checked)
  assert(smelt.signal.get('model') == 'test/second-model', tostring(smelt.signal.get('model')))
  assert(smelt.signal.get('reasoning') == 'high')
end, {spec={args='FIRST SECOND'}, control=true, headless=true})
"#,
            1,
        );
        let (_master, _owner) = if terminal {
            cmd.env("TERM", "xterm-256color")
                .env("NO_COLOR", "1")
                .arg("--control");
            let (mut pty, owner) = spawn_in_pty(cmd);
            wait_screen(&mut pty, &mut pty_terminal(), "test-model");
            (Some(pty), owner)
        } else {
            (None, worker(cmd))
        };
        let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
        let session = discover(&mut rpc);
        let rows = rpc.call("sessions/commands", json!({"session":session})).0;
        let find = |name: &str| {
            rows.as_array()
                .unwrap()
                .iter()
                .find(|row| row["name"] == name)
        };
        let has = |name: &str| find(name).is_some();
        let spec = &find("words").unwrap()["spec"];
        assert_eq!(spec["args"], "ARGS");
        assert_eq!(spec["rest"], "REST");
        assert_eq!(spec["flags"][0]["kind"], "integer");
        assert!(find("nested").unwrap().get("spec").is_none());
        assert!(
            has("check") && has("model") && has("fast") && has("reasoning") && has("compact"),
            "{rows}"
        );
        assert!(!has("thinking") && !has("private") && has("access"));
        for (method, params) in [
            (
                "sessions/set_mode",
                json!({"session":session,"mode":"read"}),
            ),
            (
                "sessions/set_model",
                json!({"session":session,"model":"test/second-model"}),
            ),
            (
                "sessions/set_reasoning",
                json!({"session":session,"effort":"low"}),
            ),
            (
                "sessions/set_fast_mode",
                json!({"session":session,"enabled":false}),
            ),
        ] {
            assert_eq!(rpc.call(method, params).0["accepted"], true);
        }
        assert!(has("terminal-probe"));
        let mut run = |name: &str, args: &[&str]| {
            rpc.send(json!({"jsonrpc":"2.0","id":300,"method":"sessions/run","params":{"session":session,"command":name,"args":args}}));
            next(&rpc)
        };
        assert_eq!(run("terminal-probe", &[])["result"]["accepted"], true);
        for (name, args) in [
            ("private", &[][..]),
            ("thinking", &[]),
            ("lua", &["print(1)"]),
            ("!ls", &[]),
            ("model", &[]),
            ("model", &["bad-model"]),
            ("access", &["read", "~/config"]),
            ("mode", &["write"]),
            ("/model test/test-model\n/new", &[]),
            ("words", &["--count", "no"]),
        ] {
            let result = run(name, args);
            assert!(result["error"].is_object(), "{name}: {result}");
        }
        let words = [
            "--json",
            "--clean",
            "--config",
            "file name",
            "--count",
            "3",
            "",
            "é \"hello\"",
            "--",
            "-file",
        ];
        assert_eq!(run("words", &words)["result"]["accepted"], true);
        let cli = command(home)
            .args(["--clean", "session", "run", "--json", &session, "words"])
            .args(words)
            .output()
            .unwrap();
        assert!(cli.status.success(), "{cli:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&cli.stdout).unwrap()["accepted"],
            true
        );
        let cli = command(home)
            .args(["session", "get", &session, "commands", "--json"])
            .output()
            .unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&cli.stdout).unwrap(), rows);
        let cli = command(home)
            .args(["session", "get", &session, "commands"])
            .output()
            .unwrap();
        let listing = String::from_utf8(cli.stdout).unwrap();
        assert!(listing.contains("model provider/model"), "{listing}");
        assert!(listing.contains("words [--count <COUNT>]"), "{listing}");
        let cli = command(home)
            .args(["session", "run", &session, "model", "test/second-model"])
            .output()
            .unwrap();
        assert!(cli.status.success(), "{cli:?}");
        assert!(run("reasoning", &["unsupported"])["error"].is_object());
        for (name, args) in [
            ("reasoning", &["high"][..]),
            ("check", &["two words", "three"]),
        ] {
            let result = run(name, args);
            assert_eq!(result["result"]["accepted"], true, "{name}: {result}");
        }
        assert!(run("check", &["wrong", "args"])["error"].is_object());
        assert_eq!(run("mode", &["audit"])["result"]["accepted"], true);
        let denied = run("mode", &["read"]);
        assert!(
            denied["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("call sessions/set_mode")),
            "{denied}"
        );
        let status = rpc.call("sessions/get", json!({"session":session})).0;
        assert_eq!(status["session"]["model"], "test/second-model");
        assert_eq!(status["session"]["mode"], "audit");
        rpc.call(
            "sessions/send",
            json!({"session":session,"text":"/model test/test-model"}),
        );
        let (stream, body) = request();
        assert_eq!(body["model"], "second-model");
        assert!(body["messages"]
            .to_string()
            .contains("/model test/test-model"));
        answer(stream, "ok");
    }
}

#[test]
fn persistent_headless_accepts_an_initial_prompt_and_stays_available() {
    let home = Home::new();
    let (mut cmd, request) = model(home.path(), "", 2);
    cmd.args(["--ephemeral", "first prompt"]);
    let _owner = worker(cmd);
    let (stream, body) = request();
    assert!(body["messages"].to_string().contains("first prompt"));
    answer(stream, "first reply");
    let mut rpc = RpcPeer::start(
        home.path(),
        command(home.path()).args(["control", "--stdio"]),
    );
    let session = discover(&mut rpc);
    rpc.call("sessions/send", json!({"session":session,"text":"next"}));
    let (stream, body) = request();
    assert!(body["messages"].to_string().contains("first reply"));
    answer(stream, "done");
}

#[test]
fn a_change_that_needs_approval_applies_once_when_signed() {
    use smelt_control::{public_key, sign};
    let dir = Home::new();
    let home = dir.path();
    let seed = "43".repeat(32);
    let (cmd, request) = model(
        home,
        &format!(
            "smelt.settings.control_approver = '{}'",
            public_key(&seed).unwrap()
        ),
        1,
    );
    for name in ["other repo", "notes", "reviewed"] {
        std::fs::create_dir(home.join(name)).unwrap();
    }
    let _owner = worker(cmd);
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    // A command never waits for a decision; it names the request to make.
    rpc.send(json!({"jsonrpc":"2.0","id":300,"method":"sessions/run","params":{"session":session,"command":"access","args":["add","~/notes"]}}));
    let refused = next(&rpc);
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("sessions/grant_directory"),
        "{refused}"
    );
    let decide = |rpc: &mut RpcPeer, pending: &Value, allow: bool| {
        let request = serde_json::from_value(pending.clone()).unwrap();
        let signature = sign(&seed, &session, &request, allow).unwrap();
        rpc.send(json!({"jsonrpc":"2.0","id":302,"method":"sessions/answer","params":{"session":session,"request":pending["request"],"allow":allow,"signature":signature}}));
        next(rpc)
    };
    let change = |rpc: &mut RpcPeer, method: &str, mut params: Value| {
        params["session"] = json!(session);
        let pending = rpc.call(&format!("sessions/{method}"), params).0;
        assert_eq!(pending["operation"]["method"], method, "{pending}");
        assert_eq!(
            rpc.call("sessions/requests", json!({"session":session})).0,
            json!([pending])
        );
        pending
    };

    let denied = change(&mut rpc, "set_mode", json!({"mode":"write"}));
    assert_eq!(decide(&mut rpc, &denied, false)["result"]["accepted"], true);
    assert_eq!(
        rpc.call("sessions/get", json!({"session":session})).0["session"]["mode"],
        "read"
    );
    let reviewed = home.join("reviewed");
    let moved = change(&mut rpc, "attach_project", json!({"path":reviewed}));
    std::fs::remove_dir(&reviewed).unwrap();
    std::os::unix::fs::symlink(home.join("other repo"), &reviewed).unwrap();
    assert_eq!(
        decide(&mut rpc, &moved, true)["error"]["message"],
        "directory changed"
    );
    for (method, params) in [
        ("grant_directory", json!({"path":"~/notes","access":"read"})),
        ("attach_project", json!({"path":"~/other repo"})),
        ("set_mode", json!({"mode":"write"})),
    ] {
        let pending = change(&mut rpc, method, params);
        assert_eq!(decide(&mut rpc, &pending, true)["result"]["accepted"], true);
        assert!(decide(&mut rpc, &pending, true)["error"].is_object());
    }
    rpc.call("sessions/send", json!({"session":session,"text":"hello"}));
    let (stream, body) = request();
    rpc.send(json!({"jsonrpc":"2.0","id":303,"method":"sessions/run","params":{"session":session,"command":"compact"}}));
    let result = next(&rpc);
    assert!(
        result["error"]["message"]
            .as_str()
            .unwrap()
            .contains("busy"),
        "{result}"
    );
    let messages = body["messages"].to_string();
    assert!(
        messages.contains("other repo") && messages.contains("Additional access (read)"),
        "{messages}"
    );
    answer(stream, "ok");
}

#[test]
fn disconnected_questions_count_until_the_model_answers() {
    let dir = Home::new();
    let home = dir.path();
    let (cmd, request) = model(home, "", 12);
    let _owner = worker(cmd);
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    let mut pending = Vec::new();
    for id in 1..=12 {
        rpc.send(json!({"jsonrpc":"2.0","id":id,"method":"sessions/ask","params":{"session":session,"text":"aside"}}));
        pending.push(request().0);
    }
    drop(rpc);
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    rpc.send(json!({"jsonrpc":"2.0","id":100,"method":"sessions/ask","params":{"session":session,"text":"extra"}}));
    let result = next(&rpc);
    assert_eq!(
        result["error"]["message"], "too many waiting requests",
        "{result}"
    );
    assert_eq!(
        rpc.call("sessions/requests", json!({"session":session})).0,
        json!([])
    );
    rpc.send(
        json!({"jsonrpc":"2.0","id":101,"method":"sessions/stop","params":{"session":session}}),
    );
    assert!(next(&rpc)["error"].is_object());
    for stream in pending {
        respond(
            stream,
            "application/json",
            r#"{"choices":[{"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}]}"#,
        );
    }
}

#[test]
fn lua_submits_literal_turns_and_asks_without_changing_history() {
    for terminal in [false, true] {
        let dir = Home::new();
        let home = dir.path();
        let (mut cmd, request) = model(
            home,
            r#"
smelt.cmd.register('workflow', function()
  local session = smelt.sessions.current()
  local result, err = session:submit('/clear @init.lua'):wait()
  assert(result, err)
  assert(result.turn and result.text == 'mine')
  local answer, why = session:ask('private question')
  assert(answer, why)
  assert(answer == 'private answer')
  assert(not pcall(smelt.permissions.allow, {tool='bash'}, 'full'))
  local later = assert(session:submit('follow up'):wait())
  assert(later.turn > result.turn and later.text == 'done')
end, {headless=true, control=true})
"#,
            4,
        );
        let (_master, _owner) = if terminal {
            cmd.env("TERM", "xterm-256color")
                .env("NO_COLOR", "1")
                .arg("--control");
            let (mut pty, owner) = spawn_in_pty(cmd);
            wait_screen(&mut pty, &mut pty_terminal(), "test-model");
            (Some(pty), owner)
        } else {
            (None, worker(cmd))
        };
        let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
        let session = discover(&mut rpc);
        rpc.call(
            "sessions/send",
            json!({"session":session, "text":"unrelated"}),
        );
        let (other, _) = request();
        rpc.send(json!({"jsonrpc":"2.0","id":301,"method":"sessions/run","params":{"session":session,"command":"workflow"}}));
        wait_queued(&mut rpc, &session, 1);
        answer(other, "theirs");
        let (mine, body) = request();
        let messages = body["messages"].to_string();
        assert!(messages.contains("/clear @init.lua") && !messages.contains("must stay literal"));
        answer(mine, "mine");
        let (side, body) = request();
        assert!(body["messages"].to_string().contains("mine"));
        let question = body["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(question["content"], "private question");
        respond(side, "application/json", &json!({"choices":[{"message":{"role":"assistant","content":"private answer"},"finish_reason":"stop"}]}).to_string());
        let (follow_up, body) = request();
        let messages = body["messages"].to_string();
        assert!(
            messages.contains("follow up")
                && !messages.contains("private question")
                && !messages.contains("private answer")
        );
        answer(follow_up, "done");
        let result = next(&rpc);
        assert_eq!(result["result"]["accepted"], true, "{result}");
        let history = rpc
            .call("sessions/messages", json!({"session":session,"limit":10}))
            .0;
        assert_eq!(history["rows"].as_array().unwrap().len(), 6, "{history}");
        assert_eq!(history["rows"][3]["text"], "mine");
    }
}

#[test]
fn acp_shows_and_approves_a_turn_a_plugin_starts_between_prompts() {
    let dir = Home::new();
    let home = std::fs::canonicalize(dir.path()).unwrap();
    let (mut cmd, request) = model(
        &home,
        r#"
smelt.tools.register({
  name = 'write_probe', description = 'Record a test side effect', access = 'write',
  parameters = {type='object', properties={}},
  execute = function() return { content = 'recorded' } end,
})
local submitted = false
smelt.events.on('turn_complete', function()
  if submitted then return end
  submitted = true
  smelt.spawn(function() smelt.sessions.current():submit('follow up') end)
end)
"#,
        3,
    );
    let mut acp = RpcPeer::start(&home, cmd.arg("--acp"));
    acp.call("initialize", json!({"protocolVersion": 1}));
    let session = acp
        .call("session/new", json!({"cwd": home, "mcpServers": []}))
        .0["sessionId"]
        .clone();
    acp.send(
        json!({"jsonrpc":"2.0","id":700,"method":"session/prompt","params":{
            "sessionId":session, "prompt":[{"type":"text", "text":"start"}]
        }}),
    );
    answer(request().0, "started");
    let (stream, body) = request();
    assert!(body["messages"].to_string().contains("follow up"));
    call_tool(stream, "write_probe", json!({}));
    let mut seen = Vec::new();
    let asked = loop {
        let message = next(&acp);
        if message["method"] == "session/request_permission" {
            break message;
        }
        seen.push(message);
    };
    assert!(
        seen.iter().any(|message| message["id"] == 700),
        "the prompt ends before the plugin's turn: {seen:?}"
    );
    acp.send(json!({"jsonrpc":"2.0", "id":asked["id"], "result":{
        "outcome":{"outcome":"selected", "optionId":"allow"}
    }}));
    let (stream, body) = request();
    assert!(body["messages"].to_string().contains("recorded"));
    answer(stream, "followed up");
    loop {
        if acp_text(&[next(&acp)], "agent_message_chunk") == "followed up" {
            break;
        }
    }
    assert!(acp.finish().success());
}

#[test]
fn a_config_saved_during_a_turn_changes_the_ui_at_once_and_the_session_on_request() {
    let dir = Home::new();
    let home = std::fs::canonicalize(dir.path()).unwrap();
    let (mut cmd, request) = model(
        &home,
        r#"
smelt.tools.register({
  name = 'step', description = 'Take a step', access = 'read',
  parameters = {type='object', properties={}},
  execute = function() return { content = 'stepped' } end,
})
if smelt.frontend.runs_session() then
  smelt.events.on('reload', function() smelt.notify.info('the session knows') end)
end
"#,
        3,
    );
    cmd.env("TERM", "xterm-256color").env("NO_COLOR", "1");
    let (mut pty, _owner) = spawn_in_pty(cmd);
    let mut screen = pty_terminal();
    wait_screen(&mut pty, &mut screen, "test-model");
    pty.write_all(b"start\r").unwrap();
    let (first, body) = request();
    let tools = |body: &Value| body["tools"].to_string();
    assert!(!tools(&body).contains("added_later"));

    let init = home.join("config/smelt/init.lua");
    let mut config = std::fs::read_to_string(&init).unwrap();
    config.push_str(
        r#"
smelt.tools.register({
  name = 'added_later', description = 'New', access = 'read',
  parameters = {type='object', properties={}},
  execute = function() return { content = 'new' } end,
})
"#,
    );
    std::fs::write(&init, config).unwrap();
    wait_screen(&mut pty, &mut screen, "lua reloaded");
    call_tool(first, "step", json!({}));
    let (second, body) = request();
    assert!(!tools(&body).contains("added_later"));
    pty.write_all(b"/reload now\r").unwrap();
    wait_screen(
        &mut pty,
        &mut screen,
        "reloads before the next model request",
    );
    // The UI says so before the session hears it.
    wait_screen(&mut pty, &mut screen, "the session knows");
    call_tool(second, "step", json!({}));
    let (third, body) = request();
    assert!(tools(&body).contains("added_later"));
    answer(third, "all done");
    wait_screen(&mut pty, &mut screen, "all done");
}

#[test]
fn acp_joins_a_session_that_is_open_in_a_terminal() {
    let dir = Home::new();
    let home = std::fs::canonicalize(dir.path()).unwrap();
    let (mut cmd, request) = model(&home, "", 3);
    cmd.env("TERM", "xterm-256color").env("NO_COLOR", "1");
    let mut editor = command(&home);
    editor.args(cmd.get_args()).arg("--acp");
    for (name, value) in cmd.get_envs() {
        value.map(|value| editor.env(name, value));
    }
    let (mut pty, _owner) = spawn_in_pty(cmd);
    let mut screen = pty_terminal();
    wait_screen(&mut pty, &mut screen, "test-model");
    pty.write_all(b"from the terminal\r").unwrap();
    answer(request().0, "first answer");
    wait_screen(&mut pty, &mut screen, "first answer");

    let mut acp = RpcPeer::start(&home, &mut editor);
    acp.call("initialize", json!({"protocolVersion": 1}));
    let session = loop {
        let listed = acp.call("session/list", json!({"cwd": home})).0;
        // Its first save may still be on the way.
        if let Some(session) = listed["sessions"].get(0) {
            break session["sessionId"].clone();
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let (_, seen) = acp.call(
        "session/load",
        json!({"sessionId": session, "cwd": home, "mcpServers": []}),
    );
    assert_eq!(acp_text(&seen, "user_message_chunk"), "from the terminal");
    assert_eq!(acp_text(&seen, "agent_message_chunk"), "first answer");
    acp.send(
        json!({"jsonrpc":"2.0","id":700,"method":"session/prompt","params":{
            "sessionId":session, "prompt":[{"type":"text", "text":"from the editor"}]
        }}),
    );
    let (stream, body) = request();
    assert!(body["messages"].to_string().contains("first answer"));
    answer(stream, "second answer");
    wait_screen(&mut pty, &mut screen, "from the editor");
    wait_screen(&mut pty, &mut screen, "second answer");
    assert!(acp.finish().success());
    pty.write_all(b"again from the terminal\r").unwrap();
    answer(request().0, "third answer");
    wait_screen(&mut pty, &mut screen, "third answer");
}

#[test]
fn control_queues_the_waited_prompt_and_asks_outside_history() {
    let dir = Home::new();
    let home = dir.path();
    let (cmd, request) = model(home, "", 3);
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let subscription = subscribe(&mut rpc, json!({}));
    assert_eq!(next(&rpc)["params"]["sessions"], json!([]));
    let mut owner = worker(cmd);
    let session = &listed(&next(&rpc)).expect("one session");
    rpc.call("sessions/unsubscribe", subscription);
    let (ack, _) = rpc.call("sessions/send", json!({"session":session,"text":"first"}));
    assert_eq!(ack["accepted"], true);
    let (first, _) = request();
    send_and_wait(&mut rpc, session, "!second @init.lua", 101);
    // A waiting call cannot block queries or permission replies on this connection.
    wait_queued(&mut rpc, session, 1);
    answer(first, "one");
    let (second, body) = request();
    assert!(!body.to_string().contains("Called the read_file tool"));
    answer(second, "two");
    let result = next(&rpc);
    assert_eq!(result["id"], 101, "{result}");
    assert_eq!(result["result"]["text"], "two", "{result}");
    let messages = |rpc: &mut RpcPeer| {
        rpc.call("sessions/messages", json!({"session":session,"limit":20}))
            .0
    };
    let before = messages(&mut rpc);
    assert_eq!(before["rows"].as_array().unwrap().len(), 4, "{before}");
    let page = rpc
        .call("sessions/messages", json!({"session":session,"limit":2}))
        .0;
    assert_eq!(page["rows"][1]["text"], "two");
    let older = rpc
        .call(
            "sessions/messages",
            json!({"session":session,"limit":2,"before":page["before"]}),
        )
        .0;
    assert_eq!(older["rows"][1]["text"], "one");
    rpc.send(json!({"jsonrpc":"2.0", "id":102,"method":"sessions/ask","params":{"session":session,"text":"Which number?"}}));
    let (side, body) = request();
    assert!(body["messages"].to_string().contains("Which number?"));
    assert!(body["messages"].to_string().contains("two"));
    respond(side, "application/json", &json!({"choices":[{"message":{"role":"assistant","content":"private"},"finish_reason":"stop"}]}).to_string());
    let result = next(&rpc);
    assert_eq!(
        result["result"], "private",
        "{result} stream={}",
        body["stream"]
    );
    assert_eq!(messages(&mut rpc), before);
    let last = command(home)
        .args(["session", "last", session])
        .output()
        .unwrap();
    assert_eq!(last.stdout, b"two\n", "{last:?}");

    // Shutdown must flush both turns and their results.
    assert_eq!(unsafe { libc::kill(owner.id, libc::SIGTERM) }, 0);
    let deadline = smelt_test_support::wait::deadline();
    while owner.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "worker did not stop");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(owner.child.wait().unwrap().success());
    assert_eq!(
        rpc.call("sessions/list", json!({})).0,
        json!({"sessions":[], "incompatible":[]})
    );
    let mut resume = command(home);
    resume.args(["--model", "test/test-model", "--resume", session]);
    let _resumed = worker(resume);
    assert_eq!(discover(&mut rpc), *session);
    let first = json!({"session":session,"submission":ack["submission"]});
    assert_eq!(rpc.call("sessions/wait", first).0["text"], "one");
    assert_eq!(
        rpc.call("sessions/messages", json!({"session":session,"limit":20}))
            .0,
        before
    );
    assert!(rpc.finish().success());
}

fn wait_screen(master: &mut File, terminal: &mut vt100::Parser, text: &str) {
    let deadline = smelt_test_support::wait::deadline();
    loop {
        let mut output = Vec::new();
        drain_pty(master, &mut output);
        terminal.process(&output);
        let contents = terminal.screen().contents();
        if contents.contains(text) {
            return;
        }
        assert!(Instant::now() < deadline, "missing {text:?}:\n{contents}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn terminal_control_is_temporary_and_preserves_the_draft() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 1);
    cmd.env("TERM", "xterm-256color").env("NO_COLOR", "1");
    let (mut master, process) = spawn_in_pty(cmd);
    let mut terminal = pty_terminal();
    wait_screen(&mut master, &mut terminal, "test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let subscription = subscribe(&mut rpc, json!({}));
    let status = loop {
        let status = next(&rpc)["params"]["sessions"][0].clone();
        if status["window"] == process.child.id() {
            break status;
        }
    };
    assert!(status["control"].is_null(), "{status}");
    let session = status["session"]["id"].as_str().unwrap();
    master.write_all(b"/control on\r").unwrap();
    while next(&rpc)["params"]["sessions"][0]["control"].is_null() {}
    rpc.call("sessions/unsubscribe", subscription);
    master.write_all(b"unfinished draft").unwrap();
    wait_screen(&mut master, &mut terminal, "unfinished draft");
    // The session hears of the draft and the lost focus at once.
    master.write_all(b"\x1b[O").unwrap();
    smelt_test_support::wait::until("the session to hear of the draft", || {
        rpc.call("sessions/get", json!({"session":session})).0["focused"] == false
    });
    rpc.send(
        json!({"jsonrpc":"2.0","id":400,"method":"sessions/stop","params":{"session":session}}),
    );
    let refused = next(&rpc);
    assert!(refused["error"].is_object(), "{refused}");
    let text = "/new !echo @init.lua";
    let mut client = command(home)
        .args(["session", "send", session, "--wait", text])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (stream, body) = request();
    assert_eq!(body["stream"], true, "expected main model request");
    assert!(body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| message["content"] == text));
    answer(stream, "terminal reply");
    wait_screen(&mut master, &mut terminal, "terminal reply");
    assert!(terminal.screen().contents().contains("unfinished draft"));
    let deadline = smelt_test_support::wait::deadline();
    while client.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "waiting CLI did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        client.wait_with_output().unwrap().stdout,
        b"terminal reply\n"
    );
    subscribe(&mut rpc, json!({}));
    assert_eq!(listed(&next(&rpc)).as_deref(), Some(session));
    let control = || next(&rpc)["params"]["sessions"][0]["control"].clone();
    master.write_all(b"\x15/control off\r").unwrap();
    while !control().is_null() {}
    master.write_all(b"/control on\r").unwrap();
    while control().is_null() {}
    master.write_all(b"/new\r").unwrap();
    while listed(&next(&rpc)).as_deref() == Some(session) {}
    rpc.send(
        json!({"jsonrpc":"2.0","id":500,"method":"sessions/get","params":{"session":session}}),
    );
    let mut refused = next(&rpc);
    while refused["id"] != 500 {
        refused = next(&rpc);
    }
    assert!(refused["error"].is_object(), "{refused}");
    assert!(rpc.finish().success());
}

#[test]
fn peers_message_each_other_while_the_terminal_refuses_control() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(home, "require('smelt.plugins.peers')", 6);
    let _worker = worker({
        let mut worker = command(home);
        worker.args(["--model", "test/test-model"]);
        worker
    });
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let peer = discover(&mut rpc);
    cmd.args(["--mode", "write"])
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1");
    let (mut master, process) = spawn_in_pty(cmd);
    let mut screen = pty_terminal();
    wait_screen(&mut master, &mut screen, "test-model");
    master.write_all(b"ask your peer\r").unwrap();
    let (stream, _) = request();
    call_tool(stream, "list_peers", json!({}));
    let (stream, body) = request();
    let content = body["messages"].as_array().unwrap().last().unwrap()["content"].clone();
    let listing: Value = serde_json::from_str(content.as_str().unwrap()).unwrap();
    let sender = listing["self"].as_str().unwrap();
    let found = listing["peers"].as_array().unwrap();
    assert_eq!(found.len(), 1, "{listing}");
    assert!(peer.starts_with(found[0]["id"].as_str().unwrap()));
    call_tool(
        stream,
        "send_peer_message",
        json!({"to":found[0]["id"], "message":"is CI green?"}),
    );
    let mut requests = [request(), request()];
    requests.sort_by_key(|(_, body)| !body["messages"].to_string().contains("Message queued"));
    let [(sent, _), (received, body)] = requests;
    let note = body["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
    assert!(
        note.contains(sender) && note.contains("is CI green?"),
        "{note}"
    );
    answer(received, "I will check");
    answer(sent, "asked");
    wait_screen(&mut master, &mut screen, "asked");

    let status = std::fs::read_dir(home.join("smelt/status"))
        .unwrap()
        .filter_map(|entry| {
            serde_json::from_slice::<Value>(&std::fs::read(entry.ok()?.path()).ok()?).ok()
        })
        .find(|status| status["window"] == process.id)
        .unwrap();
    let terminal = status["session"]["id"].as_str().unwrap();
    assert!(terminal.starts_with(sender));
    let sent = &status["session"]["peers"][0];
    assert_eq!(sent["id"], peer, "{status}");
    assert_eq!(sent["sent"], 1);
    assert_eq!(sent["received"], 0);
    assert!(sent["last_activity_ms"].as_u64().unwrap() > 0);
    let live = rpc.call("sessions/list", json!({})).0;
    let other = live["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["session"]["id"] == peer)
        .unwrap();
    let received = &other["session"]["peers"][0];
    assert_eq!(received["id"], terminal);
    assert_eq!(received["received"], 1);
    assert_eq!(received["sent"], 0);
    rpc.send(
        json!({"jsonrpc":"2.0","id":600,"method":"sessions/get","params":{"session":terminal}}),
    );
    assert!(next(&rpc)["error"].is_object());
    let message = json!({"session":terminal, "from":"ci", "text":"all green"});
    rpc.call("sessions/message", message.clone());
    let (stream, body) = request();
    assert!(body["messages"].to_string().contains("all green"));
    wait_screen(&mut master, &mut screen, "all green");
    for _ in 1..8 {
        rpc.call("sessions/message", message.clone());
    }
    rpc.send(json!({"jsonrpc":"2.0","id":601,"method":"sessions/message","params":message}));
    let refused = next(&rpc);
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("rate limited"),
        "{refused}"
    );
    drop(stream);
    assert!(rpc.finish().success());
}

#[test]
fn a_message_to_a_peer_that_ended_tells_who_ended_it() {
    let dir = Home::new();
    let home = dir.path();
    let (_, request) = model(home, "require('smelt.plugins.peers')", 4);
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let mut start = |mode: &str, task: &str| {
        let start = json!({"cwd":home, "model":"test/test-model", "mode":mode, "task":task});
        let started = rpc.call("sessions/start", start).0;
        let session = started["session"].as_str().unwrap().to_owned();
        (session, request().0)
    };
    let (peer, stream) = start("read", "first");
    answer(stream, "done");
    let stopped = session_cli(home, &["stop", &peer, "--now"]);
    assert!(stopped.status.success(), "{stopped:?}");
    wait_ended(home, &peer);

    let (_agent, stream) = start("write", "tell your peer");
    let message = json!({"to":&peer[..8], "message":"is CI green?"});
    call_tool(stream, "send_peer_message", message);
    let (stream, body) = request();
    let told = |body: &Value| {
        let last = body["messages"].as_array().unwrap().last().unwrap();
        last["content"].as_str().unwrap().to_owned()
    };
    assert!(
        told(&body).contains("a program outside smelt stopped it"),
        "{body}"
    );

    // Only the machines of its config are asked.
    let message = json!({"to":format!("elsewhere/{peer}"), "message":"and there?"});
    call_tool(stream, "send_peer_message", message);
    let (_, body) = request();
    assert!(told(&body).contains("`elsewhere` is not one of"), "{body}");
    assert!(rpc.finish().success());
}

fn wait_queued(rpc: &mut RpcPeer, session: &str, expected: usize) {
    let deadline = smelt_test_support::wait::deadline();
    while rpc.call("sessions/get", json!({"session":session})).0["activity"]["queued"] != expected {
        assert!(
            Instant::now() < deadline,
            "expected {expected} queued inputs"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn subscribe(rpc: &mut RpcPeer, params: Value) -> Value {
    rpc.call("sessions/subscribe", params).0
}

/// Sends `text` and asks for its answer as request `id`.
fn send_and_wait(rpc: &mut RpcPeer, session: &str, text: &str, id: u64) {
    let sent = json!({"session":session, "text":text});
    let job = rpc.call("sessions/send", sent).0;
    rpc.send(json!({
        "jsonrpc":"2.0", "id":id, "method":"sessions/wait",
        "params":{"session":session, "submission":job["submission"]}
    }));
}

fn discover(rpc: &mut RpcPeer) -> String {
    let subscription = subscribe(rpc, json!({}));
    let session = loop {
        if let Some(session) = listed(&next(rpc)) {
            break session;
        }
    };
    rpc.call("sessions/unsubscribe", subscription);
    session
}

/// The first session an inventory notification lists.
fn listed(update: &Value) -> Option<String> {
    update["params"]["sessions"][0]["session"]["id"]
        .as_str()
        .map(str::to_owned)
}

#[test]
fn inspection_projects_the_same_safe_resources_for_cli_and_rpc() {
    let dir = Home::new();
    let home = dir.path();
    let (cmd, _request) = model(
        home,
        "smelt.mode.register({name='audit', access='read', above='deny'})",
        1,
    );
    let _owner = worker(cmd);
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    for resource in [
        "get",
        "models",
        "providers",
        "usage",
        "modes",
        "commands",
        "permissions",
        "requests",
        "submissions",
        "turns",
        "messages",
    ] {
        let params = json!({"session":session});
        let expected = rpc.call(&format!("sessions/{resource}"), params).0;
        let mut cmd = command(home);
        cmd.args(["session", "get", &session, "--json"]);
        if resource != "get" {
            cmd.arg(resource);
        }
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{resource}: {output:?}");
        let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(actual, expected, "{resource}");
        for private in [
            "TEST_KEY",
            "test-only",
            "127.0.0.1",
            "api_key_env",
            "api_base",
        ] {
            assert!(!actual.to_string().contains(private), "{resource}");
        }
        match resource {
            "models" => {
                let rows = actual.as_array().unwrap();
                assert!(rows.iter().any(|row| row["key"] == "test/second-model"
                    && row["capabilities"]["reasoning"] == true
                    && row["pricing"].is_null()));
            }
            "providers" => assert!(actual
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["name"] == "test" && p["authenticated"] == true)),
            "modes" => assert!(actual
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["name"] == "audit" && m["above"] == "deny")),
            "get" => assert_eq!(actual["model"]["key"], "test/test-model"),
            _ => {}
        }
    }
    let output = command(home)
        .args([
            "session",
            "get",
            &session,
            "usage",
            "--refresh",
            "test",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success() && output.stdout.is_empty());
    assert!(rpc.finish().success());
}

#[test]
fn stop_waits_for_controlled_work_even_after_the_command_replies() {
    let dir = Home::new();
    let home = dir.path();
    let (cmd, _request) = model(
        home,
        r#"
smelt.cmd.register('background', function()
  smelt.spawn(function() smelt.sleep(60000) end)
end, {headless=true, control=true})
"#,
        1,
    );
    let _owner = worker(cmd);
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    let result = rpc
        .call(
            "sessions/run",
            json!({"session":session,"command":"background"}),
        )
        .0;
    assert_eq!(result["accepted"], true);
    rpc.send(
        json!({"jsonrpc":"2.0","id":600,"method":"sessions/stop","params":{"session":session}}),
    );
    let response = next(&rpc);
    assert_eq!(
        response["error"]["message"], "a command or plugin is still working",
        "{response}"
    );
    assert!(rpc.finish().success());
}

#[test]
fn a_busy_session_stops_only_when_told_to_stop_now() {
    for terminal in [false, true] {
        let dir = Home::new();
        let home = dir.path();
        let (mut cmd, request) = model(home, "", 1);
        cmd.env("TERM", "xterm-256color").env("NO_COLOR", "1");
        let mut pty = None;
        let mut owner = if terminal {
            cmd.arg("--control");
            let (mut master, owner) = spawn_in_pty(cmd);
            wait_screen(&mut master, &mut pty_terminal(), "test-model");
            pty = Some(master);
            owner
        } else {
            worker(cmd)
        };
        let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
        let session = discover(&mut rpc);
        for text in ["runs", "is queued"] {
            rpc.call("sessions/send", json!({"session":session,"text":text}));
        }
        let _unanswered = request();
        if let Some(pty) = &mut pty {
            pty.write_all(b"a draft").unwrap();
        }
        assert!(!session_cli(home, &["stop", &session]).status.success());
        assert!(owner.child.try_wait().unwrap().is_none());

        let stopped = session_cli(home, &["stop", &session, "--now"]);
        assert!(stopped.status.success(), "{stopped:?}");
        let deadline = smelt_test_support::wait::deadline();
        while owner.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "it still runs");
            std::thread::sleep(Duration::from_millis(20));
        }
        let history = session_cli(home, &["get", &session, "messages"]);
        assert!(String::from_utf8_lossy(&history.stdout).contains("runs"));
    }
}

#[test]
fn repeated_remote_stop_cannot_override_a_local_exit_check() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, _request) = model(
        home,
        "smelt.exit_check('unsaved', function() return 'a draft' end)",
        1,
    );
    cmd.env("TERM", "xterm-256color")
        .env("NO_COLOR", "1")
        .arg("--control");
    let (mut pty, _owner) = spawn_in_pty(cmd);
    wait_screen(&mut pty, &mut pty_terminal(), "test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    for id in 500..503 {
        rpc.send(
            json!({"jsonrpc":"2.0","id":id,"method":"sessions/stop","params":{"session":session}}),
        );
        let error = next(&rpc);
        assert_eq!(error["error"]["message"], "a draft");
    }
    assert!(rpc.finish().success());
}

#[test]
fn observers_follow_one_live_owner_and_restart_resumes_without_replaying_input() {
    for terminal in [false, true] {
        let dir = Home::new();
        let home = dir.path();
        let (mut cmd, request) = model(home, "", 1);
        let (mut master, mut owner) = if terminal {
            cmd.env("TERM", "xterm-256color")
                .env("NO_COLOR", "1")
                .arg("--control");
            let (mut pty, owner) = spawn_in_pty(cmd);
            wait_screen(&mut pty, &mut pty_terminal(), "test-model");
            (Some(pty), owner)
        } else {
            (None, worker(cmd))
        };
        let start = || RpcPeer::start(home, command(home).args(["control", "--stdio"]));
        let mut rpc = start();
        let session = discover(&mut rpc);
        let params = json!({"session":session});
        let mut observer = start();
        observer.call(
            "sessions/subscribe",
            json!({"session":session,"events":true}),
        );
        let mut inventory = start();
        inventory.call("sessions/subscribe", params.clone());
        assert_eq!(listed(&next(&inventory)).as_ref(), Some(&session));
        let job = rpc
            .call(
                "sessions/send",
                json!({"session":session,"text":"persist this"}),
            )
            .0;
        let (stream, _) = request();
        let start = next(&observer);
        assert_eq!(start["params"]["event"], "started", "{start}");
        let jobs = rpc.call("sessions/submissions", params.clone()).0;
        assert_eq!(jobs[0]["turn"], start["params"]["turn"]);
        assert_eq!(jobs[0]["submission"], job["submission"]);
        answer(stream, "retained");
        let mut text = String::new();
        loop {
            let msg = next(&observer);
            assert_eq!(msg["params"]["session"], session);
            let event = &msg["params"];
            match event["event"].as_str() {
                Some("text") => text.push_str(event["text"].as_str().unwrap()),
                Some("ended") => {
                    assert_eq!(event["outcome"], "complete");
                    let page = rpc.call("sessions/turns", params.clone()).0;
                    assert_eq!(page["turns"][0]["finished_at_ms"], event["finished_at_ms"]);
                    assert!(event["finished_at_ms"].is_u64());
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(text, "retained");
        let deadline = smelt_test_support::wait::deadline();
        let status = loop {
            let status = rpc.call("sessions/get", params.clone()).0;
            if status["unflushed"] == false {
                break status;
            }
            assert!(Instant::now() < deadline, "{status}");
            std::thread::sleep(Duration::from_millis(20));
        };
        let restart = command(home)
            .args(["session", "restart", &session, "--json"])
            .output()
            .unwrap();
        assert!(restart.status.success(), "{terminal}: {restart:?}");
        assert_eq!(next(&observer)["method"], "sessions/closed");
        let restored = loop {
            let follows = !terminal || windows::resumes(&owner, &session);
            rpc.send(json!({"jsonrpc":"2.0","id":900,"method":"sessions/get","params":params}));
            let answer = next(&rpc);
            let status = &answer["result"];
            if follows && status.is_object() && status["window"].is_u64() == terminal {
                break status.clone();
            }
            if let Some(pty) = master.as_mut() {
                drain_pty(pty, &mut Vec::new());
            }
            assert!(
                Instant::now() < deadline && owner.child.try_wait().unwrap().is_none(),
                "{terminal}: {answer}"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        while listed(&next(&inventory)).as_ref() != Some(&session) {}
        assert_eq!(restored["session"]["id"], status["session"]["id"]);
        assert_eq!(rpc.call("sessions/last", params.clone()).0, "retained");
        let jobs = rpc.call("sessions/submissions", params.clone()).0;
        assert_eq!(jobs[0]["submission"], job["submission"]);
        assert_eq!(jobs[0]["state"], "complete");
        let turns = rpc.call("sessions/turns", params.clone()).0;
        assert_eq!(
            turns["turns"][0]["turn"],
            restored["activity"]["last_finished_turn"]
        );
        assert_eq!(rpc.call("sessions/stop", params).0["accepted"], true);
        while owner.child.try_wait().unwrap().is_none() {
            if let Some(pty) = master.as_mut() {
                drain_pty(pty, &mut Vec::new());
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(owner.child.wait().unwrap().success());
        assert!(
            observer.finish().success() && inventory.finish().success() && rpc.finish().success()
        );
    }
}

#[test]
fn new_conversation_retires_the_target_and_releases_a_pending_question() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(home, "smelt.settings.control = true", 1);
    cmd.env("TERM", "xterm-256color").env("NO_COLOR", "1");
    let (mut master, _owner) = spawn_in_pty(cmd);
    let mut screen = pty_terminal();
    wait_screen(&mut master, &mut screen, "test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    rpc.send(json!({"jsonrpc":"2.0","id":200,"method":"sessions/ask","params":{"session":session,"text":"pending question"}}));
    let (_pending, _) = request();
    master.write_all(b"/new\r").unwrap();
    let result = next(&rpc);
    assert_eq!(result["id"], 200);
    assert!(result["error"].is_object(), "{result}");
    subscribe(&mut rpc, json!({}));
    while listed(&next(&rpc)).as_ref() == Some(&session) {}
    assert!(rpc.finish().success());
}

#[tokio::test]
async fn rust_receipts_survive_reconnection_and_cancel_only_their_submission() {
    use smelt_control::{Host, SubmissionState};
    let dir = Home::new();
    let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
    environment.set_var("XDG_RUNTIME_DIR", dir.path());
    let (cmd, request) = model(dir.path(), "", 1);
    let _owner = worker(cmd);
    let here = Host::here();
    let mut inventory = here.watch();
    let client = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, async {
        loop {
            if let Some(status) = inventory.changed().await.unwrap().sessions.first() {
                return here.session(&status.report.session.id);
            }
        }
    })
    .await
    .unwrap();
    let running = client.submit_keyed("review", "job").await.unwrap();
    let (pending, _) = request();
    let retry = client.submit_keyed("review", "job").await.unwrap();
    assert_eq!(retry.id(), running.id());
    assert_ne!(running.id().as_str(), "job");
    let queued = client.submit("withdraw me").await.unwrap();
    assert!(matches!(
        queued.state().await.unwrap(),
        SubmissionState::Queued
    ));
    queued.cancel().await.unwrap();
    assert!(matches!(
        queued.state().await.unwrap(),
        SubmissionState::Withdrawn
    ));
    let saved = serde_json::to_string(running.id()).unwrap();
    let id = serde_json::from_str(&saved).unwrap();
    let found = here.find(&running.session()[..8]).await.unwrap();
    let reopened = found.receipt(id);
    drop(running);
    answer(pending, "done");
    assert_eq!(reopened.wait().await.unwrap().text.as_deref(), Some("done"));
    assert_eq!(
        retry.wait().await.unwrap().turn,
        reopened.wait().await.unwrap().turn
    );
    assert!(retry.cancel().await.is_err());
}

/// Applies updates until `done`, and tells how many of them started over.
async fn follow_until(
    follow: &mut smelt_control::Follow,
    mirror: &mut smelt_control::feed::Mirror,
    done: impl Fn(&smelt_control::feed::Mirror) -> bool,
) -> usize {
    use smelt_control::Followed;
    let mut resets = 0;
    let followed = async {
        while !done(mirror) {
            let next = follow.next().await.unwrap();
            if let Followed::Update(update) = next.expect("the session runs") {
                resets += usize::from(update.reset);
                mirror.apply(*update).unwrap();
            }
        }
    };
    let timeout = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, followed).await;
    timeout.unwrap_or_else(|_| panic!("{mirror:#?}"));
    resets
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_follows_a_session_through_lost_connections_and_restarts() {
    use smelt_control::feed::{Entry, Mirror};
    use smelt_control::{Followed, Host};
    let dir = Home::new();
    let home = dir.path().to_owned();
    let (cmd, request) = model(&home, "", 2);
    let _owner = worker(cmd);
    let bridge = home.join("bridge");
    let host = Host::through("box", {
        let (home, bridge) = (home.clone(), bridge.clone());
        move || {
            let smelt = command(&home);
            let mut shell = Command::new("/bin/sh");
            let env = smelt.get_envs();
            shell
                .env_clear()
                .envs(env.filter_map(|(name, value)| Some((name, value?))))
                .args([
                    "-c",
                    r#"echo "welcome"; echo $$ > "$1"; exec "$0" control --stdio"#,
                ])
                .arg(smelt.get_program())
                .arg(&bridge);
            shell.into()
        }
    });
    let mut inventory = host.watch();
    let session = loop {
        if let Some(status) = inventory.changed().await.unwrap().sessions.first() {
            break status.report.session.id.clone();
        }
    };
    let client = host.session(&session);
    let mut follow = client.follow(None).await.unwrap();
    let mut mirror = Mirror::default();
    let shown = |mirror: &Mirror, text: &str| {
        let mut entries = mirror.entries().iter();
        entries.any(|entry| entry.block.to_string().contains(text))
    };
    let idle = |mirror: &Mirror| mirror.part("status").unwrap()["state"] == "idle";

    client.submit("first question").await.unwrap();
    let (stream, _) = request();
    follow_until(&mut follow, &mut mirror, |mirror| {
        shown(mirror, "first question")
    })
    .await;
    answer(stream, "first answer");
    follow_until(&mut follow, &mut mirror, |mirror| {
        shown(mirror, "first answer") && idle(mirror)
    })
    .await;

    let pid = std::fs::read_to_string(&bridge).unwrap();
    // SAFETY: the bridge is a child of this process that nobody reaped.
    unsafe { libc::kill(pid.trim().parse().unwrap(), libc::SIGKILL) };
    let lost = loop {
        match follow.next().await.unwrap().unwrap() {
            Followed::Update(update) => mirror.apply(*update).unwrap(),
            followed => break followed,
        }
    };
    assert!(matches!(lost, Followed::Lost), "{lost:?}");
    client.submit("second question").await.unwrap();
    answer(request().0, "second answer");
    let resets = follow_until(&mut follow, &mut mirror, |mirror| {
        shown(mirror, "second answer") && idle(mirror)
    })
    .await;
    assert_eq!(resets, 0, "the session still knew what the client had");

    let before = mirror.entries().to_vec();
    let settled = |mirror: &Mirror| mirror.part("status").unwrap()["unflushed"] == false;
    follow_until(&mut follow, &mut mirror, settled).await;
    client.restart().await.unwrap();
    let restarted = async {
        loop {
            let followed = follow.next().await.unwrap();
            if let Followed::Update(update) = followed.expect("the session comes back") {
                let reset = update.reset;
                mirror.apply(*update).unwrap();
                if reset {
                    break;
                }
            }
        }
    };
    tokio::time::timeout(smelt_test_support::wait::WATCHDOG, restarted)
        .await
        .unwrap();
    let text = |entries: &[Entry]| {
        let blocks = entries.iter().map(|entry| entry.block.clone());
        blocks.collect::<Vec<_>>()
    };
    assert_eq!(text(mirror.entries()), text(&before));

    client.stop().await.unwrap();
    let ended = async { while follow.next().await.unwrap().is_some() {} };
    tokio::time::timeout(smelt_test_support::wait::WATCHDOG, ended)
        .await
        .unwrap();
}

#[test]
fn keyed_send_recovers_after_disconnect_without_queueing_twice() {
    let dir = Home::new();
    let home = dir.path();
    let (cmd, request) = model(home, "", 1);
    let _owner = worker(cmd);
    let start = || RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let mut rpc = start();
    let session = discover(&mut rpc);
    let send = |text: &str| json!({"session":session, "text": text, "key":"job-1"});
    let ack = rpc.call("sessions/send", send("check")).0;
    assert_eq!(ack["key"], "job-1");
    let id = ack["submission"].as_str().unwrap();
    assert_ne!(id, "job-1");
    let listing = rpc
        .call("sessions/submissions", json!({"session":session}))
        .0;
    assert_eq!(listing[0]["submission"], id);
    assert_eq!(listing[0]["key"], "job-1");
    let (pending, _) = request();
    assert!(rpc.finish().success());
    let mut rpc = start();
    assert_eq!(rpc.call("sessions/send", send("check")).0, ack);
    let cli = |args: &[&str]| {
        command(home)
            .arg("session")
            .args(args)
            .arg("--json")
            .output()
            .unwrap()
    };
    let retry = cli(&["send", &session, "check", "--key", "job-1"]);
    assert_eq!(serde_json::from_slice::<Value>(&retry.stdout).unwrap(), ack);
    let stale = cli(&["cancel", &session, "--turn", "12345"]);
    assert!(!stale.status.success() && stale.stdout.is_empty());
    assert_eq!(
        serde_json::from_slice::<Value>(&stale.stderr).unwrap()["data"]["kind"],
        "stale_turn"
    );
    for verb in ["restart", "stop"] {
        let result = cli(&[verb, &session]);
        assert!(!result.status.success(), "{result:?}");
    }
    for (method, params, kind) in [
        ("sessions/send", send("different"), "submission_conflict"),
        ("sessions/get", json!({"session":"gone"}), "unknown_session"),
        (
            "sessions/withdraw",
            json!({"session":session,"submission":"job-1"}),
            "unknown_submission",
        ),
        (
            "sessions/cancel",
            json!({"session":session,"turn":12345}),
            "stale_turn",
        ),
    ] {
        rpc.send(json!({"jsonrpc":"2.0","id":101,"method":method,"params":params}));
        let reply = next(&rpc);
        assert_eq!(reply["error"]["data"]["kind"], kind, "{reply}");
    }
    assert_eq!(
        rpc.call("sessions/get", json!({"session":session})).0["activity"]["queued"],
        0
    );
    answer(pending, "done");
    assert_eq!(
        rpc.call("sessions/wait", json!({"session":session,"submission":id}))
            .0["text"],
        "done"
    );
    assert_eq!(rpc.call("sessions/send", send("check")).0, ack);
    let retry = cli(&["send", &session, "check", "--key", "job-1", "--wait"]);
    let answered: Value = serde_json::from_slice(&retry.stdout).unwrap();
    assert_eq!(answered["text"], "done");
    assert!(rpc.finish().success());
}

#[test]
fn submission_survives_the_client_and_cannot_cancel_another_turn() {
    for terminal in [false, true] {
        let dir = Home::new();
        let home = dir.path();
        let (mut cmd, request) = model(home, "", 2);
        let (_master, _owner) = if terminal {
            cmd.env("TERM", "xterm-256color")
                .env("NO_COLOR", "1")
                .arg("--control");
            let (mut pty, owner) = spawn_in_pty(cmd);
            wait_screen(&mut pty, &mut pty_terminal(), "test-model");
            (Some(pty), owner)
        } else {
            (None, worker(cmd))
        };
        let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
        let session = discover(&mut rpc);
        let send = |text: &str| {
            let out = command(home)
                .args(["session", "send", &session, text])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        let params = |id: &str| json!({"session":session, "submission":id});
        let inspect = |id: &str| {
            let out = command(home)
                .args(["session", "get", &session, "submissions", id, "--json"])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            serde_json::from_slice::<Value>(&out.stdout).unwrap()
        };
        let first = send("first");
        let (request_one, _) = request();
        let state = rpc.call("sessions/submission", params(&first)).0;
        assert_eq!(state["state"], "running");
        let withdrawn = send("must not run");
        let later = send("later");
        assert_eq!(
            rpc.call("sessions/submission", params(&later)).0["state"],
            "queued"
        );
        rpc.call("sessions/withdraw", params(&withdrawn));
        assert_eq!(
            rpc.call("sessions/submission", params(&withdrawn)).0["state"],
            "withdrawn"
        );
        answer(request_one, "one");
        let (_request_two, body) = request();
        assert!(body.to_string().contains("later") && !body.to_string().contains("must not run"));
        let result = rpc.call("sessions/wait", params(&first)).0;
        assert_eq!(result["turn"], state["turn"]);
        assert_eq!(result["text"], "one");
        assert_eq!(
            inspect(&first),
            json!({"state":"complete", "turn":state["turn"], "text":"one"})
        );
        let repeated = command(home)
            .args(["session", "wait", &session, &first])
            .output()
            .unwrap();
        assert_eq!(repeated.stdout, b"one\n", "{repeated:?}");
        rpc.send(
            json!({"jsonrpc":"2.0","id":300,"method":"sessions/withdraw","params":params(&first)}),
        );
        assert!(next(&rpc)["error"].is_object());
        assert_eq!(
            rpc.call("sessions/submission", params(&later)).0["state"],
            "running"
        );
        rpc.call("sessions/withdraw", params(&later));
        rpc.send(
            json!({"jsonrpc":"2.0","id":301,"method":"sessions/wait","params":params(&later)}),
        );
        let cancelled = next(&rpc);
        assert_eq!(
            cancelled["error"]["data"]["kind"], "cancelled",
            "terminal={terminal}: {cancelled}"
        );
        let failed = inspect(&later);
        assert_eq!(failed["state"], "failed");
        assert_eq!(failed["error"], cancelled["error"]["data"]);
        assert!(rpc.finish().success());
    }
}

#[test]
fn side_question_retries_use_the_original_context() {
    let dir = Home::new();
    let home = dir.path();
    let (cmd, request) = model(home, "", 3);
    let _worker = worker(cmd);
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    rpc.send(json!({"jsonrpc":"2.0","id":200,"method":"sessions/ask","params":{"session":session,"text":"private question"}}));
    let (side, body) = request();
    let prefix = body["messages"].as_array().unwrap();
    send_and_wait(&mut rpc, &session, "later turn", 201);
    let (main, _) = request();
    answer(main, "later answer");
    assert_eq!(next(&rpc)["id"], 201);
    respond(side, "application/json", &json!({"choices":[{"message":{"role":"assistant","tool_calls":[{"id":"x","type":"function","function":{"name":"grep","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}).to_string());
    let (retry, body) = request();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(&messages[..prefix.len()], prefix);
    assert_eq!(messages.len(), prefix.len() + 2);
    assert_eq!(messages[prefix.len() + 1]["tool_call_id"], "x");
    respond(retry, "application/json", &json!({"choices":[{"message":{"role":"assistant","content":"private reply"},"finish_reason":"stop"}]}).to_string());
    assert_eq!(next(&rpc)["result"], "private reply");
    assert_eq!(
        rpc.call("sessions/last", json!({"session":session})).0,
        "later answer"
    );
    assert!(rpc.finish().success());
}

#[test]
fn worker_commits_a_late_steer_once_before_the_next_waited_turn() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 3);
    cmd.arg("first");
    let _worker = worker(cmd);
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    let (first, _) = request();
    let status = rpc.call("sessions/get", json!({"session":session})).0;
    let turn = status["activity"]["turn"].as_u64().unwrap();
    rpc.call(
        "sessions/steer",
        json!({"session":session,"text":"late steer","turn":turn}),
    );
    answer(first, "first answer");
    let (second, body) = request();
    assert_eq!(
        body["messages"].to_string().matches("late steer").count(),
        1
    );
    // The steer can join the first turn or start a follow-up if the engine
    // already settled. Observe which turn actually received it.
    assert_eq!(
        rpc.call("sessions/last", json!({"session":session})).0,
        "first answer"
    );
    let status = rpc.call("sessions/get", json!({"session":session})).0;
    let steered = status["activity"]["turn"].as_u64().unwrap();
    assert!(steered == turn || steered == turn + 1);
    send_and_wait(&mut rpc, &session, "third", 301);
    answer(second, "second answer");
    let (third, body) = request();
    assert_eq!(
        body["messages"].to_string().matches("late steer").count(),
        1
    );
    answer(third, "third answer");
    let result = next(&rpc);
    assert_eq!(result["result"]["turn"], steered + 1, "{result}");
    assert_eq!(result["result"]["text"], "third answer");
    assert!(rpc.finish().success());
}

#[test]
fn worker_retains_an_uncommitted_steer_on_cancellation() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 2);
    cmd.arg("first");
    let _worker = worker(cmd);
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    let (_first, _) = request();
    let status = rpc.call("sessions/get", json!({"session":session})).0;
    let turn = status["activity"]["turn"].as_u64().unwrap();
    rpc.call(
        "sessions/steer",
        json!({"session":session,"text":"not committed","turn":turn}),
    );
    rpc.call("sessions/cancel", json!({"session":session,"turn":turn}));
    let (second, body) = request();
    assert_eq!(
        body["messages"]
            .to_string()
            .matches("not committed")
            .count(),
        1
    );
    assert_eq!(
        rpc.call("sessions/get", json!({"session":session})).0["activity"]["turn"],
        turn + 1
    );
    answer(second, "second answer");
    assert!(rpc.finish().success());
}

#[test]
fn questions_and_cancellation_during_an_active_turn() {
    let dir = Home::new();
    let home = dir.path();
    let (cmd, request) = model(home, "", 3);
    let _worker = worker(cmd);
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    for allow in [true, false] {
        rpc.send(json!({"jsonrpc":"2.0","id":200,"method":"sessions/answer","params":{"session":session,"request":"none","allow":allow,"signature":""}}));
        assert_eq!(
            next(&rpc)["error"]["message"],
            "external approvals disabled"
        );
    }
    send_and_wait(&mut rpc, &session, "main task", 201);
    let (_main, _) = request();
    let status = rpc.call("sessions/get", json!({"session":session})).0;
    let turn = status["activity"]["turn"].as_u64().unwrap();
    rpc.send(json!({"jsonrpc":"2.0","id":202,"method":"sessions/cancel","params":{"session":session,"turn":turn+1}}));
    assert_eq!(next(&rpc)["error"]["message"], "turn is no longer active");
    rpc.send(json!({"jsonrpc":"2.0","id":203,"method":"sessions/ask","params":{"session":session,"text":"side task"}}));
    let (side, body) = request();
    assert!(body["messages"].to_string().contains("side task"));
    respond(side, "application/json", &json!({"choices":[{"message":{"role":"assistant","content":"side reply"},"finish_reason":"stop"}]}).to_string());
    let side = next(&rpc);
    assert_eq!(side["result"], "side reply", "{side}");
    rpc.send(json!({"jsonrpc":"2.0","id":204,"method":"sessions/cancel","params":{"session":session,"turn":turn}}));
    let mut replies = [next(&rpc), next(&rpc)];
    replies.sort_by_key(|r| r["id"].as_u64());
    assert_eq!(replies[0]["id"], 201);
    assert_eq!(
        replies[0]["error"]["data"],
        json!({"turn":turn, "kind":"cancelled", "cancelled_by":"program"}),
        "{replies:?}"
    );
    assert_eq!(replies[1]["result"]["accepted"], true);
    send_and_wait(&mut rpc, &session, "fresh task", 205);
    let (fresh, body) = request();
    assert!(!body["messages"].to_string().contains("side task"));
    answer(fresh, "fresh reply");
    let result = next(&rpc);
    assert_eq!(result["id"], 205);
    assert_eq!(result["result"]["text"], "fresh reply");
    assert!(rpc.finish().success());
}

#[test]
fn worker_requires_one_signed_choice_while_send_is_waiting() {
    signed_choice(false);
}

#[test]
fn terminal_signed_choice_dismisses_the_permission_dialog() {
    signed_choice(true);
}

fn signed_choice(terminal: bool) {
    use smelt_control::{public_key, sign};
    let dir = Home::new();
    let home = dir.path();
    let seed = "21".repeat(32);
    let config = format!(
        r#"
if smelt.path.is_within('.', '~/trusted') then
  smelt.settings.control = true
  smelt.settings.control_approver = '{}'
end
smelt.tools.register({{
  name = 'write_probe', description = 'Record a test side effect', access = 'write',
  parameters = {{type='object', properties={{}}}},
  execute = function()
    assert(smelt.fs.write('tool-executed', 'approved'))
    return {{ content = 'recorded' }}
  end,
}})
"#,
        public_key(&seed).unwrap()
    );
    let (mut cmd, request) = model(home, &config, 2);
    let project = home.join(if terminal { "trusted/child" } else { "trusted" });
    std::fs::create_dir_all(&project).unwrap();
    cmd.current_dir(&project);
    let (mut master, _owner) = if terminal {
        cmd.env("TERM", "xterm-256color")
            .env("NO_COLOR", "1")
            .arg("--control");
        let (master, owner) = spawn_in_pty(cmd);
        (Some(master), owner)
    } else {
        (None, worker(cmd))
    };
    let mut screen = pty_terminal();
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    send_and_wait(&mut rpc, &session, "Record it", 100);
    let (stream, _) = request();
    call_tool(stream, "write_probe", json!({}));
    let deadline = smelt_test_support::wait::deadline();
    let pending = loop {
        let (requests, seen) = rpc.call("sessions/requests", json!({"session":session}));
        assert!(seen.is_empty(), "{seen:?}");
        if requests[0].is_object() {
            break requests[0].clone();
        }
        assert!(Instant::now() < deadline, "no pending request");
        std::thread::sleep(Duration::from_millis(10));
    };
    let decide = |rpc: &mut RpcPeer, allow: bool, signature: &str| {
        rpc.send(json!({"jsonrpc":"2.0","id":101,"method":"sessions/answer","params":{"session":session,"request":pending["request"],"allow":allow,"signature":signature}}));
        next(rpc)
    };
    if let Some(master) = &mut master {
        wait_screen(master, &mut screen, "write_probe");
    }
    let turn = rpc.call("sessions/get", json!({"session":session})).0["activity"]["turn"].clone();
    rpc.call(
        "sessions/steer",
        json!({"session":session,"text":"finish recording","turn":turn}),
    );
    let shown = |value: &Value| serde_json::from_value(value.clone()).unwrap();
    let mut altered = pending.clone();
    altered["args"] = json!({"path":"elsewhere"});
    let altered = sign(&seed, &session, &shown(&altered), true).unwrap();
    assert!(decide(&mut rpc, true, &altered)["error"].is_object());
    let signature = sign(&seed, &session, &shown(&pending), true).unwrap();
    assert!(decide(&mut rpc, false, &signature)["error"].is_object());
    assert!(decide(&mut rpc, true, &"00".repeat(64))["error"].is_object());
    assert!(!project.join("tool-executed").exists());
    assert_eq!(
        decide(&mut rpc, true, &signature)["result"]["accepted"],
        true
    );
    let (stream, body) = request();
    assert!(body["messages"].to_string().contains("finish recording"));
    wait_queued(&mut rpc, &session, 0);
    assert_eq!(
        std::fs::read_to_string(project.join("tool-executed")).unwrap(),
        "approved"
    );
    assert!(decide(&mut rpc, true, &signature)["error"].is_object());
    answer(stream, "recorded");
    assert_eq!(next(&rpc)["result"]["text"], "recorded");
    if let Some(master) = &mut master {
        wait_screen(master, &mut screen, "● done");
        master.write_all(b"back to editing").unwrap();
        wait_screen(master, &mut screen, "back to editing");
        master.write_all(b"\x15/control off\r").unwrap();
        wait_screen(master, &mut screen, "Local session control: off");
    }
    assert!(rpc.finish().success());
}

/// Runs `smelt session <args> --json`.
fn session_cli(home: &Path, args: &[&str]) -> std::process::Output {
    command(home)
        .arg("session")
        .args(args)
        .arg("--json")
        .output()
        .unwrap()
}

/// Waits until no controlled session named `session` runs.
fn wait_ended(home: &Path, session: &str) {
    let deadline = smelt_test_support::wait::deadline();
    loop {
        let listed = session_cli(home, &["list"]);
        if !String::from_utf8_lossy(&listed.stdout).contains(session) {
            return;
        }
        assert!(Instant::now() < deadline, "{session} still runs");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_cancelled_turn_tells_who_cancelled_it() {
    let dir = Home::new();
    let home = dir.path();
    let (_, request) = model(home, "", 3);
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let started = json!({"cwd":home, "model":"test/test-model"});
    let started = rpc.call("sessions/start", started).0;
    let session = started["session"].as_str().unwrap().to_owned();
    let mut show = command(home);
    show.args(["--resume", &session])
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1");
    let (mut pty, _process) = spawn_in_pty(show);
    let mut screen = pty_terminal();

    let other = "1234567890abcdef";
    let cancels = [
        (
            Some(other),
            json!({"session":{"id":other}}),
            "cancelled by session 1234567890abcdef",
        ),
        (None, json!("user"), "cancelled by the user"),
    ];
    for (caller, by, told) in cancels {
        let sent = json!({"session":session, "text":told});
        let job = rpc.call("sessions/send", sent).0["submission"].clone();
        // It has begun to answer, so cancelling keeps the turn.
        let (mut stream, _) = request();
        let begun = stream_event(json!({"choices":[{"delta":{"content":"half an answer\n\n"}}]}));
        write!(
            stream,
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n{begun}"
        )
        .unwrap();
        wait_screen(&mut pty, &mut screen, told);
        wait_screen(&mut pty, &mut screen, "half an answer");
        let live = rpc.call("sessions/get", json!({"session":session})).0;
        let turn = live["activity"]["turn"].as_u64().unwrap();
        match caller {
            Some(caller) => {
                let cancel = json!({"session":session, "turn":turn, "caller":caller});
                rpc.call("sessions/cancel", cancel);
            }
            None => pty.write_all(b"\x03").unwrap(),
        }
        rpc.send(json!({"jsonrpc":"2.0", "id":700, "method":"sessions/wait",
            "params":{"session":session, "submission":job}}));
        let error = next(&rpc)["error"].take();
        assert_eq!(error["message"], format!("turn {turn} {told}"));
        assert_eq!(error["data"]["cancelled_by"], by);
        let turn = json!({"session":session, "turn":turn});
        assert_eq!(rpc.call("sessions/turn", turn).0["cancelled_by"], by);
    }

    // A restart that does not wait for the turn cancels it, but not as anyone.
    let sent = json!({"session":session, "text":"the last one"});
    rpc.call("sessions/send", sent);
    let _unanswered = request();
    wait_screen(&mut pty, &mut screen, "the last one");
    pty.write_all(b"/restart now\r").unwrap();
    wait_turns(&mut rpc, &session, 3);
    let turns = rpc.call("sessions/turns", json!({"session":session})).0;
    let turn = json!({"session":session, "turn":turns["turns"][2]["turn"]});
    let turn = rpc.call("sessions/turn", turn).0;
    assert_eq!(turn["outcome"], "cancelled");
    assert_eq!(turn["cancelled_by"], Value::Null);
    assert!(rpc.finish().success());
}

/// What the list of saved sessions tells about `session`.
fn saved_row(rpc: &mut RpcPeer, session: &str) -> Value {
    let saved = rpc.call("sessions/saved", json!({})).0;
    let mut rows = saved["sessions"].as_array().unwrap().iter();
    rows.find(|row| row["id"] == session).unwrap().clone()
}

/// What a command that needs `session` to run hears of how it ended.
fn ending(home: &Path, session: &str) -> Value {
    let refused = session_cli(home, &["get", session]);
    let error: Value = serde_json::from_slice(&refused.stderr).unwrap();
    error["data"]["ended"].clone()
}

#[test]
fn a_saved_session_tells_who_ended_it_until_it_runs_again() {
    let dir = Home::new();
    let home = dir.path();
    let (_, request) = model(home, "", 3);
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let start = json!({"cwd":home, "model":"test/test-model", "task":"first"});
    let started = rpc.call("sessions/start", start).0;
    let session = started["session"].as_str().unwrap().to_owned();
    answer(request().0, "first answer");
    wait_turns(&mut rpc, &session, 1);

    // Another session does it, by the name that its commands get.
    let other = "1234567890abcdef";
    let stopped = command(home)
        .env("SMELT_SESSION_ID", other)
        .args(["session", "stop", &session])
        .output()
        .unwrap();
    assert!(stopped.status.success(), "{stopped:?}");
    wait_ended(home, &session);
    let ended = ending(home, &session);
    assert_eq!(ended["by"], json!({"session":{"id":other}}));
    for args in [vec!["get", &session], vec!["send", &session, "hello?"]] {
        let refused = session_cli(home, &args);
        let error: Value = serde_json::from_slice(&refused.stderr).unwrap();
        assert_eq!(error["data"]["kind"], "not_running", "{error}");
        assert_eq!(error["data"]["ended"], ended);
        let message = error["message"].as_str().unwrap();
        assert!(message.contains(&format!("session {other} stopped it")));
    }

    // Whoever waits for work that this interrupts hears it too.
    rpc.call("sessions/start", json!({"resume":session}));
    let waits = command(home)
        .args(["session", "send", &session, "second", "--wait"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _unanswered = request();
    let stopped = session_cli(home, &["stop", &session, "--now"]);
    assert!(stopped.status.success(), "{stopped:?}");
    let failed = waits.wait_with_output().unwrap();
    let told = String::from_utf8_lossy(&failed.stderr).into_owned();
    assert!(
        told.contains("turn 2 cancelled by a program outside smelt"),
        "{told}"
    );
    wait_ended(home, &session);
    assert_eq!(ending(home, &session)["by"], "program");

    // Its user leaves it in a terminal.
    let show = || {
        let mut show = command(home);
        show.args(["--control", "--resume", &session])
            .env("TERM", "xterm-256color")
            .env("NO_COLOR", "1");
        let (mut pty, process) = spawn_in_pty(show);
        let mut screen = pty_terminal();
        wait_screen(&mut pty, &mut screen, "first answer");
        (pty, screen, process)
    };
    let (mut pty, _, mut process) = show();
    pty.write_all(b"/exit\r").unwrap();
    process.child.wait().unwrap();
    wait_ended(home, &session);
    assert_eq!(ending(home, &session)["by"], "user");

    // The user hears it when someone else ends what the terminal shows.
    let (mut pty, mut screen, _process) = show();
    let stopped = session_cli(home, &["stop", &session, "--now"]);
    assert!(stopped.status.success(), "{stopped:?}");
    wait_screen(&mut pty, &mut screen, "a program outside smelt stopped it");
    wait_ended(home, &session);

    // A process that dies at work leaves no word, and the last one is gone.
    let before = saved_row(&mut rpc, &session)["updated_at_ms"].as_u64();
    rpc.call("sessions/start", json!({"resume":session, "task":"third"}));
    let _unanswered = request();
    let deadline = smelt_test_support::wait::deadline();
    while saved_row(&mut rpc, &session)["updated_at_ms"].as_u64() <= before {
        assert!(Instant::now() < deadline, "the third task is not saved");
        std::thread::sleep(Duration::from_millis(20));
    }
    let live = rpc.call("sessions/get", json!({"session":session})).0;
    let pid = live["pid"].as_i64().unwrap() as i32;
    // SAFETY: signals the session that this test started.
    unsafe { libc::kill(pid, libc::SIGKILL) };
    wait_ended(home, &session);
    assert_eq!(ending(home, &session)["how"], "crashed");
    assert!(rpc.finish().success());
}

#[test]
fn whoever_waits_for_a_queued_task_hears_that_its_session_ended() {
    let dir = Home::new();
    let home = dir.path();
    let (_, request) = model(home, "", 1);
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let start = json!({"cwd":home, "model":"test/test-model", "task":"first"});
    let session = rpc.call("sessions/start", start).0["session"].clone();
    let _unanswered = request();
    let queued = json!({"session":session, "text":"queued"});
    let queued = rpc.call("sessions/send", queued).0["submission"].clone();
    rpc.send(json!({"jsonrpc":"2.0", "id":700, "method":"sessions/wait",
        "params":{"session":session, "submission":queued}}));

    let stopped = session_cli(home, &["stop", session.as_str().unwrap(), "--now"]);
    assert!(stopped.status.success(), "{stopped:?}");
    let told = |error: &Value| {
        assert_eq!(error["data"]["kind"], "not_running", "{error}");
        assert_eq!(error["data"]["ended"]["by"], "program", "{error}");
    };
    told(&next(&rpc)["error"]);

    // It stays queued, so asking later says the same.
    let session = session.as_str().unwrap();
    wait_ended(home, session);
    let mut refused = |method: &str, params: Value| {
        rpc.send(json!({"jsonrpc":"2.0", "id":701, "method":method, "params":params}));
        told(&next(&rpc)["error"]);
    };
    refused(
        "sessions/wait",
        json!({"session":session, "submission":queued}),
    );
    refused(
        "sessions/subscribe",
        json!({"session":session, "events":true}),
    );
    let listed = rpc.call("sessions/submissions", json!({"session":session}));
    let listed = listed.0.to_string();
    assert!(listed.contains(r#""state":"queued""#), "{listed}");
    assert!(rpc.finish().success());
}

#[test]
fn a_started_session_outlives_its_starter_exits_idle_and_keeps_its_answers() {
    let dir = Home::new();
    let home = dir.path();
    let (_, request) = model(home, "", 2);
    let project = home.join("project");
    std::fs::create_dir(&project).unwrap();
    let start = || RpcPeer::start(home, command(home).args(["control", "--stdio"]));

    let mut rpc = start();
    let session = rpc
        .call(
            "sessions/start",
            json!({"cwd":project, "model":"test/test-model", "idle_exit":2}),
        )
        .0["session"]
        .as_str()
        .unwrap()
        .to_owned();
    let job = rpc
        .call("sessions/send", json!({"session":session, "text":"first"}))
        .0["submission"]
        .clone();
    assert!(rpc.finish().success());
    // Nobody who started it is left, and working is not idling.
    let (stream, _) = request();
    std::thread::sleep(Duration::from_millis(2500));
    answer(stream, "first answer");

    let mut rpc = start();
    let wait = json!({"session":session, "submission":job});
    let answered = rpc.call("sessions/wait", wait.clone()).0;
    assert_eq!(answered["text"], "first answer");
    let page = json!({"session":session, "limit":1});
    let newest = rpc.call("sessions/messages", page.clone()).0;
    assert_eq!(newest["rows"][0]["text"], "first answer");

    // Reading it all the time doesn't keep it running.
    let deadline = smelt_test_support::wait::deadline();
    let get = json!({"session":session});
    loop {
        rpc.send(json!({"jsonrpc":"2.0", "id":900, "method":"sessions/get", "params":get}));
        if next(&rpc)["error"].is_object() {
            break;
        }
        assert!(Instant::now() < deadline, "reading kept the session alive");
        std::thread::sleep(Duration::from_millis(100));
    }
    wait_ended(home, &session);
    assert_eq!(rpc.call("sessions/wait", wait).0, answered);
    assert_eq!(rpc.call("sessions/messages", page).0, newest);
    let older = rpc
        .call(
            "sessions/messages",
            json!({"session":session, "limit":1, "before":newest["before"]}),
        )
        .0;
    assert_eq!(older["rows"][0]["text"], "first");
    let last = session_cli(home, &["last", &session]);
    assert_eq!(last.stdout, b"\"first answer\"\n");
    let refused = session_cli(home, &["send", &session, "nobody listens"]);
    assert!(!refused.status.success());

    let resumed = session_cli(home, &["start", "--resume", &session, "--idle-exit", "30"]);
    assert!(resumed.status.success(), "{resumed:?}");
    rpc.call("sessions/send", json!({"session":session, "text":"second"}));
    let (stream, body) = request();
    assert!(body["messages"].to_string().contains("first answer"));
    answer(stream, "second answer");
    wait_turns(&mut rpc, &session, 2);
    let live = rpc.call("sessions/get", json!({"session":session})).0;
    assert_eq!(live["workspace"]["cwd"], json!(project));
    let owner =
        |rpc: &mut RpcPeer| rpc.call("sessions/list", json!({})).0["sessions"][0]["pid"].clone();
    let pid = owner(&mut rpc);
    let again = rpc.call("sessions/start", json!({"resume":session})).0;
    assert_eq!(again["session"], json!(session));
    assert_eq!(owner(&mut rpc), pid, "it stays in the process that runs it");
    rpc.call("sessions/stop", json!({"session":session}));
    wait_ended(home, &session);

    std::fs::remove_dir(&project).unwrap();
    let gone = session_cli(home, &["start", "--resume", &session]);
    let error = String::from_utf8_lossy(&gone.stderr).into_owned();
    assert!(error.contains("cannot continue in"), "{error}");
    assert!(rpc.finish().success());
}

#[test]
fn a_session_starts_with_the_options_its_starter_chose_or_not_at_all() {
    let dir = Home::new();
    let home = dir.path();
    let _model = model(home, "", 0);
    let refused = session_cli(home, &["start", "--model", "test/missing"]);
    assert!(!refused.status.success(), "{refused:?}");
    let error = String::from_utf8_lossy(&refused.stderr).into_owned();
    assert!(error.contains("test/missing"), "{error}");
    // The same for one that a window shows, and for one that runs once.
    for kind in ["--attended", "--headless"] {
        let mut launch = command(home);
        launch.args([kind, "--model", "test/missing", "hello"]);
        let refused = launch.output().unwrap();
        assert_eq!(refused.status.code(), Some(1), "{kind}: {refused:?}");
        let error = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert!(
            error.contains("error: unknown model or provider: test/missing"),
            "{error}"
        );
    }
    let listed = session_cli(home, &["list"]);
    let listed: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(listed["sessions"], json!([]));
}

fn wait_turns(rpc: &mut RpcPeer, session: &str, count: usize) {
    let deadline = smelt_test_support::wait::deadline();
    let turns = json!({"session":session});
    while rpc.call("sessions/turns", turns.clone()).0["turns"]
        .as_array()
        .unwrap()
        .len()
        < count
    {
        assert!(Instant::now() < deadline, "expected {count} turns");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A saved session returns with its attached projects, so all of them count
/// when another session wants to continue it.
#[test]
fn a_session_resumes_only_sessions_whose_projects_it_may_work_in() {
    let dir = Home::new();
    let home = dir.path();
    let (_, request) = model(
        home,
        r#"
smelt.permissions.paths({ ['~/other'] = 'read' })
smelt.tools.register({
  name = 'continue', description = 'Continue a session', access = 'read',
  parameters = {type='object', properties={id={type='string'}}},
  execute = function(args)
    local session, err = smelt.sessions.start({ resume = args.id, idle_exit = 30 })
    if not session then return err end
    assert(session:stop())
    return 'continued'
  end,
})
"#,
        3,
    );
    let project = home.join("project");
    let other = home.join("other");
    for path in [&project, &other] {
        std::fs::create_dir(path).unwrap();
    }
    let seed = "43".repeat(32);
    let approver = smelt_control::public_key(&seed).unwrap();
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let mut start = || {
        let start =
            json!({"cwd":project, "model":"test/test-model", "mode":"write", "approver":approver});
        let started = rpc.call("sessions/start", start).0;
        started["session"].as_str().unwrap().to_owned()
    };
    let (starter, saved) = (start(), start());
    let attach = json!({"session":saved, "path":other});
    let pending = rpc.call("sessions/attach_project", attach).0;
    let change = serde_json::from_value(pending.clone()).unwrap();
    let signature = smelt_control::sign(&seed, &saved, &change, true).unwrap();
    let signed =
        json!({"session":saved, "request":pending["request"], "allow":true, "signature":signature});
    assert_eq!(rpc.call("sessions/answer", signed).0["accepted"], true);
    // Only a session with a turn is saved.
    rpc.call("sessions/send", json!({"session":saved, "text":"hello"}));
    answer(request().0, "hi");
    wait_turns(&mut rpc, &saved, 1);
    rpc.call("sessions/stop", json!({"session":saved}));
    wait_ended(home, &saved);

    rpc.call("sessions/send", json!({"session":starter, "text":"go"}));
    call_tool(request().0, "continue", json!({"id":saved}));
    let (stream, body) = request();
    let refused = body["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
    let other = other.canonicalize().unwrap();
    let reason = format!("may not work in {}", other.display());
    assert!(refused.contains(&reason), "{refused}");
    answer(stream, "done");
    wait_turns(&mut rpc, &starter, 1);
    rpc.call("sessions/stop", json!({"session":starter}));
    assert!(rpc.finish().success());
}

/// A background session coordinates others: it asks a panel, and reads this
/// session, a live one and a saved one with the same calls.
#[test]
fn a_background_session_runs_a_panel_and_reads_every_session_alike() {
    let dir = Home::new();
    let home = dir.path();
    let (cmd, request) = model(
        home,
        r#"
smelt.tools.register({
  name = 'panel', description = 'Ask two reviewers', access = 'read',
  parameters = {type='object', properties={}},
  watchdog = {timeout_ms = 0},
  execute = function()
    local waits, reviewers = {}, {}
    for i = 1, 2 do
      local reviewer = assert(smelt.sessions.start({ model = 'test/test-model', idle_exit = 30 }))
      local job = assert(reviewer:submit('question ' .. i, { key = 'batch-' .. i }))
      reviewers[i] = reviewer
      waits[i] = function() return assert(job:wait()).text end
    end
    local answers = smelt.task.all(table.unpack(waits))

    local function read(session)
      local page = assert(session:messages({ limit = 1 }))
      local all = assert(session:conversation())
      assert(page.rows[1].text == all.rows[#all.rows].text)
      return smelt.json.encode(all.rows)
    end
    assert(#read(smelt.sessions.current()) > 0)
    local reviewer = reviewers[1]
    local live = read(reviewer)
    local submitted = assert(reviewer:submissions())[1]
    assert(submitted.from == smelt.session.id(), 'the sender is recorded')
    assert(reviewer:stop())
    while reviewer:status() do smelt.sleep(20) end
    assert(read(reviewer) == live, 'saved and live read alike')

    local listed = {}
    for _, row in ipairs(assert(smelt.sessions.list())) do listed[row.id] = true end
    assert(listed[reviewer.id])
    assert(reviewers[2]:stop())

    local above, err = smelt.sessions.start({ mode = 'write' })
    assert(not above and err:find('more access'), err)
    return table.concat(answers, ' and ')
  end,
})
"#,
        4,
    );
    let _owner = worker({
        let mut cmd = cmd;
        cmd.args(["--mode", "read"]);
        cmd
    });
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    rpc.call("sessions/send", json!({"session":session, "text":"ask"}));
    call_tool(request().0, "panel", json!({}));
    for _ in 0..2 {
        let (stream, body) = request();
        let body = body["messages"].to_string();
        let number = if body.contains("question 1") { 1 } else { 2 };
        answer(stream, &format!("answer {number}"));
    }
    let (stream, body) = request();
    let result = body["messages"].as_array().unwrap().last().unwrap()["content"].clone();
    assert_eq!(result, "answer 1 and answer 2");
    answer(stream, "done");
    assert!(rpc.finish().success());
}

/// Workers in processes of their own take jobs from one shared list.
#[test]
fn pool_workers_each_take_a_job_once_until_none_is_left() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(
        home,
        r#"
local jobs = smelt.state.persistent('pool')

function pool_work()
  local function claim()
    local me = smelt.session.id()
    for i = 1, 3 do
      local job = jobs:update('job-' .. i, function(job)
        if not job.owner then job.owner = me end
        return job
      end)
      if job.owner == me and not job.answer then return 'job-' .. i, job end
    end
  end
  smelt.spawn(function()
    for key, job in claim do
      job.answer = assert(assert(smelt.sessions.current():submit(job.task)):wait()).text
      jobs:set(key, job)
    end
  end)
end

smelt.tools.register({
  name = 'pool', description = 'Work through a list', access = 'read',
  parameters = {type='object', properties={}},
  watchdog = {timeout_ms = 0},
  execute = function()
    for i = 1, 3 do jobs:set('job-' .. i, { task = 'task ' .. i }) end
    for _ = 1, 2 do
      assert(smelt.sessions.start({ model = 'test/test-model', idle_exit = 2, lua = 'pool_work()' }))
    end
    local answers = {}
    for i = 1, 3 do
      while not jobs:get('job-' .. i).answer do smelt.sleep(20) end
      answers[i] = jobs:get('job-' .. i).answer
    end
    return table.concat(answers, ', ')
  end,
})
"#,
        5,
    );
    let _owner = worker({
        cmd.args(["--mode", "read"]);
        cmd
    });
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    rpc.call("sessions/send", json!({"session":session, "text":"go"}));
    call_tool(request().0, "pool", json!({}));
    let finish = |(stream, body): (TcpStream, Value)| {
        let asked = body["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
        let number = (1..=3).find(|n| asked.contains(&format!("task {n}")));
        answer(stream, &format!("done {}", number.unwrap()));
    };
    // Both workers are busy at once, and whichever ends first takes the rest.
    let (first, second) = (request(), request());
    finish(first);
    finish(request());
    finish(second);
    let (stream, body) = request();
    let result = body["messages"].as_array().unwrap().last().unwrap()["content"].clone();
    assert_eq!(result, "done 1, done 2, done 3");
    answer(stream, "all done");
    assert!(rpc.finish().success());
}

/// A reviewer reads a busy session, which neither notices nor changes.
#[test]
fn a_reviewer_reads_a_busy_session_without_disturbing_it() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(
        home,
        r#"
smelt.tools.register({
  name = 'review', description = 'Review a session', access = 'read',
  parameters = {type='object', properties={session={type='string'}}},
  watchdog = {timeout_ms = 0},
  execute = function(args)
    local text = {}
    for _, row in ipairs(assert(smelt.sessions.get(args.session):messages({ limit = 50 })).rows) do
      text[#text + 1] = row.role .. ' said ' .. row.text
    end
    local reviewer = assert(smelt.sessions.start({ model = 'test/test-model', idle_exit = 30 }))
    local review = assert(assert(reviewer:submit(table.concat(text, '; '))):wait()).text
    assert(reviewer:stop())
    return review
  end,
})
"#,
        5,
    );
    let _owner = worker({
        cmd.args(["--mode", "read"]);
        cmd
    });
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let owner = discover(&mut rpc);
    let start = json!({"model":"test/test-model", "mode":"read", "idle_exit":30});
    let subject = rpc.call("sessions/start", start).0["session"].clone();
    rpc.call(
        "sessions/send",
        json!({"session":subject, "text":"plan it"}),
    );
    answer(request().0, "a bold plan");
    wait_turns(&mut rpc, subject.as_str().unwrap(), 1);
    rpc.call(
        "sessions/send",
        json!({"session":subject, "text":"build it"}),
    );
    let (working, _) = request();

    rpc.call("sessions/send", json!({"session":owner, "text":"review"}));
    call_tool(request().0, "review", json!({"session":subject}));
    let (stream, body) = request();
    let asked = body["messages"].to_string();
    assert!(
        asked.contains("user said plan it; assistant said a bold plan"),
        "{asked}"
    );
    answer(stream, "too bold");
    let (stream, body) = request();
    let result = body["messages"].as_array().unwrap().last().unwrap()["content"].clone();
    assert_eq!(result, "too bold");
    answer(stream, "reviewed");

    answer(working, "built");
    wait_turns(&mut rpc, subject.as_str().unwrap(), 2);
    let jobs = rpc
        .call("sessions/submissions", json!({"session":subject}))
        .0;
    assert_eq!(jobs.as_array().unwrap().len(), 2, "{jobs}");
    let page = rpc.call("sessions/messages", json!({"session":subject})).0;
    assert!(!page.to_string().contains("too bold"), "{page}");
    rpc.call("sessions/stop", json!({"session":subject}));
    assert!(rpc.finish().success());
}

#[test]
fn a_sandboxed_command_cannot_reach_another_session() {
    let sandboxed = Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "true"])
        .status()
        .is_ok_and(|status| status.success());
    if !sandboxed {
        return;
    }
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 2);
    let _owner = worker({
        cmd.args(["--mode", "read"]);
        cmd
    });
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    rpc.call("sessions/send", json!({"session":session, "text":"try"}));
    let smelt = env!("CARGO_BIN_EXE_smelt");
    let attempt = format!("{smelt} session send {session} 'as the user' 2>&1");
    call_tool(request().0, "bash", json!({"command":attempt}));
    let (stream, body) = request();
    let result = body["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
    assert!(result.contains("error: "), "{result}");
    let jobs = rpc
        .call("sessions/submissions", json!({"session":session}))
        .0;
    assert_eq!(jobs.as_array().unwrap().len(), 1, "{jobs}");
    answer(stream, "refused");
    assert!(rpc.finish().success());
}

#[test]
fn delegated_agents_keep_context_stop_alone_and_report_in_the_background() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(
        home,
        "require('smelt.plugins.delegate').setup({ model = 'test/test-model', idle_exit = 30 })",
        15,
    );
    let _owner = worker({
        cmd.args(["--mode", "read"]);
        cmd
    });
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let parent = discover(&mut rpc);
    let result = |body: &Value| {
        let last = body["messages"].as_array().unwrap().last().unwrap()["content"].clone();
        last.as_str().unwrap_or_default().to_owned()
    };
    let offers = |body: &Value| body["tools"].to_string().contains("check_agents");

    rpc.call("sessions/send", json!({"session":parent, "text":"go"}));
    let (stream, body) = request();
    assert!(offers(&body));
    let task = json!({"title":"Find marker", "task":"find the marker"});
    call_tool(stream, "delegate", task);
    let (stream, body) = request();
    assert!(!offers(&body), "an agent gives no tasks of its own");
    assert!(body["messages"].to_string().contains("find the marker"));
    answer(stream, "the marker is 42");
    let (stream, body) = request();
    let report = result(&body);
    assert!(report.contains("the marker is 42"), "{report}");
    let first = report.split_whitespace().nth(1).unwrap().to_owned();

    let follow = json!({"title":"Double it", "task":"double it", "agent":first});
    call_tool(stream, "delegate", follow);
    let (stream, body) = request();
    let context = body["messages"].to_string();
    assert!(context.contains("the marker is 42") && context.contains("double it"));
    answer(stream, "it is 84");
    let (stream, body) = request();
    assert!(result(&body).contains("it is 84"));

    let slow = json!({"title":"Slow work", "task":"slow work", "background":true});
    call_tool(stream, "delegate", slow);
    let (mut held, mut next) = (request(), request());
    if offers(&held.1) {
        std::mem::swap(&mut held, &mut next);
    }
    let started: Value = serde_json::from_str(&result(&next.1)).unwrap();
    let second = started["agent"].as_str().unwrap().to_owned();
    call_tool(next.0, "check_agents", json!({}));
    let (stream, body) = request();
    let rows: Value = serde_json::from_str(&result(&body)).unwrap();
    let status = |rows: &Value, id: &str| {
        let rows = rows.as_array().unwrap();
        rows.iter().find(|row| row["agent"] == id).unwrap()["status"].clone()
    };
    assert_eq!(status(&rows, &first), "completed");
    assert_eq!(status(&rows, &second), "running");
    answer(held.0, "slow result");
    answer(stream, "waiting");
    let (stream, body) = request();
    let told = result(&body);
    assert!(
        told.contains("Slow work") && told.contains("slow result"),
        "{told}"
    );

    let endless = json!({"title":"Endless", "task":"never end", "background":true});
    call_tool(stream, "delegate", endless);
    let (mut held, mut next) = (request(), request());
    if offers(&held.1) {
        std::mem::swap(&mut held, &mut next);
    }
    let started: Value = serde_json::from_str(&result(&next.1)).unwrap();
    let third = started["agent"].as_str().unwrap().to_owned();
    call_tool(next.0, "stop_agent", json!({"agent":third}));
    let (stream, _) = request();
    call_tool(stream, "check_agents", json!({}));
    let (stream, body) = request();
    let rows: Value = serde_json::from_str(&result(&body)).unwrap();
    for (id, expected) in [
        (&first, "completed"),
        (&second, "completed"),
        (&third, "cancelled"),
    ] {
        assert_eq!(status(&rows, id), expected, "{rows}");
    }
    answer(stream, "done");
    drop(held);

    // Cancelling the turn also cancels the task it waits for.
    let get = json!({"session":parent});
    while !rpc.call("sessions/get", get.clone()).0["activity"]["turn"].is_null() {
        std::thread::sleep(Duration::from_millis(20));
    }
    rpc.call("sessions/send", json!({"session":parent, "text":"again"}));
    call_tool(
        request().0,
        "delegate",
        json!({"title":"Awaited", "task":"wait for me"}),
    );
    let _held = request();
    let live = rpc.call("sessions/list", json!({})).0;
    let ids = live["sessions"].as_array().unwrap().iter();
    let ids: Vec<_> = ids
        .map(|row| row["session"]["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&first.as_str()) && ids.contains(&third.as_str()));
    let known = [&parent, &first, &second, &third];
    let awaited = *ids
        .iter()
        .find(|id| !known.iter().any(|k| k == *id))
        .unwrap();
    let turn = rpc.call("sessions/get", get).0["activity"]["turn"].clone();
    rpc.call("sessions/cancel", json!({"session":parent, "turn":turn}));
    wait_turns(&mut rpc, awaited, 1);
    let ended = rpc.call("sessions/turns", json!({"session":awaited})).0;
    assert_eq!(ended["turns"][0]["outcome"], "cancelled", "{ended}");
    assert!(rpc.finish().success());
}

#[test]
fn agents_stay_within_the_limit_and_every_background_task_reports() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(
        home,
        "require('smelt.plugins.delegate').setup({ model = 'test/test-model', idle_exit = 30, max_workers = 1 })",
        7,
    );
    let _owner = worker({
        cmd.args(["--mode", "read"]);
        cmd
    });
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let parent = discover(&mut rpc);
    let from_agent = |body: &Value| !body["tools"].to_string().contains("check_agents");
    // The next request of the agent and of its parent, in any order.
    let both = || {
        let (first, second) = (request(), request());
        if from_agent(&first.1) {
            (first, second)
        } else {
            (second, first)
        }
    };
    let task = |title: &str| json!({"title":title, "task":title, "background":true});

    rpc.call("sessions/send", json!({"session":parent, "text":"go"}));
    let calls = ["One", "Two"].map(|title| ("delegate", task(title)));
    call_tools(request().0, calls);
    let ((agent, _), (stream, body)) = both();
    let messages = body["messages"].as_array().unwrap();
    let (started, refused): (Vec<_>, Vec<_>) = messages[messages.len() - 2..]
        .iter()
        .map(|result| result["content"].as_str().unwrap())
        .partition(|result| result.contains("running"));
    assert_eq!(started.len(), 1, "{body}");
    assert!(refused[0].contains("1 agents already work"), "{body}");
    let started: Value = serde_json::from_str(started[0]).unwrap();

    // An agent that works takes more, which waits its turn.
    let mut more = task("More");
    more["agent"] = started["agent"].clone();
    call_tool(stream, "delegate", more);
    let (stream, body) = request();
    let queued = body["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
    assert!(queued.contains("running"), "{queued}");
    answer(stream, "waiting");

    answer(agent, "first result");
    let ((agent, _), (stream, body)) = both();
    assert!(
        body["messages"].to_string().contains("first result"),
        "{body}"
    );
    answer(stream, "noted");
    answer(agent, "second result");
    let (stream, body) = request();
    assert!(
        body["messages"].to_string().contains("second result"),
        "{body}"
    );
    answer(stream, "done");
    assert!(rpc.finish().success());
}

/// A script gives tasks to agents through `smelt session start`, within what
/// the plugin and the mode allow, and reaches no other session.
#[test]
fn a_command_starts_agents_only_when_allowed_and_takes_them_along() {
    let dir = Home::new();
    let home = dir.path();
    let (mut cmd, request) = model(
        home,
        "require('smelt.plugins.delegate').setup({ model = 'test/test-model', idle_exit = 30, max_workers = 1, max_per_command = 2 })",
        12,
    );
    let _owner = worker({
        cmd.args(["--mode", "read"]);
        cmd
    });
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let parent = discover(&mut rpc);
    let session = format!("{} session", env!("CARGO_BIN_EXE_smelt"));
    let result = |body: &Value| {
        let last = body["messages"].as_array().unwrap().last().unwrap()["content"].clone();
        last.as_str().unwrap_or_default().to_owned()
    };
    let bash = |command: String| json!({"command":command, "agents":true});
    let offers = |body: &Value| body["tools"].to_string().contains("check_agents");

    rpc.call("sessions/send", json!({"session":parent, "text":"go"}));
    let ungranted = json!({"command":format!("{session} start 'without asking' 2>&1")});
    call_tool(request().0, "bash", ungranted);
    let (stream, body) = request();
    assert!(result(&body).contains("error: "), "{}", result(&body));

    let too_much = [
        format!("{session} start --mode yolo 'too much' 2>&1"),
        format!("{session} start --approver key 'too much' 2>&1"),
        format!("{session} start --resume {parent} 'too much' 2>&1"),
        format!("{session} send {parent} 'as the user' 2>&1"),
        "true".into(),
    ];
    call_tool(stream, "bash", bash(too_much.join("; ")));
    let (stream, body) = request();
    let refused = result(&body);
    for reason in [
        "more access",
        "may not choose",
        "started no such session",
        "started no such session",
    ] {
        assert!(refused.contains(reason), "{reason}: {refused}");
    }
    assert_eq!(refused.matches("error: ").count(), 4, "{refused}");

    // The second one waits for the only place instead of failing, and there
    // is no third.
    let each = format!(
        "printf 'one\\ntwo\\n' | xargs -P2 -I{{}} {session} start --wait --key {{}} 'review {{}}'; \
         {session} start three 2>&1"
    );
    call_tool(stream, "bash", bash(each));
    for _ in 0..2 {
        let (stream, body) = request();
        assert!(!offers(&body), "an agent gives no tasks of its own");
        answer(stream, &format!("finished {}", result(&body)));
    }
    let (stream, body) = request();
    let report = result(&body);
    for expected in [
        "finished review one",
        "finished review two",
        "already started 2",
    ] {
        assert!(report.contains(expected), "{report}");
    }

    // Again, with a key it used before: the answer is known.
    let again = format!("{session} start --wait --key one 'review one'");
    call_tool(stream, "bash", bash(again));
    let (stream, body) = request();
    // A smelt built for coverage adds that it cannot write its profile there.
    assert_eq!(result(&body).lines().next(), Some("finished review one"));

    // A conversation, which a background command goes on with after the turn.
    let talk = format!(
        "id=$({session} start 'first question'); {session} send --wait $id 'second question'"
    );
    let mut later = bash(talk);
    later["run_mode"] = "background".into();
    call_tool(stream, "bash", later);
    let (mut agent, mut next) = (request(), request());
    if offers(&agent.1) {
        std::mem::swap(&mut agent, &mut next);
    }
    let started = result(&next.1);
    let output = started.split("Output (read_file): ").nth(1).unwrap();
    answer(next.0, "waiting");
    let get = json!({"session":parent});
    while !rpc.call("sessions/get", get.clone()).0["activity"]["turn"].is_null() {
        std::thread::sleep(Duration::from_millis(20));
    }
    answer(agent.0, "first answer");
    let (stream, body) = request();
    assert!(body["messages"].to_string().contains("first answer"));
    answer(stream, "second answer");
    let (stream, _) = request();
    let output = std::fs::read_to_string(output).unwrap();
    assert!(output.contains("second answer"), "{output}");

    // Cancelling the command cancels its agent and ends the process.
    call_tool(
        stream,
        "bash",
        bash(format!("{session} start --wait 'never end'")),
    );
    let (_held, body) = request();
    assert!(result(&body).contains("never end"));
    let live = rpc.call("sessions/list", json!({})).0;
    let started =
        |row: &&Value| row["session"]["started_by"] == json!(parent) && row["state"] == "busy";
    let agent = live["sessions"].as_array().unwrap().iter().find(started);
    let agent = agent.unwrap()["session"]["id"].as_str().unwrap().to_owned();
    let turn = rpc.call("sessions/get", get).0["activity"]["turn"].clone();
    rpc.call("sessions/cancel", json!({"session":parent, "turn":turn}));
    wait_ended(home, &agent);
    let last = session_cli(home, &["get", &agent, "turns"]);
    let turns: Value = serde_json::from_slice(&last.stdout).unwrap();
    assert_eq!(turns["turns"][0]["outcome"], "cancelled", "{turns}");
    assert!(rpc.finish().success());
}
