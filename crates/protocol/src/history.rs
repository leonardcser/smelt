//! Append-only conversation history.
//!
//! `HistoryItem` is the canonical in-memory + on-disk representation of a
//! conversation. It supersedes the older [`crate::message::Message`] struct,
//! which now lives on as the *wire* format for OpenAI/Anthropic requests.
//!
//! The shape encodes one invariant the rest of the codebase used to enforce
//! by discipline: **an assistant step that invoked tools carries every tool
//! result inline**. There is no way to construct an `AssistantStep` with a
//! `ToolInvocation` whose `result` is missing, so the engine cannot leave the
//! history in a half-applied state mid-tool - the bug pattern that produced
//! "tool_call_id … did not have response messages" errors on resumed
//! sessions.
//!
//! Mid-flight UI state (streaming text, in-progress tool calls) is *not*
//! represented here. The engine emits `*Delta`, `ToolStarted`,
//! `ToolFinished`, and `StepCommitted` events for that. `HistoryItem` only
//! ever holds committed, complete steps.

use crate::content::Content;
use crate::message::{FunctionCall, ReasoningBlock, ToolCall, ToolOutcome};
use serde::{Deserialize, Serialize};

pub const COMPACTION_SUMMARY_PREFIX: &str = include_str!("compact_summary_prefix.md");

/// COMPAT(summary-prefix-v1): the prefix of summaries saved before the current one.
const LEGACY_COMPACTION_SUMMARY_PREFIX: &str = "Another language model started to solve this problem and produced a summary of its thinking process. You also have access to the state of the tools that were used by that language model. Use this to build on the work that has already been done and avoid duplicating work. Here is the summary produced by the other language model, use the information in this summary to assist with your own analysis:";

/// Editable prompt source, with the label of each marker and its index into the
/// content's image parts. Markers with the same image share its part, whatever
/// their labels. Image bytes remain stored only in `Content`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImagePlacement {
    pub source: String,
    pub image_indices: Vec<usize>,
    /// COMPAT(image-label-text): empty when saved without labels.
    #[serde(default)]
    pub labels: Vec<String>,
}

impl ImagePlacement {
    /// The label of marker `marker`, whose image part is labelled `image_label`.
    pub fn label<'a>(&'a self, marker: usize, image_label: &'a str) -> &'a str {
        self.labels.get(marker).map_or(image_label, String::as_str)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HistoryItem {
    System {
        content: Content,
    },
    User {
        content: Content,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        display: Option<String>,
        /// Whether `display` is a slash-command invocation rather than ordinary input.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        command: bool,
        /// Submission time as Unix epoch milliseconds, absent for undated history.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sent_at_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_placement: Option<ImagePlacement>,
    },
    /// A checkpoint, distinct from a real user message and from a note
    /// that merely reports that compaction happened.
    Summary {
        prefix: String,
        summary: String,
    },
    Assistant(AssistantStep),
    Note(HistoryNote),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobTermination {
    Exited,
    Signaled,
    #[serde(rename = "oom")]
    OutOfMemory,
    Stopped,
    /// The agent that ran the process reports a failure without its cause.
    Failed,
}

impl JobTermination {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exited => "exited",
            Self::Signaled => "signaled",
            Self::OutOfMemory => "oom",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }
}

/// How work a tool call left running in the background ended.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundOutcome {
    Completed,
    Failed,
    /// Stopped before it finished: killed by the user, or lost when its
    /// session ended.
    Stopped,
}

impl BackgroundOutcome {
    /// The outcome of a process that ended with `termination`.
    pub fn of_process(termination: JobTermination, exit_code: Option<i32>) -> Self {
        match termination {
            JobTermination::Exited if exit_code.is_none_or(|code| code == 0) => Self::Completed,
            JobTermination::Exited | JobTermination::Failed | JobTermination::OutOfMemory => {
                Self::Failed
            }
            JobTermination::Signaled | JobTermination::Stopped => Self::Stopped,
        }
    }

    /// The outcome of an agent with `status`, once it ended.
    pub fn of_agent(status: crate::AgentStatus) -> Option<Self> {
        match status {
            crate::AgentStatus::Completed => Some(Self::Completed),
            crate::AgentStatus::Failed => Some(Self::Failed),
            crate::AgentStatus::Cancelled | crate::AgentStatus::Blocked => Some(Self::Stopped),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

/// Where a delivery comes from, which decides the marker the model reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryChannel {
    /// The session's own background work: processes and monitors.
    Process,
    /// Other agents.
    Agent,
    /// Plugin-defined background events.
    Event,
}

/// What a delivery is about. Deliveries of one run that arrive together join
/// the conversation side by side, and group in the transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryRun {
    Process,
    Monitor,
    Agent,
    Custom,
}

impl DeliveryRun {
    pub fn channel(self) -> DeliveryChannel {
        match self {
            Self::Process | Self::Monitor => DeliveryChannel::Process,
            Self::Agent => DeliveryChannel::Agent,
            Self::Custom => DeliveryChannel::Event,
        }
    }
}

/// What joined the conversation on its own, outside a tool call: background
/// work ended or reported, or another agent wrote.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DeliveryEvent {
    /// A notice read back from its model text, without its structure.
    #[default]
    Notice,
    /// A background process ended.
    ProcessEnded {
        process_id: String,
        /// What the process did, for people; see [`process_name`].
        #[serde(skip_serializing_if = "Option::is_none", default)]
        name: Option<Box<str>>,
        termination: JobTermination,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        exit_code: Option<i32>,
        /// When the process ended, in Unix milliseconds.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        ended_at_ms: Option<u64>,
    },
    /// A plugin-defined event. The topic is stable for transcript selectors.
    Custom { topic: String, label: String },
    /// A monitor reported what its command printed.
    MonitorEvent { process_id: String, name: String },
    /// Another agent, such as a peer session or a teammate, sent a message.
    AgentMessage { from: String },
    /// An agent that worked in the background ended.
    AgentEnded {
        agent_id: String,
        title: String,
        status: crate::AgentStatus,
        /// When the agent ended, in Unix milliseconds.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        ended_at_ms: Option<u64>,
    },
    /// An agent that works in the background stopped to wait on background
    /// work of its own. It runs again when that work reports.
    AgentWaiting { agent_id: String, title: String },
}

/// A delivery event with what follows from it, in the flat shape renderers,
/// group selectors and buckets read.
#[derive(Serialize)]
pub struct DeliveryFields<'a> {
    #[serde(flatten)]
    event: &'a DeliveryEvent,
    run: DeliveryRun,
    failed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_id: Option<&'a str>,
    source_before: &'static str,
    source: &'a str,
    source_after: String,
}

impl DeliveryEvent {
    pub fn process_ended(
        process_id: impl Into<String>,
        exit_code: Option<i32>,
        termination: JobTermination,
    ) -> Self {
        Self::ProcessEnded {
            process_id: process_id.into(),
            name: None,
            termination,
            exit_code,
            ended_at_ms: None,
        }
    }

    /// The event, with the process it reports ended called `process_name`.
    pub fn named(mut self, process_name: Option<String>) -> Self {
        if let Self::ProcessEnded { name, .. } = &mut self {
            *name = process_name.map(String::into_boxed_str);
        }
        self
    }

    /// The event, recording that its work ended at `at_ms`.
    pub fn ended_at(mut self, at_ms: u64) -> Self {
        if let Self::ProcessEnded { ended_at_ms, .. } | Self::AgentEnded { ended_at_ms, .. } =
            &mut self
        {
            *ended_at_ms = Some(at_ms);
        }
        self
    }

