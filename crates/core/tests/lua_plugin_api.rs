//! Integration tests for the Lua plugin API surface.
//!
//! Boots a [`LuaRuntime`] with the host-tier API registered and the
//! bundled bootstrap chunks evaluated, then exercises the public
//! primitives (`smelt.task.timeout/race/all`, `smelt.reg.compose`,
//! `smelt.fs.watch`, `smelt.fs.read`, `smelt.process.run`,
//! cancellation behavior, …) end-to-end.
//!
//! Tests that need tokio (anything that goes through `tokio::spawn` -
//! `process.run`) use `#[tokio::test]`; everything else uses the
//! plain `#[test]` form.

use smelt_core::lua::{
    Audience, LuaRuntime, TaskDriveOutput, ToolCallIds, ToolEnv, ToolExecResult,
};
use smelt_llm::{
    CacheConfig, CancellationToken, ChatOptions, ChatProvider, ChatRequest, FunctionSchema,
    ProviderClient, ProviderKind, ToolDefinition,
};
use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const LSP_PLUGIN_LUA: &str = include_str!("../../../runtime/lua/smelt/plugins/lsp.lua");

/// Build a runtime with the trusted Host bootstrap evaluated. Tests that don't
/// need host I/O can drive coroutines through this directly. A drive runs every
/// ready task, however busy the machine is.
fn fresh() -> LuaRuntime {
    let rt = LuaRuntime::new();
    rt.shared().set_pump_time(None);
    rt
}

fn load_lsp_plugin(rt: &LuaRuntime) {
    let smelt: mlua::Table = rt.lua.globals().get("smelt").expect("smelt table");
    let public_lsp: mlua::Table = smelt.get("lsp").expect("public lsp table");
    let environment = smelt_core::lua::module::bundled_chunk_environment(&rt.lua)
        .expect("bundled chunk environment");
    // A stub answers the wait `id` with `{ value }`, as host work does.
    if let Ok(stub) = public_lsp.get::<mlua::Function>("__call") {
        rt.lua
            .load(
                r#"
                local stub = ...
                __smelt_internal.lsp.__call = function(operation, args)
                    local id = __smelt_internal.task.alloc()
                    stub(id, operation, args)
                    return id
                end
                "#,
            )
            .set_environment(environment.clone())
            .call::<()>(stub)
            .expect("install test lsp backend");
    }
    rt.lua
        .load(LSP_PLUGIN_LUA)
        .set_name("smelt/plugins/lsp.lua")
        .set_environment(environment)
        .exec()
        .expect("load lsp plugin");
}

fn execute_tool(
    rt: &LuaRuntime,
    tool_name: &str,
    args: &HashMap<String, serde_json::Value>,
    request_id: u64,
    call_id: &str,
    env: ToolEnv<'_>,
    now: Instant,
) -> ToolExecResult {
    LuaRuntime::execute_tool(
        rt,
        tool_name,
        args,
        ToolCallIds {
            invocation_id: protocol::InvocationId::new(request_id),
            request_id,
            call_id,
        },
        env,
        now,
    )
}

/// Pump task events + drive the runtime in a tight loop until `done`
/// returns true or the deadline expires. Sync version (no tokio yield);
/// safe for tests that don't depend on tokio-spawned work.
fn pump_until_sync(rt: &LuaRuntime, ms: u64, done: impl Fn(&LuaRuntime) -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < deadline {
        rt.pump_task_events();
        let _ = rt.drive_tasks(Instant::now());
        if done(rt) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    false
}

/// Same shape as `pump_until_sync` but yields to tokio between ticks so
/// `tokio::spawn` tasks (e.g. `process.run`) can run.
async fn pump_until_async(rt: &LuaRuntime, ms: u64, done: impl Fn(&LuaRuntime) -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < deadline {
        rt.pump_task_events();
        let _ = rt.drive_tasks(Instant::now());
        if done(rt) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    false
}

/// Read a Lua global by name. Panics if the global is absent or the
/// wrong type - keeps test bodies free of unwrap chains.
fn get_global<T: mlua::FromLua>(rt: &LuaRuntime, name: &str) -> T {
    rt.lua
        .globals()
        .get::<T>(name)
        .unwrap_or_else(|e| panic!("global `{name}`: {e}"))
}

async fn spawn_openai_compatible_capture() -> (String, tokio::task::JoinHandle<serde_json::Value>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut chunk = [0_u8; 4096];
        let header_end = loop {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "request ended before headers");
            request.extend_from_slice(&chunk[..read]);
            if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let headers = String::from_utf8_lossy(&request[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .expect("request content-length");
        while request.len() < header_end + content_length {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "request ended before body");
            request.extend_from_slice(&chunk[..read]);
        }
        let body =
            serde_json::from_slice(&request[header_end..header_end + content_length]).unwrap();

        let response = r#"{"choices":[{"message":{"content":"ok"}}],"usage":{}}"#;
        let headers = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            response.len()
        );
        stream.write_all(headers.as_bytes()).await.unwrap();
        stream.write_all(response.as_bytes()).await.unwrap();
        body
    });
    (format!("http://{addr}/v1"), server)
}

// -- time ---------------------------------------------------------------

#[test]
fn time_api_parses_and_formats_iso8601_timestamps() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            assert(smelt.clock == nil)
            assert(math.type(smelt.time.now_ms()) == "integer")
            local stamp = assert(smelt.time.parse_iso8601("2026-07-31T20:08:39.887867Z"))
            assert(stamp == 1785528519887)
            assert(smelt.time.format("%Y-%m-%d %H:%M:%S", { at = stamp, utc = true }) == "2026-07-31 20:08:39")
            local date = smelt.time.date({ at = stamp, utc = true })
            assert(date.year == 2026 and date.month == 7 and date.day == 31 and date.hour == 20, "date")
            assert(date.wday == 6 and date.yday == 212, "weekday and day of year")
            assert(smelt.time.from_date({ year = 2026, month = 7, day = 31, hour = 20, min = 8, sec = 39 }, { utc = true }) == 1785528519000)
            assert(smelt.time.parse_iso8601("not a timestamp") == nil)
            local ok, err = pcall(smelt.time.format, "%Q", { at = stamp })
            assert(not ok and tostring(err):find("invalid format", 1, true), tostring(err))
            "#,
        )
        .exec()
        .expect("time api");
}

// -- json ---------------------------------------------------------------

#[test]
fn json_api_round_trips_tables_and_reports_decode_errors() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            local encoded = smelt.json.encode({
                kind = "smelt.plan",
                title = "quote \" ok",
                items = { "a", "b" },
            }, { pretty = true })
            assert(encoded:match('"kind"'))
            assert(encoded:match('"items"'))
            local decoded, err = smelt.json.decode(encoded)
            assert(err == nil, err)
            assert(decoded.kind == "smelt.plan")
            assert(decoded.title == 'quote " ok')
            assert(decoded.items[2] == "b")
            assert(smelt.json.encode({}) == "{}")
            assert(smelt.json.encode(smelt.json.array()) == "[]")
            local empty = assert(smelt.json.decode("[]"))
            assert(smelt.json.encode(empty) == "[]")
            local cleared = assert(smelt.json.decode("[1]"))
            cleared[1] = nil
            assert(smelt.json.encode(cleared) == "[]")
            local bad, bad_err = smelt.json.decode("{")
            assert(bad == nil)
            assert(type(bad_err) == "string" and #bad_err > 0)
            "#,
        )
        .exec()
        .expect("json api round trip");
}

#[test]
fn json_encode_rejects_values_it_cannot_represent() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            local function fails(value, pattern)
                local ok, err = pcall(smelt.json.encode, value)
                assert(not ok, "expected an error")
                assert(tostring(err):find(pattern, 1, true), tostring(err))
            end

            local cyclic = {}
            cyclic.self = cyclic
            fails(cyclic, "table cycle")

            local deep = {}
            local node = deep
            for _ = 1, 100000 do
                local child = {}
                node[1] = child
                node = child
            end
            fails(deep, "depth limit")

            fails({ value = 0 / 0 }, "non-finite")
            fails({ value = math.huge }, "non-finite")
            fails({ callback = function() end }, "unsupported Lua function")
            fails({ text = "\255" }, "UTF-8")
            "#,
        )
        .exec()
        .expect("json encode failures");
}

// -- tools.register -------------------------------------------------------

#[test]
fn permission_policy_resolves_tool_access_per_mode() {
    let rt = fresh();
    let workspace = tempfile::tempdir().unwrap();
    let workspace_path = workspace.path().to_str().unwrap().replace('\\', "/");
    rt.lua
        .load(format!(
            r#"
            smelt.permissions.paths({{ ["{workspace_path}"] = "allow" }})
            smelt.mode.register({{ name = "review", access = "read", above = "deny" }})
            smelt.tools.register({{
                name = "reader",
                access = "read",
                execute = function() return "ok" end,
            }})
            smelt.tools.register({{
                name = "writer",
                access = "write",
                paths = function(args) return {{ args.path }} end,
                execute = function() return "ok" end,
            }})
            smelt.tools.register({{
                name = "pathless",
                execute = function() return "ok" end,
            }})
            smelt.tools.register({{
                name = "chooser",
                access = function(args, mode) return args.access or mode.access end,
                paths = function() return {{}} end,
                execute = function() return "ok" end,
            }})
            "#
        ))
        .exec()
        .expect("register tools");

    let check = |tool: &str, args: serde_json::Value, mode: &str| {
        let args: HashMap<String, serde_json::Value> = serde_json::from_value(args).unwrap();
        let mode = protocol::AgentMode::parse(mode).unwrap();
        let check = rt
            .check_permission(tool, &args, mode, Default::default())
            .unwrap();
        (check.decision, check.access.as_str())
    };
    let inside = serde_json::json!({ "path": format!("{workspace_path}/new/file.txt") });
    let outside = serde_json::json!({ "path": "/outside-the-workspace/file.txt" });
    use protocol::Decision::{Allow, Ask, Deny};

    assert_eq!(
        check("reader", serde_json::json!({}), "read"),
        (Allow, "read")
    );
    assert_eq!(check("writer", inside.clone(), "read"), (Ask, "write"));
    assert_eq!(check("writer", inside.clone(), "write"), (Allow, "write"));
    assert_eq!(check("writer", inside, "review"), (Deny, "write"));
    assert_eq!(check("writer", outside.clone(), "write"), (Ask, "full"));
    assert_eq!(check("writer", outside, "yolo"), (Allow, "full"));
    assert_eq!(
        check("pathless", serde_json::json!({}), "write"),
        (Ask, "full")
    );
    assert_eq!(
        check("chooser", serde_json::json!({}), "write"),
        (Allow, "write")
    );
    assert_eq!(
        check("chooser", serde_json::json!({ "access": "full" }), "write"),
        (Ask, "full")
    );
}

