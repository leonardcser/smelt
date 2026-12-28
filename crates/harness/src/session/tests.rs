//! Sessions without a UI, against an engine that the test plays.

use super::{Report, RunOptions, Session, SessionOptions, Stay};
use protocol::{AgentMode, EngineEvent, InvocationId, TurnEvent, UiCommand};
use smelt_core::env::RuntimeEnv;
use smelt_core::lua::LuaRuntime;
use smelt_core::part::Part;
use smelt_core::FrontendKind;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

mod history;
mod shell_escape;

struct Fixture {
    session: Session,
    commands: UnboundedReceiver<UiCommand>,
    engine: engine::EngineOutputInjector,
    /// Holds the files of the session.
    root: tempfile::TempDir,
}

/// A headless session whose config is `lua`, besides its model.
fn headless(lua: &str) -> Fixture {
    session_with(lua, smelt_session::SessionPersistence::ephemeral().unwrap())
}

fn session_with(lua: &str, persistence: smelt_session::SessionPersistence) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let dir = |name: &str| root.path().join(name);
    std::fs::create_dir(dir("cwd")).unwrap();
    let env = Arc::new(
        RuntimeEnv::scripted(
            4242,
            dir("home"),
            dir("config"),
            dir("state"),
            dir("cache"),
            dir("data"),
            dir("runtime"),
            dir("cwd"),
            std::num::NonZeroUsize::new(1).unwrap(),
        )
        .with_user_config(smelt_paths::UserConfig::Clean),
    );
    let mut runtime = LuaRuntime::new_for_runtime(&env, FrontendKind::Headless, None, None)
        .with_api(super::api::register);
    let model = r#"
        smelt.provider.register("test", {
            type = "openai-compatible",
            api_base = "http://127.0.0.1:9/v1",
            models = { "model" },
        })
    "#;
    runtime.set_cli_lua(vec![model.into(), lua.into()]);
    let resolved = smelt_lifecycle::startup::resolve(
        &Default::default(),
        runtime.to_config(),
        &runtime.mode_names(),
    );
    let (handle, commands, engine) = engine::EngineHandle::for_test();
    let mcp = smelt_mcp::McpManager::start_detached(&HashMap::new(), &dir("cwd"));
    let session = Session::new(
        resolved.unwrap().runtime,
        Default::default(),
        handle,
        runtime,
        Arc::new(protocol::clock::RealClock),
        env,
        SessionOptions {
            mcp: Some(mcp),
            persistence,
            ..Default::default()
        },
    );
    Fixture {
        session,
        commands,
        engine,
        root,
    }
}

impl Fixture {
    /// Runs `message` while `engine` answers. Returns what the session
    /// reported and the exit code.
    async fn run(
        mut self,
        message: &str,
        engine: impl AsyncFnOnce(UnboundedReceiver<UiCommand>, engine::EngineOutputInjector),
    ) -> (Vec<Report>, i32) {
        let (reports, mut received) = unbounded_channel();
        let options = RunOptions {
            http_client: smelt_llm::http_client(),
            resume: None,
            initial_message: Some(message.into()),
            stay: Stay::Once(reports),
            handoff: None,
        };
        let run = async {
            tokio::join!(
                self.session.run(options),
                engine(self.commands, self.engine)
            )
        };
        smelt_test_support::wait::finish("the run to end", run).await;
        let code = self.session.exit_status().map_or(0, |status| status.code);
        drop(self.session);
        let mut all = Vec::new();
        while let Some(report) = received.recv().await {
            all.push(report);
        }
        (all, code)
    }
}

/// The turn that the session asks the engine for.
async fn started(commands: &mut UnboundedReceiver<UiCommand>) -> u64 {
    loop {
        match commands.recv().await {
            Some(UiCommand::StartTurn(turn)) => return turn.turn_id,
            Some(_) => {}
            None => panic!("no turn started"),
        }
    }
}

fn complete(turn_id: u64) -> EngineEvent {
    EngineEvent::Turn(TurnEvent::TurnComplete {
        turn_id,
        history: None,
        meta: None,
    })
}