    pub fn event_type(&self) -> &'static str {
        match self {
            Self::Custom { .. } => "custom",
            Self::Notice => "notice",
            Self::ProcessEnded { .. } => "process_ended",
            Self::MonitorEvent { .. } => "monitor_event",
            Self::AgentMessage { .. } => "agent_message",
            Self::AgentEnded { .. } => "agent_ended",
            Self::AgentWaiting { .. } => "agent_waiting",
        }
    }

    pub fn run(&self) -> DeliveryRun {
        match self {
            Self::Notice | Self::ProcessEnded { .. } => DeliveryRun::Process,
            Self::MonitorEvent { .. } => DeliveryRun::Monitor,
            Self::Custom { .. } => DeliveryRun::Custom,
            Self::AgentMessage { .. } | Self::AgentEnded { .. } | Self::AgentWaiting { .. } => {
                DeliveryRun::Agent
            }
        }
    }

    pub fn channel(&self) -> DeliveryChannel {
        self.run().channel()
    }

    /// The background job the event is about: a process, a monitor, or an
    /// agent.
    pub fn job_id(&self) -> Option<&str> {
        match self {
            Self::ProcessEnded { process_id, .. } | Self::MonitorEvent { process_id, .. } => {
                Some(process_id)
            }
            Self::AgentEnded { agent_id, .. } | Self::AgentWaiting { agent_id, .. } => {
                Some(agent_id)
            }
            Self::Custom { .. } | Self::Notice | Self::AgentMessage { .. } => None,
        }
    }

    /// The background job the event reports ended: its ID, how it ended,
    /// and when.
    pub fn ended_job(&self) -> Option<(&str, BackgroundOutcome, Option<u64>)> {
        match self {
            Self::ProcessEnded {
                process_id,
                termination,
                exit_code,
                ended_at_ms,
                ..
            } => Some((
                process_id,
                BackgroundOutcome::of_process(*termination, *exit_code),
                *ended_at_ms,
            )),
            Self::AgentEnded {
                agent_id,
                status,
                ended_at_ms,
                ..
            } => Some((
                agent_id,
                BackgroundOutcome::of_agent(*status)?,
                *ended_at_ms,
            )),
            _ => None,
        }
    }

    pub fn exit_code(&self) -> Option<i32> {
        match self {
            Self::ProcessEnded { exit_code, .. } => *exit_code,
            _ => None,
        }
    }

    /// Whether the event reports a failure, or an agent that cannot go on.
    pub fn failed(&self) -> bool {
        match self {
            Self::AgentEnded {
                status: crate::AgentStatus::Blocked,
                ..
            } => true,
            _ => self
                .ended_job()
                .is_some_and(|(_, outcome, _)| outcome == BackgroundOutcome::Failed),
        }
    }

    /// Whether the model reads the body. A finished process keeps its output
    /// for the transcript; the model reads it with its own tools.
    pub fn body_reaches_model(&self) -> bool {
        !matches!(self, Self::ProcessEnded { .. })
    }

    pub fn fields(&self) -> DeliveryFields<'_> {
        let (source_before, source, source_after) = self.display_parts();
        DeliveryFields {
            event: self,
            run: self.run(),
            failed: self.failed(),
            job_id: self.job_id(),
            source_before,
            source,
            source_after,
        }
    }

    /// Field `field` of [`Self::fields`] as text, as selectors and buckets
    /// match it.
    pub fn field_value(&self, field: &str) -> Option<String> {
        match serde_json::to_value(self.fields()).ok()?.get(field)? {
            serde_json::Value::Null => None,
            serde_json::Value::String(value) => Some(value.clone()),
            value => Some(value.to_string()),
        }
    }

    /// The name that identifies where the event came from: the sender, the
    /// agent, the monitor, or the process, by its name if it has one.
    pub fn source_name(&self) -> &str {
        self.display_parts().1
    }

    pub fn display_text(&self) -> String {
        let (before, name, after) = self.display_parts();
        format!("{before}{name}{after}")
    }

    /// [`Self::display_text`] for the model, which knows a process by its ID.
    fn model_text(&self) -> Option<String> {
        let Self::ProcessEnded {
            process_id,
            name: Some(_),
            ..
        } = self
        else {
            return None;
        };
        let (before, name, after) = self.display_parts();
        Some(format!("{before}{process_id} ({name}){after}"))
    }

    /// [`Self::display_text`] split around [`Self::source_name`].
    fn display_parts(&self) -> (&'static str, &str, String) {
        match self {
            Self::Custom { label, .. } => ("", label, String::new()),
            Self::Notice => ("", "", String::new()),
            Self::ProcessEnded {
                process_id,
                name,
                termination,
                exit_code,
                ..
            } => {
                let status = match (termination, exit_code) {
                    (JobTermination::Exited, Some(0)) => " finished successfully".to_owned(),
                    (JobTermination::Exited, Some(code)) => format!(" exited with code {code}"),
                    (JobTermination::Exited, None) => " exited".to_owned(),
                    (JobTermination::Signaled, _) => " was terminated by a signal".to_owned(),
                    (JobTermination::OutOfMemory, _) => {
                        " was terminated after an out-of-memory event".to_owned()
                    }
                    (JobTermination::Stopped, _) => " was stopped".to_owned(),
                    (JobTermination::Failed, _) => " failed".to_owned(),
                };
                (
                    "background process ",
                    name.as_deref().unwrap_or(process_id),
                    status,
                )
            }
            Self::MonitorEvent { name, .. } => ("event from monitor ", name, String::new()),
            Self::AgentMessage { from } => ("message from ", from, String::new()),
            Self::AgentEnded { title, status, .. } => {
                let outcome = match status {
                    crate::AgentStatus::Failed => " failed",
                    crate::AgentStatus::Cancelled => " was stopped",
                    crate::AgentStatus::Blocked => " is blocked",
                    _ => " finished",
                };
                ("background agent ", title, outcome.to_owned())
            }
            Self::AgentWaiting { title, .. } => (
                "background agent ",
                title,
                " is waiting on its background work".to_owned(),
            ),
        }
    }
}

/// What to call a shell command: the description its caller gave, or the start
/// of the command, on one line. `None` when both are blank.
pub fn process_name(description: Option<&str>, command: &str) -> Option<String> {
    let short = |text: &str, max_bytes: usize| {
        let line = text
            .split(|c: char| c.is_whitespace() || c.is_control())
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if line.len() > max_bytes {
            return Some(format!("{}…", text::slice(&line, 0..max_bytes).trim_end()));
        }
        (!line.is_empty()).then_some(line)
    };
    description
        .and_then(|description| short(description, 80))
        .or_else(|| short(command, 40))
}

/// A raw token count as `1.2k`, `3.4m`, or the bare integer under 1000.
pub fn format_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}m", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub const DEFAULT_CONTEXT_NOTE_NAME: &str = "cwd";

fn default_context_note_name() -> String {
    DEFAULT_CONTEXT_NOTE_NAME.to_string()
}