#[test]
fn path_rules_apply_in_every_mode_and_per_mode_layers_override_them() {
    let rt = fresh();
    // Outside the temp directories, which are always "allow".
    let Some(home) = smelt_test_support::tempdir_outside(&smelt_core::permissions::temp_dirs())
    else {
        eprintln!("skipped: no directory outside the temp directories");
        return;
    };
    let home_path = home.path().to_str().unwrap().replace('\\', "/");
    rt.lua
        .load(format!(
            r#"
            smelt.permissions.paths({{
                ["{home_path}/secrets"] = "ask",
                ["{home_path}/keys"] = "deny",
                ["{home_path}/other"] = "allow",
                ["{home_path}/other/config"] = "read",
            }})
            smelt.permissions.paths({{ ["{home_path}/secrets"] = "deny" }}, {{ modes = {{ "yolo" }} }})
            smelt.mode.register({{ name = "review", access = "read", above = "deny" }})
            smelt.tools.register({{
                name = "reader",
                access = "read",
                paths = function(args) return {{ args.path }} end,
                execute = function() return "ok" end,
            }})
            smelt.tools.register({{
                name = "writer",
                access = "write",
                paths = function(args) return {{ args.path }} end,
                execute = function() return "ok" end,
            }})
            "#
        ))
        .exec()
        .expect("set rules and register tools");

    let check = |tool: &str, path: &str, mode: &str| {
        let args = HashMap::from([(
            "path".to_string(),
            serde_json::json!(format!("{home_path}/{path}")),
        )]);
        let mode = protocol::AgentMode::parse(mode).unwrap();
        let check = rt
            .check_permission(tool, &args, mode, Default::default())
            .unwrap();
        (check.decision, check.access.as_str())
    };
    use protocol::Decision::{Allow, Ask, Deny};

    assert_eq!(check("reader", "notes", "read"), (Allow, "read"));
    assert_eq!(check("reader", "secrets/token", "read"), (Ask, "full"));
    assert_eq!(check("reader", "secrets/token", "review"), (Deny, "full"));
    assert_eq!(check("reader", "secrets/token", "yolo").0, Deny);
    assert_eq!(check("reader", "keys/id", "yolo").0, Deny);
    assert_eq!(check("reader", "other/config", "read"), (Allow, "read"));
    assert_eq!(check("writer", "other/config", "write"), (Ask, "full"));
    assert_eq!(check("writer", "other/a.rs", "write"), (Allow, "write"));
    assert_eq!(check("writer", "other/a.rs", "read"), (Ask, "write"));
    assert_eq!(check("writer", "notes", "write"), (Ask, "full"));
    assert_eq!(check("writer", "notes", "yolo"), (Allow, "full"));

    let rules: (Option<String>, Option<String>) = rt
        .lua
        .load(format!(
            r#"local path = "{home_path}/secrets/token"
            return smelt.permissions.rule(path, "read"), smelt.permissions.rule(path, smelt.mode.get("yolo"))"#
        ))
        .eval()
        .unwrap();
    assert_eq!(
        (rules.0.as_deref(), rules.1.as_deref()),
        (Some("ask"), Some("deny"))
    );
    let removed: bool = rt
        .lua
        .load(format!(
            r#"local rules = smelt.permissions.paths({{ ["{home_path}/other"] = false }})
            return rules["{home_path}/other"] == nil"#
        ))
        .eval()
        .unwrap();
    assert!(removed);
}

#[test]
fn wrapped_permission_check_overrides_the_default() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            smelt.tools.register({
                name = "reader",
                access = "read",
                execute = function() return "ok" end,
            })
            smelt.extend("permissions.check", "test.policy", function(next, call)
              if call.args.secret then return "deny" end
              return next(call)
            end)
            "#,
        )
        .exec()
        .expect("wrap check");
    let args: HashMap<String, serde_json::Value> =
        serde_json::from_value(serde_json::json!({ "secret": true })).unwrap();
    let check = rt
        .check_permission(
            "reader",
            &args,
            protocol::AgentMode::read(),
            Default::default(),
        )
        .unwrap();
    assert_eq!(check.decision, protocol::Decision::Deny);
}

#[test]
fn shell_parse_gives_a_policy_every_command_or_nil() {
    let rt = fresh();
    let (programs, unparsed): (Vec<String>, bool) = rt
        .lua
        .load(
            r#"
            local programs = {}
            for _, argv in ipairs(smelt.shell.parse("git log | head -5; ls 'a b'")) do
              programs[#programs + 1] = argv[1] .. ":" .. argv[2]
            end
            return programs, smelt.shell.parse("git log $(rm x)") == nil
            "#,
        )
        .eval()
        .unwrap();
    assert_eq!(programs, ["git:log", "head:-5", "ls:a b"]);
    assert!(unparsed);
}

#[test]
fn a_ui_name_raises_a_clear_error_once_the_config_is_loaded() {
    let env =
        smelt_core::env::RuntimeEnv::snapshot().with_user_config(smelt_paths::UserConfig::Clean);
    let mut rt = LuaRuntime::new_for_runtime(&env, smelt_core::FrontendKind::Headless, None, None);
    rt.set_cli_lua(vec![r#"
        calls = {
            ["smelt.dialog.new"] = function() smelt.dialog.new({}) end,
            ["smelt.prompt.set_text"] = function() smelt.prompt.set_text("hi") end,
            ["smelt.ui.configure"] = function() smelt.ui.configure("diff", { width = 60 }) end,
            ["smelt.statusline.add"] = function() smelt.statusline:add("clock", function() end) end,
        }
        for _, call in pairs(calls) do call() end
        "#
    .into()]);
    let cwd = tempfile::tempdir().unwrap();
    let error = rt.load_generation(smelt_core::lua::GenerationLoad {
        cwd: Some(cwd.path()),
        state: None,
        source: smelt_core::lua::LoadSource::Config,
    });
    assert_eq!(error, None);

    rt.activate();
    let check = r#"
        for api, call in pairs(calls) do
            local ok, err = pcall(call)
            assert(not ok and tostring(err):find(api .. " requires an active terminal UI", 1, true),
                api .. ": " .. tostring(err))
        end
    "#;
    rt.lua.load(check).exec().unwrap();
}

#[test]
fn a_session_loads_every_plugin_and_a_config_that_sets_up_the_ui() {
    let env =
        smelt_core::env::RuntimeEnv::snapshot().with_user_config(smelt_paths::UserConfig::Clean);
    let mut rt = LuaRuntime::new_for_runtime(&env, smelt_core::FrontendKind::Session, None, None);
    let mut snippets: Vec<String> = smelt_core::lua::runtime::OPTIONAL_PLUGINS
        .iter()
        .map(|plugin| format!("require('{plugin}')"))
        .collect();
    snippets.push(
        r#"
        smelt.keymap.set("n", "<leader>x", function() end)
        smelt.statusline:add("clock", function() return {} end)
        smelt.prompt.bottom.gap = 2
        local win = smelt.win.new({ buf = smelt.buf.new() })
        win:key("n", "q", function() end):remove()
        late = function() win:close() end
        "#
        .into(),
    );
    rt.set_cli_lua(snippets);
    let cwd = tempfile::tempdir().unwrap();
    let error = rt.load_generation(smelt_core::lua::GenerationLoad {
        cwd: Some(cwd.path()),
        state: None,
        source: smelt_core::lua::LoadSource::Config,
    });
    assert_eq!(error, None);
    assert_eq!(rt.take_load_warnings(), Vec::<String>::new());

    rt.activate();
    let late: mlua::Function = rt.lua.globals().get("late").unwrap();
    let error = late.call::<()>(()).unwrap_err().to_string();
    assert!(
        error.contains("smelt.win.new.close requires an active terminal UI"),
        "{error}"
    );
}

#[test]
fn a_changed_copy_of_a_tool_layers_over_the_original() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            local original = smelt.tools.register({
                name = "adjustable_tool",
                description = "before",
                access = "read",
                headless = false,
                execute = function() return "ok" end,
            })
            local def = smelt.tools.get("adjustable_tool")
            def.description = "after"
            def.headless = nil
            adjusted = smelt.tools.register(def)
            assert(smelt.tools.get("missing") == nil)
            original:remove()
            "#,
        )
        .exec()
        .unwrap();
    let description = |rt: &LuaRuntime| {
        rt.tool_defs(Audience::HEADLESS)
            .into_iter()
            .find(|def| def.name == "adjustable_tool")
            .map(|def| def.description)
    };
    assert_eq!(description(&rt).as_deref(), Some("after"));

    rt.lua.load("adjusted:remove()").exec().unwrap();
    assert_eq!(description(&rt), None);
    assert!(!rt.has_tool("adjustable_tool"));
}

#[tokio::test(flavor = "current_thread")]
async fn lua_tool_schema_reaches_openai_compatible_request_with_array_required_fields() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            smelt.tools.register({
                name = "ollama_schema_probe",
                description = "schema probe",
                parameters = {
                    type = "object",
                    properties = {
                        progress = {
                            type = "object",
                            properties = { label = { type = "string" } },
                            required = smelt.json.array(),
                        },
                    },
                    required = smelt.json.array(),
                },
                execute = function() return "ok" end,
            })
            "#,
        )
        .exec()
        .expect("register schema probe");

    let tools: Vec<_> = rt
        .tool_defs(Audience::INTERACTIVE)
        .into_iter()
        .map(|tool| {
            ToolDefinition::new(FunctionSchema {
                name: tool.name,
                description: tool.description,
                parameters: tool.parameters,
            })
        })
        .collect();
    let (api_base, captured_request) = spawn_openai_compatible_capture().await;
    let messages = [protocol::Message::user(protocol::Content::text("test"))];
    let config = protocol::ModelConfig::default();
    let cancel = CancellationToken::new();
    let options = ChatOptions::new(&cancel);

    ProviderClient::new(smelt_llm::http_client())
        .chat(
            ChatRequest {
                provider: ChatProvider::api_key(ProviderKind::OpenAiCompatible, "test-key"),
                api_base: &api_base,
                model: "test-model",
                messages: &messages,
                tools: &tools,
                effort: protocol::ReasoningEffort::Off,
                config: &config,
                cache: CacheConfig::default(),
                response_format: None,
                fast_mode: false,
            },
            &options,
        )
        .await
        .expect("OpenAI-compatible request");

    let request = captured_request.await.unwrap();
    let tool = &request["tools"][0]["function"]["parameters"];
    assert_eq!(tool["required"], serde_json::json!([]));
    assert_eq!(
        tool["properties"]["progress"]["required"],
        serde_json::json!([])
    );
}

#[test]
fn agent_system_prompt_fragments_are_registered_and_removed() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            reg = smelt.agent.add_system_prompt("extra guidance")
            "#,
        )
        .exec()
        .expect("add system prompt fragment");
    assert_eq!(
        rt.system_prompt_fragments(),
        vec!["extra guidance".to_string()]
    );

    rt.lua
        .load("reg:remove()")
        .exec()
        .expect("remove system prompt fragment");
    assert!(rt.system_prompt_fragments().is_empty());
}

#[test]
fn tool_invocation_context_survives_a_yield() {
    let rt = fresh();
    let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let capture_observed = observed.clone();
    let capture = rt
        .lua
        .create_function(move |_, ()| {
            capture_observed
                .lock()
                .unwrap()
                .push(smelt_core::lua::current_tool_invocation());
            Ok(())
        })
        .unwrap();
    rt.lua.globals().set("capture_invocation", capture).unwrap();
    rt.lua
        .load(
            r#"
            smelt.tools.register({
                name = "yielding_invocation_probe",
                execution_mode = "sequential",
                execute = function()
                    capture_invocation()
                    smelt.sleep(0)
                    capture_invocation()
                    return "ok"
                end,
            })
            "#,
        )
        .exec()
        .expect("register yielding invocation probe");

    let result = execute_tool(
        &rt,
        "yielding_invocation_probe",
        &HashMap::new(),
        84,
        "call-yielding-invocation-probe",
        ToolEnv {
            mode: protocol::AgentMode::read(),
            session_id: "sess",
            artifact_dir: Path::new("/tmp"),
        },
        Instant::now(),
    );
    assert!(matches!(result, ToolExecResult::Pending));
    let outputs = rt.drive_tasks(Instant::now());
    assert!(outputs.iter().any(|output| matches!(
        output,
        TaskDriveOutput::ToolComplete { invocation, .. }
            if invocation.request_id == 84
                && invocation.execution_mode == protocol::ToolExecutionMode::Sequential
    )));

    let observed = observed.lock().unwrap();
    assert_eq!(observed.len(), 2);
    assert!(observed.iter().all(|invocation| {
        invocation.is_some_and(|invocation| {
            invocation.request_id == 84
                && invocation.execution_mode == protocol::ToolExecutionMode::Sequential
        })
    }));
    assert!(smelt_core::lua::current_tool_invocation().is_none());
}

