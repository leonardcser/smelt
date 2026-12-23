use crate::EngineConfig;
use futures_util::future::BoxFuture;
use protocol::{
    AskReply, AskTask, Content, EngineEvent, Message, ModelError, TurnEvent, UiCommand,
};
use smelt_kernel::Tools;
use smelt_llm::AgentKind;
use smelt_llm::CancellationToken;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_request_id() -> u64 {
    NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
}

/// Main engine task. Runs in a tokio::spawn and processes commands/events.
pub(crate) async fn engine_task(
    mut config: EngineConfig,
    mcp_tools: Box<dyn smelt_kernel::Tools>,
    mut cmd_rx: mpsc::UnboundedReceiver<UiCommand>,
    event_tx: crate::EngineEventSender,
    host_tx: crate::HostCallSender,
) {
    // Some openai-compatible endpoints gate on User-Agent (e.g. api.kimi.com).
    // Per-request header() calls (Copilot, Codex) still override this.
    let client = smelt_llm::http_client_builder()
        .user_agent(concat!("smelt/", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_else(|_| smelt_llm::http_client());
    if config.transport.is_none() {
        smelt_llm::catalog::init(Some(smelt_paths::cache_dir().join("web")), client.clone());
    }

    let _ = event_tx.send(EngineEvent::Ready);

    let mut background = BackgroundTasks::default();
    let mut pending_command = None;

    loop {
        if background.turn.is_cancelled() {
            background.turn = CancellationToken::new();
        }
        let cmd = match pending_command.take() {
            Some(cmd) => cmd,
            None => match cmd_rx.recv().await {
                Some(cmd) => cmd,
                None => break,
            },
        };
        match cmd {
            UiCommand::StartTurn(payload) => {
                if let Some(agent) = crate::external::agent_of(&payload) {
                    crate::external::run_session(
                        agent,
                        &mut config,
                        mcp_tools.as_ref(),
                        *payload,
                        &mut cmd_rx,
                        &event_tx,
                        &host_tx,
                        &client,
                        &background,
                        &mut pending_command,
                    )
                    .await;
                    continue;
                }
                crate::turn::run(
                    *payload,
                    &mut config,
                    mcp_tools.as_ref(),
                    &mut cmd_rx,
                    &event_tx,
                    &host_tx,
                    &client,
                    &background,
                )
                .await;
            }
            UiCommand::SetTurnModel { .. } => {}
            UiCommand::UpdateAgentProjectContext(context) => {
                config.install_project_context(&context);
            }
            UiCommand::SetMode { .. } => {}
            UiCommand::SetFastMode { .. } => {}
            UiCommand::Cancel => {
                background.turn.cancel();
            }
            other => {
                let ctx = BackgroundCtx {
                    config: &config,
                    http_client: &client,
                    mcp_tools: &*mcp_tools,
                    event_tx: &event_tx,
                    host_tx: &host_tx,
                    background: &background,
                };
                let _ = dispatch_background_cmd(other, &ctx);
            }
        }
    }

    let _ = event_tx.send(EngineEvent::Shutdown { reason: None });
}

/// Requests that run next to the turn. They end with it, except a speculative
/// summary, which can still be useful then: a newer one, or its owner on rewind,
/// unload or session change, ends it.
#[derive(Default)]
pub(crate) struct BackgroundTasks {
    pub turn: CancellationToken,
    asks: Arc<Mutex<HashMap<u64, CancellationToken>>>,
    summary: Mutex<Option<u64>>,
}

impl BackgroundTasks {
    fn start_ask(&self, id: u64, speculative: bool) -> CancellationToken {
        let token = if speculative {
            if let Some(old) = self.summary.lock().unwrap().replace(id) {
                self.cancel_ask(old);
            }
            CancellationToken::new()
        } else {
            self.turn.child_token()
        };
        self.asks.lock().unwrap().insert(id, token.clone());
        token
    }

    fn cancel_ask(&self, id: u64) {
        if let Some(token) = self.asks.lock().unwrap().remove(&id) {
            token.cancel();
        }
    }
}

impl Drop for BackgroundTasks {
    fn drop(&mut self) {
        self.turn.cancel();
        for (_, token) in self.asks.lock().unwrap().drain() {
            token.cancel();
        }
    }
}

/// What out-of-band command dispatch needs. Every loop that reads commands
/// (the engine's idle loop, a native turn, an agent session) routes
/// background commands through [`dispatch_background_cmd`] with it.
pub(crate) struct BackgroundCtx<'a> {
    pub config: &'a EngineConfig,
    pub http_client: &'a reqwest::Client,
    pub mcp_tools: &'a dyn Tools,
    pub event_tx: &'a crate::EngineEventSender,
    pub host_tx: &'a crate::HostCallSender,
    pub background: &'a BackgroundTasks,
}

/// Dispatch a command that doesn't depend on turn state. Returns `None`
/// when the command was consumed; `Some(cmd)` when the caller should
/// handle it (turn-control, per-tool protocol, lifecycle, etc.).
pub(crate) fn dispatch_background_cmd(
    cmd: UiCommand,
    ctx: &BackgroundCtx<'_>,
) -> Option<UiCommand> {
    if let UiCommand::CancelAsk { id } = cmd {
        ctx.background.cancel_ask(id);
        return None;
    }
    match cmd {
        UiCommand::EngineAsk(task) => {
            spawn_ask_task(*task, ctx);
            None
        }
        other => Some(other),
    }
}

pub(crate) fn spawn_ask_task(task: AskTask, ctx: &BackgroundCtx<'_>) {
    let answerer = Answerer::for_task(&task, ctx);
    spawn_answer(task, answerer, ctx);
}

/// Answers `task` with `answerer` and reports the answer as `EngineAskResponse`.
pub(crate) fn spawn_answer(task: AskTask, answerer: Answerer, ctx: &BackgroundCtx<'_>) {
    let tx = ctx.event_tx.clone();
    let speculative = matches!(&task.reply, AskReply::Summary(compaction) if compaction.ahead);
    let cancel = ctx.background.start_ask(task.id, speculative);
    let asks = Arc::clone(&ctx.background.asks);
    tokio::spawn(async move {
        let id = task.id;
        let (message, error) = match answerer.respond(task, &tx, &cancel).await {
            Ok(message) => (message, None),
            Err(error) => (None, Some(error)),
        };
        asks.lock().unwrap().remove(&id);
        let _ = tx.send(EngineEvent::EngineAskResponse { id, message, error });
    });
}

/// Where an ask is answered: by the kernel on a provider, or by an agent.
pub(crate) enum Answerer {
    Kernel {
        client: smelt_llm::ProviderClient,
        tools: Vec<smelt_llm::ToolDefinition>,
        hooks: crate::turn::HostHooks,
    },
    ClaudeCode {
        cwd: std::path::PathBuf,
        /// Where to fork the native session for a request that inherits it.
        fork: Option<crate::claude_code::ForkPoint>,
    },
    Acp {
        cwd: std::path::PathBuf,
    },
}

impl Answerer {
    fn for_task(task: &AskTask, ctx: &BackgroundCtx<'_>) -> Self {
        let cwd = ctx.config.cwd.clone();
        match smelt_llm::BackendKind::agent_of(&task.target.provider_type) {
            Some(AgentKind::ClaudeCode) => return Self::ClaudeCode { cwd, fork: None },
            Some(AgentKind::Acp) => return Self::Acp { cwd },
            None => {}
        }
        // A request that inherits the session carries its host tools and
        // offers what the main turn offers, so it shares its prompt cache.
        // Other requests offer none.
        let tools = if task.tools.is_empty() {
            Vec::new()
        } else {
            crate::turn::tool_section(ctx.mcp_tools.definitions(), &task.tools, &task.mode)
        };
        Self::Kernel {
            client: provider_client(ctx.http_client, ctx.config),
            tools,
            hooks: crate::turn::HostHooks::new(
                ctx.host_tx.clone(),
                task.request_config.request_audit,
            ),
        }
    }

    /// The answer to `task`: the model's reply, or for a compaction the
    /// summary, `None` when nothing was old enough to summarize.
    async fn respond(
        &self,
        mut task: AskTask,
        tx: &crate::EngineEventSender,
        cancel: &CancellationToken,
    ) -> Result<Option<Message>, ModelError> {
        let reply = std::mem::take(&mut task.reply);
        if reply == AskReply::Any {
            return self.answer(&task, tx, cancel).await.map(Some);
        }
        let messages = std::mem::take(&mut task.messages);
        let mut attempts = 0;
        let answer = |messages| -> BoxFuture<'_, _> {
            if attempts > 0 {
                let _ = tx.send(EngineEvent::EngineAskDraftRejected { id: task.id });
            }
            attempts += 1;
            let attempt = AskTask {
                messages,
                ..task.clone()
            };
            Box::pin(async move { self.answer(&attempt, tx, cancel).await })
        };
        let AskReply::Summary(compaction) = reply else {
            return smelt_kernel::text_answer(messages, answer).await.map(Some);
        };
        let summary = smelt_kernel::summarize_messages(&messages, &compaction, answer).await?;
        Ok(summary.map(|summary| Message::assistant(Some(Content::text(summary)), None, None)))
    }

    async fn answer(
        &self,
        task: &AskTask,
        tx: &crate::EngineEventSender,
        cancel: &CancellationToken,
    ) -> Result<Message, ModelError> {
        match self {
            Self::Kernel {
                client,
                tools,
                hooks,
            } => {
                let messages = match &task.inherited {
                    Some(inherited) => inherited.messages(task.messages.clone()),
                    None => task.messages.clone(),
                };
                let ask = smelt_kernel::Ask {
                    id: task.id,
                    settings: smelt_kernel::TurnSettings {
                        system_prompt: task.system.clone(),
                        reasoning_effort: task.reasoning_effort.clone(),
                        fast_mode: task.fast_mode,
                        cache_ttl_long: task.request_config.cache_ttl_long,
                        session_id: task.session_id.clone(),
                        ..smelt_kernel::TurnSettings::new(task.target.clone())
                    },
                    messages,
                    response_format: task.response_format.clone(),
                    tools: tools.clone(),
                    stream: task.stream,
                    visible_retries: task.visible_retries,
                };
                let id = task.id;
                let events = |event| {
                    let event = match event {
                        TurnEvent::TextDelta { delta } => EngineEvent::EngineAskDelta { id, delta },
                        TurnEvent::ResponseDraftRejected => {
                            EngineEvent::EngineAskDraftRejected { id }
                        }
                        event => event.into(),
                    };
                    let _ = tx.send(event);
                };
                smelt_kernel::ask(ask, client, cancel, &events, hooks).await
            }
            Self::ClaudeCode { cwd, fork } => {
                crate::claude_code::ask(cwd, task, fork.clone(), tx, cancel).await
            }
            Self::Acp { cwd } => crate::acp::ask(cwd, task, tx, cancel).await,
        }
    }
}

