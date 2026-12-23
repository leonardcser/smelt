//! Events a plugin tells the model about with `smelt.session.deliver`.
use lua_doc_derive::{LuaAlias, LuaOpts};
use mlua::prelude::*;

/// What an event delivered with `smelt.session.deliver` is.
#[derive(Clone, Copy, LuaAlias)]
#[lua(name = "smelt.session.DeliveryEvent")]
enum DeliveryEventKind {
    Notice,
    Custom,
    AgentMessage,
    MonitorEvent,
    AgentWaiting,
    AgentEnded,
    ProcessEnded,
}

/// How a background process ended.
#[derive(Clone, Copy, LuaAlias)]
#[lua(
    name = "smelt.session.JobTermination",
    mirror = "protocol::JobTermination"
)]
enum LuaJobTermination {
    Exited,
    Signaled,
    #[lua(rename = "oom")]
    OutOfMemory,
    Stopped,
    Failed,
}

/// The state of an agent that works in the background.
#[derive(Clone, Copy, LuaAlias)]
#[lua(name = "smelt.session.AgentStatus", mirror = "protocol::AgentStatus")]
enum LuaAgentStatus {
    Queued,
    Running,
    Waiting,
    Completed,
    Blocked,
    Failed,
    Cancelled,
}

/// An event for `smelt.session.deliver`. A field that names events is
/// required for them.
#[derive(LuaOpts)]
#[lua(name = "smelt.session.DeliverSpec")]
pub(super) struct DeliverSpec {
    /// Text the model reads.
    body: String,
    /// What the event is.
    event: DeliveryEventKind,
    /// `custom`: stable name that transcript selectors match.
    topic: Option<String>,
    /// `custom`: title in the transcript.
    label: Option<String>,
    /// `agent_message`: who wrote.
    from: Option<String>,
    /// `monitor_event` and `process_ended`: id of the background process.
    process_id: Option<String>,
    /// `monitor_event`: name of the monitor. `process_ended`: what the process did, shown instead of its id; optional.
    name: Option<String>,
    /// `agent_waiting` and `agent_ended`: id of the agent.
    agent_id: Option<String>,
    /// `agent_waiting` and `agent_ended`: title of the agent's task.
    title: Option<String>,
    /// `agent_ended`: how the agent ended.
    status: Option<LuaAgentStatus>,
    /// `process_ended`: how the process ended.
    termination: Option<LuaJobTermination>,
    /// `process_ended`: exit code, when it has one.
    exit_code: Option<i32>,
}

impl DeliverSpec {
    pub(super) fn into_note(self) -> LuaResult<protocol::HistoryNote> {
        use protocol::DeliveryEvent;
        fn need<T>(value: Option<T>, field: &str) -> LuaResult<T> {
            value.ok_or_else(|| {
                LuaError::external(format!("smelt.session.DeliverSpec.{field}: required"))
            })
        }
        let event = match self.event {
            DeliveryEventKind::Notice => DeliveryEvent::Notice,
            DeliveryEventKind::Custom => DeliveryEvent::Custom {
                topic: need(self.topic, "topic")?,
                label: need(self.label, "label")?,
            },
            DeliveryEventKind::AgentMessage => DeliveryEvent::AgentMessage {
                from: need(self.from, "from")?,
            },
            DeliveryEventKind::MonitorEvent => DeliveryEvent::MonitorEvent {
                process_id: need(self.process_id, "process_id")?,
                name: need(self.name, "name")?,
            },
            DeliveryEventKind::AgentWaiting => DeliveryEvent::AgentWaiting {
                agent_id: need(self.agent_id, "agent_id")?,
                title: need(self.title, "title")?,
            },
            DeliveryEventKind::AgentEnded => DeliveryEvent::AgentEnded {
                agent_id: need(self.agent_id, "agent_id")?,
                title: need(self.title, "title")?,
                status: need(self.status, "status")?.into(),
                ended_at_ms: None,
            },
            DeliveryEventKind::ProcessEnded => DeliveryEvent::process_ended(
                need(self.process_id, "process_id")?,
                self.exit_code,
                need(self.termination, "termination")?.into(),
            )
            .named(self.name),
        };
        delivery_note(event, self.body)
    }
}

fn delivery_note(event: protocol::DeliveryEvent, body: String) -> LuaResult<protocol::HistoryNote> {
    use protocol::{DeliveryEvent, HistoryNote};
    if body.len() > 65536 {
        return Err(LuaError::external("delivery body exceeds 64 KiB"));
    }
    if event == DeliveryEvent::Notice {
        if body.trim().is_empty() {
            return Err(LuaError::external("empty notice"));
        }
        return Ok(HistoryNote::notice(body));
    }
    for field in [
        Some(event.source_name()),
        event.job_id(),
        match &event {
            DeliveryEvent::Custom { topic, .. } => Some(topic.as_str()),
            _ => None,
        },
    ]
    .into_iter()
    .flatten()
    {
        if field.trim().is_empty() || field.len() > 256 || field.chars().any(char::is_control) {
            return Err(LuaError::external("delivery identifiers and labels must be nonempty, single-line and at most 256 bytes"));
        }
    }
    Ok(HistoryNote::delivery(event, body))
}