#[test]
fn execute_tool_does_not_hold_task_mutex_while_stepping_handler() {
    // Only a deadlock takes this long, however busy the machine is.
    const STALLED: Duration = Duration::from_secs(30);
    #[derive(Debug)]
    enum Msg {
        ReturnedPending,
        ReturnedImmediate,
        Completed(String, bool),
    }

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let rt = fresh();
        rt.lua
            .load(
                r#"
                smelt.tools.register({
                    name = "task_all_tool",
                    execute = function()
                        local results = smelt.task.all(
                            function() return "a" end,
                            function() return "b" end
                        )
                        return results[1] .. "," .. results[2]
                    end,
                })
                "#,
            )
            .exec()
            .expect("register task_all_tool");

        let result = execute_tool(
            &rt,
            "task_all_tool",
            &HashMap::new(),
            42,
            "call-1",
            ToolEnv {
                mode: protocol::AgentMode::read(),
                session_id: "sess",
                artifact_dir: Path::new("/tmp"),
            },
            Instant::now(),
        );
        match result {
            ToolExecResult::Pending => tx.send(Msg::ReturnedPending).unwrap(),
            ToolExecResult::Immediate(protocol::ToolOutcome { .. }) => {
                tx.send(Msg::ReturnedImmediate).unwrap();
                return;
            }
        }

        let deadline = Instant::now() + STALLED;
        while Instant::now() < deadline {
            rt.pump_task_events();
            for out in rt.drive_tasks(Instant::now()) {
                if let TaskDriveOutput::ToolComplete {
                    invocation,
                    call_id,
                    outcome:
                        protocol::ToolOutcome {
                            content, is_error, ..
                        },
                    ..
                } = out
                {
                    assert_eq!(invocation.request_id, 42);
                    assert_eq!(call_id, "call-1");
                    tx.send(Msg::Completed(content, is_error)).unwrap();
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    });

    match rx.recv_timeout(STALLED) {
        Ok(Msg::ReturnedPending) => {}
        Ok(Msg::ReturnedImmediate) => panic!("unexpected immediate result from execute_tool"),
        Ok(Msg::Completed(content, is_error)) => {
            panic!("tool completed before execute_tool returned pending: is_error={is_error}, content={content}")
        }
        Err(_) => panic!("execute_tool did not return; likely held task mutex across Lua resume"),
    }

    match rx.recv_timeout(STALLED) {
        Ok(Msg::Completed(content, is_error)) => {
            assert!(!is_error, "tool completed with error: {content}");
            assert_eq!(content, "a,b");
        }
        Ok(Msg::ReturnedPending) => panic!("execute_tool returned pending twice"),
        Ok(Msg::ReturnedImmediate) => panic!("unexpected late immediate result"),
        Err(_) => panic!("task_all_tool did not complete after execute_tool returned"),
    }
}

#[test]
fn parallel_tool_execute_steps_the_new_task_not_an_older_ready_task() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            smelt.tools.register({
                name = "yield_once",
                execute = function(args)
                    smelt.sleep(0)
                    return args.value
                end,
            })
            "#,
        )
        .exec()
        .expect("register yield_once");

    let now = Instant::now();
    let mut first_args = HashMap::new();
    first_args.insert("value".into(), serde_json::json!("first"));
    let first = execute_tool(
        &rt,
        "yield_once",
        &first_args,
        1,
        "call-1",
        ToolEnv {
            mode: protocol::AgentMode::read(),
            session_id: "sess",
            artifact_dir: Path::new("/tmp"),
        },
        now,
    );
    assert!(matches!(first, ToolExecResult::Pending));

    let mut second_args = HashMap::new();
    second_args.insert("value".into(), serde_json::json!("second"));
    let second = execute_tool(
        &rt,
        "yield_once",
        &second_args,
        2,
        "call-2",
        ToolEnv {
            mode: protocol::AgentMode::read(),
            session_id: "sess",
            artifact_dir: Path::new("/tmp"),
        },
        now,
    );
    assert!(matches!(second, ToolExecResult::Pending));

    let outs = rt.drive_tasks(now);
    let completions: Vec<_> = outs
        .into_iter()
        .filter_map(|out| match out {
            TaskDriveOutput::ToolComplete {
                invocation,
                call_id,
                outcome:
                    protocol::ToolOutcome {
                        content, is_error, ..
                    },
                ..
            } => Some((invocation.request_id, call_id, content, is_error)),
            _ => None,
        })
        .collect();

    assert_eq!(
        completions,
        vec![
            (1, "call-1".to_string(), "first".to_string(), false),
            (2, "call-2".to_string(), "second".to_string(), false),
        ]
    );
}

#[test]
fn tool_execute_preserves_result_metadata() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            smelt.tools.register({
                name = "metadata_tool",
                execute = function()
                    return {
                        content = "{\"ok\":true}",
                        metadata = { syntax = "json" },
                    }
                end,
            })
            "#,
        )
        .exec()
        .expect("register metadata_tool");

    let result = execute_tool(
        &rt,
        "metadata_tool",
        &HashMap::new(),
        3,
        "call-metadata",
        ToolEnv {
            mode: protocol::AgentMode::read(),
            session_id: "sess",
            artifact_dir: Path::new("/tmp"),
        },
        Instant::now(),
    );

    match result {
        ToolExecResult::Immediate(protocol::ToolOutcome {
            content,
            is_error,
            metadata,
            ..
        }) => {
            assert_eq!(content, "{\"ok\":true}");
            assert!(!is_error);
            assert_eq!(metadata, Some(serde_json::json!({ "syntax": "json" })));
        }
        ToolExecResult::Pending => panic!("metadata_tool should complete immediately"),
    }
}

fn evaluate_call(
    rt: &LuaRuntime,
    request: &smelt_core::lua::ToolEvaluationRequest,
) -> protocol::ToolEvaluation {
    let now = Instant::now();
    let metadata = rt
        .evaluate_tool_metadata(request, now)
        .unwrap()
        .unwrap_or_else(|| {
            rt.pump_task_events();
            let TaskDriveOutput::ToolEvaluated { result, .. } = rt.drive_tasks(now).pop().unwrap()
            else {
                panic!("expected evaluation")
            };
            rt.finish_tool_evaluation(request, result)
        });
    rt.decide_tool(request, metadata)
}

fn execute_evaluated_call(
    rt: &LuaRuntime,
    request: &smelt_core::lua::ToolEvaluationRequest,
) -> protocol::ToolOutcome {
    let now = Instant::now();
    let env = ToolEnv {
        mode: request.mode.clone(),
        session_id: "sess",
        artifact_dir: Path::new("/tmp"),
    };
    match execute_tool(
        rt,
        &request.tool_name,
        &request.args,
        request.request_id,
        "call",
        env,
        now,
    ) {
        ToolExecResult::Immediate(outcome) => outcome,
        ToolExecResult::Pending => {
            rt.pump_task_events();
            let TaskDriveOutput::ToolComplete { outcome, .. } = rt.drive_tasks(now).pop().unwrap()
            else {
                panic!("expected completion")
            };
            outcome
        }
    }
}

#[test]
fn lsp_rename_checks_all_prepared_targets_before_applying() {
    use protocol::Decision::{Allow, Ask, Deny};
    let rt = fresh();
    rt.lua
        .load(
            r#"
        smelt.permissions.paths({ ["/project"] = "allow", ["/project/blocked"] = "deny" })
        smelt.lsp = {
            configure = function(_) end,
            __call = function(id, operation, args)
                if operation == "rename_apply" then
                    assert(args.files["/project/lib.rs"])
                    smelt.task.resume(id, {})
                    return
                end
                assert(operation == "rename_preview")
                smelt.task.resume(id, { value = { files = {
                    ["/project/main.rs"] = { edits = {} }, [args.target] = { edits = {} },
                } } })
            end,
        }
        for _, name in ipairs({ "glob", "grep", "edit_file" }) do
            smelt.tools.register({ name = name, execute = function() return "" end })
        end
    "#,
        )
        .exec()
        .unwrap();
    load_lsp_plugin(&rt);
    for (id, mode, target, expected) in [
        (1, "write", "/project/lib.rs", Allow),
        (2, "read", "/project/lib.rs", Ask),
        (3, "write", "/elsewhere/lib.rs", Ask),
        (4, "yolo", "/project/blocked/lib.rs", Deny),
    ] {
        let mut request = evaluation_request(id);
        request.tool_name = "rename_symbol".into();
        request.mode = protocol::AgentMode::parse(mode).unwrap();
        request.args.insert("target".into(), target.into());
        let evaluation = evaluate_call(&rt, &request);
        assert_eq!(evaluation.decision, expected);
        if expected == Allow {
            let outcome = execute_evaluated_call(&rt, &request);
            assert!(!outcome.is_error);
            assert!(outcome.content.starts_with("applied"));
        }
        if expected == Ask {
            let check = rt
                .check_permission(
                    &request.tool_name,
                    &request.args,
                    request.mode,
                    smelt_core::lua::PermissionContext {
                        access: Some(evaluation.metadata.access),
                        invocation_id: Some(request.invocation_id),
                        ..Default::default()
                    },
                )
                .unwrap();
            assert_eq!(check.decision, Ask);
            if id == 3 {
                assert_eq!(check.target.unwrap().path, Path::new(target));
            }
        }
    }
}

#[test]
fn lsp_plugin_formats_semantic_results_as_text() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            smelt.lsp = {
                configure = function(_) end,
                __call = function(id, operation, _)
                    assert(operation == "outline")
                    smelt.task.resume(id, { value = {
                        file_path = "/tmp/example.rs",
                        total = 2,
                        shown = 2,
                        omitted = 0,
                        filters = { max_depth = 1 },
                        symbols = {
                            { kind = "function", name = "outer", line = 3, column = 1, children = {
                                { kind = "method", name = "inner", line = 5, column = 3 },
                            } },
                        },
                    } })
                end,
            }
            for _, name in ipairs({ "glob", "grep", "edit_file" }) do
                smelt.tools.register({ name = name, execute = function() return "" end })
            end
            "#,
        )
        .exec()
        .expect("stub lsp backend");
    load_lsp_plugin(&rt);

    let mut args = HashMap::new();
    args.insert("file_path".into(), serde_json::json!("/tmp/example.rs"));
    let result = execute_tool(
        &rt,
        "outline",
        &args,
        4,
        "call-get-file-outline",
        ToolEnv {
            mode: protocol::AgentMode::read(),
            session_id: "sess",
            artifact_dir: Path::new("/tmp"),
        },
        Instant::now(),
    );

    let (content, is_error, metadata) = match result {
        ToolExecResult::Immediate(protocol::ToolOutcome {
            content,
            is_error,
            metadata,
            ..
        }) => (content, is_error, metadata),
        ToolExecResult::Pending => {
            rt.pump_task_events();
            rt.drive_tasks(Instant::now())
                .into_iter()
                .find_map(|out| match out {
                    TaskDriveOutput::ToolComplete {
                        invocation,
                        call_id,
                        outcome:
                            protocol::ToolOutcome {
                                content,
                                is_error,
                                metadata,
                                ..
                            },
                        ..
                    } if invocation.request_id == 4 && call_id == "call-get-file-outline" => {
                        Some((content, is_error, metadata))
                    }
                    _ => None,
                })
                .expect("outline completion")
        }
    };

    assert!(!is_error);
    assert_eq!(content, "2 symbols\n- fn outer 3:1\n  - method inner 5:3");
    assert!(!content.contains("/tmp/example.rs"));
    assert_eq!(
        metadata,
        Some(serde_json::json!({
            "display_count": { "value": 2, "unit": "symbol" }
        }))
    );
}

