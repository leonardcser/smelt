use crate::EngineConfig;
use protocol::TurnEvent;
use protocol::{EngineEvent, ModelTarget, ReasoningEffort, RequestRuntimeConfig, UiCommand};
use smelt_kernel::Tools;
use smelt_llm::CancellationToken;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::mpsc;

static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_request_id() -> u64 {
    NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
}

/// Main engine task. Runs in a tokio::spawn and processes commands/events.
pub(crate) async fn engine_task(
    mut config: EngineConfig,
    core_tools: Box<dyn smelt_kernel::Tools>,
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

    let mut bg_cancel = CancellationToken::new();
    let mut pending_command = None;

    loop {
        if bg_cancel.is_cancelled() {
            bg_cancel = CancellationToken::new();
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
                if let Some(agent) = crate::native::agent_of(&payload) {
                    crate::native::run_session(
                        agent,
                        &mut config,
                        core_tools.as_ref(),
                        *payload,
                        &mut cmd_rx,
                        &event_tx,
                        &host_tx,
                        &client,
                        &bg_cancel,
                        &mut pending_command,
                    )
                    .await;
                    continue;
                }
                crate::turn::run(
                    *payload,
                    &mut config,
                    core_tools.as_ref(),
                    &mut cmd_rx,
                    &event_tx,
                    &host_tx,
                    &client,
                    &bg_cancel,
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
                bg_cancel.cancel();
            }
            other => {
                let ctx = BackgroundCtx {
                    config: &config,
                    http_client: &client,
                    core_tools: &*core_tools,
                    event_tx: &event_tx,
                    host_tx: &host_tx,
                    bg_cancel: bg_cancel.clone(),
                };
                let _ = dispatch_background_cmd(other, &ctx);
            }
        }
    }

    let _ = event_tx.send(EngineEvent::Shutdown { reason: None });
}

/// One pending out-of-band LLM call. Mirrors the fields plumbed through
/// `UiCommand::EngineAsk`; bundles them so the spawn surface stays a
/// two-arg function (config + task) instead of an ever-growing arg list.
pub(crate) struct AskTask {
    pub id: u64,
    pub system: String,
    pub messages: Vec<protocol::Message>,
    pub target: ModelTarget,
    pub request_config: RequestRuntimeConfig,
    pub response_format: Option<protocol::AskResponseFormat>,
    pub reasoning_effort: ReasoningEffort,
    pub fast_mode: bool,
    /// Host tools of the session. When present, the request offers the
    /// tools a main turn in `mode` offers, so it shares its prompt cache.
    pub tools: Vec<protocol::ToolDef>,
    /// Agent mode that selects which of `tools` the request offers.
    pub mode: protocol::AgentMode,
    /// Session id forwarded as `prompt_cache_key` to OpenAI / Codex so
    /// the EngineAsk hits the same cache shard as the main turn.
    pub session_id: String,
    /// Whether text deltas for this auxiliary request should be forwarded
    /// as `EngineAskDelta` events.
    pub stream: bool,
    /// Whether provider retries for this auxiliary request should update the
    /// visible work state.
    pub visible_retries: bool,
    /// The live session history `messages` continue.
    pub inherited: Option<Box<protocol::InheritedHistory>>,
}

/// What out-of-band command dispatch needs. Every loop that reads commands
/// (the engine's idle loop, a native turn, an agent session) routes
/// background commands through [`dispatch_background_cmd`] with it.
pub(crate) struct BackgroundCtx<'a> {
    pub config: &'a EngineConfig,
    pub http_client: &'a reqwest::Client,
    pub core_tools: &'a dyn Tools,
    pub event_tx: &'a crate::EngineEventSender,
    pub host_tx: &'a crate::HostCallSender,
    pub bg_cancel: CancellationToken,
}

impl AskTask {
    /// The request an `EngineAsk` describes, or any other command as it is.
    pub(crate) fn from_command(cmd: UiCommand) -> Result<Self, Box<UiCommand>> {
        match cmd {
            UiCommand::EngineAsk {
                id,
                system,
                messages,
                target,
                request_config,
                response_format,
                reasoning_effort,
                fast_mode,
                tools,
                mode,
                session_id,
                stream,
                visible_retries,
                inherited,
            } => Ok(Self {
                id,
                system,
                messages,
                target: *target,
                request_config,
                response_format,
                reasoning_effort,
                fast_mode,
                tools,
                mode,
                session_id,
                stream,
                visible_retries,
                inherited,
            }),
            other => Err(Box::new(other)),
        }
    }
}