/// How the engine's turns and asks reach model providers.
pub(crate) fn provider_client(
    client: &reqwest::Client,
    config: &EngineConfig,
) -> smelt_llm::ProviderClient {
    smelt_llm::ProviderClient::new(client.clone())
        .with_transport(config.transport.clone())
        .with_clock(config.clock.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{
        AgentMode, Content, HistoryItem, ModelConfig, ModelTarget, ReasoningEffort,
        RequestRuntimeConfig,
    };

    fn model_target() -> ModelTarget {
        ModelTarget {
            model: "m".into(),
            api_base: "https://x/".into(),
            api_key: "k".into(),
            provider_type: "openai".into(),
            provider: "openai".into(),
            config: ModelConfig::default(),
            agent: None,
        }
    }

    fn test_engine_config(clock: std::sync::Arc<dyn protocol::clock::Clock>) -> EngineConfig {
        EngineConfig::new(std::path::PathBuf::from("/tmp"), clock)
    }

    #[tokio::test]
    async fn checkpointed_start_turn_emits_canonical_typed_note_update() {
        let note = protocol::HistoryNote::delivery(
            protocol::DeliveryEvent::process_ended(
                "751225",
                Some(1),
                protocol::JobTermination::Exited,
            ),
            "",
        );
        let config = test_engine_config(std::sync::Arc::new(protocol::clock::RealClock));
        let mut handle = crate::start(config, Box::new(smelt_kernel::NoTools));

        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(1), handle.recv())
                .await
                .expect("engine ready")
            {
                Some(EngineEvent::Ready) => break,
                Some(_) => continue,
                None => panic!("engine closed before Ready"),
            }
        }

        let prior = HistoryItem::user(Content::text("prior"));
        handle.send(UiCommand::StartTurn(Box::new(protocol::StartTurnPayload {
            turn_id: 1,
            input: protocol::StartTurnInput::note(note.clone()),
            mode: AgentMode::read(),
            model_target: model_target(),
            request_config: RequestRuntimeConfig::default(),
            reasoning_effort: ReasoningEffort::Off,
            fast_mode: false,
            control_env: Default::default(),
            history: protocol::ModelHistorySource::projected_items(
                vec![
                    HistoryItem::user(Content::text("SUMMARY:\ncheckpoint")),
                    prior.clone(),
                ],
                protocol::ModelHistoryCoordinates::projected(1, 24),
            )
            .into(),
            session_id: "s".into(),
            artifact_dir: std::path::PathBuf::from("/tmp"),
            ephemeral: false,
            native_prompt: Default::default(),
            tool_visibility: protocol::ToolVisibility::Interactive,
            system_prompt: "sys".into(),
            tools: Vec::new(),
        })));

        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(1), handle.recv())
                .await
                .expect("history snapshot")
            {
                Some(EngineEvent::Turn(TurnEvent::HistoryUpdated { update, .. })) => {
                    assert_eq!(update.items, vec![HistoryItem::note(note)]);
                    assert_eq!(update.first_index, 25);
                    break;
                }
                Some(_) => continue,
                None => panic!("engine closed before HistoryUpdated"),
            }
        }
        handle.send(UiCommand::Cancel);
    }

    // ---- next_request_id ----

    #[test]
    fn next_request_id_returns_monotonically_increasing_values() {
        let a = next_request_id();
        let b = next_request_id();
        let c = next_request_id();
        assert!(b > a);
        assert!(c > b);
    }
}