#[test]
fn lsp_plugin_formats_null_outline_result_as_empty_outline() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            smelt.lsp = {
                configure = function(_) end,
                __call = function(id, operation, _)
                    assert(operation == "outline")
                    smelt.task.resume(id, {})
                end,
            }
            for _, name in ipairs({ "glob", "grep", "edit_file" }) do
                smelt.tools.register({ name = name, execute = function() return "" end })
            end
            "#,
        )
        .exec()
        .expect("stub lsp backend");
    load_lsp_plugin(&rt);

    let mut args = HashMap::new();
    args.insert("file_path".into(), serde_json::json!("/tmp/empty.rs"));
    let result = execute_tool(
        &rt,
        "outline",
        &args,
        7,
        "call-null-outline",
        ToolEnv {
            mode: protocol::AgentMode::read(),
            session_id: "sess",
            artifact_dir: Path::new("/tmp"),
        },
        Instant::now(),
    );

    let (content, is_error) = match result {
        ToolExecResult::Immediate(protocol::ToolOutcome {
            content, is_error, ..
        }) => (content, is_error),
        ToolExecResult::Pending => {
            rt.pump_task_events();
            rt.drive_tasks(Instant::now())
                .into_iter()
                .find_map(|out| match out {
                    TaskDriveOutput::ToolComplete {
                        invocation,
                        call_id,
                        outcome:
                            protocol::ToolOutcome {
                                content, is_error, ..
                            },
                        ..
                    } if invocation.request_id == 7 && call_id == "call-null-outline" => {
                        Some((content, is_error))
                    }
                    _ => None,
                })
                .expect("outline completion")
        }
    };

    assert!(!is_error);
    assert_eq!(content, "0 symbols");
}

#[test]
fn lsp_plugin_registers_agent_friendly_semantic_tools() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            smelt.lsp = { configure = function(_) end }
            for _, name in ipairs({ "glob", "grep", "edit_file" }) do
                smelt.tools.register({ name = name, execute = function() return "" end })
            end
            "#,
        )
        .exec()
        .expect("stub lsp backend");
    load_lsp_plugin(&rt);

    let defs = rt.tool_defs(Audience::INTERACTIVE);
    let outline = defs
        .iter()
        .find(|def| def.name == "outline")
        .expect("outline tool");
    assert_eq!(
        outline.parameters["required"],
        serde_json::json!(["file_path"])
    );
    assert!(outline.parameters["properties"].get("symbol").is_some());
    assert!(outline.parameters["properties"].get("max_depth").is_some());
    assert!(outline.parameters["properties"]
        .get("around_line")
        .is_none());
    assert!(outline.parameters["properties"]
        .get("name_contains")
        .is_some());

    let find = defs
        .iter()
        .find(|def| def.name == "find_symbol")
        .expect("find_symbol tool");
    assert!(find.description.contains("semantic name search"));
    assert!(find.parameters["properties"].get("path_glob").is_some());
    assert!(find.parameters["properties"].get("exact").is_some());
    assert_eq!(find.parameters["required"], serde_json::json!(["query"]));

    let inspect_at = defs
        .iter()
        .find(|def| def.name == "inspect_symbol_at")
        .expect("inspect_symbol_at tool");
    assert!(inspect_at.parameters["properties"].get("depth").is_some());
    assert_eq!(
        inspect_at.parameters["required"],
        serde_json::json!(["file_path", "line", "column"])
    );

    let inspect = defs
        .iter()
        .find(|def| def.name == "inspect_symbol")
        .expect("inspect_symbol tool");
    assert!(inspect.parameters["properties"].get("depth").is_some());
    assert!(inspect.parameters["properties"].get("query").is_some());
    assert_eq!(inspect.parameters["required"], serde_json::json!(["query"]));

    let refs = defs
        .iter()
        .find(|def| def.name == "find_references")
        .expect("find_references tool");
    assert!(refs.description.contains("normalized locations"));
    assert!(refs.parameters["properties"].get("raw").is_some());
    assert!(refs.parameters["properties"].get("group_by").is_none());

    for (name, required) in [
        ("language_server_status", serde_json::Value::Null),
        (
            "find_definition",
            serde_json::json!(["file_path", "line", "column"]),
        ),
        ("diagnostics", serde_json::Value::Null),
        (
            "preview_rename",
            serde_json::json!(["file_path", "line", "column", "new_name"]),
        ),
        (
            "rename_symbol",
            serde_json::json!(["file_path", "line", "column", "new_name"]),
        ),
    ] {
        let tool = defs
            .iter()
            .find(|definition| definition.name == name)
            .unwrap_or_else(|| panic!("{name} tool"));
        assert_eq!(tool.parameters["required"], required, "{name}");
    }
}

#[test]
fn lsp_plugin_formats_reference_summaries_as_text() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            smelt.lsp = {
                configure = function(_) end,
                __call = function(id, operation, _)
                    assert(operation == "references")
                    smelt.task.resume(id, { value = {
                        warning = "Results may be incomplete.",
                        symbol = { file_path = "/tmp/example.rs", line = 10, column = 4 },
                        total = 2,
                        shown = 2,
                        omitted = 0,
                        locations = {
                            { file_path = "/tmp/example.rs", line = 12, column = 8, preview = "call_site()" },
                            { file_path = "/tmp/example.rs", line = 18, column = 2 },
                        },
                    } })
                end,
            }
            for _, name in ipairs({ "glob", "grep", "edit_file" }) do
                smelt.tools.register({ name = name, execute = function() return "" end })
            end
            "#,
        )
        .exec()
        .expect("stub lsp backend");
    load_lsp_plugin(&rt);

    let mut args = HashMap::new();
    args.insert("file_path".into(), serde_json::json!("/tmp/example.rs"));
    args.insert("line".into(), serde_json::json!(10));
    args.insert("column".into(), serde_json::json!(4));
    let result = execute_tool(
        &rt,
        "find_references",
        &args,
        6,
        "call-lsp-references-text",
        ToolEnv {
            mode: protocol::AgentMode::read(),
            session_id: "sess",
            artifact_dir: Path::new("/tmp"),
        },
        Instant::now(),
    );

    let (content, is_error, metadata) = match result {
        ToolExecResult::Immediate(protocol::ToolOutcome {
            content,
            is_error,
            metadata,
            ..
        }) => (content, is_error, metadata),
        ToolExecResult::Pending => {
            rt.pump_task_events();
            rt.drive_tasks(Instant::now())
                .into_iter()
                .find_map(|out| match out {
                    TaskDriveOutput::ToolComplete {
                        invocation,
                        call_id,
                        outcome:
                            protocol::ToolOutcome {
                                content,
                                is_error,
                                metadata,
                                ..
                            },
                        ..
                    } if invocation.request_id == 6 && call_id == "call-lsp-references-text" => {
                        Some((content, is_error, metadata))
                    }
                    _ => None,
                })
                .expect("find_references completion")
        }
    };

    assert!(!is_error);
    assert!(content.starts_with("Results may be incomplete.\n2 references\n"));
    assert!(content.contains("/tmp/example.rs:12:8 - call_site()"));
    assert!(!content.contains("References for"));
    assert_eq!(
        metadata,
        Some(serde_json::json!({
            "display_count": { "value": 2, "unit": "reference" }
        }))
    );
}

#[test]
fn lsp_plugin_truncates_large_structured_results() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            smelt.lsp = {
                configure = function(_) end,
                __call = function(id, operation, _)
                    assert(operation == "references")
                    local refs = {}
                    for i = 1, 205 do
                        refs[i] = {
                            uri = "file:///tmp/example" .. i .. ".rs",
                            range = {
                                start = { line = i, character = 1 },
                                ["end"] = { line = i, character = 2 },
                            },
                        }
                    end
                    smelt.task.resume(id, { value = refs })
                end,
            }
            for _, name in ipairs({ "glob", "grep", "edit_file" }) do
                smelt.tools.register({ name = name, execute = function() return "" end })
            end
            "#,
        )
        .exec()
        .expect("stub lsp backend");
    load_lsp_plugin(&rt);

    let mut args = HashMap::new();
    args.insert("file_path".into(), serde_json::json!("/tmp/example.rs"));
    args.insert("line".into(), serde_json::json!(1));
    args.insert("column".into(), serde_json::json!(1));
    let result = execute_tool(
        &rt,
        "find_references",
        &args,
        5,
        "call-lsp-references",
        ToolEnv {
            mode: protocol::AgentMode::read(),
            session_id: "sess",
            artifact_dir: Path::new("/tmp"),
        },
        Instant::now(),
    );

    let (content, is_error, metadata) = match result {
        ToolExecResult::Immediate(protocol::ToolOutcome {
            content,
            is_error,
            metadata,
            ..
        }) => (content, is_error, metadata),
        ToolExecResult::Pending => {
            rt.pump_task_events();
            rt.drive_tasks(Instant::now())
                .into_iter()
                .find_map(|out| match out {
                    TaskDriveOutput::ToolComplete {
                        invocation,
                        call_id,
                        outcome:
                            protocol::ToolOutcome {
                                content,
                                is_error,
                                metadata,
                                ..
                            },
                        ..
                    } if invocation.request_id == 5 && call_id == "call-lsp-references" => {
                        Some((content, is_error, metadata))
                    }
                    _ => None,
                })
                .expect("find_references completion")
        }
    };

    assert!(!is_error);
    assert!(content.contains("\"truncated\": true"));
    assert!(content.contains("\"total\": 205"));
    assert!(content.contains("\"shown\": 200"));
    assert!(!content.contains("example205.rs"));
    assert_eq!(metadata, Some(serde_json::json!({ "syntax": "json" })));
}
fn evaluation_request(id: u64) -> smelt_core::lua::ToolEvaluationRequest {
    smelt_core::lua::ToolEvaluationRequest {
        scope: smelt_core::lua::TaskScope::Turn,
        request_id: id,
        invocation_id: protocol::InvocationId::new(id),
        tool_name: "prepared_tool".into(),
        args: HashMap::new(),
        mode: protocol::AgentMode::read(),
    }
}

