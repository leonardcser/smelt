mod acp;
mod agent;
mod claude_code;
pub use acp::cached_models as acp_cached_models;
pub use agent_client_protocol_schema::v1 as acp_schema;
pub use claude_code::cached_models as claude_code_cached_models;
pub use claude_code::checked_as as claude_code_checked_as;
pub use claude_code::installed as claude_code_installed;
pub use claude_code::knows as claude_code_knows;
pub use claude_code::models_stale as claude_code_models_stale;
pub use claude_code::plan_directory as claude_code_plan_directory;
pub use claude_code::refresh_models as claude_code_refresh_models;
pub use claude_code::tool_call as claude_code_tool_call;
pub mod env;
pub mod host;
pub mod jsonrpc;
mod native;
mod native_prompt;
pub mod ndjson;
mod prompt;
mod request_log;
pub use native::NativeToolCall;
pub use native_prompt::build_native_system_prompt;
pub use prompt::{
    assemble_system_prompt, build_system_prompt, SystemPromptBehavior, SystemPromptCapabilities,
    HOST_INSTRUCTIONS,
};
pub mod opener;
pub(crate) mod skills;
mod turn;
pub mod usage;

pub use host::{HostCall, RequestReply};
use protocol::TurnEvent;
use protocol::{EngineEvent, UiCommand};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Re-export so non-engine crates (the TUI) can store an HTTP client
/// without depending on `reqwest` directly.
pub use reqwest::Client as HttpClient;

pub use skills::SkillLoader;

/// The context window of `model` on `provider`. The Claude Code agent backend
/// reports its own window; every other backend answers through
/// [`smelt_llm::Provider::fetch_context_window`].
pub async fn fetch_context_window(
    provider: &smelt_llm::Provider,
    model: &str,
) -> Result<Option<u32>, String> {
    let claude_code = smelt_llm::BackendKind::Agent(smelt_llm::AgentKind::ClaudeCode);
    if provider.backend() == claude_code && provider.model_config().context_window.is_none() {
        if let Some(window) = claude_code::context_window(model).await? {
            protocol::log::entry(
                protocol::log::Level::Info,
                "fetch_context_window",
                &serde_json::json!({
                    "model": model,
                    "provider": claude_code.as_config_str(),
                    "from_provider": window,
                    "result": window,
                }),
            );
            return Ok(Some(window));
        }
    }
    provider.fetch_context_window(model).await
}

/// Whether the frontend services callbacks emitted by the engine.
/// Disabled callbacks fail immediately so the engine can use their fallback
/// without waiting for a frontend that only consumes protocol events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostCallbacks {
    Enabled,
    Disabled,
}

pub struct EngineConfig {
    pub host_callbacks: HostCallbacks,
    pub cwd: PathBuf,
    /// Source of monotonic + wall-clock time. Production uses
    /// [`protocol::clock::RealClock`]; deterministic-simulation harnesses inject a
    /// [`protocol::clock::VirtualClock`] so scenarios can replay against advanced time.
    pub clock: Arc<dyn protocol::clock::Clock>,
    /// Replaces the network for provider chat requests. Production leaves this
    /// unset; deterministic harnesses answer requests in-process, which also
    /// keeps the engine from fetching the model catalog.
    pub transport: Option<Arc<dyn smelt_llm::ChatTransport>>,
    /// How long a native agent process may sit idle before it is released.
    /// The session's next turn relaunches it and resumes the conversation.
    pub native_idle_timeout: std::time::Duration,
}

impl EngineConfig {
    pub fn new(cwd: PathBuf, clock: Arc<dyn protocol::clock::Clock>) -> Self {
        Self {
            host_callbacks: HostCallbacks::Enabled,
            cwd,
            clock,
            transport: None,
            native_idle_timeout: std::time::Duration::from_secs(5 * 60),
        }
    }

    fn install_project_context(&mut self, context: &protocol::AgentProjectContext) {
        self.cwd.clone_from(&context.cwd);
    }
}

/// Ordered output from the engine task. Host callbacks share the protocol-event
/// channel so frontends always apply preceding history updates before a callback.
pub enum EngineOutput {
    Event(EngineEvent),
    HostCall(HostCall),
}