#[tokio::test(flavor = "current_thread")]
async fn a_run_hears_of_agents_but_not_of_what_their_engine_asks() {
    let output = |event| EngineEvent::AgentOutput {
        session_id: "parent".into(),
        agent_id: "child".into(),
        generation: 1,
        event: Box::new(event),
    };
    let (reports, code) = headless("")
        .run("go", async |mut commands, engine| {
            let turn = started(&mut commands).await;
            let asked = EngineEvent::ToolDispatch {
                request_id: 9,
                invocation_id: InvocationId::new(9),
                call_id: "call".into(),
                tool_name: "read_file".into(),
                args: HashMap::new(),
            };
            let said = EngineEvent::Turn(TurnEvent::Text {
                content: "said".into(),
            });
            for event in [output(asked), output(said), complete(turn)] {
                engine.send(event).unwrap();
            }
        })
        .await;
    assert_eq!(code, 0);
    let events: Vec<_> = reports
        .iter()
        .filter_map(|report| match report {
            Report::Event(event) => Some(event.as_ref()),
            _ => None,
        })
        .collect();
    let [EngineEvent::AgentOutput { event, .. }, EngineEvent::Turn(TurnEvent::TurnComplete { .. })] =
        events[..]
    else {
        panic!("unexpected events: {events:?}");
    };
    assert!(matches!(**event, EngineEvent::Turn(TurnEvent::Text { .. })));
}

#[tokio::test(flavor = "current_thread")]
async fn a_run_fails_when_the_engine_stops_during_the_turn() {
    let (reports, code) = headless("")
        .run("go", async |mut commands, engine| {
            started(&mut commands).await;
            drop(engine);
        })
        .await;
    assert_eq!(code, 3);
    assert!(reports.iter().any(|report| matches!(
        report,
        Report::Notice(notice) if notice.notice.body == "the engine stopped during the turn"
    )));
}

#[tokio::test(flavor = "current_thread")]
async fn a_background_session_is_ready_only_if_it_launched_with_what_was_chosen() {
    let launch = async |model: Option<&str>, lua: &str| {
        let mut session = headless(lua).session;
        session.core.startup_overrides.model = model.map(Into::into);
        session.record_status_updates();
        let options = RunOptions {
            http_client: smelt_llm::http_client(),
            resume: None,
            initial_message: None,
            stay: Stay::Background(Some(std::time::Duration::ZERO)),
            handoff: None,
        };
        smelt_test_support::wait::finish("the session to end", session.run(options)).await;
        let code = session.exit_status().map_or(0, |status| status.code);
        let ready: Vec<_> = session.status_updates().iter().map(|it| it.ready).collect();
        assert!(!ready.is_empty());
        (code, ready)
    };

    // It stays ready while it ends.
    let (code, ready) = launch(Some("test/model"), "").await;
    assert_eq!(code, 0);
    assert!(ready.iter().all(|ready| *ready), "{ready:?}");

    let missing_default = "smelt.defaults.model = 'test/missing'";
    for (model, lua) in [(Some("test/missing"), ""), (None, missing_default)] {
        let (code, ready) = launch(model, lua).await;
        assert_eq!(code, 1, "{model:?}");
        assert!(ready.iter().all(|ready| !ready), "{model:?}: {ready:?}");
    }
}

#[test]
fn a_tool_that_needs_a_ui_is_denied_and_does_not_run_without_one() {
    let _runtime = crate::testing::enter_runtime();
    let Fixture {
        mut session,
        mut commands,
        ..
    } = headless("");
    session.with_lua(|lua| {
        let register = r#"
            smelt.tools.register({
                name = "ui_only",
                description = "needs a UI",
                parameters = { type = "object", properties = {} },
                headless = false,
                execute = function() return "ok" end,
            })
        "#;
        lua.lua.load(register).exec().unwrap();
    });
    let call = InvocationId::new(7);
    session.evaluate_tool(
        7,
        call,
        "ui_only".into(),
        HashMap::new(),
        AgentMode::default(),
    );
    let Ok(UiCommand::ToolEvaluationResponse { evaluation, .. }) = commands.try_recv() else {
        panic!("the tool was not evaluated");
    };
    assert_eq!(evaluation.decision, protocol::Decision::Deny);

    session.dispatch_tool(8, call, "call".into(), "ui_only".into(), HashMap::new());
    let Ok(UiCommand::ToolResult { outcome, .. }) = commands.try_recv() else {
        panic!("the call has no result");
    };
    assert!(outcome.is_error);
    assert!(
        outcome.content.contains("not available in this session"),
        "{}",
        outcome.content
    );
}