#[test]
fn tool_preparation_yields_and_retains_independent_invocation_snapshots() {
    let rt = LuaRuntime::new();
    rt.lua
        .load(
            r#"
        preparation_ids = {}
        smelt.tools.register({
            name = "prepared_tool",
            prepare = function()
                return smelt.task.external(function(id)
                    preparation_ids[#preparation_ids + 1] = id
                end)
            end,
            preflight = function(_, prepared)
                smelt.sleep(1)
                assert(prepared.value ~= nil)
            end,
            preview = function(_, prepared)
                return prepared and smelt.layout.text(prepared.value)
            end,
            preview_output = function(_, prepared)
                return prepared and { content = prepared.value }
            end,
            execute = function(_, ctx) return ctx.prepared.value end,
        })
    "#,
        )
        .exec()
        .unwrap();
    let now = Instant::now();
    for id in [91, 92] {
        assert!(rt
            .evaluate_tool_metadata(&evaluation_request(id), now)
            .unwrap()
            .is_none());
    }
    let ids: Vec<u64> = get_global::<mlua::Table>(&rt, "preparation_ids")
        .sequence_values()
        .collect::<mlua::Result<_>>()
        .unwrap();
    assert_eq!(ids.len(), 2);
    for (external, value) in ids.into_iter().zip(["first", "second"]) {
        let prepared = rt.lua.create_table().unwrap();
        prepared.set("value", value).unwrap();
        assert!(rt.resolve_external(external, mlua::Value::Table(prepared)));
    }
    assert!(rt.drive_tasks(now).is_empty(), "preflight must also yield");
    let mut completed = 0;
    for output in rt.drive_tasks(now + Duration::from_millis(2)) {
        let TaskDriveOutput::ToolEvaluated { request, result } = output else {
            panic!("unexpected task output");
        };
        assert!(rt
            .finish_tool_evaluation(&request, result)
            .preflight_error
            .is_none());
        completed += 1;
    }
    assert_eq!(completed, 2);
    for (id, expected) in [(91, "first"), (92, "second")] {
        let invocation = protocol::InvocationId::new(id);
        let output = rt
            .tool_preview_output("prepared_tool", &HashMap::new(), Some(invocation))
            .unwrap();
        assert_eq!(output.content.snapshot(), expected);
        let request = smelt_core::ConfirmRequest {
            invocation_id: invocation,
            call_id: "prepared-call".into(),
            tool_name: "prepared_tool".into(),
            provider: None,
            native: None,
            args: HashMap::new(),
            access: protocol::Access::Read,
            summary: Default::default(),
            request_id: id,
        };
        assert!(rt.tool_preview(&request).is_some());
        let result = execute_tool(
            &rt,
            "prepared_tool",
            &HashMap::new(),
            id,
            "prepared-call",
            ToolEnv {
                mode: protocol::AgentMode::read(),
                session_id: "sess",
                artifact_dir: Path::new("/tmp"),
            },
            now,
        );
        assert!(
            matches!(result, ToolExecResult::Immediate(protocol::ToolOutcome { content, is_error: false, .. }) if content == expected)
        );
        assert!(rt
            .tool_preview_output("prepared_tool", &HashMap::new(), Some(invocation))
            .is_none());
    }
}

#[test]
fn tool_display_hooks_report_failures_once_and_allow_nil() {
    for (hook, body, message) in [
        ("summary", "error('hook failed')", "hook failed"),
        ("summary", "return false", "tool summary"),
        ("preview_output", "error('hook failed')", "hook failed"),
        (
            "preview_output",
            "return false",
            "expected result table or nil, got boolean",
        ),
        (
            "preview_output",
            "return { display_content = false }",
            "invalid result",
        ),
        ("summary", "return nil", ""),
        ("preview_output", "return nil", ""),
    ] {
        let rt = fresh();
        rt.lua
            .load(format!(
                r#"
            hook_errors = {{}}
            smelt.notify = {{ error = function(message)
                hook_errors[#hook_errors + 1] = message
            end }}
            smelt.tools.register({{
                name = "display_hook",
                {hook} = function() {body} end,
                execute = function() return "" end,
            }})
        "#
            ))
            .exec()
            .unwrap();
        let args = HashMap::new();
        if hook == "summary" {
            assert_eq!(rt.tool_summary("display_hook", &args).as_plain_text(), "");
        } else {
            assert!(rt
                .tool_preview_output("display_hook", &args, None)
                .is_none());
        }
        let errors: Vec<String> = get_global::<mlua::Table>(&rt, "hook_errors")
            .sequence_values()
            .collect::<mlua::Result<_>>()
            .unwrap();
        if message.is_empty() {
            assert!(errors.is_empty(), "{hook}: {errors:?}");
        } else {
            assert_eq!(errors.len(), 1, "{hook}: {errors:?}");
            assert!(errors[0].starts_with(&format!("tool {hook} `display_hook`:")));
            assert!(errors[0].contains(message), "{}", errors[0]);
        }
    }
}

#[test]
fn tool_preparation_errors_and_invalid_results_fail_closed() {
    for hook in [
        "prepare = function() error('preparation failed') end",
        "prepare = function() return 42 end",
        "preflight = function() error('validation failed') end",
    ] {
        let rt = fresh();
        rt.lua.load(format!("smelt.tools.register({{ name = 'prepared_tool', {hook}, execute = function() return '' end }})")).exec().unwrap();
        let metadata = rt
            .evaluate_tool_metadata(&evaluation_request(93), Instant::now())
            .unwrap()
            .unwrap();
        assert!(
            metadata.preflight_error.is_some(),
            "invalid hook authorized: {hook}"
        );
    }
}

#[test]
fn cancelling_one_invocation_unwinds_its_children_without_stopping_other_tasks() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
        cancelled = 0
        unrelated = false
        smelt.spawn(function()
            smelt.sleep(100)
            unrelated = true
        end)
        smelt.tools.register({
            name = "prepared_tool",
            prepare = function()
                smelt.spawn(function()
                    smelt.spawn(function()
                        local ok = pcall(smelt.sleep, 10000)
                        if not ok then cancelled = cancelled + 1 end
                    end)
                    local ok = pcall(smelt.sleep, 10000)
                    if not ok then cancelled = cancelled + 1 end
                end)
                return smelt.task.external(function(id) parked_id = id end)
            end,
            execute = function() return "" end,
        })
    "#,
        )
        .exec()
        .unwrap();
    let now = Instant::now();
    assert!(rt
        .evaluate_tool_metadata(&evaluation_request(94), now)
        .unwrap()
        .is_none());
    for _ in 0..3 {
        assert!(rt.drive_tasks(now).is_empty());
    }
    rt.cancel_tool_tasks(protocol::InvocationId::new(94));
    assert!(rt.drive_tasks(now).is_empty());
    assert_eq!(get_global::<u64>(&rt, "cancelled"), 2);
    assert!(!get_global::<bool>(&rt, "unrelated"));
    let parked_id = get_global::<u64>(&rt, "parked_id");
    assert!(!rt.resolve_external(parked_id, mlua::Value::Nil));
    assert!(rt.drive_tasks(now + Duration::from_millis(200)).is_empty());
    assert!(get_global::<bool>(&rt, "unrelated"));
}

#[test]
fn tool_preparation_timeout_and_cancellation_discard_pending_work() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
        smelt.tools.register({
            name = "prepared_tool",
            prepare = function()
                return smelt.task.external(function(id) parked_id = id end)
            end,
            execute = function() return "" end,
        })
    "#,
        )
        .exec()
        .unwrap();
    let now = Instant::now();
    let mut request = evaluation_request(94);
    request
        .args
        .insert("timeout_ms".into(), serde_json::json!(5));
    assert!(rt.evaluate_tool_metadata(&request, now).unwrap().is_none());
    let metadata = rt
        .drive_tasks(now + Duration::from_millis(6))
        .into_iter()
        .find_map(|output| match output {
            TaskDriveOutput::ToolEvaluated { request, result } => {
                Some(rt.finish_tool_evaluation(&request, result))
            }
            _ => None,
        })
        .expect("timed out evaluation");
    assert!(metadata.preflight_error.unwrap().contains("timed out"));
    assert!(rt
        .evaluate_tool_metadata(&evaluation_request(95), now)
        .unwrap()
        .is_none());
    rt.cancel_turn_tasks();
    let parked_id = get_global::<u64>(&rt, "parked_id");
    assert!(!rt.resolve_external(parked_id, mlua::Value::Nil));
    assert!(rt.drive_tasks(now + Duration::from_secs(1)).is_empty());
}

#[test]
fn tool_timeout_completes_a_parked_tool_with_error() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            smelt.tools.register({
                name = "slow_tool",
                execute = function()
                    smelt.sleep(1000)
                    return "too late"
                end,
            })
            "#,
        )
        .exec()
        .expect("register slow_tool");

    let now = Instant::now();
    let mut args = HashMap::new();
    args.insert("timeout_ms".into(), serde_json::json!(5));
    let result = execute_tool(
        &rt,
        "slow_tool",
        &args,
        9,
        "call-timeout",
        ToolEnv {
            mode: protocol::AgentMode::read(),
            session_id: "sess",
            artifact_dir: Path::new("/tmp"),
        },
        now,
    );
    assert!(matches!(result, ToolExecResult::Pending));

    let outs = rt.drive_tasks(now + Duration::from_millis(6));
    assert!(outs.iter().any(|out| matches!(
        out,
        TaskDriveOutput::ToolComplete { invocation, call_id, outcome: protocol::ToolOutcome { content, is_error: true, .. }, .. } if invocation.request_id == 9
            && call_id == "call-timeout"
            && content.contains("timed out")
    )));
}

#[test]
fn tool_watchdog_uses_explicit_timeout_arg_metadata() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            smelt.tools.register({
                name = "seconds_timeout_tool",
                watchdog = { arg = "deadline", arg_scale_ms = 1000, grace_ms = 5, max_ms = 2000 },
                execute = function()
                    smelt.sleep(5000)
                    return "too late"
                end,
            })
            "#,
        )
        .exec()
        .expect("register seconds_timeout_tool");

    let now = Instant::now();
    let mut args = HashMap::new();
    args.insert("deadline".into(), serde_json::json!(1));
    let result = execute_tool(
        &rt,
        "seconds_timeout_tool",
        &args,
        10,
        "call-deadline",
        ToolEnv {
            mode: protocol::AgentMode::read(),
            session_id: "sess",
            artifact_dir: Path::new("/tmp"),
        },
        now,
    );
    assert!(matches!(result, ToolExecResult::Pending));

    let outs = rt.drive_tasks(now + Duration::from_millis(1005));
    assert!(outs.iter().any(|out| matches!(
        out,
        TaskDriveOutput::ToolComplete { invocation, call_id, outcome: protocol::ToolOutcome { content, is_error: true, .. }, .. } if invocation.request_id == 10
            && call_id == "call-deadline"
            && content.contains("timed out after 1.0s")
    )));
}

// -- reg.compose / reg.new ----------------------------------------------

#[test]
fn reg_compose_fires_every_inner_undoer_once() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            CALLS = {}
            local a = smelt.reg.new(function() table.insert(CALLS, "a") end)
            local b = smelt.reg.new(function() table.insert(CALLS, "b") end)
            REG = smelt.reg.compose(a, b)
            assert(REG:remove() == true)
            assert(REG:remove() == false, "second remove must be a no-op")
            "#,
        )
        .exec()
        .expect("compose");
    let calls: Vec<String> = get_global(&rt, "CALLS");
    assert_eq!(calls, vec!["a", "b"]);
}

#[test]
fn reg_compose_skips_nil_inputs() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            FIRED = false
            local r = smelt.reg.new(function() FIRED = true end)
            local composed = smelt.reg.compose(nil, r, nil)
            composed:remove()
            "#,
        )
        .exec()
        .expect("compose nil");
    let fired: bool = get_global(&rt, "FIRED");
    assert!(fired, "non-nil inner must still fire");
}

// -- spawn cancellation -------------------------------------------------

#[test]
fn spawn_remove_raises_cancelled_inside_sleep() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            UNWOUND = false
            REG = smelt.spawn(function()
                local ok, err = pcall(function() smelt.sleep(60000) end)
                UNWOUND = (not ok) and err.kind == "cancelled" and tostring(err) == "cancelled"
            end)
            "#,
        )
        .exec()
        .expect("spawn");
    // First drive parks the coroutine on the long sleep.
    rt.pump_task_events();
    let _ = rt.drive_tasks(Instant::now());
    let unwound_before: bool = get_global(&rt, "UNWOUND");
    assert!(!unwound_before, "must still be parked");

    // Cancel via the returned Reg, then drive to let the coroutine unwind.
    rt.lua.load("REG:remove()").exec().unwrap();
    assert!(pump_until_sync(&rt, 500, |rt| {
        rt.lua.globals().get::<bool>("UNWOUND").unwrap_or(false)
    }));
}