#[derive(Clone)]
pub(crate) struct EngineEventSender {
    output_tx: mpsc::UnboundedSender<EngineOutput>,
    route: Option<EventRoute>,
}

#[derive(Clone)]
enum EventRoute {
    Agent {
        session_id: String,
        agent_id: String,
        generation: u64,
    },
    NativeSession(String),
}

impl EngineEventSender {
    pub(crate) fn for_agent(&self, session_id: &str, agent_id: &str, generation: u64) -> Self {
        Self {
            output_tx: self.output_tx.clone(),
            route: Some(EventRoute::Agent {
                session_id: session_id.into(),
                agent_id: agent_id.into(),
                generation,
            }),
        }
    }

    pub(crate) fn for_native_session(&self, session_id: &str) -> Self {
        Self {
            output_tx: self.output_tx.clone(),
            route: Some(EventRoute::NativeSession(session_id.into())),
        }
    }

    pub(crate) fn send(&self, event: EngineEvent) -> Result<(), Box<EngineEvent>> {
        let event = match &self.route {
            Some(EventRoute::Agent {
                session_id,
                agent_id,
                generation,
            }) => EngineEvent::AgentOutput {
                session_id: session_id.clone(),
                agent_id: agent_id.clone(),
                generation: *generation,
                event: Box::new(event),
            },
            Some(EventRoute::NativeSession(session_id)) => EngineEvent::NativeSessionEvent {
                session_id: session_id.clone(),
                event: Box::new(event),
            },
            None => event,
        };
        self.output_tx
            .send(EngineOutput::Event(event))
            .map_err(|error| match error.0 {
                EngineOutput::Event(event) => Box::new(event),
                EngineOutput::HostCall(_) => unreachable!("sent an engine event"),
            })
    }
}

#[derive(Clone)]
pub(crate) struct HostCallSender {
    output_tx: mpsc::UnboundedSender<EngineOutput>,
    enabled: bool,
}

impl HostCallSender {
    pub(crate) fn send(&self, call: HostCall) -> Result<(), Box<HostCall>> {
        if !self.enabled {
            return Err(Box::new(call));
        }
        self.output_tx
            .send(EngineOutput::HostCall(call))
            .map_err(|error| match error.0 {
                EngineOutput::HostCall(call) => Box::new(call),
                EngineOutput::Event(_) => unreachable!("sent a host call"),
            })
    }
}

