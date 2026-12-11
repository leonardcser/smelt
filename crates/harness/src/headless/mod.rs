//! Headless frontend (`smelt --headless`): one prompt, its output on stdout
//! and stderr.

use protocol::TurnEvent;
use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::Arc;

use protocol::{Content, EngineEvent};

mod sink;

use crate::runner::{Approval, ApprovalPrompt, Client, ClientInput, Runner, TurnEnd};
pub use sink::{ColorMode, HeadlessSink, OutputFormat};
use smelt_core::messages::MessageKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadlessExit {
    Success,
    Error,
    TurnError,
    Interrupted,
    Command(i32),
}

impl HeadlessExit {
    pub fn code(self) -> i32 {
        match self {
            Self::Success => 0,
            Self::Error => 1,
            Self::TurnError => 3,
            Self::Interrupted => 130,
            Self::Command(code) => code,
        }
    }
}

pub type HeadlessApp = Runner<HeadlessClient>;

/// Prints a run: JSON events, or text with the answer at the end.
pub struct HeadlessClient {
    pub(crate) sink: HeadlessSink,
    cancel: Arc<tokio::sync::Notify>,
    final_message: String,
    draft_text_start: usize,
    total_usage: protocol::TokenUsage,
    last_tps: Option<f64>,
    total_cost: f64,
    /// Name, summary and output lines of each running tool.
    pending_tools: HashMap<protocol::InvocationId, (String, String, Vec<String>)>,
}

impl HeadlessClient {
    /// A client the run stops for once `cancel` is notified.
    pub fn new(sink: HeadlessSink, cancel: Arc<tokio::sync::Notify>) -> Self {
        Self {
            sink,
            cancel,
            final_message: String::new(),
            draft_text_start: 0,
            total_usage: protocol::TokenUsage::default(),
            last_tps: None,
            total_cost: 0.0,
            pending_tools: HashMap::new(),
        }
    }

    /// Prints the usage summary and the answer, in text mode.
    fn finish(&mut self) {
        if self.sink.format != OutputFormat::Text {
            return;
        }
        self.sink
            .log_token_usage(&self.total_usage, self.last_tps, self.total_cost);
        let message = &self.final_message;
        if message.is_empty() {
            return;
        }
        use std::io::IsTerminal;
        if io::stdout().is_terminal() && io::stderr().is_terminal() {
            // Both TTY: print to stderr so the answer appears after tool output.
            eprintln!();
            eprint!("{message}");
            if !message.ends_with('\n') {
                eprintln!();
            }
        } else {
            print!("{message}");
            if !message.ends_with('\n') {
                println!();
            }
            let _ = io::stdout().flush();
        }
    }
}

impl Client for HeadlessClient {
    fn engine_event(&mut self, event: &EngineEvent) {
        if self.sink.format == OutputFormat::Json {
            self.sink.emit_json(event);
        }
    }