// -- task.timeout -------------------------------------------------------

#[test]
fn task_timeout_returns_result_when_fast() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            smelt.spawn(function()
                local out, err = smelt.task.timeout(500, function()
                    smelt.sleep(5)
                    return 42
                end)
                RESULT = out
                ERR = err
                DONE = true
            end)
            "#,
        )
        .exec()
        .expect("spawn timeout");
    assert!(pump_until_sync(&rt, 1000, |rt| rt
        .lua
        .globals()
        .get::<bool>("DONE")
        .unwrap_or(false)));
    let result: Option<i64> = get_global(&rt, "RESULT");
    let err: Option<String> = get_global(&rt, "ERR");
    assert_eq!(result, Some(42));
    assert_eq!(err, None);
}

#[test]
fn task_timeout_raises_the_error_from_fn() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            smelt.spawn(function()
                local ok, err = pcall(smelt.task.timeout, 500, function()
                    smelt.sleep(5)
                    error({ code = 7 })
                end)
                OK = ok
                CODE = type(err) == "table" and err.code or nil
                DONE = true
            end)
            "#,
        )
        .exec()
        .expect("spawn timeout");
    assert!(pump_until_sync(&rt, 1000, |rt| rt
        .lua
        .globals()
        .get::<bool>("DONE")
        .unwrap_or(false)));
    assert!(!get_global::<bool>(&rt, "OK"));
    assert_eq!(get_global::<i64>(&rt, "CODE"), 7);
}

// NOTE: `task_timeout_returns_nil_err_on_deadline` would belong here
// but timer firings depend on `Core::timers` which the host-only test
// runtime doesn't install. The deadline path is covered by the
// TUI-integration test suite where a full `Core` drives `drain_due`.

// -- task.race ----------------------------------------------------------

#[test]
fn task_race_returns_first_to_finish() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            smelt.spawn(function()
                local idx, val = smelt.task.race(
                    function() smelt.sleep(100); return "slow" end,
                    function() smelt.sleep(5);   return "fast" end
                )
                INDEX = idx
                RESULT = val
                DONE = true
            end)
            "#,
        )
        .exec()
        .expect("spawn race");
    assert!(pump_until_sync(&rt, 1000, |rt| rt
        .lua
        .globals()
        .get::<bool>("DONE")
        .unwrap_or(false)));
    let index: i64 = get_global(&rt, "INDEX");
    let result: String = get_global(&rt, "RESULT");
    assert_eq!(index, 2);
    assert_eq!(result, "fast");
}

// -- task.all -----------------------------------------------------------

#[test]
fn task_all_preserves_input_order() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            smelt.spawn(function()
                local results = smelt.task.all(
                    function() smelt.sleep(30); return "a" end,
                    function() smelt.sleep(5);  return "b" end,
                    function() smelt.sleep(15); return "c" end
                )
                R1, R2, R3 = results[1], results[2], results[3]
                DONE = true
            end)
            "#,
        )
        .exec()
        .expect("spawn all");
    assert!(pump_until_sync(&rt, 1000, |rt| rt
        .lua
        .globals()
        .get::<bool>("DONE")
        .unwrap_or(false)));
    let r1: String = get_global(&rt, "R1");
    let r2: String = get_global(&rt, "R2");
    let r3: String = get_global(&rt, "R3");
    assert_eq!((r1.as_str(), r2.as_str(), r3.as_str()), ("a", "b", "c"));
}

// -- fs ------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn fs_operations_yield_in_tasks_and_run_inline_elsewhere() {
    let dir = tempfile::tempdir().expect("tmp");
    let rt = fresh();
    rt.lua
        .globals()
        .set("DIR", dir.path().to_string_lossy().into_owned())
        .unwrap();
    rt.lua
        .load(
            r#"
            smelt.spawn(function()
                local nested = DIR .. "/a/b"
                assert(smelt.fs.mkdir(nested))
                assert(smelt.fs.write(nested .. "/f.txt", "hello"))
                CONTENT = smelt.fs.read(nested .. "/f.txt")
                STAT = smelt.fs.stat(nested .. "/f.txt")
                assert(smelt.fs.remove(DIR .. "/a", { recursive = true }))
                MISSING, MISSING_ERR = smelt.fs.stat(DIR .. "/a")
                DONE = true
            end)
            "#,
        )
        .exec()
        .expect("spawn fs operations");
    assert!(
        pump_until_async(&rt, 1000, |rt| rt
            .lua
            .globals()
            .get::<bool>("DONE")
            .unwrap_or(false))
        .await
    );
    assert_eq!(get_global::<String>(&rt, "CONTENT"), "hello");
    let stat: mlua::Table = get_global(&rt, "STAT");
    assert_eq!(stat.get::<String>("kind").unwrap(), "file");
    assert_eq!(stat.get::<u64>("size").unwrap(), 5);
    assert!(matches!(
        rt.lua.globals().get::<mlua::Value>("MISSING").unwrap(),
        mlua::Value::Nil
    ));
    assert!(get_global::<String>(&rt, "MISSING_ERR").contains("No such file"));

    std::fs::write(dir.path().join("inline.txt"), "inline").unwrap();
    let (content, kind): (String, String) = rt
        .lua
        .load(r#"return smelt.fs.read(DIR .. "/inline.txt"), smelt.fs.stat(DIR).kind"#)
        .eval()
        .expect("inline fs reads");
    assert_eq!((content.as_str(), kind.as_str()), ("inline", "dir"));
}

// -- process.run --------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn process_run_happy_path() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            smelt.spawn(function()
                local out, err = smelt.process.run("echo", { "hello async" })
                STDOUT = out and out.stdout or ""
                EXIT = out and out.exit_code or -99
                ERR = err
                DONE = true
            end)
            "#,
        )
        .exec()
        .expect("spawn run");
    assert!(
        pump_until_async(&rt, 2000, |rt| rt
            .lua
            .globals()
            .get::<bool>("DONE")
            .unwrap_or(false))
        .await
    );
    let stdout: String = get_global(&rt, "STDOUT");
    let exit: i64 = get_global(&rt, "EXIT");
    let err: Option<String> = get_global(&rt, "ERR");
    assert_eq!(stdout.trim_end(), "hello async");
    assert_eq!(exit, 0);
    assert!(err.is_none());
}

#[test]
fn runtime_constructor_defers_bootstrap_until_explicit_load() {
    let root = tempfile::tempdir().expect("runtime root");
    let runtime_dir = root.path().join("runtime");
    for chunk in smelt_core::lua::runtime::BOOTSTRAP_CHUNKS {
        let relative_path = chunk.path;
        let path = runtime_dir.join("smelt").join(relative_path);
        std::fs::create_dir_all(path.parent().unwrap()).expect("bootstrap parent");
        let source = if relative_path == smelt_core::lua::runtime::BOOTSTRAP_CHUNKS[0].path {
            "BOOTSTRAP_COUNT = (BOOTSTRAP_COUNT or 0) + 1\n"
        } else {
            ""
        };
        std::fs::write(path, source).expect("bootstrap override");
    }

    let env = smelt_core::env::RuntimeEnv::scripted(
        4242,
        root.path().join("home"),
        root.path().join("config"),
        root.path().join("state"),
        root.path().join("cache"),
        root.path().join("data"),
        root.path().join("process-runtime"),
        root.path().join("workspace"),
        std::num::NonZeroUsize::new(1).unwrap(),
    );
    let mut rt = LuaRuntime::new_for_runtime(
        &env,
        smelt_core::FrontendKind::Headless,
        Some(runtime_dir),
        None,
    );

    assert_eq!(
        rt.lua
            .globals()
            .get::<Option<i64>>("BOOTSTRAP_COUNT")
            .unwrap(),
        None
    );

    rt.load_full_bootstrap();

    assert_eq!(rt.load_error, None);
    assert_eq!(get_global::<i64>(&rt, "BOOTSTRAP_COUNT"), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn process_run_uses_runtime_cwd_without_core_host() {
    let root = tempfile::tempdir().expect("runtime root");
    let cwd = root.path().join("workspace");
    std::fs::create_dir(&cwd).expect("runtime cwd");
    let env = smelt_core::env::RuntimeEnv::scripted(
        4242,
        root.path().join("home"),
        root.path().join("config"),
        root.path().join("state"),
        root.path().join("cache"),
        root.path().join("data"),
        root.path().join("runtime"),
        cwd.clone(),
        std::num::NonZeroUsize::new(1).unwrap(),
    );
    let mut rt = LuaRuntime::new_for_runtime(&env, smelt_core::FrontendKind::Headless, None, None);
    rt.load_host_bootstrap();
    rt.lua
        .load(
            r#"
            smelt.spawn(function()
                local out = assert(smelt.process.run("pwd"))
                PROCESS_CWD = out.stdout
            end)
            "#,
        )
        .exec()
        .expect("spawn run");

    assert!(
        pump_until_async(&rt, 2000, |rt| rt
            .lua
            .globals()
            .get::<Option<String>>("PROCESS_CWD")
            .ok()
            .flatten()
            .is_some())
        .await
    );
    let actual: String = get_global(&rt, "PROCESS_CWD");
    assert_eq!(actual.trim_end(), cwd.to_string_lossy());
}

#[tokio::test(flavor = "current_thread")]
async fn process_run_kills_child_on_cancel() {
    let rt = fresh();
    // Spawn a coroutine that runs `sleep 5`, then cancel it after a short
    // delay. The coroutine must unwind with `cancelled` (raised by the
    // task runtime when the cancellation marker reaches the wait).
    rt.lua
        .load(
            r#"
            CANCELLED = false
            REG = smelt.spawn(function()
                local ok, err = pcall(function()
                    smelt.process.run("sleep", { "5" })
                end)
                CANCELLED = (not ok) and err.kind == "cancelled"
            end)
            "#,
        )
        .exec()
        .expect("spawn run");
    // Let smelt.process.run actually launch its tokio task + spawn the child.
    let _ = pump_until_async(&rt, 200, |_| false).await;

    let started = Instant::now();
    rt.lua.load("REG:remove()").exec().unwrap();
    assert!(
        pump_until_async(&rt, 2000, |rt| rt
            .lua
            .globals()
            .get::<bool>("CANCELLED")
            .unwrap_or(false))
        .await,
        "coroutine never observed cancelled"
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "child should die fast after cancel; took {elapsed:?}"
    );
}

// -- process.spawn ------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn process_spawn_streams_stdin_bytes_to_stdout_then_exits() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            OUT = ""
            local proc = assert(smelt.process.spawn("cat", nil, {
                on_stdout = function(data) OUT = OUT .. data end,
                on_exit = function(exit) EXIT = exit end,
            }))
            PID = proc:pid()
            assert(proc:write("hello "))
            assert(proc:write("\255world"))
            proc:close_stdin()
            WRITE_AFTER_CLOSE = { proc:write("late") }
            "#,
        )
        .exec()
        .expect("spawn cat");
    assert!(
        pump_until_async(&rt, 3000, |rt| rt
            .lua
            .globals()
            .get::<Option<mlua::Table>>("EXIT")
            .ok()
            .flatten()
            .is_some())
        .await
    );
    let out: mlua::LuaString = get_global(&rt, "OUT");
    assert_eq!(out.as_bytes().as_ref(), b"hello \xffworld");
    let exit: mlua::Table = get_global(&rt, "EXIT");
    assert_eq!(exit.get::<Option<i64>>("code").unwrap(), Some(0));
    assert!(get_global::<i64>(&rt, "PID") > 0);
    let late: mlua::Table = get_global(&rt, "WRITE_AFTER_CLOSE");
    assert!(!late.get::<bool>(1).unwrap());
    assert_eq!(late.get::<String>(2).unwrap(), "stdin is closed");
}