pub(crate) fn output_channel(
    host_callbacks: HostCallbacks,
) -> (
    EngineEventSender,
    HostCallSender,
    mpsc::UnboundedReceiver<EngineOutput>,
) {
    let (output_tx, output_rx) = mpsc::unbounded_channel();
    (
        EngineEventSender {
            output_tx: output_tx.clone(),
            route: None,
        },
        HostCallSender {
            output_tx,
            enabled: host_callbacks == HostCallbacks::Enabled,
        },
        output_rx,
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EngineDisconnected;

pub struct EngineHandle {
    cmd_tx: mpsc::UnboundedSender<UiCommand>,
    event_tx: EngineEventSender,
    output_rx: mpsc::UnboundedReceiver<EngineOutput>,
    task: Option<tokio::task::JoinHandle<()>>,
    /// The command receiver of an [`Self::idle`] handle, held so the
    /// channel stays open while no engine reads it.
    _idle_rx: Option<mpsc::UnboundedReceiver<UiCommand>>,
}

/// How long [`EngineHandle::shutdown`] waits: Claude Code has two seconds to
/// exit once its shell commands are stopped.
const SHUTDOWN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(3);

impl EngineHandle {
    pub fn send(&self, cmd: UiCommand) {
        let _ = self.try_send(cmd);
    }

    pub fn try_send(&self, cmd: UiCommand) -> Result<(), EngineDisconnected> {
        self.cmd_tx.send(cmd).map_err(|_| EngineDisconnected)
    }

    /// Disconnects the engine and waits, within a deadline, for it to end, so
    /// a native agent stops the processes it runs instead of orphaning them.
    pub async fn shutdown(&mut self) {
        // Every engine loop ends when its command channel closes.
        self.cmd_tx = mpsc::unbounded_channel().0;
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(SHUTDOWN_DEADLINE, task).await;
        }
    }

    /// Receive the next ordered engine output. Returns `None` when the engine's
    /// command receiver disconnects, after draining any output already queued.
    pub async fn recv_output(&mut self) -> Option<EngineOutput> {
        tokio::select! {
            biased;
            output = self.output_rx.recv() => output,
            _ = self.cmd_tx.closed() => None,
        }
    }

    pub fn try_recv_output(&mut self) -> Result<EngineOutput, mpsc::error::TryRecvError> {
        match self.output_rx.try_recv() {
            Err(mpsc::error::TryRecvError::Empty) if self.cmd_tx.is_closed() => {
                Err(mpsc::error::TryRecvError::Disconnected)
            }
            result => result,
        }
    }

    /// Receive only protocol events, dropping unsupported host callbacks.
    /// Frontends that implement host callbacks should use `recv_output`.
    pub async fn recv(&mut self) -> Option<EngineEvent> {
        while let Some(output) = self.recv_output().await {
            if let EngineOutput::Event(event) = output {
                return Some(event);
            }
        }
        None
    }

    pub fn try_recv(&mut self) -> Result<EngineEvent, mpsc::error::TryRecvError> {
        loop {
            match self.try_recv_output()? {
                EngineOutput::Event(event) => return Ok(event),
                EngineOutput::HostCall(_) => {}
            }
        }
    }

    pub fn injector(&self) -> EventInjector {
        EventInjector {
            event_tx: self.event_tx.clone(),
        }
    }

    /// A handle with no engine behind it, for a frontend that runs no agent
    /// session. It stays connected, but nothing reads its commands and no
    /// output arrives.
    pub fn idle() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, _, output_rx) = output_channel(HostCallbacks::Disabled);
        EngineHandle {
            cmd_tx,
            event_tx,
            output_rx,
            task: None,
            _idle_rx: Some(cmd_rx),
        }
    }

    /// Build a handle backed by caller-owned channels, with no agent task.
    /// Used by the storybook harness to drive UI state without a real engine.
    pub fn for_test() -> (
        Self,
        mpsc::UnboundedReceiver<UiCommand>,
        EngineOutputInjector,
    ) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, host_tx, output_rx) = output_channel(HostCallbacks::Enabled);
        let handle = EngineHandle {
            cmd_tx,
            event_tx: event_tx.clone(),
            output_rx,
            task: None,
            _idle_rx: None,
        };
        (handle, cmd_rx, EngineOutputInjector { event_tx, host_tx })
    }
}

#[derive(Clone)]
pub struct EngineOutputInjector {
    event_tx: EngineEventSender,
    host_tx: HostCallSender,
}

impl EngineOutputInjector {
    pub fn send(&self, event: EngineEvent) -> Result<(), Box<EngineEvent>> {
        self.event_tx.send(event)
    }

    pub fn send_host_call(&self, call: HostCall) -> Result<(), Box<HostCall>> {
        self.host_tx.send(call)
    }
}

#[derive(Clone)]
pub struct EventInjector {
    event_tx: EngineEventSender,
}

impl EventInjector {
    pub fn inject_tool_output(
        &self,
        invocation_id: protocol::InvocationId,
        call_id: String,
        line: String,
    ) {
        let _ = self.event_tx.send(EngineEvent::Turn(TurnEvent::ToolOutput {
            invocation_id,
            call_id,
            line,
        }));
    }
}

/// Runs `call` of a core tool. A tool that went away answers as an error.
pub(crate) async fn run_core_tool(
    tools: &dyn smelt_kernel::Tools,
    call: smelt_kernel::ToolCall,
) -> protocol::ToolOutcome {
    if tools.execution(&call.name).is_none() {
        return protocol::ToolOutcome::error(format!("tool not found: {}", call.name));
    }
    tools.call(&call).await
}

/// The call a running frontend tool makes of a core tool.
pub(crate) fn nested_call(
    parent_invocation_id: protocol::InvocationId,
    parent_call_id: String,
    name: String,
    args: std::collections::HashMap<String, serde_json::Value>,
    cancel: smelt_llm::CancellationToken,
) -> smelt_kernel::ToolCall {
    smelt_kernel::ToolCall {
        invocation_id: parent_invocation_id,
        call_id: parent_call_id,
        name,
        args,
        called_at_ms: 0,
        cancel,
        output: smelt_kernel::OutputSink::discard(),
    }
}