    fn event(&mut self, event: &EngineEvent) {
        let text = self.sink.format == OutputFormat::Text;
        match event {
            EngineEvent::Turn(TurnEvent::Reasoning { content, .. }) if text => {
                self.sink.log_thinking(content);
            }
            EngineEvent::Turn(TurnEvent::ResponseDraftAccepted) => {
                self.draft_text_start = self.final_message.len();
            }
            EngineEvent::Turn(TurnEvent::ResponseDraftRejected) => {
                let end = self.final_message.len();
                smelt_text::replace_range(&mut self.final_message, self.draft_text_start..end, "");
            }
            EngineEvent::Turn(TurnEvent::TextDelta { delta }) => {
                self.final_message.push_str(delta);
            }
            EngineEvent::Turn(TurnEvent::Text { content }) => {
                self.final_message = content.clone();
            }
            EngineEvent::Turn(TurnEvent::ToolStarted {
                invocation_id,
                tool_name,
                args,
                ..
            }) => {
                let mut arg_keys: Vec<String> = args.keys().cloned().collect();
                arg_keys.sort();
                let summary = format!("{tool_name}({})", arg_keys.join(", "));
                self.pending_tools
                    .insert(*invocation_id, (tool_name.clone(), summary, Vec::new()));
            }
            EngineEvent::Turn(TurnEvent::ToolOutput {
                invocation_id,
                line,
                ..
            }) if text && self.sink.verbose => {
                if let Some((_, _, output)) = self.pending_tools.get_mut(invocation_id) {
                    output.push(line.clone());
                }
            }
            EngineEvent::Turn(TurnEvent::ToolFinished {
                invocation_id,
                result,
                elapsed_ms,
                ..
            }) => {
                let (name, summary, output) =
                    self.pending_tools.remove(invocation_id).unwrap_or_default();
                if text {
                    let display_output = if !self.sink.verbose {
                        String::new()
                    } else if result.is_error {
                        result.content.clone()
                    } else {
                        output.join("\n")
                    };
                    self.sink.log_tool(
                        &name,
                        &summary,
                        &display_output,
                        result.is_error,
                        *elapsed_ms,
                    );
                }
            }
            EngineEvent::Turn(TurnEvent::TokenUsage {
                usage,
                tokens_per_sec,
                cost_usd,
                ..
            }) => {
                self.total_cost += cost_usd.unwrap_or(0.0);
                self.total_usage.accumulate(usage);
                self.last_tps = tokens_per_sec.or(self.last_tps);
            }
            EngineEvent::Turn(TurnEvent::Retrying { delay_ms, attempt }) if text => {
                self.sink.log_retry(*attempt, *delay_ms);
            }
            EngineEvent::RequestAuditError { message }
            | EngineEvent::TurnPreparationError { message, .. }
            | EngineEvent::Turn(TurnEvent::TurnError { message, .. })
                if text =>
            {
                self.sink.log_error(message);
            }
            _ => {}
        }
    }

    fn ask_approval(&mut self, prompt: &ApprovalPrompt<'_>) -> Option<Approval> {
        Some(Approval {
            approved: false,
            for_session: false,
            message: Some(format!(
                "`{}` needs approval in this mode, and a headless run cannot ask",
                prompt.tool_name
            )),
        })
    }

    fn notice(&mut self, kind: MessageKind, body: &str) {
        self.sink.log_notice(kind, body);
    }

    fn warn(&mut self, message: &str) {
        self.sink.log_notice(MessageKind::Warning, message);
    }

    fn turn_error(&mut self, message: &str) {
        if self.sink.format == OutputFormat::Json {
            self.sink
                .emit_json(&EngineEvent::Turn(TurnEvent::TurnError {
                    message: message.into(),
                    kind: None,
                    retry_at_ms: None,
                }));
        } else {
            self.sink.log_error(message);
        }
    }

    async fn input(&mut self) -> ClientInput {
        self.cancel.notified().await;
        ClientInput::Cancel
    }
}

impl Runner<HeadlessClient> {
    /// Gives MCP servers the startup limit to list their tools, and warns
    /// about those that did not.
    async fn wait_for_mcp_tools(&mut self) {
        let Some(manager) = self.core.mcp.clone() else {
            return;
        };
        let readiness = manager
            .wait_until_ready(smelt_mcp::STARTUP_DISCOVERY_WAIT)
            .await;
        if let Some(warning) = manager.unavailable_warning(readiness) {
            self.client.warn(&warning);
        }
    }