#[tokio::test(flavor = "current_thread")]
async fn process_spawn_drains_more_than_one_output_queue_before_exit() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
        COUNT, EXITED = 0, false
        local proc = assert(smelt.process.spawn("cat", nil, {
            on_stdout = function(data) COUNT = COUNT + #data end,
            on_exit = function() EXITED = true end,
        }))
        assert(proc:write(string.rep("x", 2 * 1024 * 1024)))
        proc:close_stdin()
    "#,
        )
        .exec()
        .unwrap();
    assert!(pump_until_async(&rt, 5000, |rt| get_global::<bool>(rt, "EXITED")).await);
    assert_eq!(get_global::<usize>(&rt, "COUNT"), 2 * 1024 * 1024);
}

// `cat` echoes each message: a request comes back as a request of the
// server, and the answer to it comes back as the response.
#[tokio::test(flavor = "current_thread")]
async fn rpc_frames_requests_answers_and_notifications() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            local client = assert(smelt.rpc.start("cat", nil, {
                on_notification = function(method, params) NOTIFIED = method .. ":" .. params.text end,
                on_request = {
                    add = function(params) return params.a + params.b end,
                    empty = function() return nil end,
                    invalid = function() return function() end end,
                },
            }))
            client:notify("hello", { text = "wörld" })
            smelt.spawn(function()
                SUM = client:request("add", { a = 2, b = 3 })
                local value, err = client:request("empty")
                assert(value == nil and err == nil)
                local _, bad = client:request("invalid")
                assert(bad ~= nil)
                RESULT, ERR = client:request("unknown")
                client:remove()
            end)
            "#,
        )
        .exec()
        .expect("start rpc");
    assert!(
        pump_until_async(&rt, 3000, |rt| rt
            .lua
            .globals()
            .get::<Option<String>>("ERR")
            .ok()
            .flatten()
            .is_some())
        .await
    );
    assert_eq!(get_global::<String>(&rt, "NOTIFIED"), "hello:wörld");
    assert_eq!(get_global::<i64>(&rt, "SUM"), 5);
    assert!(get_global::<Option<mlua::Value>>(&rt, "RESULT").is_none());
    assert_eq!(
        get_global::<String>(&rt, "ERR"),
        "method not found: unknown"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn rpc_bad_frame_fails_pending_requests_and_stops_the_server() {
    let rt = fresh();
    rt.lua.load(r#"
        EXITED = false
        local client = assert(smelt.rpc.start("sh", { "-c", [[read line; printf 'Content-Length: 999999999\r\n\r\n'; exec cat]] }, {
            on_exit = function() EXITED = true end,
        }))
        smelt.spawn(function() local _; _, ERR = client:request("broken") end)
    "#).exec().unwrap();
    assert!(
        pump_until_async(&rt, 3000, |rt| get_global::<bool>(rt, "EXITED")
            && rt.lua.globals().contains_key("ERR").unwrap())
        .await
    );
    assert_eq!(get_global::<String>(&rt, "ERR"), "invalid RPC frame");
}

#[test]
fn rpc_decoder_preserves_nested_nulls() {
    let rt = fresh();
    let rpc = smelt_core::lua::module::internal_api_table(&rt.lua, "smelt.rpc").unwrap();
    let decoder = rpc
        .get::<mlua::Function>("decoder")
        .unwrap()
        .call::<mlua::Function>(())
        .unwrap();
    let body = r#"{"id":1,"result":[null,{"key":null}]}"#;
    let frames: mlua::Table = decoder
        .call(format!("Content-Length: {}\r\n\r\n{body}", body.len()))
        .unwrap();
    let message = frames.get::<mlua::Value>(1).unwrap();
    assert_eq!(
        smelt_core::lua::value::to_json(&rt.lua, &message).unwrap(),
        serde_json::json!({"id":1, "result":[null, {"key":null}]})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn rpc_reader_survives_session_switch_but_handler_tasks_do_not() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            CLIENT = assert(smelt.rpc.start("cat", nil, {
                on_request = {
                    wait = function()
                        WAITING = true
                        local ok, err = pcall(smelt.sleep, 60000)
                        CANCELLED = not ok and err.kind == "cancelled"
                    end,
                    ping = function() return "pong" end,
                },
            }))
            smelt.spawn(function() CLIENT:request("wait") end)
            "#,
        )
        .exec()
        .unwrap();
    assert!(pump_until_async(&rt, 3000, |rt| get_global::<bool>(rt, "WAITING")).await);
    rt.cancel_session_tasks();
    rt.lua
        .load(r#"smelt.spawn(function() REPLY = CLIENT:request("ping") end)"#)
        .exec()
        .unwrap();
    assert!(
        pump_until_async(&rt, 3000, |rt| get_global::<Option<String>>(rt, "REPLY")
            .is_some())
        .await,
        "server stopped answering after session switch"
    );
    assert_eq!(get_global::<String>(&rt, "REPLY"), "pong");
    assert!(get_global::<bool>(&rt, "CANCELLED"));
}

#[tokio::test(flavor = "current_thread")]
async fn rpc_request_to_removed_server_fails_at_once() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            local client = assert(smelt.rpc.start("cat"))
            client:remove()
            NOTIFY = { client:notify("hello") }
            smelt.spawn(function()
                RESULT, ERR = client:request("add")
            end)
            "#,
        )
        .exec()
        .expect("start rpc");
    let _ = rt.drive_tasks(Instant::now());
    assert_eq!(get_global::<String>(&rt, "ERR"), "stdin is closed");
    assert!(get_global::<Option<mlua::Value>>(&rt, "RESULT").is_none());
    let notify: mlua::Table = get_global(&rt, "NOTIFY");
    assert!(!notify.get::<bool>(1).unwrap());
    assert_eq!(notify.get::<String>(2).unwrap(), "stdin is closed");
}

#[tokio::test(flavor = "current_thread")]
async fn rpc_request_to_exited_server_fails_at_once() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            EXITED = false
            CLIENT = assert(smelt.rpc.start("true", nil, {
                on_exit = function() EXITED = true end,
            }))
            "#,
        )
        .exec()
        .expect("start rpc");
    assert!(
        pump_until_async(&rt, 3000, |rt| get_global::<bool>(rt, "EXITED")).await,
        "server never exited"
    );
    rt.lua
        .load(r#"smelt.spawn(function() RESULT, ERR = CLIENT:request("add") end)"#)
        .exec()
        .expect("request");
    let _ = rt.drive_tasks(Instant::now());
    assert_eq!(get_global::<String>(&rt, "ERR"), "stdin is closed");
    assert!(get_global::<Option<mlua::Value>>(&rt, "RESULT").is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn rpc_cancelled_request_stops_waiting_for_its_answer() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            local client = assert(smelt.rpc.start("sleep", { "30" }))
            REQUEST = smelt.spawn(function()
                local _, err = pcall(client.request, client, "never")
                KIND = err.kind
                WAITING = next(client.pending) ~= nil
                client:remove()
            end)
            "#,
        )
        .exec()
        .expect("start rpc");
    let _ = rt.drive_tasks(Instant::now());
    rt.lua.load("REQUEST:remove()").exec().expect("cancel");
    let _ = rt.drive_tasks(Instant::now());
    assert_eq!(get_global::<String>(&rt, "KIND"), "cancelled");
    assert!(!get_global::<bool>(&rt, "WAITING"));
}

#[tokio::test(flavor = "current_thread")]
async fn process_spawn_reports_a_program_that_cannot_start() {
    let rt = fresh();
    rt.lua
        .load(r#"PROC, ERR = smelt.process.spawn("smelt-test-no-such-program")"#)
        .exec()
        .expect("spawn missing program");
    assert!(get_global::<Option<mlua::Table>>(&rt, "PROC").is_none());
    assert!(get_global::<String>(&rt, "ERR").starts_with("smelt-test-no-such-program: "));
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn process_spawn_remove_kills_the_child_without_calling_handlers() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            EXITED = false
            PROC = assert(smelt.process.spawn("sleep", { "30" }, {
                on_exit = function() EXITED = true end,
            }))
            "#,
        )
        .exec()
        .expect("spawn sleep");
    let pid: i32 = rt.lua.load("return PROC:pid()").eval().unwrap();
    let _ = pump_until_async(&rt, 100, |_| false).await;
    assert!(rt.lua.load("return PROC:remove()").eval::<bool>().unwrap());
    assert!(!rt.lua.load("return PROC:remove()").eval::<bool>().unwrap());
    // SAFETY: signal 0 only checks whether the process exists.
    let gone = || unsafe { libc::kill(pid, 0) } != 0;
    assert!(
        pump_until_async(&rt, 4000, |_| gone()).await,
        "child still runs"
    );
    let _ = pump_until_async(&rt, 100, |_| false).await;
    assert!(!get_global::<bool>(&rt, "EXITED"));
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn process_spawn_child_dies_with_its_generation() {
    let rt = fresh();
    let pid: i32 = rt
        .lua
        .load(r#"return assert(smelt.process.spawn("sleep", { "30" })):pid()"#)
        .eval()
        .expect("spawn sleep");
    let _ = pump_until_async(&rt, 100, |_| false).await;
    rt.retire();
    // SAFETY: signal 0 only checks whether the process exists.
    let gone = || unsafe { libc::kill(pid, 0) } != 0;
    assert!(
        pump_until_async(&rt, 4000, |_| gone()).await,
        "child still runs"
    );
}

#[test]
fn turn_cancellation_preserves_top_level_spawned_app_tasks() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            APP_DONE = false
            smelt.spawn(function()
                smelt.sleep(1000)
                APP_DONE = true
            end)
            smelt.tools.register({
                name = "slow_turn_tool",
                execute = function()
                    smelt.sleep(1000)
                    return "too late"
                end,
            })
            "#,
        )
        .exec()
        .expect("setup scoped tasks");

    let now = Instant::now();
    assert!(rt.drive_tasks(now).is_empty());
    let result = execute_tool(
        &rt,
        "slow_turn_tool",
        &HashMap::new(),
        77,
        "call-turn-cancel",
        ToolEnv {
            mode: protocol::AgentMode::read(),
            session_id: "sess",
            artifact_dir: Path::new("/tmp"),
        },
        now,
    );
    assert!(matches!(result, ToolExecResult::Pending));

    rt.cancel_turn_tasks();
    let outs = rt.drive_tasks(now);
    assert!(
        outs.is_empty(),
        "turn cancellation should not surface Lua task output: {outs:?}"
    );
    let app_done: bool = get_global(&rt, "APP_DONE");
    assert!(
        !app_done,
        "app-scoped task should survive turn cancellation"
    );

    let _ = rt.drive_tasks(now + Duration::from_millis(1001));
    let app_done: bool = get_global(&rt, "APP_DONE");
    assert!(
        app_done,
        "surviving app-scoped task should still resume later"
    );
}