/// `smelt.tools.call` gives a running Lua tool the result of an MCP tool, an
/// error for an unknown one, and cancels the call on the server with the tool.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn a_lua_tool_calls_mcp_tools() {
    let root = tempfile::tempdir().unwrap();
    let log = root.path().join("server.log");
    // Answers the handshake and the first call, then records what follows.
    let script = r#"
        read -r _; printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"sh","version":"1"}}}'
        read -r _
        read -r _; printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}}'
        read -r call; printf '%s\n' "$call" >> "$0"
        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"echoed"}]}}'
        cat >> "$0"
    "#;
    let config = format!(
        r#"
        smelt.mcp.register("sh", {{ command = {{ "sh", "-c", [=[{script}]=], "{log}" }} }})
        smelt.tools.register({{
            name = "caller",
            description = "calls another tool",
            parameters = {{ type = "object", properties = {{}} }},
            execute = function(args, ctx)
                local result = smelt.tools.call(args.tool, {{ text = "hi" }})
                return {{ content = "done", metadata = {{ result = result }} }}
            end,
        }})
        "#,
        log = log.display()
    );
    let logged = async |expected: &str| {
        while !std::fs::read_to_string(&log).is_ok_and(|text| text.contains(expected)) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    let (_, code) = headless(&config)
        .run("go", async |mut commands, engine| {
            let turn_id = started(&mut commands).await;
            let call = |id: u64, tool: &str| {
                let dispatch = EngineEvent::ToolDispatch {
                    request_id: id,
                    invocation_id: InvocationId::new(id),
                    call_id: format!("call-{id}"),
                    tool_name: "caller".into(),
                    args: HashMap::from([("tool".into(), tool.into())]),
                };
                engine.send(dispatch).unwrap();
            };
            let mut result = async || loop {
                if let Some(UiCommand::ToolResult { outcome, .. }) = commands.recv().await {
                    return outcome.metadata.unwrap()["result"].take();
                }
            };
            call(1, "sh_echo");
            assert_eq!(
                result().await,
                serde_json::json!({"content": "echoed", "is_error": false})
            );
            logged(r#""arguments":{"text":"hi"}"#).await;

            call(2, "sh_missing");
            assert_eq!(
                result().await,
                serde_json::json!({"content": "tool not found: sh_missing", "is_error": true})
            );

            call(3, "sh_echo");
            logged(r#""id":3"#).await;
            let cancel = EngineEvent::ToolExecutionCancelled {
                turn_id,
                invocation_id: InvocationId::new(3),
            };
            engine.send(cancel).unwrap();
            logged("notifications/cancelled").await;
            engine.send(complete(turn_id)).unwrap();
        })
        .await;
    assert_eq!(code, 0);
}

#[tokio::test(flavor = "current_thread")]
async fn the_notebook_tool_edits_without_a_ui() {
    let session = headless("require('smelt.plugins.notebook')");
    let notebook = session.root.path().join("cwd/analysis.ipynb");
    let cell = serde_json::json!({
        "cell_type": "code",
        "id": "first",
        "metadata": {},
        "execution_count": null,
        "outputs": [],
        "source": ["print('before')\n"],
    });
    let saved = serde_json::json!({
        "nbformat": 4,
        "nbformat_minor": 5,
        "metadata": {},
        "cells": [cell],
    });
    std::fs::write(&notebook, saved.to_string()).unwrap();
    let path = notebook.to_str().unwrap().to_owned();
    // An edit needs the file read first.
    let calls = [
        ("read_file", serde_json::json!({ "file_path": path })),
        (
            "edit_notebook",
            serde_json::json!({
                "notebook_path": path,
                "cell_number": 0,
                "edit_mode": "replace",
                "new_source": "print('after')",
            }),
        ),
    ];
    let edited = std::cell::Cell::new(None);
    let (_, code) = session
        .run("go", async |mut commands, engine| {
            let turn = started(&mut commands).await;
            for (id, (tool, args)) in (1..).zip(calls) {
                let dispatch = EngineEvent::ToolDispatch {
                    request_id: id,
                    invocation_id: InvocationId::new(id),
                    call_id: format!("call-{id}"),
                    tool_name: tool.into(),
                    args: serde_json::from_value(args).unwrap(),
                };
                engine.send(dispatch).unwrap();
                let outcome = loop {
                    if let Some(UiCommand::ToolResult { outcome, .. }) = commands.recv().await {
                        break outcome;
                    }
                };
                assert!(!outcome.is_error, "{tool}: {}", outcome.content);
            }
            edited.set(std::fs::read(&notebook).ok());
            engine.send(complete(turn)).unwrap();
        })
        .await;
    assert_eq!(code, 0);
    let edited: serde_json::Value = serde_json::from_slice(&edited.take().unwrap()).unwrap();
    assert_eq!(
        edited["cells"][0]["source"],
        serde_json::json!(["print('after')"])
    );
}