/// Dispatch a command that doesn't depend on turn state. Returns `None`
/// when the command was consumed; `Some(cmd)` when the caller should
/// handle it (turn-control, per-tool protocol, lifecycle, etc.). Today
/// only `EngineAsk` is handled here; new "anywhere" commands extend the
/// match and instantly become available at every call site.
pub(crate) fn dispatch_background_cmd(
    cmd: UiCommand,
    ctx: &BackgroundCtx<'_>,
) -> Option<UiCommand> {
    match AskTask::from_command(cmd) {
        Ok(task) => {
            spawn_ask_task(task, ctx);
            None
        }
        Err(other) => Some(*other),
    }
}

pub(crate) fn spawn_ask_task(task: AskTask, ctx: &BackgroundCtx<'_>) {
    spawn_engine_ask(
        ctx.config,
        ctx.http_client,
        ctx.core_tools,
        task,
        ctx.event_tx,
        ctx.host_tx,
        ctx.bg_cancel.clone(),
    );
}

fn spawn_engine_ask(
    config: &EngineConfig,
    client: &reqwest::Client,
    core_tools: &dyn Tools,
    task: AskTask,
    event_tx: &crate::EngineEventSender,
    host_tx: &crate::HostCallSender,
    cancel: CancellationToken,
) {
    if let Some(agent) = smelt_llm::BackendKind::agent_of(&task.target.provider_type) {
        crate::native::spawn_ask(agent, config, task, event_tx, cancel);
        return;
    }
    let AskTask {
        id,
        system,
        messages,
        target,
        request_config,
        response_format,
        reasoning_effort,
        fast_mode,
        tools,
        mode,
        session_id,
        stream,
        visible_retries,
        inherited,
    } = task;
    let messages = match inherited {
        Some(inherited) => inherited.messages(messages),
        None => messages,
    };
    // A request that inherits the session carries its host tools and offers
    // what the main turn offers, so it shares its prompt cache. Plain
    // callers (predict, title) carry none and offer none.
    let tools = if tools.is_empty() {
        Vec::new()
    } else {
        crate::turn::tool_section(core_tools.definitions(), &tools, &mode)
    };
    let client = provider_client(client, config);
    let ask = smelt_kernel::Ask {
        id,
        settings: smelt_kernel::TurnSettings {
            system_prompt: system,
            reasoning_effort,
            fast_mode,
            cache_ttl_long: request_config.cache_ttl_long,
            session_id,
            ..smelt_kernel::TurnSettings::new(target)
        },
        messages,
        response_format,
        tools,
        stream,
        visible_retries,
    };
    let tx = event_tx.clone();
    let hooks = crate::turn::HostHooks::new(host_tx.clone(), request_config.request_audit);
    tokio::spawn(async move {
        let events = |event| {
            let event = match event {
                TurnEvent::TextDelta { delta } => EngineEvent::EngineAskDelta { id, delta },
                TurnEvent::ResponseDraftRejected => EngineEvent::EngineAskDraftRejected { id },
                event => event.into(),
            };
            let _ = tx.send(event);
        };
        let (message, error) = match smelt_kernel::ask(ask, &client, &cancel, &events, &hooks).await
        {
            Ok(message) => (Some(message), None),
            Err(error) => (None, Some(error)),
        };
        let _ = tx.send(EngineEvent::EngineAskResponse { id, message, error });
    });
}

/// How the engine's turns and asks reach model providers.
pub(crate) fn provider_client(
    client: &reqwest::Client,
    config: &EngineConfig,
) -> smelt_llm::ProviderClient {
    smelt_llm::ProviderClient::new(client.clone()).with_transport(config.transport.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{AgentMode, Content, HistoryItem, ModelConfig};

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
        EngineConfig {
            ..EngineConfig::new(std::path::PathBuf::from("/tmp"), clock)
        }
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
        let mut config = test_engine_config(std::sync::Arc::new(protocol::clock::RealClock));
        config.host_callbacks = crate::HostCallbacks::Disabled;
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
                    assert_eq!(update.first_index.get(), 25);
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