#[test]
fn turn_cancellation_cancels_spawned_child_tasks() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            CHILD_DONE = false
            smelt.tools.register({
                name = "spawns_child_turn_task",
                execute = function()
                    smelt.spawn(function()
                        smelt.sleep(1000)
                        CHILD_DONE = true
                    end)
                    smelt.sleep(1000)
                    return "too late"
                end,
            })
            "#,
        )
        .exec()
        .expect("setup child task tool");

    let now = Instant::now();
    let result = execute_tool(
        &rt,
        "spawns_child_turn_task",
        &HashMap::new(),
        78,
        "call-child-turn-cancel",
        ToolEnv {
            mode: protocol::AgentMode::read(),
            session_id: "sess",
            artifact_dir: Path::new("/tmp"),
        },
        now,
    );
    assert!(matches!(result, ToolExecResult::Pending));

    rt.cancel_turn_tasks();
    let outs = rt.drive_tasks(now);
    assert!(
        outs.is_empty(),
        "turn cancellation should not surface Lua task output: {outs:?}"
    );

    let _ = rt.drive_tasks(now + Duration::from_millis(1001));
    let child_done: bool = get_global(&rt, "CHILD_DONE");
    assert!(!child_done, "turn-scoped child task should be cancelled");
}

// -- path completion -----------------------------------------------------

#[test]
fn path_completion_filters_sorts_and_limits_entries() {
    let dir = tempfile::tempdir().expect("tmp");
    std::fs::create_dir(dir.path().join("zeta-dir")).unwrap();
    std::fs::create_dir(dir.path().join("alpha-dir")).unwrap();
    std::fs::write(dir.path().join("beta.txt"), "beta").unwrap();
    std::fs::write(dir.path().join("aardvark.txt"), "aardvark").unwrap();
    std::fs::write(dir.path().join(".hidden"), "hidden").unwrap();

    let rt = fresh();
    rt.lua
        .globals()
        .set("DIR", dir.path().to_string_lossy().into_owned())
        .unwrap();
    let complete =
        smelt_core::lua::module::internal_api_function(&rt.lua, "smelt.fs", "__complete_path")
            .unwrap();
    rt.lua.globals().set("COMPLETE", complete).unwrap();
    rt.lua
        .load(
            r#"
            RESULT, ERR = COMPLETE(DIR, "", {
                limit = 3,
                insert_prefix = "~/tmp/",
            })
            HIDDEN, HIDDEN_ERR = COMPLETE(DIR, ".", { limit = 10 })
            PREFIXED, PREFIXED_ERR = COMPLETE(DIR, "aa", { limit = 10 })
            EMPTY_LIMIT, EMPTY_LIMIT_ERR = COMPLETE(DIR, "", { limit = 0 })
            DEFAULT_PREFIX, DEFAULT_PREFIX_ERR = COMPLETE(DIR, "aa", { limit = 10 })
            FUZZY = COMPLETE(DIR, "btt", { kind = "file", limit = 1 })
            "#,
        )
        .exec()
        .expect("complete_path");

    assert!(matches!(
        rt.lua.globals().get::<mlua::Value>("ERR").unwrap(),
        mlua::Value::Nil
    ));

    let labels = lua_item_labels(get_global(&rt, "RESULT"));
    assert_eq!(labels, vec!["alpha-dir/", "zeta-dir/", "aardvark.txt"]);

    let result: mlua::Table = get_global(&rt, "RESULT");
    let items: mlua::Table = result.get("items").unwrap();
    let first: mlua::Table = items.raw_get(1).unwrap();
    assert_eq!(first.get::<String>("kind").unwrap(), "dir");
    assert_eq!(
        first.get::<String>("insert_text").unwrap(),
        "~/tmp/alpha-dir/"
    );

    assert!(matches!(
        rt.lua.globals().get::<mlua::Value>("HIDDEN_ERR").unwrap(),
        mlua::Value::Nil
    ));
    assert_eq!(lua_item_labels(get_global(&rt, "HIDDEN")), vec![".hidden"]);
    assert_eq!(lua_item_labels(get_global(&rt, "FUZZY")), vec!["beta.txt"]);
    assert_eq!(
        lua_item_labels(get_global(&rt, "PREFIXED")),
        vec!["aardvark.txt"]
    );
    assert_eq!(
        lua_item_labels(get_global(&rt, "EMPTY_LIMIT")),
        Vec::<String>::new()
    );

    assert!(matches!(
        rt.lua
            .globals()
            .get::<mlua::Value>("DEFAULT_PREFIX_ERR")
            .unwrap(),
        mlua::Value::Nil
    ));
    let default_result: mlua::Table = get_global(&rt, "DEFAULT_PREFIX");
    let default_items: mlua::Table = default_result.get("items").unwrap();
    let default_item: mlua::Table = default_items.raw_get(1).unwrap();
    assert_eq!(
        default_item.get::<String>("insert_text").unwrap(),
        dir.path().join("aardvark.txt").to_string_lossy()
    );
}

fn lua_item_labels(result: mlua::Table) -> Vec<String> {
    let items: mlua::Table = result.get("items").unwrap();
    items
        .sequence_values::<mlua::Table>()
        .map(|item| item.unwrap().get::<String>("label").unwrap())
        .collect()
}

// -- fs.watch -----------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn fs_watch_delivers_events_until_removed() {
    let dir = tempfile::tempdir().expect("tmp");
    let dir_path = dir.path().to_string_lossy().into_owned();
    let rt = fresh();
    rt.lua.globals().set("WATCH_DIR", dir_path.clone()).unwrap();
    rt.lua
        .load(
            r#"
            EVENTS = 0
            REG = smelt.fs.watch(WATCH_DIR, function(_ev)
                EVENTS = EVENTS + 1
            end)
            "#,
        )
        .exec()
        .expect("watch setup");

    // Changes can arrive before the Lua task arms its first wait.
    std::fs::write(dir.path().join("a.txt"), "one").unwrap();
    // notify backends batch events; give them up to 2s on macOS (FSEvents
    // delivers via a thread with a small flush interval).
    assert!(
        pump_until_async(&rt, 2000, |rt| {
            rt.lua.globals().get::<i64>("EVENTS").unwrap_or(0) > 0
        })
        .await,
        "no events observed"
    );

    // Stop the watcher; further mutations must not increment.
    let events_before: i64 = get_global(&rt, "EVENTS");
    rt.lua.load("REG:remove()").exec().unwrap();
    std::fs::write(dir.path().join("b.txt"), "two").unwrap();
    let _ = pump_until_async(&rt, 400, |_| false).await;
    let events_after: i64 = get_global(&rt, "EVENTS");
    assert_eq!(events_after, events_before, "no events after remove");
}

#[tokio::test(flavor = "current_thread")]
async fn fs_watch_with_a_name_reports_only_that_entry() {
    let dir = tempfile::tempdir().expect("tmp");
    let rt = fresh();
    let globals = rt.lua.globals();
    globals.set("WATCH_DIR", dir.path()).unwrap();
    rt.lua
        .load(
            r#"
            NAMES = {}
            smelt.fs.watch(WATCH_DIR, function(event)
                for _, path in ipairs(event.paths) do NAMES[path:match("[^/\\\\]+$")] = true end
            end, { recursive = false, name = "wanted" })
            "#,
        )
        .exec()
        .expect("watch setup");

    std::fs::write(dir.path().join("other"), "one").unwrap();
    std::fs::write(dir.path().join("wanted"), "two").unwrap();
    let seen = |rt: &LuaRuntime, name: &str| {
        let names: mlua::Table = get_global(rt, "NAMES");
        names.contains_key(name).unwrap()
    };
    assert!(pump_until_async(&rt, 2000, |rt| seen(rt, "wanted")).await);
    assert!(!seen(&rt, "other"));
}

#[tokio::test(flavor = "current_thread")]
async fn fs_watches_of_one_directory_stay_separate() {
    let dir = tempfile::tempdir().expect("tmp");
    let nested = dir.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let rt = fresh();
    rt.lua.globals().set("WATCH_DIR", dir.path()).unwrap();
    rt.lua
        .load(
            r#"
            SEEN = {}
            local function watch(key, opts)
                return smelt.fs.watch(WATCH_DIR, function(event)
                    for _, path in ipairs(event.paths) do
                        SEEN[key .. ":" .. path:match("[^/\\\\]+$")] = true
                    end
                end, opts)
            end
            DEEP = watch("deep", { recursive = true })
            watch("flat", { recursive = false })
            "#,
        )
        .exec()
        .expect("watch setup");
    let seen = |rt: &LuaRuntime, key: &str| {
        let names: mlua::Table = get_global(rt, "SEEN");
        names.contains_key(key).unwrap()
    };

    std::fs::write(nested.join("inner"), "one").unwrap();
    std::fs::write(dir.path().join("outer"), "two").unwrap();
    assert!(
        pump_until_async(&rt, 2000, |rt| {
            seen(rt, "deep:inner") && seen(rt, "deep:outer") && seen(rt, "flat:outer")
        })
        .await
    );
    assert!(!seen(&rt, "flat:inner"));

    rt.lua.load("DEEP:remove()").exec().unwrap();
    std::fs::write(dir.path().join("later"), "three").unwrap();
    assert!(pump_until_async(&rt, 2000, |rt| seen(rt, "flat:later")).await);
    assert!(!seen(&rt, "deep:later"));
}

// -- smelt.state --------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn a_store_reports_changes_of_one_key_until_removed() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            STORE = smelt.state.persistent("on_change_probe")
            STORE:set("n", 1)
            SEEN = ""
            REG = STORE:on_change("n", function(value) SEEN = SEEN .. tostring(value) .. "," end)
            STORE:set("other", true)
            -- Another handle on the file, as in another process.
            smelt.state.persistent("on_change_probe"):set("n", 2)
            "#,
        )
        .exec()
        .expect("store setup");
    let seen = |rt: &LuaRuntime| get_global::<String>(rt, "SEEN");
    assert!(pump_until_async(&rt, 5000, |rt| !seen(rt).is_empty()).await);
    rt.lua.load(r#"STORE:set("n", nil)"#).exec().unwrap();
    assert!(pump_until_async(&rt, 5000, |rt| seen(rt) == "2,nil,").await);

    rt.lua
        .load(r#"REG:remove(); STORE:set("n", 3)"#)
        .exec()
        .unwrap();
    let _ = pump_until_async(&rt, 300, |_| false).await;
    assert_eq!(seen(&rt), "2,nil,");
}

#[test]
fn smelt_state_returns_same_table_for_same_name() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            local a = smelt.state.get("plugin_x")
            a.counter = 1
            local b = smelt.state.get("plugin_x")
            SAME = rawequal(a, b)
            B_COUNTER = b.counter
            "#,
        )
        .exec()
        .expect("state");
    let same: bool = get_global(&rt, "SAME");
    let counter: i64 = get_global(&rt, "B_COUNTER");
    assert!(same, "second call must return the same table");
    assert_eq!(counter, 1);
}

#[test]
fn mcp_servers_take_a_command_or_a_url() {
    let rt = fresh();
    rt.lua
        .load(
            r#"
            smelt.mcp.register("local", { command = "server", args = { "--flag" } })
            smelt.mcp.register("web", { url = "https://example.com/mcp", headers = { Authorization = "x" } })
            for expected, config in pairs({
                ["only for `http`"] = { command = "server", url = "https://example.com/mcp", type = "local" },
                ["only for `local`"] = { command = "server", url = "https://example.com/mcp" },
                ["needs a `url`"] = { type = "http" },
                ["unknown type `sse`"] = { type = "sse", url = "https://example.com/mcp" },
            }) do
                local ok, err = pcall(smelt.mcp.register, "bad", config)
                assert(not ok and tostring(err):find(expected, 1, true), expected .. ": " .. tostring(err))
            end
            "#,
        )
        .exec()
        .unwrap();
}