    /// Runs `message` - a prompt, or a `!` shell command - then closes the
    /// session and prints the answer.
    pub async fn run_oneshot(&mut self, message: String) -> HeadlessExit {
        let trimmed = smelt_text::trim_whitespace(&message);

        if let Some(cmd) = trimmed.strip_prefix('!') {
            let cmd = smelt_text::trim_whitespace(cmd);
            if cmd.is_empty() {
                return HeadlessExit::Success;
            }
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .current_dir(self.core.env.cwd())
                .output();
            return match output {
                Ok(output) => {
                    let _ = io::stdout().write_all(&output.stdout);
                    let _ = io::stderr().write_all(&output.stderr);
                    let _ = io::stdout().flush();
                    let _ = io::stderr().flush();
                    match output.status.code() {
                        Some(0) => HeadlessExit::Success,
                        Some(code) => HeadlessExit::Command(code),
                        None => HeadlessExit::Error,
                    }
                }
                Err(error) => {
                    eprintln!("error: {error}");
                    HeadlessExit::Error
                }
            };
        }

        if smelt_core::commands::command_name(trimmed).is_some() {
            eprintln!("\"{}\" requires interactive mode", trimmed);
            return HeadlessExit::Error;
        }

        self.wait_for_mcp_tools().await;
        if !self.is_ephemeral() {
            let id = self.session_id().to_owned();
            self.client.sink.report_session(&id);
        }
        let cwd = self.core.env.cwd().to_string_lossy().into_owned();
        let content = smelt_core::file_ref::expand_at_file_refs(&message, &cwd, &self.core.files);
        let mut exit = match self.run_turn(Content::text(content)).await {
            TurnEnd::Completed => HeadlessExit::Success,
            TurnEnd::Interrupted => HeadlessExit::Interrupted,
            TurnEnd::NotStarted => HeadlessExit::Error,
            TurnEnd::Failed => HeadlessExit::TurnError,
        };
        if let Err(error) = self.close().await {
            self.client
                .turn_error(&format!("session not saved: {error}"));
            if exit == HeadlessExit::Success {
                exit = HeadlessExit::Error;
            }
        }
        self.client.finish();
        if exit == HeadlessExit::Interrupted {
            let _ = io::stderr().flush();
        }
        exit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_host::SessionFrontend;
    use protocol::UiCommand;
    use smelt_core::runtime::Core;
    use smelt_core::{config, FrontendKind, RuntimeState, StartupOverrides};
    use smelt_session::SessionPersistence;

    fn runtime_state(tool_calling: bool) -> RuntimeState {
        let config = config::Config {
            providers: vec![config::ProviderConfig {
                name: Some("test".into()),
                provider_type: Some("openai".into()),
                api_base: Some("http://example.invalid".into()),
                api_key_env: None,
                models: vec![protocol::ModelConfig {
                    name: Some("test-model".into()),
                    tool_calling: Some(tool_calling),
                    ..Default::default()
                }],
                agent: None,
            }],
            ..Default::default()
        };
        let models = config.resolve_models();
        smelt_core::resolve_runtime(smelt_core::RuntimeInputs {
            config: &config,
            startup: &StartupOverrides::default(),
            available_models: &models,
            registered_modes: &[],
            selections: &smelt_core::RuntimeSelections::default(),
            previous: None,
            headless: true,
        })
        .unwrap()
    }

    /// A runtime without the bundled plugins, so the compact plugin is off.
    fn bare_lua() -> smelt_core::lua::LuaRuntime {
        let lua = smelt_core::lua::LuaRuntime::new();
        lua.shared()
            .disabled_modules
            .lock()
            .unwrap()
            .insert("smelt.plugins.compact".into());
        lua
    }

    fn lua_with_probe_tools() -> smelt_core::lua::LuaRuntime {
        let lua = bare_lua();
        lua.lua
            .load(
                r#"
                smelt.tools.register({
                    name = "headless_probe",
                    description = "test tool",
                    parameters = { type = "object", properties = {} },
                    execute = function(args) return "ok" end,
                })
                smelt.tools.register({
                    name = "ui_only_probe",
                    description = "ui only",
                    parameters = { type = "object", properties = {} },
                    headless = false,
                    execute = function(args) return "ok" end,
                })
                "#,
            )
            .exec()
            .unwrap();
        lua
    }

    fn test_core(
        config: RuntimeState,
        engine: engine::EngineHandle,
        clock: Arc<dyn protocol::clock::Clock>,
        env: &Arc<engine::env::RuntimeEnv>,
    ) -> Core {
        Core::new(
            config,
            engine,
            clock,
            Arc::clone(env),
            smelt_core::CoreOptions::new(
                FrontendKind::Headless,
                smelt_worktree::project_context(&env.cwd(), None),
                smelt_core::prompt_inputs::PromptInputs::for_runtime(env),
            ),
        )
    }

    fn headless_app(tool_calling: bool) -> HeadlessApp {
        headless_app_with_cmd_rx(tool_calling).0
    }

    fn headless_app_with_cmd_rx(
        tool_calling: bool,
    ) -> (HeadlessApp, tokio::sync::mpsc::UnboundedReceiver<UiCommand>) {
        let (engine, cmd_rx, _event_tx) = engine::EngineHandle::for_test();
        let clock: Arc<dyn protocol::clock::Clock> = Arc::new(protocol::clock::RealClock);
        let env = Arc::new(engine::env::RuntimeEnv::snapshot());
        let core = test_core(runtime_state(tool_calling), engine, clock, &env);
        let lua = if tool_calling {
            lua_with_probe_tools()
        } else {
            bare_lua()
        };
        (
            HeadlessApp::new(
                core,
                HeadlessClient::new(
                    HeadlessSink::new(OutputFormat::Json, ColorMode::Never, false),
                    Arc::new(tokio::sync::Notify::new()),
                ),
                lua,
                SessionPersistence::ephemeral().unwrap(),
            ),
            cmd_rx,
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ephemeral_session_artifacts_are_writable_at_read_access() {
        let app = headless_app(false);
        let plan = app.session.artifact_dir().join("plan.md");
        let rules = app.core.permissions.rules(Vec::new());
        assert_eq!(
            rules.need(&plan, smelt_core::permissions::Intent::Write),
            Some(protocol::Access::Read)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn headless_approval_requests_follow_the_policy_recheck() {
        let (mut app, mut commands) = headless_app_with_cmd_rx(true);
        let mut decide = |access| {
            app.handle_control_event(&EngineEvent::RequestPermission {
                request_id: 7,
                invocation_id: protocol::InvocationId::new(7),
                call_id: "call".into(),
                tool_name: "headless_probe".into(),
                provider: None,
                native: None,
                args: HashMap::new(),
                called_at_ms: 0,
                summary: Default::default(),
                access,
            });
            match commands.try_recv() {
                Ok(UiCommand::PermissionDecision { approved, .. }) => approved,
                other => panic!("expected a permission decision, got {other:?}"),
            }
        };
        assert!(decide(protocol::Access::Read));
        assert!(!decide(protocol::Access::Write));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn headless_notebook_preparation_retains_preview_and_rejects_newer_read() {
        let (mut app, mut commands) = headless_app_with_cmd_rx(true);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("prepared.ipynb");
        let raw = serde_json::json!({ "nbformat": 4, "nbformat_minor": 5, "metadata": {},
            "cells": [{ "cell_type": "code", "id": "cell", "metadata": {},
                "source": ["PROBE_OLD\n"], "execution_count": null, "outputs": [] }] })
        .to_string();
        std::fs::write(&path, &raw).unwrap();
        let path = path.to_str().unwrap();
        app.core.files.record_read(path, raw.clone(), (0, 1));
        let mtime = smelt_tools::fs::file_mtime_ms(path).unwrap();
        let lua = &app.lua;
        lua.lua
            .load(include_str!(
                "../../../../runtime/lua/smelt/plugins/notebook.lua"
            ))
            .set_environment(smelt_core::lua::module::bundled_chunk_environment(&lua.lua).unwrap())
            .exec()
            .unwrap();
        let args = HashMap::from([
            ("notebook_path".into(), serde_json::json!(path)),
            ("cell_number".into(), serde_json::json!(0)),
            ("new_source".into(), serde_json::json!("PROBE_NEW\n")),
        ]);
        let invocation = protocol::InvocationId::new(91);
        crate::session_host::tools::evaluate(
            &mut app,
            91,
            invocation,
            "edit_notebook".into(),
            args.clone(),
            protocol::AgentMode::default(),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            app.drive_lua();
            if let Ok(UiCommand::ToolEvaluationResponse { evaluation, .. }) = commands.try_recv() {
                assert!(
                    evaluation.metadata.preflight_error.is_none(),
                    "{:?}",
                    evaluation.metadata
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "notebook preparation stalled"
            );
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        let updated = raw.replace("PROBE_OLD", "EXTERNAL_CHANGE");
        std::fs::write(path, &updated).unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_millis(mtime + 2000),
            ))
            .unwrap();
        app.core.files.record_read(path, updated.clone(), (0, 1));
        let preview = app
            .lua
            .tool_preview_output("edit_notebook", &args, Some(invocation))
            .unwrap();
        assert!(preview
            .content_fields
            .iter()
            .any(|field| field.name == "old_source" && field.content.contains("PROBE_OLD")));
        crate::session_host::tools::dispatch(
            &mut app,
            92,
            invocation,
            "notebook-call".into(),
            "edit_notebook".into(),
            args.clone(),
        );
        loop {
            app.drive_lua();
            if let Ok(UiCommand::ToolResult {
                content, is_error, ..
            }) = commands.try_recv()
            {
                assert!(is_error);
                assert!(
                    content.contains("changed since edit preparation"),
                    "{content}"
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "notebook execution stalled"
            );
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(std::fs::read_to_string(path).unwrap(), updated);
        assert!(app
            .lua
            .tool_preview_output("edit_notebook", &args, Some(invocation))
            .is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn headless_startup_dispatches_complete_target_and_request_config() {
        let (engine, mut cmd_rx, event_tx) = engine::EngineHandle::for_test();
        let clock: Arc<dyn protocol::clock::Clock> = Arc::new(protocol::clock::RealClock);
        let env = Arc::new(engine::env::RuntimeEnv::snapshot());
        let mut config = runtime_state(false);
        let active = config.active_model_mut().unwrap();
        active.config.max_tokens = Some(3210);
        config.settings.cache_ttl_long = true;
        let core = test_core(config, engine, Arc::clone(&clock), &env);
        let mut app = HeadlessApp::new(
            core,
            HeadlessClient::new(
                HeadlessSink::new(OutputFormat::Text, ColorMode::Never, false),
                Arc::new(tokio::sync::Notify::new()),
            ),
            bare_lua(),
            SessionPersistence::ephemeral().unwrap(),
        );

        let assert_request = async move {
            let command = cmd_rx.recv().await.expect("headless StartTurn");
            let UiCommand::StartTurn(payload) = command else {
                panic!("expected StartTurn");
            };
            assert_eq!(payload.model_target.model, "test-model");
            assert_eq!(payload.model_target.api_base, "http://example.invalid");
            assert_eq!(payload.model_target.provider_type, "openai");
            assert_eq!(payload.model_target.config.max_tokens, Some(3210));
            assert_eq!(payload.model_target.config.tool_calling, Some(false));
            assert!(payload.request_config.cache_ttl_long);
            event_tx
                .send(EngineEvent::Turn(TurnEvent::TurnComplete {
                    turn_id: 1,
                    history: None,
                    meta: None,
                }))
                .unwrap();
        };

        tokio::join!(app.run_oneshot("hello".into()), assert_request);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn headless_turn_fails_when_engine_disconnects() {
        let (mut app, mut cmd_rx) = headless_app_with_cmd_rx(false);
        let turn = app.run_oneshot("hello".into());
        let disconnect = async move {
            assert!(matches!(cmd_rx.recv().await, Some(UiCommand::StartTurn(_))));
            drop(cmd_rx);
        };

        let (outcome, ()) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(turn, disconnect)
        })
        .await
        .expect("headless turn should not hang after engine disconnect");

        assert_eq!(outcome, HeadlessExit::TurnError);
    }

    #[test]
    fn headless_tool_defs_hold_the_registry_and_filter_by_visibility() {
        let registry = headless_app(true).project_context().tools;
        assert!(registry
            .iter()
            .any(|tool| tool.name == "headless_probe" && tool.headless));
        assert!(registry
            .iter()
            .any(|tool| tool.name == "ui_only_probe" && !tool.headless));
        let available: Vec<_> = registry
            .iter()
            .filter(|tool| protocol::ToolVisibility::Headless.includes(tool.headless))
            .collect();
        assert!(available.iter().any(|tool| tool.name == "headless_probe"));
        assert!(!available.iter().any(|tool| tool.name == "ui_only_probe"));
    }

    #[test]
    fn headless_denies_ui_only_tool_evaluation() {
        let (mut app, mut cmd_rx) = headless_app_with_cmd_rx(true);
        crate::session_host::tools::evaluate(
            &mut app,
            7,
            protocol::InvocationId::new(7),
            "ui_only_probe".into(),
            HashMap::new(),
            protocol::AgentMode::default(),
        );

        match cmd_rx.try_recv().unwrap() {
            UiCommand::ToolEvaluationResponse {
                request_id,
                evaluation,
            } => {
                assert_eq!(request_id, 7);
                assert_eq!(evaluation.decision, protocol::Decision::Deny);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn headless_rejects_ui_only_tool_dispatch() {
        let (mut app, mut cmd_rx) = headless_app_with_cmd_rx(true);
        crate::session_host::tools::dispatch(
            &mut app,
            7,
            protocol::InvocationId::new(1),
            "call-1".into(),
            "ui_only_probe".into(),
            HashMap::new(),
        );

        match cmd_rx.try_recv().unwrap() {
            UiCommand::ToolResult {
                request_id,
                call_id,
                content,
                is_error,
                ..
            } => {
                assert_eq!(request_id, 7);
                assert_eq!(call_id, "call-1");
                assert!(is_error);
                assert!(content.contains("not available without a terminal"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    /// A headless app saving to a store under `root`, and the engine side of it.
    fn saving_headless_app(
        root: &std::path::Path,
    ) -> (
        HeadlessApp,
        tokio::sync::mpsc::UnboundedReceiver<UiCommand>,
        engine::EngineOutputInjector,
    ) {
        let (engine, cmd_rx, event_tx) = engine::EngineHandle::for_test();
        let env = Arc::new(engine::env::RuntimeEnv::snapshot());
        let mut core = test_core(
            runtime_state(false),
            engine,
            Arc::new(protocol::clock::RealClock),
            &env,
        );
        core.sessions = smelt_session::SessionStorage::new(root.to_path_buf());
        let app = HeadlessApp::new(
            core,
            HeadlessClient::new(
                HeadlessSink::new(OutputFormat::Json, ColorMode::Never, false),
                Arc::new(tokio::sync::Notify::new()),
            ),
            bare_lua(),
            SessionPersistence::Persistent,
        );
        (app, cmd_rx, event_tx)
    }

    /// Answers one turn with `reply`, returning the history the turn started from.
    async fn answer_turn(
        cmd_rx: &mut tokio::sync::mpsc::UnboundedReceiver<UiCommand>,
        event_tx: &engine::EngineOutputInjector,
        prompt: &str,
        reply: &str,
    ) -> Vec<protocol::HistoryItem> {
        let Some(UiCommand::StartTurn(payload)) = cmd_rx.recv().await else {
            panic!("expected StartTurn");
        };
        let history = payload
            .history
            .items()
            .expect("history items")
            .items
            .clone();
        let first_index = history.len();
        event_tx
            .send(EngineEvent::Turn(TurnEvent::HistoryAppended {
                turn_id: payload.turn_id,
                delta: protocol::CanonicalHistoryDelta::new(
                    first_index,
                    vec![
                        protocol::HistoryItem::user(Content::text(prompt)),
                        protocol::HistoryItem::assistant(protocol::AssistantStep::terminal(
                            Some(Content::text(reply)),
                            None,
                            Vec::new(),
                        )),
                    ],
                ),
            }))
            .unwrap();
        event_tx
            .send(EngineEvent::Turn(TurnEvent::TurnComplete {
                turn_id: payload.turn_id,
                history: None,
                meta: None,
            }))
            .unwrap();
        history
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lua_turn_events_fire_in_order() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx, event_tx) = saving_headless_app(root.path());
        let lua = app.lua.execution();
        app.lend(|| {
            lua.lua
                .load(
                    r#"
                    seen = {}
                    smelt.events.on({ "turn_start", "turn_complete", "turn_end" }, function(_, name)
                        table.insert(seen, name)
                    end)
                    "#,
                )
                .exec()
        })
        .unwrap();

        let (end, _) = tokio::join!(
            app.run_turn(Content::text("hello")),
            answer_turn(&mut cmd_rx, &event_tx, "hello", "hi"),
        );

        assert_eq!(end, TurnEnd::Completed);
        let seen: Vec<String> = lua.lua.globals().get("seen").unwrap();
        assert_eq!(seen, ["turn_start", "turn_complete", "turn_end"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn interrupted_turn_keeps_the_history_it_reports_on_completion() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx, event_tx) = saving_headless_app(root.path());
        let reported = vec![protocol::HistoryItem::user(Content::text("hello"))];
        let engine = async {
            let Some(UiCommand::StartTurn(payload)) = cmd_rx.recv().await else {
                panic!("expected StartTurn");
            };
            let first_index = payload.history.items().expect("history items").items.len();
            event_tx
                .send(EngineEvent::Turn(TurnEvent::TurnComplete {
                    turn_id: payload.turn_id,
                    history: Some(protocol::CanonicalHistoryDelta::new(
                        first_index,
                        reported.clone(),
                    )),
                    meta: Some(protocol::TurnMeta {
                        elapsed_ms: 0,
                        avg_tps: None,
                        display_tps: None,
                        interrupted: true,
                    }),
                }))
                .unwrap();
            first_index
        };

        let (end, first_index) = tokio::join!(app.run_turn(Content::text("hello")), engine);

        assert_eq!(end, TurnEnd::Interrupted);
        assert_eq!(app.history().unwrap()[first_index..], reported[..]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn headless_run_saves_a_session_a_later_run_resumes() {
        let root = tempfile::tempdir().unwrap();

        let (mut first, mut cmd_rx, event_tx) = saving_headless_app(root.path());
        let (exit, _) = tokio::join!(
            first.run_oneshot("first".into()),
            answer_turn(&mut cmd_rx, &event_tx, "first", "one"),
        );
        assert_eq!(exit, HeadlessExit::Success);
        let id = first.session_id().to_owned();
        let saved = smelt_session::SessionStorage::new(root.path().to_path_buf())
            .load_full(&id)
            .unwrap();
        assert_eq!(saved.history.len(), 3, "cwd note, prompt and reply");

        let (mut second, mut cmd_rx, event_tx) = saving_headless_app(root.path());
        second.resume(&id).unwrap();
        let (exit, resumed_history) = tokio::join!(
            second.run_oneshot("second".into()),
            answer_turn(&mut cmd_rx, &event_tx, "second", "two"),
        );
        assert_eq!(exit, HeadlessExit::Success);
        assert_eq!(
            resumed_history.len(),
            3,
            "the first run; the cwd is unchanged"
        );
        let saved = smelt_session::SessionStorage::new(root.path().to_path_buf())
            .load_full(&id)
            .unwrap();
        assert_eq!(saved.history.len(), 5);
    }
}