/// Start the engine. Must be called from within a tokio runtime.
pub fn start(config: EngineConfig, core_tools: Box<dyn smelt_kernel::Tools>) -> EngineHandle {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, host_tx, output_rx) = output_channel(config.host_callbacks);
    let task = tokio::spawn(agent::engine_task(
        config,
        core_tools,
        cmd_rx,
        event_tx.clone(),
        host_tx,
    ));
    EngineHandle {
        cmd_tx,
        event_tx,
        output_rx,
        task: Some(task),
        _idle_rx: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- EngineHandle / EventInjector ----

    #[tokio::test]
    async fn for_test_returns_paired_channels_and_send_recv_works() {
        let (mut handle, mut cmd_rx, event_tx) = EngineHandle::for_test();

        handle.send(UiCommand::Cancel);
        let cmd = cmd_rx.recv().await.unwrap();
        assert!(matches!(cmd, UiCommand::Cancel));

        let _ = event_tx.send(EngineEvent::Turn(TurnEvent::ToolOutput {
            invocation_id: protocol::InvocationId::new(1),
            call_id: "id".into(),
            line: "x".into(),
        }));
        match handle.recv().await.unwrap() {
            EngineEvent::Turn(TurnEvent::ToolOutput { call_id, line, .. }) => {
                assert_eq!(call_id, "id");
                assert_eq!(line, "x");
            }
            _ => panic!("unexpected event"),
        }
    }

    #[tokio::test]
    async fn recv_detects_engine_disconnect_while_event_injectors_remain() {
        let (mut handle, cmd_rx, _output_injector) = EngineHandle::for_test();
        drop(cmd_rx);

        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), handle.recv())
                .await
                .expect("engine disconnect should wake receivers")
                .is_none()
        );
        assert!(matches!(
            handle.try_recv_output(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[tokio::test]
    async fn engine_outputs_preserve_event_and_host_call_order() {
        let (mut handle, _cmd_rx, output_injector) = EngineHandle::for_test();
        let _ = output_injector.send(EngineEvent::Ready);
        let (reply, _reply_rx) = tokio::sync::oneshot::channel();
        assert!(output_injector
            .send_host_call(HostCall::PrepareRequest {
                turn_id: 1,
                messages: smelt_kernel::PreparedRequestMessages::new(Vec::new(), 0),
                estimated_tokens: 0,
                reply,
            })
            .is_ok());

        assert!(matches!(
            handle.recv_output().await,
            Some(EngineOutput::Event(EngineEvent::Ready))
        ));
        assert!(matches!(
            handle.recv_output().await,
            Some(EngineOutput::HostCall(HostCall::PrepareRequest { .. }))
        ));
    }

    #[test]
    fn disabled_host_calls_are_rejected_before_queueing() {
        let (_event_tx, host_tx, mut output_rx) = output_channel(HostCallbacks::Disabled);
        let (reply, _reply_rx) = tokio::sync::oneshot::channel();

        assert!(host_tx
            .send(HostCall::PrepareRequest {
                turn_id: 1,
                messages: smelt_kernel::PreparedRequestMessages::new(Vec::new(), 0),
                estimated_tokens: 0,
                reply,
            })
            .is_err());
        assert!(matches!(
            output_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn event_injector_forwards_tool_output() {
        let (mut handle, _cmd_rx, _event_tx) = EngineHandle::for_test();
        let injector = handle.injector();
        injector.inject_tool_output(protocol::InvocationId::new(1), "c".into(), "out".into());
        match handle.recv().await.unwrap() {
            EngineEvent::Turn(TurnEvent::ToolOutput { call_id, line, .. }) => {
                assert_eq!(call_id, "c");
                assert_eq!(line, "out");
            }
            _ => panic!("unexpected event"),
        }
    }

    #[tokio::test]
    async fn try_recv_returns_empty_when_no_events_pending() {
        let (mut handle, _cmd_rx, _event_tx) = EngineHandle::for_test();
        let res = handle.try_recv();
        assert!(matches!(res, Err(mpsc::error::TryRecvError::Empty)));
    }
}
