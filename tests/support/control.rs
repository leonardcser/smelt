use super::*;
use serde_json::{json, Value};

fn next(peer: &RpcPeer) -> Value {
    peer.messages
        .recv_timeout(Duration::from_secs(15))
        .expect("expected control response")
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
            .recv_timeout(Duration::from_secs(10))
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
    let body = stream_event(json!({"choices":[{"delta":{"tool_calls":[{
        "index":0, "id":name, "type":"function",
        "function":{"name":name, "arguments":args.to_string()}
    }]}}]}))
        + &stream_finish_reason("tool_calls");
    respond(stream, "text/event-stream", &body);
}

fn worker(mut cmd: Command) -> ChildProcessGroup {
    spawn_owner(cmd.args(["--headless", "--control"]))
}

fn spawn_owner(cmd: &mut Command) -> ChildProcessGroup {
    let child = cmd.process_group(0).spawn().unwrap();
    ChildProcessGroup {
        id: child.id() as i32,
        child,
    }
}

#[test]
fn discover_child_by_pid_and_reconcile_missed_turns() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 2);
    let other = worker(command(home));
    let owner = spawn_owner(cmd.args(["--headless", "--control", "--", "--help"]));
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
fn commands_respect_target_frontend_and_change_the_next_request() {
    for terminal in [false, true] {
        let dir = tempfile::tempdir().unwrap();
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
  assert(smelt.signal.get('model') == 'test/second-model')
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
        assert_eq!(has("terminal-probe"), terminal);
        let mut run = |name: &str, args: &[&str]| {
            rpc.send(json!({"jsonrpc":"2.0","id":300,"method":"sessions/run","params":{"session":session,"command":name,"args":args}}));
            next(&rpc)
        };
        assert_eq!(
            run("terminal-probe", &[])["result"]["accepted"] == true,
            terminal
        );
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
    let home = tempfile::tempdir().unwrap();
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
    let dir = tempfile::tempdir().unwrap();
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
    let dir = tempfile::tempdir().unwrap();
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
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let (mut cmd, request) = model(
            home,
            r#"
smelt.cmd.register('workflow', function()
  local result, err = smelt.session.submit('/clear @init.lua')
  assert(result, err)
  assert(result.turn and result.text == 'mine')
  local answer, why = smelt.session.ask('private question')
  assert(answer, why)
  assert(answer == 'private answer')
  assert(not pcall(smelt.permissions.allow, {tool='bash'}, 'full'))
  local later = assert(smelt.session.submit('follow up'))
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
    let dir = tempfile::tempdir().unwrap();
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
  smelt.spawn(function() smelt.session.submit('follow up') end)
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
fn control_queues_the_waited_prompt_and_asks_outside_history() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (cmd, request) = model(home, "", 3);
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let subscription = subscribe(&mut rpc, json!({}));
    assert_eq!(next(&rpc)["params"]["sessions"], json!([]));
    let mut owner = worker(cmd);
    let session = &listed(&next(&rpc)).expect("one session");
    rpc.call("sessions/unsubscribe", subscription);
    let send = |text, wait| json!({"session":session,"text":text,"wait":wait});
    let (ack, _) = rpc.call("sessions/send", send("first", false));
    assert_eq!(ack["accepted"], true);
    let (first, _) = request();
    rpc.send(json!({"jsonrpc":"2.0", "id":101,"method":"sessions/send","params":send("!second @init.lua", true)}));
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
    let deadline = Instant::now() + Duration::from_secs(10);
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
    let deadline = Instant::now() + Duration::from_secs(10);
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
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (mut cmd, request) = model(home, "", 1);
    cmd.env("TERM", "xterm-256color").env("NO_COLOR", "1");
    let (mut master, _process) = spawn_in_pty(cmd);
    let mut terminal = pty_terminal();
    wait_screen(&mut master, &mut terminal, "test-model");
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let subscription = subscribe(&mut rpc, json!({}));
    assert_eq!(next(&rpc)["params"]["sessions"], json!([]));
    master.write_all(b"/control on\r").unwrap();
    let status = next(&rpc)["params"]["sessions"][0].clone();
    let session = status["session"]["id"].as_str().unwrap();
    assert_eq!(status["control"]["headless"], false);
    rpc.call("sessions/unsubscribe", subscription);
    master.write_all(b"unfinished draft").unwrap();
    wait_screen(&mut master, &mut terminal, "unfinished draft");
    rpc.send(
        json!({"jsonrpc":"2.0","id":400,"method":"sessions/stop","params":{"session":session}}),
    );
    assert!(next(&rpc)["error"].is_object());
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
    let deadline = Instant::now() + Duration::from_secs(10);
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
    master.write_all(b"\x15/control off\r").unwrap();
    assert_eq!(next(&rpc)["params"]["sessions"], json!([]));
    master.write_all(b"/control on\r").unwrap();
    assert_eq!(listed(&next(&rpc)).as_deref(), Some(session));
    master.write_all(b"/new\r").unwrap();
    while listed(&next(&rpc)).as_deref() == Some(session) {}
    rpc.send(
        json!({"jsonrpc":"2.0","id":500,"method":"sessions/last","params":{"session":session}}),
    );
    assert!(next(&rpc)["error"].is_object());
    assert!(rpc.finish().success());
}

#[test]
fn peers_message_each_other_while_the_terminal_refuses_control() {
    let dir = tempfile::tempdir().unwrap();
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

    let status: Value = serde_json::from_slice(
        &std::fs::read(home.join(format!("smelt/status/{}.json", process.id))).unwrap(),
    )
    .unwrap();
    let terminal = status["session"]["id"].as_str().unwrap();
    assert!(terminal.starts_with(sender));
    rpc.send(
        json!({"jsonrpc":"2.0","id":600,"method":"sessions/last","params":{"session":terminal}}),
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

fn wait_queued(rpc: &mut RpcPeer, session: &str, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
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
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (cmd, _request) = model(
        home,
        "smelt.mode.register({name='audit', access='read', above='deny'})",
        1,
    );
    let _owner = worker(cmd);
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    for resource in std::iter::once("get").chain(smelt_control::RESOURCES.iter().copied()) {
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
    let dir = tempfile::tempdir().unwrap();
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
        response["error"]["message"], "session has active or pending work",
        "{response}"
    );
    assert!(rpc.finish().success());
}

#[test]
fn repeated_remote_stop_cannot_override_a_local_quit_check() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (mut cmd, _request) = model(
        home,
        "smelt.quit_check('unsaved', function() return 'a draft' end)",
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
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("unsaved input"),
            "{error}"
        );
    }
    assert!(rpc.finish().success());
}

#[test]
fn observers_follow_one_live_owner_and_restart_resumes_without_replaying_input() {
    for terminal in [false, true] {
        let dir = tempfile::tempdir().unwrap();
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
        let deadline = Instant::now() + Duration::from_secs(15);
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
            rpc.send(json!({"jsonrpc":"2.0","id":900,"method":"sessions/get","params":params}));
            let answer = next(&rpc);
            if answer["result"].is_object() {
                break answer["result"].clone();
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
        assert_eq!(restored["control"]["headless"], !terminal);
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
    let dir = tempfile::tempdir().unwrap();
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
    use smelt_control::{Client, SubmissionState};
    let dir = tempfile::tempdir().unwrap();
    let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
    environment.set_var("XDG_RUNTIME_DIR", dir.path());
    let (cmd, request) = model(dir.path(), "", 1);
    let _owner = worker(cmd);
    let mut inventory = smelt_control::watch();
    let client = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(status) = inventory.changed().await.unwrap().sessions.first() {
                return Client::connect(&status.report.session.id).unwrap();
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
    let reopened = Client::connect(running.session()).unwrap().receipt(id);
    drop(running);
    answer(pending, "done");
    assert_eq!(reopened.wait().await.unwrap().text.as_deref(), Some("done"));
    assert_eq!(
        retry.wait().await.unwrap().turn,
        reopened.wait().await.unwrap().turn
    );
    assert!(retry.cancel().await.is_err());
}

#[test]
fn keyed_send_recovers_after_disconnect_without_queueing_twice() {
    let dir = tempfile::tempdir().unwrap();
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
    assert!(rpc.finish().success());
}

#[test]
fn submission_survives_the_client_and_cannot_cancel_another_turn() {
    for terminal in [false, true] {
        let dir = tempfile::tempdir().unwrap();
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
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (cmd, request) = model(home, "", 3);
    let _worker = worker(cmd);
    let mut rpc = RpcPeer::start(home, command(home).args(["control", "--stdio"]));
    let session = discover(&mut rpc);
    rpc.send(json!({"jsonrpc":"2.0","id":200,"method":"sessions/ask","params":{"session":session,"text":"private question"}}));
    let (side, body) = request();
    let prefix = body["messages"].as_array().unwrap();
    rpc.send(json!({"jsonrpc":"2.0","id":201,"method":"sessions/send","params":{"session":session,"text":"later turn", "wait":true}}));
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
    let dir = tempfile::tempdir().unwrap();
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
    rpc.send(json!({"jsonrpc":"2.0", "id":301,"method":"sessions/send","params":{"session":session,"text":"third", "wait":true}}));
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
    let dir = tempfile::tempdir().unwrap();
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
    let dir = tempfile::tempdir().unwrap();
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
    rpc.send(json!({"jsonrpc":"2.0","id":201,"method":"sessions/send","params":{"session":session,"text":"main task", "wait":true}}));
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
        json!({"turn":turn, "kind":"cancelled"}),
        "{replies:?}"
    );
    assert_eq!(replies[1]["result"]["accepted"], true);
    rpc.send(json!({"jsonrpc":"2.0","id":205,"method":"sessions/send","params":{"session":session,"text":"fresh task", "wait":true}}));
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
    let dir = tempfile::tempdir().unwrap();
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
    rpc.send(json!({"jsonrpc":"2.0","id":100,"method":"sessions/send","params":{"session":session,"text":"Record it", "wait":true}}));
    let (stream, _) = request();
    call_tool(stream, "write_probe", json!({}));
    let deadline = Instant::now() + Duration::from_secs(10);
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
        master.write_all(b"back to editing").unwrap();
        wait_screen(master, &mut screen, "back to editing");
        master.write_all(b"\x15/control off\r").unwrap();
        wait_screen(master, &mut screen, "Local session control: off");
    }
    assert!(rpc.finish().success());
}