fn is_default_context_note_name(name: &str) -> bool {
    name == DEFAULT_CONTEXT_NOTE_NAME
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "note_kind", rename_all = "snake_case")]
pub enum HistoryNote {
    ModeChange {
        #[serde(skip_serializing_if = "Option::is_none", default)]
        mode: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        base_mode: Option<String>,
        text: String,
    },
    Context {
        #[serde(
            default = "default_context_note_name",
            skip_serializing_if = "is_default_context_note_name"
        )]
        name: String,
        text: String,
    },
    /// What joined the conversation on its own: what `text` names, and what
    /// it carries in `body`, such as a message or a process's output.
    Delivery {
        text: String,
        #[serde(default)]
        event: DeliveryEvent,
        #[serde(skip_serializing_if = "String::is_empty", default)]
        body: String,
    },
    /// A native agent compacted its own context. The agent keeps the summary,
    /// so only the outcome is recorded.
    Compaction { text: String },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HistoryNoteKind {
    ModeChange,
    Context,
    Delivery,
    Compaction,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HistoryAppendPolicy {
    Append,
    SetContext { name: String },
    ClearContext { name: String },
    ModeChange { base: crate::mode::AgentMode },
}

#[derive(Debug, Clone, PartialEq)]
pub struct HistoryAppend {
    pub item: HistoryItem,
    pub policy: HistoryAppendPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryAppendResult {
    Unchanged,
    Pushed,
    ReplacedLast,
    RemovedLast,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HistoryNoteProjection {
    pub kind: HistoryNoteKind,
    pub mode: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HistoryTailBudget {
    remaining_items: usize,
    max_bytes: Option<usize>,
    json_bytes: usize,
    limit_reached: bool,
}

impl HistoryTailBudget {
    pub fn new(max_items: usize, max_bytes: Option<usize>) -> Self {
        Self {
            remaining_items: max_items,
            max_bytes,
            json_bytes: 0,
            limit_reached: false,
        }
    }

    pub fn can_prepend_bytes(&self, bytes: usize) -> bool {
        self.remaining_items > 0
            && self
                .max_bytes
                .is_none_or(|limit| bytes <= limit.saturating_sub(self.json_bytes))
    }

    pub fn try_prepend(&mut self, item: &HistoryItem) -> Result<bool, serde_json::Error> {
        if self.remaining_items == 0 {
            self.limit_reached = true;
            return Ok(false);
        }
        let bytes = if self.max_bytes.is_some() {
            serde_json::to_vec(item)?.len()
        } else {
            0
        };
        Ok(self.try_prepend_bytes(bytes))
    }

    pub fn try_prepend_bytes(&mut self, bytes: usize) -> bool {
        if !self.can_prepend_bytes(bytes) {
            self.limit_reached = true;
            return false;
        }
        self.remaining_items = self.remaining_items.saturating_sub(1);
        self.json_bytes = self.json_bytes.saturating_add(bytes);
        true
    }

    pub fn json_bytes(&self) -> usize {
        self.json_bytes
    }

    pub fn remaining_bytes(&self) -> Option<usize> {
        self.max_bytes
            .map(|limit| limit.saturating_sub(self.json_bytes))
    }

    pub fn limit_reached(&self) -> bool {
        self.limit_reached
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HistoryAppendPlan {
    Unchanged,
    Push,
    ReplaceLast,
    RemoveLast,
}

impl HistoryAppendPlan {
    pub fn result(self) -> HistoryAppendResult {
        match self {
            Self::Unchanged => HistoryAppendResult::Unchanged,
            Self::Push => HistoryAppendResult::Pushed,
            Self::ReplaceLast => HistoryAppendResult::ReplacedLast,
            Self::RemoveLast => HistoryAppendResult::RemovedLast,
        }
    }
}

pub trait HistoryAppendView {
    type Error;

    fn history_len(&self) -> usize;
    fn last_note_projection(&self) -> Result<Option<HistoryNoteProjection>, Self::Error>;
    fn last_context_note_index(&self, name: &str) -> Result<Option<usize>, Self::Error>;
    fn history_item_matches(&self, index: usize, item: &HistoryItem) -> Result<bool, Self::Error>;
    fn effective_mode_at(&self, index: usize, fallback: &str) -> Result<String, Self::Error>;
}

impl HistoryAppendPolicy {
    pub fn coalescing_note_kind(&self) -> Option<HistoryNoteKind> {
        match self {
            Self::Append => None,
            Self::SetContext { .. } | Self::ClearContext { .. } => Some(HistoryNoteKind::Context),
            Self::ModeChange { .. } => Some(HistoryNoteKind::ModeChange),
        }
    }
}

impl HistoryAppend {
    pub fn context(name: String, text: String) -> Self {
        Self::set_context(
            HistoryItem::note(HistoryNote::named_context(name.clone(), text)),
            name,
        )
    }

    pub fn transition(base: crate::mode::AgentMode, mode: &str, text: String) -> Self {
        let note = HistoryNote::mode_change_for_transition(base.as_str(), mode, text);
        Self::mode_change(HistoryItem::note(note), base)
    }

    pub fn mode(&self) -> Option<&str> {
        self.item.as_note().and_then(HistoryNote::mode)
    }

    pub fn context_name(&self) -> Option<&str> {
        self.item.as_note().and_then(HistoryNote::context_name)
    }

    pub fn is_delivery(&self) -> bool {
        self.item.note_kind() == Some(HistoryNoteKind::Delivery)
    }

    /// A provider may echo a note without the host's transition metadata.
    pub fn matches_history_item(&self, item: &HistoryItem) -> bool {
        match (self.item.as_note(), item.as_note()) {
            (Some(expected), Some(actual)) => {
                expected.kind() == actual.kind()
                    && expected.context_name() == actual.context_name()
                    && expected.text() == actual.text()
            }
            _ => &self.item == item,
        }
    }

    pub fn append(item: HistoryItem) -> Self {
        Self {
            item,
            policy: HistoryAppendPolicy::Append,
        }
    }

    pub fn set_context(item: HistoryItem, name: impl Into<String>) -> Self {
        Self {
            item,
            policy: HistoryAppendPolicy::SetContext { name: name.into() },
        }
    }

    pub fn clear_context(name: impl Into<String>) -> Self {
        let name = name.into();
        Self {
            item: HistoryItem::note(HistoryNote::named_context(name.clone(), String::new())),
            policy: HistoryAppendPolicy::ClearContext { name },
        }
    }

    pub fn mode_change(item: HistoryItem, base: crate::mode::AgentMode) -> Self {
        Self {
            item,
            policy: HistoryAppendPolicy::ModeChange { base },
        }
    }

    pub fn coalescing_note_kind(&self) -> Option<HistoryNoteKind> {
        self.policy.coalescing_note_kind()
    }
}

impl HistoryNote {
    pub fn mode_change(text: impl Into<String>) -> Self {
        Self::ModeChange {
            mode: None,
            base_mode: None,
            text: text.into(),
        }
    }

    pub fn mode_change_for_mode(mode: impl Into<String>, text: impl Into<String>) -> Self {
        Self::ModeChange {
            mode: Some(mode.into()),
            base_mode: None,
            text: text.into(),
        }
    }

    pub fn mode_change_for_transition(
        base_mode: impl Into<String>,
        mode: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        Self::ModeChange {
            mode: Some(mode.into()),
            base_mode: Some(base_mode.into()),
            text: text.into(),
        }
    }

    pub fn context(text: impl Into<String>) -> Self {
        Self::named_context(DEFAULT_CONTEXT_NOTE_NAME, text)
    }

    pub fn named_context(name: impl Into<String>, text: impl Into<String>) -> Self {
        Self::Context {
            name: name.into(),
            text: text.into(),
        }
    }

    /// A compaction with the context sizes the agent reported, when it did.
    pub fn compaction(before_tokens: Option<u32>, after_tokens: Option<u32>) -> Self {
        Self::Compaction {
            text: match (before_tokens, after_tokens) {
                (Some(before), Some(after)) => format!(
                    "compacted context: {} -> {} tokens",
                    format_tokens(before.into()),
                    format_tokens(after.into())
                ),
                _ => "compacted context".into(),
            },
        }
    }

    /// A delivery of `event`, carrying `body`.
    pub fn delivery(event: DeliveryEvent, body: impl Into<String>) -> Self {
        Self::Delivery {
            text: event.display_text(),
            event,
            body: body.into(),
        }
    }

    /// A delivery known only by its text.
    pub fn notice(text: impl Into<String>) -> Self {
        Self::Delivery {
            text: text.into(),
            event: DeliveryEvent::Notice,
            body: String::new(),
        }
    }

    pub fn kind(&self) -> HistoryNoteKind {
        match self {
            HistoryNote::ModeChange { .. } => HistoryNoteKind::ModeChange,
            HistoryNote::Context { .. } => HistoryNoteKind::Context,
            HistoryNote::Delivery { .. } => HistoryNoteKind::Delivery,
            HistoryNote::Compaction { .. } => HistoryNoteKind::Compaction,
        }
    }

    pub fn text(&self) -> &str {
        match self {
            HistoryNote::ModeChange { text, .. }
            | HistoryNote::Context { text, .. }
            | HistoryNote::Delivery { text, .. }
            | HistoryNote::Compaction { text } => text,
        }
    }

    pub fn mode(&self) -> Option<&str> {
        match self {
            HistoryNote::ModeChange { mode, .. } => mode.as_deref(),
            _ => None,
        }
    }

    pub fn base_mode(&self) -> Option<&str> {
        match self {
            HistoryNote::ModeChange { base_mode, .. } => base_mode.as_deref(),
            _ => None,
        }
    }

    pub fn context_name(&self) -> Option<&str> {
        match self {
            HistoryNote::Context { name, .. } => Some(name),
            _ => None,
        }
    }

    pub fn delivery_event(&self) -> Option<&DeliveryEvent> {
        match self {
            HistoryNote::Delivery { event, .. } => Some(event),
            _ => None,
        }
    }

    pub fn delivery_body(&self) -> Option<&str> {
        match self {
            HistoryNote::Delivery { body, .. } if !body.is_empty() => Some(body),
            _ => None,
        }
    }

    pub fn to_model_text(&self) -> String {
        match self {
            HistoryNote::ModeChange { text, .. } => crate::note::mode_change_note(text),
            HistoryNote::Context { name, text }
                if text.trim().is_empty() && name == DEFAULT_CONTEXT_NOTE_NAME =>
            {
                crate::note::cleared_session_context_note()
            }
            HistoryNote::Context { name, text } if text.trim().is_empty() => {
                crate::note::cleared_context_note(name)
            }
            HistoryNote::Context { name, text } if name != DEFAULT_CONTEXT_NOTE_NAME => {
                crate::note::named_context_note(name, text)
            }
            HistoryNote::Context { text, .. } => crate::note::context_note(text),
            HistoryNote::Delivery { text, event, body } => crate::note::delivery_note(
                event.channel(),
                event.model_text().as_deref().unwrap_or(text),
                if event.body_reaches_model() { body } else { "" },
            ),
            HistoryNote::Compaction { text } => crate::note::compaction_note(text),
        }
    }
}

/// A committed assistant message.
///
/// - `invocations` empty ⇒ terminal step (the assistant produced text /
///   reasoning and the conversation continues with the user).
/// - `invocations` non-empty ⇒ tool step. Every tool the model asked for is
///   in this vec, and each one already has its `result` recorded.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AssistantStep {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub content: Option<Content>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub reasoning: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub reasoning_blocks: Vec<ReasoningBlock>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub invocations: Vec<ToolInvocation>,
}

impl AssistantStep {
    /// Terminal step - no tool calls. The conversation continues with the
    /// next user message (or ends if the user does nothing).
    pub fn terminal(
        content: Option<Content>,
        reasoning: Option<String>,
        reasoning_blocks: Vec<ReasoningBlock>,
    ) -> Self {
        Self {
            content,
            reasoning,
            reasoning_blocks,
            invocations: Vec::new(),
        }
    }

    /// Tool step - every `ToolCall` in `calls` is paired with the matching
    /// `ToolOutcome` from `results`. Panics in debug if the lengths or
    /// call_ids don't line up; that's a bug in the caller.
    pub fn with_invocations(
        content: Option<Content>,
        reasoning: Option<String>,
        reasoning_blocks: Vec<ReasoningBlock>,
        invocations: Vec<ToolInvocation>,
    ) -> Self {
        Self {
            content,
            reasoning,
            reasoning_blocks,
            invocations,
        }
    }
}

/// One tool call from an assistant step together with its execution result.
///
/// `arguments` is the JSON-encoded argument object the LLM emitted (kept as
/// a string so the wire format round-trips byte-identically).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolInvocation {
    pub call_id: String,
    pub name: String,
    pub arguments: String,
    pub result: ToolOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub called_at_ms: Option<u64>,
    /// The provider that ran this tool natively, when it is not smelt's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

const TOOL_DENIED: &str =
    "The user denied this tool call. Try a different approach or ask the user for guidance.";
const TOOL_DENIED_REASON: &str = "The user denied this tool call with message: ";
const TOOL_BLOCKED: &str = "The user's permission settings blocked this tool call. Try a different approach or ask the user for guidance.";

impl ToolOutcome {
    /// Keep the decision separate from the explanation sent to the model.
    pub fn denied(reason: Option<String>) -> Self {
        let content = match &reason {
            Some(reason) => format!("{TOOL_DENIED_REASON}{reason}"),
            None => TOOL_DENIED.to_owned(),
        };
        let metadata = serde_json::json!({"denied": true, "reason": reason});
        // A pasted reason can exceed the metadata budget. Never replace the
        // denial with a metadata validation error.
        Self {
            content,
            metadata: crate::validate_tool_metadata(&metadata)
                .ok()
                .map(|_| metadata),
            ..Self::default()
        }
    }

    pub fn blocked() -> Self {
        Self::new(
            TOOL_BLOCKED.to_owned(),
            false,
            Some(serde_json::json!({"denied": true})),
        )
    }

    pub fn is_denied(&self) -> bool {
        match &self.metadata {
            Some(meta) => meta["denied"] == true,
            // Saved text-only results and reasons too large for metadata.
            None => {
                matches!(self.content.as_str(), TOOL_DENIED | TOOL_BLOCKED)
                    || self.content.starts_with(TOOL_DENIED_REASON)
            }
        }
    }

    pub fn denial_reason(&self) -> Option<&str> {
        match &self.metadata {
            Some(meta) if meta["denied"] == true => meta["reason"].as_str(),
            Some(_) => None,
            None => self.content.strip_prefix(TOOL_DENIED_REASON),
        }
    }
}

/// The name a tool call is shown under: a provider's native tools are
/// namespaced as `provider/Name`, which no smelt tool name can collide with.
pub fn displayed_tool_name(provider: Option<&str>, name: &str) -> String {
    match provider {
        Some(provider) => format!("{provider}/{name}"),
        None => name.to_owned(),
    }
}

impl ToolInvocation {
    pub fn displayed_name(&self) -> String {
        displayed_tool_name(self.provider.as_deref(), &self.name)
    }

    pub fn as_tool_call(&self) -> ToolCall {
        ToolCall::new(
            self.call_id.clone(),
            FunctionCall {
                name: self.name.clone(),
                arguments: self.arguments.clone(),
            },
        )
    }
}

impl HistoryItem {
    pub fn system(text: impl Into<String>) -> Self {
        HistoryItem::System {
            content: Content::text(text),
        }
    }

    pub fn user(content: Content) -> Self {
        HistoryItem::User {
            content,
            display: None,
            command: false,
            sent_at_ms: None,
            image_placement: None,
        }
    }

    pub fn user_command(content: Content, display: impl Into<String>) -> Self {
        HistoryItem::User {
            content,
            display: Some(display.into()),
            command: true,
            sent_at_ms: None,
            image_placement: None,
        }
    }

    pub fn with_sent_at_ms(mut self, timestamp_ms: u64) -> Self {
        if let Self::User { sent_at_ms, .. } = &mut self {
            *sent_at_ms = Some(timestamp_ms);
        }
        self
    }

    pub fn note(note: HistoryNote) -> Self {
        HistoryItem::Note(note)
    }

    pub fn note_kind(&self) -> Option<HistoryNoteKind> {
        match self {
            HistoryItem::Note(note) => Some(note.kind()),
            _ => None,
        }
    }

    pub fn is_transcript_visible(&self) -> bool {
        !matches!(
            self,
            HistoryItem::System { .. } | HistoryItem::Note(HistoryNote::Context { .. })
        )
    }

    pub fn note_text(&self) -> Option<&str> {
        match self {
            HistoryItem::Note(note) => Some(note.text()),
            _ => None,
        }
    }

    /// What an assistant step says, without its reasoning or tool calls.
    pub fn assistant_text(&self) -> Option<String> {
        match self {
            HistoryItem::Assistant(step) => step
                .content
                .as_ref()
                .map(|content| content.text_content().into_owned()),
            _ => None,
        }
    }

    pub fn as_note(&self) -> Option<&HistoryNote> {
        match self {
            HistoryItem::Note(note) => Some(note),
            _ => None,
        }
    }

    pub fn assistant(turn: AssistantStep) -> Self {
        HistoryItem::Assistant(turn)
    }

    pub fn as_assistant(&self) -> Option<&AssistantStep> {
        match self {
            HistoryItem::Assistant(turn) => Some(turn),
            _ => None,
        }
    }
}

/// Orders items that join the conversation at the same moment: deliveries
/// gather into runs of one [`DeliveryEvent::run`], each where its first
/// delivery arrived, and keep their arrival order within it. Each other item
/// is a run of its own. `note` gives the note of an item, if it is one.
pub fn in_arrival_runs<T>(items: Vec<T>, note: impl Fn(&T) -> Option<&HistoryNote>) -> Vec<T> {
    let mut first = std::collections::HashMap::new();
    let mut keyed: Vec<(usize, T)> = items
        .into_iter()
        .enumerate()
        .map(|(index, value)| {
            let run = note(&value)
                .and_then(HistoryNote::delivery_event)
                .map(DeliveryEvent::run);
            let key = run.map_or(index, |run| *first.entry(run).or_insert(index));
            (key, value)
        })
        .collect();
    keyed.sort_by_key(|(key, _)| *key);
    keyed.into_iter().map(|(_, value)| value).collect()
}

pub fn replace_last_note_kind(
    items: &mut [HistoryItem],
    item: &HistoryItem,
    kind: HistoryNoteKind,
) -> bool {
    if item.note_kind() != Some(kind) {
        return false;
    }
    let Some(last) = items.last_mut() else {
        return false;
    };
    if last.note_kind() != Some(kind) {
        return false;
    }
    *last = item.clone();
    true
}

impl HistoryAppendView for [HistoryItem] {
    type Error = std::convert::Infallible;

    fn history_len(&self) -> usize {
        self.len()
    }

    fn last_note_projection(&self) -> Result<Option<HistoryNoteProjection>, Self::Error> {
        Ok(self
            .last()
            .and_then(HistoryItem::as_note)
            .map(|note| HistoryNoteProjection {
                kind: note.kind(),
                mode: note.mode().map(str::to_string),
            }))
    }

    fn last_context_note_index(&self, name: &str) -> Result<Option<usize>, Self::Error> {
        Ok(self
            .iter()
            .rposition(|item| item.as_note().and_then(HistoryNote::context_name) == Some(name)))
    }

    fn history_item_matches(&self, index: usize, item: &HistoryItem) -> Result<bool, Self::Error> {
        Ok(self.get(index) == Some(item))
    }

    fn effective_mode_at(&self, index: usize, fallback: &str) -> Result<String, Self::Error> {
        Ok(effective_mode_at(self, index, fallback).to_string())
    }
}

pub fn plan_history_append<V: HistoryAppendView + ?Sized>(
    view: &V,
    append: &HistoryAppend,
) -> Result<HistoryAppendPlan, V::Error> {
    let len = view.history_len();
    match &append.policy {
        HistoryAppendPolicy::Append => Ok(HistoryAppendPlan::Push),
        HistoryAppendPolicy::SetContext { name } => {
            if append.item.as_note().and_then(HistoryNote::context_name) != Some(name.as_str()) {
                return Ok(HistoryAppendPlan::Unchanged);
            }
            let Some(index) = view.last_context_note_index(name)? else {
                return Ok(HistoryAppendPlan::Push);
            };
            if view.history_item_matches(index, &append.item)? {
                Ok(HistoryAppendPlan::Unchanged)
            } else {
                Ok(HistoryAppendPlan::Push)
            }
        }
        HistoryAppendPolicy::ClearContext { name } => {
            let Some(note) = append.item.as_note() else {
                return Ok(HistoryAppendPlan::Unchanged);
            };
            if note.context_name() != Some(name.as_str()) || !note.text().trim().is_empty() {
                return Ok(HistoryAppendPlan::Unchanged);
            }
            let Some(index) = view.last_context_note_index(name)? else {
                return Ok(HistoryAppendPlan::Unchanged);
            };
            if view.history_item_matches(index, &append.item)? {
                Ok(HistoryAppendPlan::Unchanged)
            } else {
                Ok(HistoryAppendPlan::Push)
            }
        }
        HistoryAppendPolicy::ModeChange { base } => {
            let Some(new_mode) = append.item.as_note().and_then(HistoryNote::mode) else {
                return Ok(
                    if append.item.note_kind() == Some(HistoryNoteKind::ModeChange)
                        && view
                            .last_note_projection()?
                            .is_some_and(|note| note.kind == HistoryNoteKind::ModeChange)
                    {
                        HistoryAppendPlan::ReplaceLast
                    } else {
                        HistoryAppendPlan::Push
                    },
                );
            };
            let fallback = append
                .item
                .as_note()
                .and_then(HistoryNote::base_mode)
                .unwrap_or(base.as_str());
            let last = view.last_note_projection()?;
            if last
                .as_ref()
                .is_some_and(|note| note.kind == HistoryNoteKind::ModeChange)
            {
                if last.as_ref().is_some_and(|note| note.mode.is_some())
                    && new_mode == view.effective_mode_at(len.saturating_sub(1), fallback)?
                {
                    Ok(HistoryAppendPlan::RemoveLast)
                } else {
                    Ok(HistoryAppendPlan::ReplaceLast)
                }
            } else if new_mode == view.effective_mode_at(len, fallback)? {
                Ok(HistoryAppendPlan::Unchanged)
            } else {
                Ok(HistoryAppendPlan::Push)
            }
        }
    }
}

pub fn apply_history_append(
    items: &mut Vec<HistoryItem>,
    append: &HistoryAppend,
) -> HistoryAppendResult {
    let plan = plan_history_append(items.as_slice(), append)
        .expect("in-memory history append planning is infallible");
    match plan {
        HistoryAppendPlan::Unchanged => {}
        HistoryAppendPlan::Push => items.push(append.item.clone()),
        HistoryAppendPlan::ReplaceLast => {
            *items
                .last_mut()
                .expect("replace-last plan requires history") = append.item.clone();
        }
        HistoryAppendPlan::RemoveLast => {
            items.pop().expect("remove-last plan requires history");
        }
    }
    plan.result()
}

pub fn effective_mode_at<'a>(
    items: &'a [HistoryItem],
    hist_idx: usize,
    fallback: &'a str,
) -> &'a str {
    let end = hist_idx.min(items.len());
    items[..end]
        .iter()
        .rev()
        .filter_map(HistoryItem::as_note)
        .find_map(HistoryNote::mode)
        .or_else(|| {
            items[end..]
                .iter()
                .filter_map(HistoryItem::as_note)
                .find_map(HistoryNote::base_mode)
        })
        .unwrap_or(fallback)
}

// Provider-wire `Vec<Message>` ↔ semantic `Vec<HistoryItem>` conversion.
//
// `history_to_messages` builds provider requests. `history_from_messages` accepts
// host-hook replacements that still speak the provider message shape and repairs
// orphan tool_use blocks by synthesizing an "interrupted" result.

use crate::message::{Message, Role};
use smelt_text as text;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserHistoryContent {
    Plain,
    CompactionSummary { summary: String },
    ModeChange { text: String },
    Delivery { text: String },
}

pub fn classify_user_history_content(content: &Content) -> UserHistoryContent {
    let text = content.text_content();
    if let Some(summary) = text
        .strip_prefix(COMPACTION_SUMMARY_PREFIX.trim_end())
        .or_else(|| text.strip_prefix(LEGACY_COMPACTION_SUMMARY_PREFIX))
    {
        return UserHistoryContent::CompactionSummary {
            summary: summary.trim_start_matches('\n').to_string(),
        };
    }
    if let Some(note) = text.strip_prefix(crate::note::MODE_NOTE_PREFIX) {
        return UserHistoryContent::ModeChange {
            text: text::trim_whitespace(note).to_owned(),
        };
    }
    if let Some(note) = crate::note::DELIVERY_NOTE_PREFIXES
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))
    {
        return UserHistoryContent::Delivery {
            text: text::trim_whitespace(note).to_owned(),
        };
    }
    UserHistoryContent::Plain
}

pub fn compaction_summary_content(summary: &str) -> Content {
    summary_content(COMPACTION_SUMMARY_PREFIX.trim_end(), summary)
}

fn summary_content(prefix: &str, summary: &str) -> Content {
    if prefix.is_empty() {
        Content::text(summary)
    } else {
        Content::text(format!("{prefix}\n{summary}"))
    }
}

pub fn note_from_user_content(content: &Content) -> Option<HistoryNote> {
    match classify_user_history_content(content) {
        UserHistoryContent::ModeChange { text } => Some(HistoryNote::mode_change(text)),
        UserHistoryContent::Delivery { text } => Some(HistoryNote::notice(text)),
        UserHistoryContent::Plain | UserHistoryContent::CompactionSummary { .. } => None,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HistoryTranscriptProjection {
    User,
    Assistant,
    Mode,
    Delivery,
    Compacted,
}

impl HistoryTranscriptProjection {
    fn from_block_kind(kind: &str) -> Option<Self> {
        match kind {
            "user" => Some(Self::User),
            "assistant" | "thinking" | "tool" | "exec" | "code" => Some(Self::Assistant),
            "mode" => Some(Self::Mode),
            "delivery" => Some(Self::Delivery),
            "compacted" => Some(Self::Compacted),
            _ => None,
        }
    }
}

fn history_item_transcript_projection(item: &HistoryItem) -> Option<HistoryTranscriptProjection> {
    match item {
        HistoryItem::User { content, .. } => match classify_user_history_content(content) {
            UserHistoryContent::Plain => Some(HistoryTranscriptProjection::User),
            UserHistoryContent::CompactionSummary { .. } => {
                Some(HistoryTranscriptProjection::Compacted)
            }
            UserHistoryContent::ModeChange { .. } => Some(HistoryTranscriptProjection::Mode),
            UserHistoryContent::Delivery { .. } => Some(HistoryTranscriptProjection::Delivery),
        },
        HistoryItem::Summary { .. } => Some(HistoryTranscriptProjection::Compacted),
        HistoryItem::Assistant(_) => Some(HistoryTranscriptProjection::Assistant),
        HistoryItem::Note(note) => match note.kind() {
            HistoryNoteKind::ModeChange => Some(HistoryTranscriptProjection::Mode),
            HistoryNoteKind::Delivery => Some(HistoryTranscriptProjection::Delivery),
            HistoryNoteKind::Compaction => Some(HistoryTranscriptProjection::Compacted),
            HistoryNoteKind::Context => None,
        },
        HistoryItem::System { .. } => None,
    }
}

pub fn transcript_block_kind_matches_history_item(block_kind: &str, item: &HistoryItem) -> bool {
    let Some(block_projection) = HistoryTranscriptProjection::from_block_kind(block_kind) else {
        return false;
    };
    history_item_transcript_projection(item) == Some(block_projection)
}

/// Convert user-role wire content into semantic history.
///
/// Reserved `[smelt:*]` prefixes are model-visible encodings for internal
/// notes, not real user turns.
pub fn history_item_from_user_content(content: Content) -> HistoryItem {
    match note_from_user_content(&content) {
        Some(note) => HistoryItem::Note(note),
        None => HistoryItem::user(content),
    }
}

/// Fold provider-wire messages into semantic history.
///
/// This is used when host hooks replace a request with provider messages.
/// Pairs each assistant message that has `tool_calls` with the immediately
/// following `Role::Tool` messages by `tool_call_id`. Any `tool_call` whose
/// id isn't satisfied by a following tool message gets a synthetic
/// "interrupted (resumed)" result so the result is loss-bounded on disk and
/// LLM requests never go out with orphaned tool_use blocks.
pub fn history_from_messages(messages: Vec<Message>) -> Vec<HistoryItem> {
    let mut out: Vec<HistoryItem> = Vec::with_capacity(messages.len());
    let mut i = 0usize;
    while i < messages.len() {
        let m = &messages[i];
        match m.role {
            Role::System => {
                if let Some(c) = m.content.clone() {
                    out.push(HistoryItem::System { content: c });
                }
                i += 1;
            }
            Role::User => {
                if let Some(c) = m.content.clone() {
                    out.push(history_item_from_user_content(c));
                }
                i += 1;
            }
            Role::Assistant => {
                let calls: Vec<ToolCall> = m.tool_calls.clone().unwrap_or_default();
                // Collect Role::Tool messages directly following this
                // assistant. Pair by call_id.
                let mut results_by_id: std::collections::HashMap<String, ToolOutcome> =
                    std::collections::HashMap::new();
                let mut j = i + 1;
                while j < messages.len() && matches!(messages[j].role, Role::Tool) {
                    let message = &messages[j];
                    if let (Some(id), Some(content)) = (&message.tool_call_id, &message.content) {
                        results_by_id.insert(
                            id.clone(),
                            ToolOutcome::from_parts(
                                content.as_text().to_string(),
                                message.is_error,
                                message.tool_metadata.clone(),
                                Vec::new(),
                                message.attachments.clone(),
                            ),
                        );
                    }
                    j += 1;
                }
                let invocations = calls
                    .into_iter()
                    .map(|tc| {
                        let result = results_by_id.remove(&tc.id).unwrap_or_else(|| {
                            ToolOutcome::new(
                                "interrupted (resumed): no recorded tool result".into(),
                                true,
                                None,
                            )
                        });
                        ToolInvocation {
                            call_id: tc.id,
                            name: tc.function.name,
                            arguments: tc.function.arguments,
                            result,
                            elapsed_ms: None,
                            called_at_ms: None,
                            provider: None,
                        }
                    })
                    .collect::<Vec<_>>();
                out.push(HistoryItem::Assistant(AssistantStep {
                    content: m.content.clone(),
                    reasoning: m.reasoning_content.clone(),
                    reasoning_blocks: m.reasoning_details.clone().unwrap_or_default(),
                    invocations,
                }));
                i = j;
            }
            Role::Tool => {
                // Stray tool message with no preceding assistant tool_call -
                // drop it. (This can happen in synthetic test fixtures; real
                // sessions never see it.)
                i += 1;
            }
        }
    }
    out
}

/// Render a slice of `HistoryItem`s back into the provider-wire `Vec<Message>`
/// shape. The result satisfies the
/// assistant-tool_calls ↔ tool_call_id pairing invariant by construction.
pub fn history_to_messages(items: &[HistoryItem]) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::with_capacity(items.len() * 2);
    for item in items {
        match item {
            HistoryItem::System { content } => {
                out.push(Message::system_content(content.clone()));
            }
            HistoryItem::User { content, .. } => {
                out.push(Message::user(content.clone()));
            }
            HistoryItem::Summary { prefix, summary } => {
                out.push(Message::user(summary_content(prefix, summary)));
            }
            HistoryItem::Note(note) => {
                out.push(Message::user(Content::text(note.to_model_text())));
            }
            HistoryItem::Assistant(turn) => {
                let tool_calls = if turn.invocations.is_empty() {
                    None
                } else {
                    Some(
                        turn.invocations
                            .iter()
                            .map(|inv| inv.as_tool_call())
                            .collect(),
                    )
                };
                let reasoning_details = if turn.reasoning_blocks.is_empty() {
                    None
                } else {
                    Some(turn.reasoning_blocks.clone())
                };
                out.push(Message::assistant_with_reasoning(
                    turn.content.clone(),
                    turn.reasoning.clone(),
                    reasoning_details,
                    tool_calls,
                ));
                for inv in &turn.invocations {
                    out.push(
                        Message::tool_with_metadata(
                            inv.call_id.clone(),
                            inv.result.content.clone(),
                            inv.result.is_error,
                            inv.result.metadata.clone(),
                        )
                        .with_attachments(inv.result.attachments.clone()),
                    );
                }
            }
        }
    }
    out
}

/// Number of provider-wire messages emitted for one semantic history item.
/// Keep this in lockstep with [`history_to_messages`].
pub fn history_item_message_count(item: &HistoryItem) -> usize {
    match item {
        HistoryItem::System { .. }
        | HistoryItem::User { .. }
        | HistoryItem::Summary { .. }
        | HistoryItem::Note(_) => 1,
        HistoryItem::Assistant(turn) => 1 + turn.invocations.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::FunctionCall;

    #[test]
    fn image_placement_round_trips_and_is_omitted_when_absent() {
        let mut item = HistoryItem::user(Content::with_images(
            "look".into(),
            vec![("pic.png".into(), "data:image/png;base64,AAA".into())],
        ));
        let unplaced = serde_json::to_value(&item).unwrap();
        assert!(unplaced.get("image_placement").is_none());
        assert_eq!(
            serde_json::from_value::<HistoryItem>(unplaced).unwrap(),
            item
        );

        let placement = ImagePlacement {
            source: format!(
                "look {} then {}",
                smelt_text::ATTACHMENT_MARKER,
                smelt_text::ATTACHMENT_MARKER
            ),
            image_indices: vec![0, 0],
            labels: vec!["pic.png".into(), "copy.png".into()],
        };
        if let HistoryItem::User {
            image_placement, ..
        } = &mut item
        {
            *image_placement = Some(placement.clone());
        }
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(
            json["image_placement"]["image_indices"],
            serde_json::json!([0, 0])
        );
        assert!(!json["image_placement"].to_string().contains("base64"));
        assert_eq!(serde_json::from_value::<HistoryItem>(json).unwrap(), item);
    }

    #[test]
    fn denial_reason_is_independent_of_model_wording() {
        let mut result = ToolOutcome::denied(Some("use nextest".into()));
        result.content = "try another command".into();
        let result: ToolOutcome =
            serde_json::from_value(serde_json::to_value(result).unwrap()).unwrap();
        assert!(result.is_denied());
        assert_eq!(result.denial_reason(), Some("use nextest"));
        for old in [ToolOutcome::blocked(), ToolOutcome::denied(None)] {
            assert!(ToolOutcome::ok(old.content).is_denied());
        }
        assert!(!ToolOutcome::ok("The user denied this tool call yesterday").is_denied());
        let long = "界".repeat(30_000);
        let result = ToolOutcome::denied(Some(long.clone()));
        assert_eq!(result.denial_reason(), Some(long.as_str()));
    }

    fn tc(id: &str, name: &str) -> ToolCall {
        ToolCall::new(
            id.into(),
            FunctionCall {
                name: name.into(),
                arguments: "{}".into(),
            },
        )
    }

    fn mode_item(mode: &str) -> HistoryItem {
        HistoryItem::note(HistoryNote::mode_change_for_mode(
            mode,
            format!("now in {mode} mode"),
        ))
    }

    fn transition_item(base: &str, mode: &str) -> HistoryItem {
        HistoryItem::note(HistoryNote::mode_change_for_transition(
            base,
            mode,
            format!("now in {mode} mode"),
        ))
    }

    #[test]
    fn history_tail_budget_enforces_item_and_byte_limits() {
        let item = HistoryItem::user(Content::text("tail"));
        let item_bytes = serde_json::to_vec(&item).unwrap().len();
        let mut budget = HistoryTailBudget::new(2, Some(item_bytes * 2));

        assert!(budget.try_prepend(&item).unwrap());
        assert!(budget.try_prepend(&item).unwrap());
        assert!(!budget.try_prepend(&item).unwrap());
        assert_eq!(budget.json_bytes(), item_bytes * 2);
        assert_eq!(budget.remaining_bytes(), Some(0));
        assert!(budget.limit_reached());

        let mut undersized = HistoryTailBudget::new(1, Some(item_bytes - 1));
        assert!(!undersized.try_prepend(&item).unwrap());
        assert_eq!(undersized.json_bytes(), 0);
    }

    #[test]
    fn effective_mode_at_uses_transition_base_after_rewind_boundary() {
        let history = vec![
            HistoryItem::user(Content::text("before")),
            transition_item("read", "write"),
            HistoryItem::user(Content::text("after")),
        ];

        assert_eq!(effective_mode_at(&history, 1, "write"), "read");
        assert_eq!(effective_mode_at(&history, 2, "read"), "write");
    }

    #[test]
    fn mode_append_back_to_base_removes_pending_mode_note() {
        let base = crate::mode::AgentMode::parse("read").unwrap();
        let mut history = vec![HistoryItem::user(Content::text("hello"))];

        assert_eq!(
            apply_history_append(
                &mut history,
                &HistoryAppend::mode_change(mode_item("write"), base.clone()),
            ),
            HistoryAppendResult::Pushed
        );
        assert_eq!(
            apply_history_append(
                &mut history,
                &HistoryAppend::mode_change(mode_item("read"), base.clone()),
            ),
            HistoryAppendResult::RemovedLast
        );

        assert_eq!(history, vec![HistoryItem::user(Content::text("hello"))]);
    }

    #[test]
    fn mode_append_replaces_with_distinct_mode() {
        let base = crate::mode::AgentMode::parse("read").unwrap();
        let mut history = vec![
            HistoryItem::user(Content::text("hello")),
            mode_item("write"),
        ];

        assert_eq!(
            apply_history_append(
                &mut history,
                &HistoryAppend::mode_change(mode_item("yolo"), base.clone()),
            ),
            HistoryAppendResult::ReplacedLast
        );

        assert_eq!(
            history
                .last()
                .and_then(HistoryItem::as_note)
                .and_then(HistoryNote::mode),
            Some("yolo")
        );
    }

    #[test]
    fn mode_append_matching_effective_mode_is_noop() {
        let base = crate::mode::AgentMode::parse("read").unwrap();
        let mut history = vec![HistoryItem::user(Content::text("hello"))];

        assert_eq!(
            apply_history_append(
                &mut history,
                &HistoryAppend::mode_change(mode_item("read"), base.clone()),
            ),
            HistoryAppendResult::Unchanged
        );

        assert_eq!(history, vec![HistoryItem::user(Content::text("hello"))]);
    }

    #[test]
    fn assistant_step_with_no_invocations_round_trips() {
        let turn = AssistantStep::terminal(Some(Content::text("hi")), None, vec![]);
        let item = HistoryItem::Assistant(turn);
        let msgs = history_to_messages(std::slice::from_ref(&item));
        let back = history_from_messages(msgs);
        assert_eq!(back, vec![item]);
    }

    #[test]
    fn user_timestamp_round_trips_without_entering_provider_messages() {
        let undated = HistoryItem::user(Content::text("hello"));
        let dated = undated.clone().with_sent_at_ms(1_742_567_823_000);
        let json = serde_json::to_value(&dated).unwrap();
        assert_eq!(json["sent_at_ms"], 1_742_567_823_000u64);
        assert_eq!(serde_json::from_value::<HistoryItem>(json).unwrap(), dated);
        assert_eq!(
            history_to_messages(&[dated]),
            history_to_messages(std::slice::from_ref(&undated))
        );
        let json = serde_json::to_value(&undated).unwrap();
        assert!(json.get("sent_at_ms").is_none());
        assert_eq!(
            serde_json::from_value::<HistoryItem>(json).unwrap(),
            undated
        );
    }

    #[test]
    fn tool_invocation_json_round_trip_preserves_called_at_ms() {
        let invocation = ToolInvocation {
            call_id: "call-1".into(),
            name: "f".into(),
            arguments: "{\"x\":1}".into(),
            result: ToolOutcome::new("ok".into(), false, None),
            elapsed_ms: Some(42),
            called_at_ms: Some(1_700_000_000_123),
            provider: None,
        };

        let json = serde_json::to_value(&invocation).unwrap();
        assert_eq!(json["called_at_ms"], 1_700_000_000_123u64);
        assert_eq!(
            serde_json::from_value::<ToolInvocation>(json).unwrap(),
            invocation
        );

        let untimed = serde_json::json!({
            "call_id": "call-1",
            "name": "f",
            "arguments": "{}",
            "result": { "content": "ok", "is_error": false },
        });
        assert_eq!(
            serde_json::from_value::<ToolInvocation>(untimed)
                .unwrap()
                .called_at_ms,
            None
        );
    }

    #[test]
    fn assistant_with_invocations_round_trips_through_provider_messages() {
        let inv = ToolInvocation {
            call_id: "call-1".into(),
            name: "f".into(),
            arguments: "{\"x\":1}".into(),
            result: ToolOutcome::from_parts(
                "ok".into(),
                false,
                Some(serde_json::json!({ "path": "image.png" })),
                Vec::new(),
                vec![crate::ToolAttachment::from_base64(
                    crate::ToolAttachmentModality::Image,
                    "image/png",
                    "aW1hZ2U=",
                    None,
                )],
            ),
            elapsed_ms: None,
            called_at_ms: None,
            provider: None,
        };
        let item = HistoryItem::Assistant(AssistantStep::with_invocations(
            None,
            None,
            vec![],
            vec![inv],
        ));
        let history = vec![item.clone()];
        let back = history_from_messages(history_to_messages(&history));
        assert_eq!(back, history);
    }

    #[test]
    fn notes_round_trip_through_provider_user_messages() {
        let item = HistoryItem::note(HistoryNote::mode_change("now in write mode"));
        let messages = history_to_messages(std::slice::from_ref(&item));
        assert!(matches!(messages[0].role, Role::User));
        assert!(messages[0].content.as_ref().is_some_and(|content| content
            .text_content()
            .starts_with(crate::note::MODE_NOTE_PREFIX)));
        assert_eq!(history_from_messages(messages), vec![item]);
    }

    #[test]
    fn user_content_helper_classifies_reserved_notes() {
        let process = history_item_from_user_content(Content::text(crate::note::delivery_note(
            DeliveryChannel::Process,
            "background process 751225 exited with code 1",
            "",
        )));
        assert_eq!(
            process,
            HistoryItem::note(HistoryNote::notice(
                "background process 751225 exited with code 1"
            ))
        );

        let mode = history_item_from_user_content(Content::text(crate::note::mode_change_note(
            "now in write mode.",
        )));
        assert_eq!(
            mode,
            HistoryItem::note(HistoryNote::mode_change("now in write mode."))
        );
    }

    #[test]
    fn compaction_summary_stays_user_history_but_projects_as_compacted() {
        let content = compaction_summary_content("# Goal\nRetain this");
        assert_eq!(
            classify_user_history_content(&content),
            UserHistoryContent::CompactionSummary {
                summary: "# Goal\nRetain this".into()
            }
        );
        let item = history_item_from_user_content(content);
        assert!(matches!(item, HistoryItem::User { .. }));
        assert!(transcript_block_kind_matches_history_item(
            "compacted",
            &item
        ));
        assert!(!transcript_block_kind_matches_history_item("user", &item));
    }

    #[test]
    fn summaries_saved_with_the_legacy_prefix_stay_summaries() {
        let content = Content::text(format!(
            "{LEGACY_COMPACTION_SUMMARY_PREFIX}\n# Goal\nRetain this"
        ));
        assert_eq!(
            classify_user_history_content(&content),
            UserHistoryContent::CompactionSummary {
                summary: "# Goal\nRetain this".into()
            }
        );
    }

    #[test]
    fn transcript_block_kinds_follow_semantic_history_projection() {
        let user = HistoryItem::user(Content::text("follow up"));
        let encoded_mode =
            HistoryItem::user(Content::text(crate::note::mode_change_note("write mode")));
        let encoded_process = HistoryItem::user(Content::text(crate::note::delivery_note(
            DeliveryChannel::Agent,
            "message from worker",
            "",
        )));
        let mode = HistoryItem::note(HistoryNote::mode_change("write mode"));
        let process = HistoryItem::note(HistoryNote::notice("process finished"));
        let context = HistoryItem::note(HistoryNote::context("cwd changed"));

        for (kind, item) in [
            ("user", &user),
            ("mode", &encoded_mode),
            ("delivery", &encoded_process),
            ("mode", &mode),
            ("delivery", &process),
        ] {
            assert!(transcript_block_kind_matches_history_item(kind, item));
        }
        for (kind, item) in [
            ("user", &encoded_mode),
            ("mode", &process),
            ("delivery", &mode),
            ("user", &context),
            ("unknown", &context),
        ] {
            assert!(!transcript_block_kind_matches_history_item(kind, item));
        }
    }

    #[test]
    fn context_notes_are_model_visible_replacement_events() {
        let note = HistoryNote::context("Current working directory: /work.");
        let expected = "[smelt:context] Session context replaces earlier session context:\nCurrent working directory: /work.";
        assert_eq!(note.to_model_text(), expected);
        assert_eq!(
            history_to_messages(&[HistoryItem::note(note.clone())])[0]
                .content
                .as_ref()
                .map(Content::text_content)
                .as_deref(),
            Some(expected)
        );
        assert_eq!(
            HistoryNote::named_context(DEFAULT_CONTEXT_NOTE_NAME, "").to_model_text(),
            "[smelt:context] Session context is no longer active. Ignore earlier session context."
        );
    }

    #[test]
    fn named_context_updates_append_without_rewriting_history() {
        let mut history = vec![
            HistoryItem::note(HistoryNote::named_context("plugin", "plugin one")),
            HistoryItem::note(HistoryNote::named_context("goal", "goal one")),
        ];
        let update = HistoryItem::note(HistoryNote::named_context("plugin", "plugin two"));

        assert_eq!(
            apply_history_append(
                &mut history,
                &HistoryAppend::set_context(update.clone(), "plugin"),
            ),
            HistoryAppendResult::Pushed
        );
        assert_eq!(history.last(), Some(&update));
        assert_eq!(history.len(), 3);
        assert_eq!(
            history
                .last()
                .and_then(HistoryItem::as_note)
                .map(HistoryNote::to_model_text),
            Some(
                "[smelt:context] Named context \"plugin\" replaces earlier context with the same name:\nplugin two"
                    .to_string()
            )
        );
        assert_eq!(
            apply_history_append(&mut history, &HistoryAppend::set_context(update, "plugin"),),
            HistoryAppendResult::Unchanged
        );
    }

    #[test]
    fn context_note_policy_name_mismatch_is_unchanged() {
        let mut history = vec![HistoryItem::note(HistoryNote::named_context(
            "cwd", "cwd one",
        ))];

        assert_eq!(
            apply_history_append(
                &mut history,
                &HistoryAppend::set_context(
                    HistoryItem::note(HistoryNote::named_context("goal", "goal one")),
                    "cwd",
                ),
            ),
            HistoryAppendResult::Unchanged
        );

        assert_eq!(
            history,
            vec![HistoryItem::note(HistoryNote::named_context(
                "cwd", "cwd one"
            ))]
        );

        let mismatched_remove = HistoryAppend {
            item: HistoryItem::note(HistoryNote::named_context("goal", "")),
            policy: HistoryAppendPolicy::ClearContext { name: "cwd".into() },
        };
        assert_eq!(
            apply_history_append(&mut history, &mismatched_remove),
            HistoryAppendResult::Unchanged
        );
    }

    #[test]
    fn removing_named_context_appends_model_visible_tombstone_once() {
        let mut history = vec![
            HistoryItem::note(HistoryNote::named_context("cwd", "cwd")),
            HistoryItem::note(HistoryNote::named_context("goal", "goal")),
        ];
        let remove = HistoryAppend::clear_context("goal");

        assert_eq!(
            apply_history_append(&mut history, &remove),
            HistoryAppendResult::Pushed
        );
        assert_eq!(history.len(), 3);
        assert_eq!(history.last(), Some(&remove.item));
        assert_eq!(
            history.last().and_then(HistoryItem::as_note).map(HistoryNote::to_model_text),
            Some(
                "[smelt:context] Named context \"goal\" is no longer active. Ignore earlier context with this name."
                    .to_string()
            )
        );
        assert_eq!(
            apply_history_append(&mut history, &remove),
            HistoryAppendResult::Unchanged
        );
    }

    #[test]
    fn context_note_deserialize_defaults_to_cwd_name() {
        let note: HistoryNote = serde_json::from_value(serde_json::json!({
            "note_kind": "context",
            "text": "Current working directory: /work."
        }))
        .expect("deserialize context note");

        assert_eq!(note.context_name(), Some(DEFAULT_CONTEXT_NOTE_NAME));
    }

    #[test]
    fn ordinary_user_content_stays_user() {
        let item = history_item_from_user_content(Content::text("hello"));
        assert!(
            matches!(item, HistoryItem::User { content, .. } if content.text_content() == "hello")
        );
    }

    #[test]
    fn notes_serialize_without_kind_field_collision() {
        let item = HistoryItem::note(HistoryNote::mode_change_for_mode(
            "write",
            "now in write mode",
        ));
        let json = serde_json::to_value(&item).expect("serialize note item");
        assert_eq!(json["kind"], "note");
        assert_eq!(json["note_kind"], "mode_change");
        assert_eq!(json["mode"], "write");
        assert_eq!(json["text"], "now in write mode");
        let back: HistoryItem = serde_json::from_value(json).expect("deserialize note item");
        assert_eq!(back, item);
    }

    #[test]
    fn custom_delivery_retains_topic_label_and_model_body() {
        let event = DeliveryEvent::Custom {
            topic: "alarm".into(),
            label: "Scheduled wakeup".into(),
        };
        assert_eq!(event.field_value("topic").as_deref(), Some("alarm"));
        let note = HistoryNote::delivery(event, "Review CI");
        assert_eq!(
            note.to_model_text(),
            "[smelt:event] Scheduled wakeup:\nReview CI"
        );
        let item = HistoryItem::note(note);
        let encoded = serde_json::to_vec(&item).unwrap();
        assert_eq!(
            serde_json::from_slice::<HistoryItem>(&encoded).unwrap(),
            item
        );
    }

    #[test]
    fn delivery_serializes_its_typed_event() {
        let item = HistoryItem::note(HistoryNote::delivery(
            DeliveryEvent::process_ended("751225", Some(1), JobTermination::Exited),
            "",
        ));
        let json = serde_json::to_value(&item).expect("serialize note item");
        assert_eq!(json["kind"], "note");
        assert_eq!(json["note_kind"], "delivery");
        assert_eq!(json["text"], "background process 751225 exited with code 1");
        assert_eq!(json["event"]["event"], "process_ended");
        assert_eq!(json["event"]["process_id"], "751225");
        assert_eq!(json["event"]["termination"], "exited");
        assert_eq!(json["event"]["exit_code"], 1);
        assert!(json.get("body").is_none());
        let back: HistoryItem = serde_json::from_value(json).expect("deserialize note item");
        assert_eq!(back, item);

        let oom = HistoryNote::delivery(
            DeliveryEvent::process_ended("proc_123", None, JobTermination::OutOfMemory),
            "",
        );
        assert_eq!(
            oom.text(),
            "background process proc_123 was terminated after an out-of-memory event"
        );
    }

    #[test]
    fn each_channel_tells_the_model_what_arrived_and_its_body() {
        let message = HistoryNote::delivery(
            DeliveryEvent::AgentMessage {
                from: "worker".into(),
            },
            "Tests pass.",
        );
        assert_eq!(
            message.to_model_text(),
            "[smelt:agent] message from worker:\nTests pass."
        );
        // A finished process keeps its output out of the notification.
        let process = HistoryNote::delivery(
            DeliveryEvent::process_ended("proc_1", Some(0), JobTermination::Exited),
            "stdout\nstderr",
        );
        assert_eq!(process.delivery_body(), Some("stdout\nstderr"));
        assert_eq!(
            process.to_model_text(),
            "[smelt:process] background process proc_1 finished successfully"
        );
        // People read the name of a process; the model also needs its ID.
        let named = HistoryNote::delivery(
            DeliveryEvent::process_ended("proc_1", Some(1), JobTermination::Exited)
                .named(process_name(Some("Run core\ntests"), "cargo test")),
            "",
        );
        assert_eq!(
            named.text(),
            "background process Run core tests exited with code 1"
        );
        assert_eq!(
            named.to_model_text(),
            "[smelt:process] background process proc_1 (Run core tests) exited with code 1"
        );
        for note in [message, process, named] {
            let item = HistoryItem::note(note);
            let json = serde_json::to_value(&item).unwrap();
            assert_eq!(serde_json::from_value::<HistoryItem>(json).unwrap(), item);
        }
    }

    #[test]
    fn deliveries_join_in_runs_ordered_by_first_arrival() {
        let message = |from: &str| {
            HistoryItem::note(HistoryNote::delivery(
                DeliveryEvent::AgentMessage { from: from.into() },
                "",
            ))
        };
        let process = |id: &str| {
            HistoryItem::note(HistoryNote::delivery(
                DeliveryEvent::process_ended(id, Some(0), JobTermination::Exited),
                "",
            ))
        };
        let mode = mode_item("write");
        let arrived = vec![
            message("a"),
            process("1"),
            mode.clone(),
            message("b"),
            process("2"),
        ];
        assert_eq!(
            in_arrival_runs(arrived, HistoryItem::as_note),
            vec![message("a"), message("b"), process("1"), process("2"), mode]
        );
    }

    #[test]
    fn delivery_fields_flatten_the_event_with_what_follows_from_it() {
        let oom = DeliveryEvent::process_ended("7", None, JobTermination::OutOfMemory);
        assert_eq!(
            serde_json::to_value(oom.fields()).unwrap(),
            serde_json::json!({
                "event": "process_ended",
                "process_id": "7",
                "termination": "oom",
                "run": "process",
                "failed": true,
                "job_id": "7",
                "source_before": "background process ",
                "source": "7",
                "source_after": " was terminated after an out-of-memory event",
            })
        );
        assert_eq!(oom.field_value("failed").as_deref(), Some("true"));
        assert_eq!(oom.field_value("exit_code"), None);
        let blocked = DeliveryEvent::AgentEnded {
            agent_id: "a1".into(),
            title: "Review".into(),
            status: crate::AgentStatus::Blocked,
            ended_at_ms: None,
        };
        assert_eq!(blocked.field_value("status").as_deref(), Some("blocked"));
        assert_eq!(blocked.field_value("run").as_deref(), Some("agent"));
        assert!(blocked.failed());
    }

    #[test]
    fn orphan_tool_use_in_provider_messages_is_repaired_with_interrupted_result() {
        // Mimic the broken state from issue #8: assistant with tool_calls
        // followed by no Tool messages.
        let messages = vec![
            Message::user(Content::text("go")),
            Message::assistant_with_reasoning(
                None,
                None,
                None,
                Some(vec![tc("web_fetch:36", "web_fetch")]),
            ),
        ];
        let history = history_from_messages(messages);
        let assistant = history
            .iter()
            .find_map(|i| i.as_assistant())
            .expect("assistant step");
        assert_eq!(assistant.invocations.len(), 1);
        assert!(assistant.invocations[0].result.is_error);
        assert!(assistant.invocations[0]
            .result
            .content
            .contains("interrupted"));
    }

    #[test]
    fn pairs_assistant_with_immediately_following_tool_messages() {
        let messages = vec![
            Message::user(Content::text("go")),
            Message::assistant_with_reasoning(
                None,
                None,
                None,
                Some(vec![tc("a", "f"), tc("b", "g")]),
            ),
            Message::tool("a".into(), "result-a", false),
            Message::tool("b".into(), "result-b", true),
        ];
        let history = history_from_messages(messages);
        let assistant = history
            .iter()
            .find_map(|i| i.as_assistant())
            .expect("assistant step");
        assert_eq!(assistant.invocations.len(), 2);
        assert_eq!(assistant.invocations[0].result.content, "result-a");
        assert!(!assistant.invocations[0].result.is_error);
        assert_eq!(assistant.invocations[1].result.content, "result-b");
        assert!(assistant.invocations[1].result.is_error);
    }
}
