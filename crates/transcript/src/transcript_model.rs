//! Transcript domain model: content-addressed block store, layout cache,
//! and mutable sidecar state (tool output, exec output). Held inside
//! `content::transcript::Transcript`, which adds streaming.

use crate::content::tool_draft::{ToolArguments, ToolDraft, ToolDraftAppend};
use crate::image_label::ImageLabel;
use crate::paused_timer::PausedTimer;
use crate::transcript_content::{ContentId, ContentStore, SharedContentSlice, TranscriptContent};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Handle to an in-flight tool call; full mutable state lives on its transcript block.
pub struct ActiveTool {
    pub invocation_id: protocol::InvocationId,
    pub(crate) block_id: BlockId,
    timer: PausedTimer,
}

impl ActiveTool {
    pub fn new(
        invocation_id: protocol::InvocationId,
        block_id: BlockId,
        start_time: Instant,
    ) -> Self {
        Self {
            invocation_id,
            block_id,
            timer: PausedTimer::new(start_time),
        }
    }

    pub fn elapsed_at(&self, now: Instant) -> Duration {
        self.timer.elapsed_at(now)
    }

    pub fn pause(&mut self, now: Instant) {
        self.timer.pause(now);
    }

    pub fn resume(&mut self, now: Instant) {
        self.timer.resume(now);
    }
}

pub use protocol::ask::ConfirmChoice;

#[derive(Clone, Debug)]
pub struct ConfirmRequest {
    pub invocation_id: protocol::InvocationId,
    pub call_id: String,
    /// The name permission rules match.
    pub tool_name: String,
    /// The provider that runs this tool natively, when it is not smelt's.
    pub provider: Option<String>,
    /// The agent's own tool for a call it runs natively, even when
    /// `tool_name` is a smelt tool.
    pub native: Option<protocol::NativeTool>,
    pub args: std::collections::HashMap<String, serde_json::Value>,
    /// The access the permission policy resolved for this call.
    pub access: protocol::Access,
    /// Styled summary of the pending call. Sole source for the dialog
    /// body header.
    pub summary: protocol::StyledLines,
    pub request_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ToolStatus {
    Pending,
    Confirm,
    Ok,
    Err,
    Denied,
}

impl ToolStatus {
    pub fn label(self) -> &'static str {
        match self {
            ToolStatus::Pending => "pending",
            ToolStatus::Confirm => "confirm",
            ToolStatus::Ok => "ok",
            ToolStatus::Err => "err",
            ToolStatus::Denied => "denied",
        }
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ToolOutputContentField {
    pub name: String,
    pub content: TranscriptContent,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ToolOutput {
    pub content: TranscriptContent,
    pub is_error: bool,
    pub metadata: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content_fields: Vec<ToolOutputContentField>,
}

impl ToolOutput {
    pub fn new(
        content: impl Into<TranscriptContent>,
        is_error: bool,
        metadata: Option<serde_json::Value>,
    ) -> Self {
        Self {
            content: content.into(),
            is_error,
            metadata,
            content_fields: Vec::new(),
        }
    }

    /// What the transcript shows of `outcome`. The first image the model saw
    /// becomes the `image` field, unless the tool shows one of its own.
    pub fn from_outcome(outcome: protocol::ToolOutcome) -> Self {
        let mut output = Self::from_display_content(
            outcome.content,
            outcome.is_error,
            outcome.metadata,
            outcome.display_content,
        );
        if output.content_field("image").is_none() {
            let image = outcome
                .attachments
                .iter()
                .find(|file| file.modality() == protocol::ToolAttachmentModality::Image);
            output
                .content_fields
                .extend(image.map(|image| ToolOutputContentField {
                    name: "image".into(),
                    content: image.shared_data_url().into(),
                }));
        }
        output
    }

    pub(crate) fn from_display_content(
        content: impl Into<TranscriptContent>,
        is_error: bool,
        metadata: Option<serde_json::Value>,
        display_content: Vec<protocol::ToolDisplayContent>,
    ) -> Self {
        Self {
            content: content.into(),
            is_error,
            metadata,
            content_fields: display_content
                .into_iter()
                .map(|field| ToolOutputContentField {
                    name: field.name,
                    content: field.content.into(),
                })
                .collect(),
        }
    }

    pub fn content_field(&self, name: &str) -> Option<&TranscriptContent> {
        self.content_fields
            .iter()
            .find(|field| field.name == name)
            .map(|field| &field.content)
    }

    fn registered_contents(&self) -> impl Iterator<Item = &TranscriptContent> {
        std::iter::once(&self.content).chain(self.content_fields.iter().map(|field| &field.content))
    }
}

pub type ToolOutputRef = Box<ToolOutput>;

/// How a block's output reads: terminal text that may carry ANSI styles, or
/// Markdown an agent wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputFormat {
    Ansi,
    Markdown,
}

/// The complete output of a block, as [`BlockHistory::block_output`] finds it.
#[derive(Debug)]
pub struct BlockOutput<'a> {
    /// What produced the output, in one line.
    pub title: String,
    pub content: &'a TranscriptContent,
    pub format: OutputFormat,
}

/// Typed updates to the mutable state of a committed tool call.
///
/// Elapsed synchronization is animation state. It remains observable to renderers
/// without changing the tool's retained presentation identity or dirtying its
/// persisted record. Every other mutation can change renderer structure and advances
/// the presentation revision.
#[derive(Debug)]
pub enum ToolStateMutation {
    SyncElapsed(Duration),
    SetElapsedActive {
        elapsed: Duration,
        active: bool,
    },
    SetStatus {
        status: ToolStatus,
        elapsed: Option<Duration>,
    },
    SetUserMessage(String),
    /// Shows the running call in the background, with its time stopped at
    /// `elapsed`, or, with `false`, as waited for again.
    SetInBackground {
        in_background: bool,
        elapsed: Duration,
    },
    Finish {
        status: ToolStatus,
        output: Option<ToolOutputRef>,
        elapsed: Option<Duration>,
    },
    /// The work the call left running in the background ended, `elapsed`
    /// after the call started when that is known.
    EndBackground {
        outcome: protocol::BackgroundOutcome,
        elapsed: Option<Duration>,
    },
    SetDisplayState(Option<Arc<serde_json::Value>>),
}

impl ToolStateMutation {
    fn is_animation_only(&self) -> bool {
        matches!(self, Self::SyncElapsed(_))
    }

    fn search_changed(&self) -> bool {
        matches!(
            self,
            Self::SetStatus { .. } | Self::SetUserMessage(_) | Self::Finish { .. }
        )
    }

    fn apply(self, state: &mut ToolState) {
        match self {
            Self::SyncElapsed(elapsed) => state.elapsed = Some(elapsed),
            Self::SetElapsedActive { elapsed, active } => {
                state.elapsed = Some(elapsed);
                state.elapsed_active = active;
            }
            Self::SetStatus { status, elapsed } => {
                state.status = status;
                state.elapsed_active = status == ToolStatus::Pending;
                if let Some(elapsed) = elapsed {
                    state.elapsed = Some(elapsed);
                }
            }
            Self::SetUserMessage(message) => state.user_message = Some(message),
            Self::SetInBackground {
                in_background,
                elapsed,
            } => {
                state.in_background = in_background;
                state.elapsed = Some(elapsed);
                state.elapsed_active = !in_background && state.status == ToolStatus::Pending;
            }
            Self::Finish {
                status,
                output,
                elapsed,
            } => {
                state.status = status;
                if let Some(output) = output {
                    state.output = Some(output);
                }
                state.elapsed = elapsed;
                state.elapsed_active = false;
                state.preview_output = None;
                state.in_background = false;
            }
            Self::EndBackground { outcome, elapsed } => {
                state.background_outcome = Some(outcome);
                state.elapsed = elapsed;
            }
            Self::SetDisplayState(display_state) => state.display_state = display_state,
        }
    }
}

/// Mutable side state for a committed `Block::ToolCall`, keyed by its `BlockId`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ToolState {
    pub status: ToolStatus,
    /// Live only: the call as the session process that started it knows it.
    #[serde(skip)]
    pub invocation_id: Option<protocol::InvocationId>,
    pub elapsed: Option<Duration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub called_at_ms: Option<u64>,
    #[serde(default)]
    pub elapsed_active: bool,
    pub output: Option<ToolOutputRef>,
    pub user_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_output: Option<ToolOutputRef>,
    /// Live only: the running call's work continues in the background, so
    /// nothing waits for its result.
    #[serde(skip)]
    pub in_background: bool,
    /// How the work the call left running in the background ended. `None`
    /// while it runs, and for calls without background work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_outcome: Option<protocol::BackgroundOutcome>,
    /// What the tool last asked its renderer to show, during the call or after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_state: Option<Arc<serde_json::Value>>,
}

/// A call whose background work still runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningBackgroundJob {
    pub block_id: BlockId,
    pub job_id: String,
}

/// Where the work a tool call left running in the background stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackgroundState {
    Running,
    Ended(protocol::BackgroundOutcome),
}

impl BackgroundState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Ended(outcome) => outcome.as_str(),
        }
    }
}

impl ToolState {
    /// A call with `status` and nothing else to tell yet.
    pub fn new(status: ToolStatus) -> Self {
        Self {
            status,
            invocation_id: None,
            elapsed: None,
            called_at_ms: None,
            elapsed_active: false,
            output: None,
            user_message: None,
            preview_output: None,
            in_background: false,
            background_outcome: None,
            display_state: None,
        }
    }

    /// The job a successful call left running in the background, named by
    /// its result's `metadata.background_id`.
    pub fn background_id(&self) -> Option<&str> {
        let output = self.output.as_deref().filter(|output| !output.is_error)?;
        output
            .metadata
            .as_ref()?
            .get("background_id")?
            .as_str()
            .filter(|id| !id.is_empty())
    }

    /// Includes a detached call before its launch result arrives.
    pub fn display_background_state(&self) -> Option<&'static str> {
        if self.in_background {
            Some("running")
        } else {
            self.background_state().map(|state| state.label())
        }
    }

    pub fn background_state(&self) -> Option<BackgroundState> {
        let output = self.output.as_deref().filter(|output| !output.is_error)?;
        let metadata = output.metadata.as_ref()?;
        if metadata.get("background")?.as_bool() != Some(true) {
            return None;
        }
        Some(match self.background_outcome {
            Some(outcome) => BackgroundState::Ended(outcome),
            None if self.background_id().is_some() => BackgroundState::Running,
            None => BackgroundState::Ended(protocol::BackgroundOutcome::Stopped),
        })
    }

    pub fn content(&self, channel: ContentChannel) -> Option<&TranscriptContent> {
        match channel {
            ContentChannel::ToolOutput => self.output.as_deref().map(|output| &output.content),
            ContentChannel::ToolPreview => {
                self.preview_output.as_deref().map(|output| &output.content)
            }
            _ => None,
        }
    }

    pub fn registered_contents(&self) -> impl Iterator<Item = &TranscriptContent> {
        self.output
            .iter()
            .chain(self.preview_output.iter())
            .flat_map(|output| output.registered_contents())
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self.status,
            ToolStatus::Ok | ToolStatus::Err | ToolStatus::Denied
        )
    }
}

/// A transcript entry the model still receives verbatim after a compaction
/// checkpoint. The compacted marker renders these again after its summary.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum KeptHistoryItem {
    User {
        text: String,
    },
    Assistant {
        content: String,
    },
    Tool {
        name: String,
        summary: protocol::StyledLines,
        status: ToolStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        presentation: Option<Box<crate::tool_presentation::ToolPresentation>>,
    },
}

impl KeptHistoryItem {
    fn dynamic_retained_bytes(&self) -> usize {
        match self {
            Self::User { text } | Self::Assistant { content: text } => text.capacity(),
            Self::Tool {
                name,
                summary,
                presentation,
                ..
            } => name
                .capacity()
                .saturating_add(summary.dynamic_retained_bytes())
                .saturating_add(presentation.as_ref().map_or(0, |presentation| {
                    std::mem::size_of::<crate::tool_presentation::ToolPresentation>()
                        .saturating_add(presentation.dynamic_retained_bytes())
                })),
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Block {
    #[serde(deserialize_with = "crate::image_label::deserialize_user")]
    User {
        text: String,
        /// Labels of the message's images, in text order.
        image_labels: Vec<ImageLabel>,
        /// Whether the leading slash-command token receives accent styling.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        command: bool,
        /// Submission time as Unix epoch milliseconds, absent for undated history.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sent_at_ms: Option<u64>,
    },
    Mode {
        text: String,
        icon: String,
        hl_group: String,
    },
    /// What joined the conversation on its own, and what it carries.
    Delivery {
        text: String,
        #[serde(default)]
        event: protocol::DeliveryEvent,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        body: Option<TranscriptContent>,
    },
    Thinking {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        summary_titles: Vec<String>,
        content: TranscriptContent,
        #[serde(default)]
        kind: protocol::ReasoningKind,
    },
    Text {
        content: TranscriptContent,
    },
    CodeLine {
        content: String,
        lang: String,
    },
    ToolDraft(ToolDraft),
    ToolCall {
        call_id: String,
        name: String,
        /// Styled summary, produced by the tool's `summary(args)` Lua
        /// hook. The renderer consumes the styled spans; for plain-text
        /// callers (copy, search, snapshots) call `summary.as_plain_text()`.
        summary: protocol::StyledLines,
        args: ToolArguments,
    },
    Exec {
        command: String,
        output: TranscriptContent,
    },
    Compacted {
        summary: String,
        /// History the model still receives verbatim after this
        /// checkpoint, oldest first.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        kept: Vec<KeptHistoryItem>,
    },
    CompactionPreview {
        summary: String,
    },
}

impl Block {
    pub fn normalize_content(self) -> Self {
        match self {
            Block::Thinking {
                title,
                summary_titles,
                content,
                kind,
            } => Block::Thinking {
                title,
                summary_titles,
                content: crate::content::markdown_stream::normalize_thinking_title_spacing(content),
                kind,
            },
            other => other,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Block::User { .. } => "user",
            Block::Mode { .. } => "mode",
            Block::Delivery { .. } => "delivery",
            Block::Thinking { .. } => "thinking",
            Block::Text { .. } => "assistant",
            Block::CodeLine { .. } => "code",
            Block::ToolDraft(_) | Block::ToolCall { .. } => "tool",
            Block::Exec { .. } => "exec",
            Block::Compacted { .. } => "compacted",
            Block::CompactionPreview { .. } => "compaction_preview",
        }
    }

    /// Whether a viewport content anchor inside this block can be reused across
    /// later projection frames. Live-rewritten blocks can shift their rendered
    /// rows while preserving `BlockId`, so row-based viewport gestures should
    /// fall back to the resolved row instead.
    pub fn is_stable_scroll_anchor(&self) -> bool {
        !matches!(
            self,
            Block::ToolDraft(ToolDraft {
                finished: false,
                ..
            })
        )
    }

    pub fn row_estimate_text(&self) -> Option<BlockText<'_>> {
        match self {
            Block::User { text, .. }
            | Block::Delivery { text, .. }
            | Block::Compacted { summary: text, .. }
            | Block::CompactionPreview { summary: text }
            | Block::CodeLine { content: text, .. } => Some(BlockText::Plain(text)),
            Block::Text { content } => Some(BlockText::Content(content)),
            Block::Thinking {
                title,
                summary_titles,
                content,
                ..
            } => Some(BlockText::Thinking {
                title: title.as_deref(),
                summary_titles,
                content,
            }),
            Block::Mode { text, icon, .. } => Some(BlockText::Prefixed { prefix: icon, text }),
            Block::Exec { command, output } => Some(BlockText::Exec { command, output }),
            Block::ToolDraft(_) | Block::ToolCall { .. } => None,
        }
    }

    /// The first nonblank line, as navigation lists show it: a tool call is
    /// named after its tool.
    pub fn first_line(&self) -> String {
        match self.row_estimate_text() {
            Some(text) => text.first_source_line(),
            None => self.tool_name().unwrap_or_default().to_owned(),
        }
    }

    /// Stable content hash of this block. Two blocks with the same
    /// content hash produce identical `LayoutIr` for the same
    /// `LayoutKey` and `ToolState`. For `ToolCall`, `ToolState` (status
    /// / output / elapsed) is deliberately *not* hashed - mutable tool
    /// state lives separately and is invalidated via
    /// `BlockHistory::invalidate_block_layout`.
    pub fn content_hash(&self) -> u64 {
        match self {
            Self::ToolDraft(draft) => draft.content_hash(),
            Self::ToolCall {
                call_id,
                name,
                summary,
                args,
            } => crate::hash::hash_serializable(&(
                "tool_call",
                call_id,
                name,
                summary,
                args.content_hash(),
            )),
            _ => crate::hash::hash_serializable(self),
        }
    }

    /// Raw source text for the block, before markdown rendering. Used
    /// by whole-block yank so copying a rendered markdown block returns
    /// the original `**bold**`, `` `code` ``, fenced ```` ``` ```` blocks,
    /// `|` tables, `---` rules, etc. - instead of walking display cells
    /// (which strips inline markup).
    ///
    /// Returns `None` for structured blocks (tool calls,
    /// confirm dialogs) that don't have a single "markdown source"; the
    /// caller falls back to cell-walking for those.
    pub fn raw_text(&self) -> Option<String> {
        match self {
            Block::User { text, .. } => Some(text.clone()),
            Block::Mode { text, icon, .. } => Some(format!("{icon}{text}")),
            Block::Delivery {
                text, body: output, ..
            } => Some(match output {
                Some(output) => format!("{text}\n{}", output.snapshot()),
                None => text.clone(),
            }),
            Block::Text { content } => Some(content.snapshot()),
            Block::Thinking {
                title,
                summary_titles,
                content,
                ..
            } => Some(thinking_markdown_source(
                title.as_deref(),
                summary_titles,
                &content.snapshot(),
            )),
            Block::Compacted { summary, .. } | Block::CompactionPreview { summary } => {
                Some(summary.clone())
            }
            Block::CodeLine { content, .. } => Some(content.clone()),
            Block::Exec { command, output } => Some(format!("$ {command}\n{}", output.snapshot())),
            Block::ToolDraft(_) | Block::ToolCall { .. } => None,
        }
    }

    pub fn content(&self, channel: ContentChannel) -> Option<&TranscriptContent> {
        match (self, channel) {
            (Self::Text { content } | Self::Thinking { content, .. }, ContentChannel::Primary) => {
                Some(content)
            }
            (Self::Delivery { body, .. }, ContentChannel::Primary) => body.as_ref(),
            (Self::ToolDraft(draft), ContentChannel::DraftArguments) => Some(&draft.raw_arguments),
            (Self::Exec { output, .. }, ContentChannel::ExecOutput) => Some(output),
            _ => None,
        }
    }

    pub fn registered_contents(&self) -> Vec<&TranscriptContent> {
        match self {
            Self::Text { content } | Self::Thinking { content, .. } => vec![content],
            Self::Delivery { body, .. } => body.iter().collect(),
            Self::ToolDraft(draft) => draft.contents().collect(),
            Self::ToolCall { args, .. } => args.contents().collect(),
            Self::Exec { output, .. } => vec![output],
            _ => Vec::new(),
        }
    }

    pub fn tool_name(&self) -> Option<&str> {
        match self {
            Self::ToolDraft(draft) => Some(&draft.name),
            Self::ToolCall { name, .. } => Some(name),
            _ => None,
        }
    }

    /// The background job this note reports ended: its ID, how it ended,
    /// and when.
    pub fn ended_background_job(
        &self,
    ) -> Option<(String, protocol::BackgroundOutcome, Option<u64>)> {
        match self {
            Block::Delivery { event, .. } => event
                .ended_job()
                .map(|(id, outcome, at)| (id.to_owned(), outcome, at)),
            _ => None,
        }
    }

    pub fn tool_call_id(&self) -> Option<&str> {
        match self {
            Self::ToolDraft(draft) => draft.call_id.as_deref(),
            Self::ToolCall { call_id, .. } => Some(call_id),
            _ => None,
        }
    }

    pub fn delivery_event(&self) -> Option<&protocol::DeliveryEvent> {
        match self {
            Self::Delivery { event, .. } => Some(event),
            _ => None,
        }
    }

    pub fn arg_field(&self, arg: &str) -> Option<&serde_json::Value> {
        match self {
            Self::ToolDraft(draft) => draft.arguments.get(arg),
            Self::ToolCall { args, .. } => args.get(arg),
            _ => None,
        }
    }
}

pub(crate) fn thinking_markdown_source(
    title: Option<&str>,
    summary_titles: &[String],
    content: &str,
) -> String {
    let mut sections = Vec::with_capacity(summary_titles.len().saturating_add(1));
    if summary_titles.is_empty() {
        if let Some(title) = title {
            sections.push(format!("**{title}**"));
        }
    } else {
        sections.extend(summary_titles.iter().map(|title| format!("**{title}**")));
    }
    if !content.is_empty() {
        sections.push(content.to_string());
    }
    sections.join("\n")
}

/// Stable monotonic per-session handle. Mutating a block in place preserves its
/// `BlockId`; content changes are detected via `LayoutKey::content_hash`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct BlockId(pub u64);

impl BlockId {
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContentChannel {
    Primary,
    ToolOutput,
    ToolPreview,
    ExecOutput,
    DraftArguments,
    DraftField,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptPatchOperation {
    Insert {
        id: BlockId,
        index: usize,
    },
    Append {
        id: BlockId,
        content_id: ContentId,
        channel: ContentChannel,
        byte_range: std::ops::Range<usize>,
    },
    Replace {
        id: BlockId,
    },
    SetStatus {
        id: BlockId,
    },
    SetSideState {
        id: BlockId,
    },
    SetAnimationState {
        id: BlockId,
    },
    Remove {
        id: BlockId,
        index: usize,
    },
    Commit {
        id: BlockId,
    },
    Reset,
}

impl TranscriptPatchOperation {
    fn block_id(&self) -> Option<BlockId> {
        match self {
            Self::Insert { id, .. }
            | Self::Append { id, .. }
            | Self::Replace { id }
            | Self::SetStatus { id }
            | Self::SetSideState { id }
            | Self::SetAnimationState { id }
            | Self::Remove { id, .. }
            | Self::Commit { id } => Some(*id),
            Self::Reset => None,
        }
    }

    fn is_structural(&self) -> bool {
        matches!(
            self,
            Self::Insert { .. } | Self::Remove { .. } | Self::Reset
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptPatch {
    pub revision: u64,
    pub operations: Vec<TranscriptPatchOperation>,
    pub navigation_changed: bool,
    pub search_changed: bool,
    pub persistable_changed: bool,
}

impl TranscriptPatch {
    fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(
            self.operations
                .capacity()
                .saturating_mul(std::mem::size_of::<TranscriptPatchOperation>()),
        )
    }

    fn coalesce<'a>(revision: u64, patches: impl IntoIterator<Item = &'a TranscriptPatch>) -> Self {
        let mut navigation_changed = false;
        let mut search_changed = false;
        let mut persistable_changed = false;
        let mut replaced = HashSet::new();
        let mut status_changed = HashSet::new();
        let mut side_state_changed = HashSet::new();
        let mut animation_state_changed = HashSet::new();
        let mut committed = HashSet::new();
        let mut reset = false;
        for patch in patches {
            navigation_changed |= patch.navigation_changed;
            search_changed |= patch.search_changed;
            persistable_changed |= patch.persistable_changed;
            for operation in &patch.operations {
                match operation {
                    TranscriptPatchOperation::Append { id, .. }
                    | TranscriptPatchOperation::Replace { id } => {
                        replaced.insert(*id);
                    }
                    TranscriptPatchOperation::SetStatus { id } => {
                        status_changed.insert(*id);
                    }
                    TranscriptPatchOperation::SetSideState { id } => {
                        side_state_changed.insert(*id);
                    }
                    TranscriptPatchOperation::SetAnimationState { id } => {
                        animation_state_changed.insert(*id);
                    }
                    TranscriptPatchOperation::Commit { id } => {
                        committed.insert(*id);
                    }
                    TranscriptPatchOperation::Insert { .. }
                    | TranscriptPatchOperation::Remove { .. }
                    | TranscriptPatchOperation::Reset => reset = true,
                }
            }
        }
        let operations = if reset {
            vec![TranscriptPatchOperation::Reset]
        } else {
            let mut operations = Vec::new();
            let mut replaced = replaced.into_iter().collect::<Vec<_>>();
            replaced.sort_by_key(|id| id.get());
            for id in replaced {
                operations.push(TranscriptPatchOperation::Replace { id });
            }
            let mut status_changed = status_changed.into_iter().collect::<Vec<_>>();
            status_changed.sort_by_key(|id| id.get());
            for id in status_changed {
                operations.push(TranscriptPatchOperation::SetStatus { id });
            }
            let mut side_state_changed = side_state_changed.into_iter().collect::<Vec<_>>();
            side_state_changed.sort_by_key(|id| id.get());
            for id in &side_state_changed {
                operations.push(TranscriptPatchOperation::SetSideState { id: *id });
            }
            let mut animation_state_changed = animation_state_changed
                .into_iter()
                .filter(|id| !side_state_changed.contains(id))
                .collect::<Vec<_>>();
            animation_state_changed.sort_by_key(|id| id.get());
            for id in animation_state_changed {
                operations.push(TranscriptPatchOperation::SetAnimationState { id });
            }
            let mut committed = committed.into_iter().collect::<Vec<_>>();
            committed.sort_by_key(|id| id.get());
            for id in committed {
                operations.push(TranscriptPatchOperation::Commit { id });
            }
            operations
        };
        Self {
            revision,
            operations,
            navigation_changed,
            search_changed,
            persistable_changed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum BlockOrigin {
    /// Visible input whose preparation has not yet entered canonical history.
    #[serde(skip)]
    Accepted,
    /// A note that waits to join history at the next request boundary. It
    /// stays after every other block until it joins as a new block.
    #[serde(skip)]
    Pending,
    History(usize),
    Checkpoint {
        history_index: usize,
    },
}

/// How the block is presented in the transcript. Independent of [`Status`] -
/// a streaming block can be `Collapsed`. The layout cache keys on this, so
/// flipping view state invalidates only that block.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize,
)]
pub enum ViewState {
    /// Full content - default.
    #[default]
    Expanded,
    /// A compact live preview; renderers decide exact rows.
    Peek,
    /// One summary line only.
    Collapsed,
    /// No rows at all.
    Hidden,
}

impl std::str::FromStr for ViewState {
    type Err = String;

    /// Reads a view state that settings and registrations can name.
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name {
            "hidden" => Ok(Self::Hidden),
            "collapsed" => Ok(Self::Collapsed),
            "peek" => Ok(Self::Peek),
            "expanded" => Ok(Self::Expanded),
            other => Err(format!(
                "unknown view state `{other}`; expected \"hidden\", \"collapsed\", \"peek\", or \"expanded\""
            )),
        }
    }
}

impl ViewState {
    /// The name that renderers see.
    pub fn label(self) -> &'static str {
        match self {
            Self::Hidden => "hidden",
            Self::Collapsed => "collapsed",
            Self::Peek => "peek",
            Self::Expanded => "expanded",
        }
    }

    /// Rows this view shows at most of a block with `rows` content rows.
    pub fn estimated_rows(self, rows: u64) -> u64 {
        match self {
            Self::Expanded | Self::Peek => rows,
            Self::Hidden => 0,
            Self::Collapsed => rows.min(2),
        }
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize,
)]
pub enum Status {
    Streaming,
    #[default]
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockText<'a> {
    Plain(&'a str),
    Content(&'a TranscriptContent),
    Prefixed {
        prefix: &'a str,
        text: &'a str,
    },
    Thinking {
        title: Option<&'a str>,
        summary_titles: &'a [String],
        content: &'a TranscriptContent,
    },
    Exec {
        command: &'a str,
        output: &'a TranscriptContent,
    },
}

impl BlockText<'_> {
    pub fn first_source_line(self) -> String {
        fn first_nonempty_line(text: &str) -> String {
            text.lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or_default()
                .to_string()
        }

        match self {
            Self::Plain(text) => first_nonempty_line(text),
            Self::Content(content) => content.read().first_nonempty_line(),
            Self::Prefixed { prefix, text } => {
                let first_text_line = text.lines().next().unwrap_or_default();
                let first_line = format!("{prefix}{first_text_line}");
                if first_line.trim().is_empty() {
                    text.lines()
                        .skip(1)
                        .find(|line| !line.trim().is_empty())
                        .unwrap_or_default()
                        .to_string()
                } else {
                    first_line
                }
            }
            Self::Thinking {
                title,
                summary_titles,
                content,
            } => {
                let title = summary_titles.first().map(String::as_str).or(title);
                title
                    .map(|title| format!("**{title}**"))
                    .unwrap_or_else(|| content.read().first_nonempty_line())
            }
            Self::Exec { command, .. } => format!("$ {command}"),
        }
    }
}

/// Cache key for a block's per-frame layout. When content changes, the new
/// `content_hash` misses the old entry - invalidation by keying, not eviction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct LayoutKey {
    pub width: u16,
    pub view_state: ViewState,
    pub content_hash: u64,
    pub sidecar_hash: u64,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TranscriptBlockRecord {
    pub block: Block,
    #[serde(default)]
    pub content_hash: u64,
    pub origin: Option<BlockOrigin>,
    pub tool_state: Option<ToolState>,
    #[serde(default)]
    pub tool_render_revision: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptBlockRecordWithId {
    pub block_id: BlockId,
    pub record: TranscriptBlockRecord,
}

/// An immutable record capture whose streaming hash can be prepared off the UI.
/// The captured block shares immutable text bodies, not mutable transcript entries.
#[derive(Clone, Debug, PartialEq)]
pub struct CapturedTranscriptBlockRecord {
    record: TranscriptBlockRecordWithId,
    contents: Vec<Vec<SharedContentSlice>>,
    hash_pending: bool,
}

impl CapturedTranscriptBlockRecord {
    fn capture(mut record: TranscriptBlockRecordWithId, hash_pending: bool) -> Self {
        let mut contents = Vec::new();
        visit_record_contents_mut(&mut record.record, |content| {
            contents.push(content.read().chunks().to_vec());
            *content = TranscriptContent::new();
        });
        Self {
            record,
            contents,
            hash_pending,
        }
    }

    pub fn block_id(&self) -> BlockId {
        self.record.block_id
    }

    pub fn prepare(mut self) -> TranscriptBlockRecordWithId {
        let mut contents = self.contents.into_iter();
        visit_record_contents_mut(&mut self.record.record, |content| {
            *content = TranscriptContent::new();
            for chunk in contents.next().expect("captured content channel") {
                content.append_shared(chunk);
            }
        });
        debug_assert!(contents.next().is_none());
        if self.hash_pending {
            self.record.record.content_hash = self.record.record.block.content_hash();
        }
        self.record
    }
}

fn visit_record_contents_mut(
    record: &mut TranscriptBlockRecord,
    mut visit: impl FnMut(&mut TranscriptContent),
) {
    match &mut record.block {
        Block::Text { content } | Block::Thinking { content, .. } => visit(content),
        Block::Delivery { body, .. } => {
            if let Some(body) = body {
                visit(body);
            }
        }
        Block::ToolDraft(draft) => {
            visit(&mut draft.raw_arguments);
            for content in draft.arguments.contents_mut() {
                visit(content);
            }
        }
        Block::ToolCall { args, .. } => {
            for content in args.contents_mut() {
                visit(content);
            }
        }
        Block::Exec { output, .. } => visit(output),
        Block::User { .. }
        | Block::Mode { .. }
        | Block::CodeLine { .. }
        | Block::Compacted { .. }
        | Block::CompactionPreview { .. } => {}
    }
    if let Some(state) = &mut record.tool_state {
        for output in state
            .output
            .iter_mut()
            .chain(state.preview_output.iter_mut())
        {
            visit(&mut output.content);
            for field in &mut output.content_fields {
                visit(&mut field.content);
            }
        }
    }
}

impl TryFrom<smelt_store::StoredTranscriptBlock> for TranscriptBlockRecord {
    type Error = serde_json::Error;

    fn try_from(row: smelt_store::StoredTranscriptBlock) -> Result<Self, Self::Error> {
        let block: Block = serde_json::from_str(&row.block_json)?;
        let origin = row
            .origin_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .or_else(|| {
                row.history_idx
                    .map(|idx| BlockOrigin::History(idx as usize))
            });
        let tool_state = row
            .tool_state_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        let content_hash = row.content_hash.parse::<u64>().unwrap_or_default();
        Ok(Self {
            block,
            content_hash,
            origin,
            tool_state,
            tool_render_revision: row.tool_render_revision,
        })
    }
}

impl TryFrom<smelt_store::StoredTranscriptBlock> for TranscriptBlockRecordWithId {
    type Error = serde_json::Error;

    fn try_from(row: smelt_store::StoredTranscriptBlock) -> Result<Self, Self::Error> {
        let block_id = BlockId::new(row.block_idx);
        let record = TranscriptBlockRecord::try_from(row)?;
        Ok(Self { block_id, record })
    }
}

/// How much of a block's first line is stored.
const FIRST_LINE_MAX_BYTES: usize = 512;

impl TranscriptBlockRecordWithId {
    /// The record as a store row.
    pub fn to_stored(&self) -> serde_json::Result<smelt_store::StoredTranscriptBlock> {
        let record = &self.record;
        let mut first_line = record.block.first_line();
        first_line.truncate(smelt_buffer::text::snap(&first_line, FIRST_LINE_MAX_BYTES));
        Ok(smelt_store::StoredTranscriptBlock {
            block_idx: self.block_id.get(),
            history_idx: match record.origin {
                Some(BlockOrigin::History(idx)) => Some(idx as u64),
                _ => None,
            },
            kind: record.block.kind().to_owned(),
            first_line,
            content_hash: record.content_hash.to_string(),
            block_json: serde_json::to_string(&record.block)?,
            origin_json: record
                .origin
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
            tool_state_json: record
                .tool_state
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
            tool_render_revision: record.tool_render_revision,
        })
    }
}

const SELECTOR_VALUE_MAX_BYTES: usize = 512;
const SELECTOR_FIELDS_MAX_BYTES: usize = 4 * 1024;
const GROUP_CHILD_SUMMARY_MAX_BYTES: usize = 4 * 1024;

fn bounded_selector_fields(
    args: &HashMap<String, serde_json::Value>,
) -> HashMap<String, serde_json::Value> {
    let mut fields = args.iter().collect::<Vec<_>>();
    fields.sort_unstable_by_key(|(key, _)| *key);
    let mut remaining = SELECTOR_FIELDS_MAX_BYTES;
    fields
        .into_iter()
        .filter_map(|(key, value)| {
            let encoded_len = serde_json::to_vec(value).ok()?.len();
            let retained_len = key.len().saturating_add(encoded_len);
            if encoded_len > SELECTOR_VALUE_MAX_BYTES || retained_len > remaining {
                return None;
            }
            remaining = remaining.saturating_sub(retained_len);
            Some((key.clone(), value.clone()))
        })
        .collect()
}

fn bounded_styled_text(lines: &protocol::StyledLines, max_bytes: usize) -> String {
    let mut text = String::with_capacity(max_bytes.min(256));
    for (line_index, line) in lines.0.iter().enumerate() {
        if line_index > 0 {
            if text.len() == max_bytes {
                break;
            }
            text.push('\n');
        }
        for span in line.iter().filter(|span| !span.title_suffix) {
            let remaining = max_bytes.saturating_sub(text.len());
            if remaining == 0 {
                return text;
            }
            text.push_str(smelt_buffer::text::slice(&span.text, 0..remaining));
        }
    }
    text
}

fn group_child_summary(block: &Block) -> Option<&protocol::StyledLines> {
    match block {
        Block::ToolDraft(draft) => Some(&draft.summary),
        Block::ToolCall { summary, .. } => Some(summary),
        _ => None,
    }
}

fn group_child_args(block: &Block) -> Option<HashMap<String, serde_json::Value>> {
    match block {
        Block::ToolDraft(draft) => Some(bounded_selector_fields(draft.arguments.preview())),
        Block::ToolCall { args, .. } => Some(bounded_selector_fields(args.preview())),
        _ => None,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TranscriptGroupChildOutputMetadata {
    pub content_lines: Option<usize>,
    pub is_error: Option<bool>,
}

/// Payload-independent semantic data exposed for one retained group child.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct TranscriptGroupChildMetadata {
    pub id: BlockId,
    pub kind: &'static str,
    pub name: Option<String>,
    pub status: Option<&'static str>,
    pub background_state: Option<&'static str>,
    pub summary_text: Option<String>,
    /// Lines of the complete summary, which `summary_text` may cut short.
    pub summary_lines: Option<usize>,
    pub called_at_ms: Option<u64>,
    pub args: Option<HashMap<String, serde_json::Value>>,
    pub output: TranscriptGroupChildOutputMetadata,
    /// What a delivery child delivers, as the flat [`protocol::history::DeliveryFields`].
    #[serde(
        flatten,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_delivery_fields"
    )]
    pub delivery: Option<protocol::DeliveryEvent>,
}

fn serialize_delivery_fields<S: serde::Serializer>(
    event: &Option<protocol::DeliveryEvent>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serde::Serialize::serialize(
        &event.as_ref().map(protocol::DeliveryEvent::fields),
        serializer,
    )
}

fn delivery_event_retained_bytes(event: &protocol::DeliveryEvent) -> usize {
    use protocol::DeliveryEvent as E;
    match event {
        E::Notice => 0,
        E::Custom { topic, label } => topic.capacity() + label.capacity(),
        E::ProcessEnded {
            process_id, name, ..
        } => process_id.capacity() + name.as_ref().map_or(0, |name| name.len()),
        E::MonitorEvent { process_id, name } => process_id.capacity() + name.capacity(),
        E::AgentMessage { from } => from.capacity(),
        E::AgentEnded {
            agent_id, title, ..
        }
        | E::AgentWaiting { agent_id, title } => agent_id.capacity() + title.capacity(),
    }
}

fn materialized_group_child_metadata(
    id: BlockId,
    block: &Block,
    tool_state: Option<&ToolState>,
) -> TranscriptGroupChildMetadata {
    let output = tool_state
        .and_then(|state| state.output.as_deref())
        .map(|output| TranscriptGroupChildOutputMetadata {
            content_lines: Some(output.content.read().logical_line_count()),
            is_error: Some(output.is_error),
        })
        .unwrap_or_default();
    let summary = group_child_summary(block);
    TranscriptGroupChildMetadata {
        id,
        kind: block.kind(),
        name: block.tool_name().map(str::to_string),
        status: match block {
            Block::ToolDraft(_) => Some("drafting"),
            Block::ToolCall { .. } => Some(
                tool_state
                    .map_or(ToolStatus::Pending, |state| state.status)
                    .label(),
            ),
            _ => None,
        },
        background_state: tool_state.and_then(ToolState::display_background_state),
        summary_text: summary
            .map(|summary| bounded_styled_text(summary, GROUP_CHILD_SUMMARY_MAX_BYTES)),
        summary_lines: summary.map(protocol::StyledLines::title_line_count),
        called_at_ms: tool_state.and_then(|state| state.called_at_ms),
        args: group_child_args(block),
        output,
        delivery: block.delivery_event().cloned(),
    }
}

impl ToolOutputContentField {
    fn dynamic_retained_bytes(&self) -> usize {
        self.name
            .capacity()
            .saturating_add(self.content.dynamic_retained_bytes())
    }
}

impl ToolOutput {
    fn dynamic_retained_bytes(&self) -> usize {
        self.content
            .dynamic_retained_bytes()
            .saturating_add(
                self.metadata
                    .as_ref()
                    .map_or(0, protocol::json_value_dynamic_retained_bytes),
            )
            .saturating_add(
                self.content_fields
                    .capacity()
                    .saturating_mul(std::mem::size_of::<ToolOutputContentField>()),
            )
            .saturating_add(
                self.content_fields
                    .iter()
                    .map(ToolOutputContentField::dynamic_retained_bytes)
                    .sum::<usize>(),
            )
    }

    fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(self.dynamic_retained_bytes())
    }
}

impl ToolState {
    fn dynamic_retained_bytes(&self) -> usize {
        self.output
            .as_deref()
            .map_or(0, ToolOutput::retained_bytes)
            .saturating_add(self.user_message.as_ref().map_or(0, String::capacity))
            .saturating_add(
                self.preview_output
                    .as_deref()
                    .map_or(0, ToolOutput::retained_bytes),
            )
            .saturating_add(self.display_state.as_deref().map_or(0, |state| {
                std::mem::size_of::<serde_json::Value>()
                    .saturating_add(protocol::json_value_dynamic_retained_bytes(state))
            }))
    }

    fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(self.dynamic_retained_bytes())
    }
}

impl Block {
    fn dynamic_retained_bytes(&self) -> usize {
        match self {
            Self::User {
                text, image_labels, ..
            } => text.capacity().saturating_add(
                image_labels
                    .capacity()
                    .saturating_mul(std::mem::size_of::<ImageLabel>()),
            ),
            Self::Mode {
                text,
                icon,
                hl_group,
            } => text
                .capacity()
                .saturating_add(icon.capacity())
                .saturating_add(hl_group.capacity()),
            Self::Delivery { text, event, body } => text
                .capacity()
                .saturating_add(delivery_event_retained_bytes(event))
                .saturating_add(
                    body.as_ref()
                        .map_or(0, TranscriptContent::dynamic_retained_bytes),
                ),
            Self::Thinking {
                title,
                summary_titles,
                content,
                ..
            } => title
                .as_ref()
                .map_or(0, String::capacity)
                .saturating_add(
                    summary_titles
                        .capacity()
                        .saturating_mul(std::mem::size_of::<String>()),
                )
                .saturating_add(summary_titles.iter().map(String::capacity).sum::<usize>())
                .saturating_add(content.dynamic_retained_bytes()),
            Self::Text { content } => content.dynamic_retained_bytes(),
            Self::CodeLine { content, lang } => content.capacity().saturating_add(lang.capacity()),
            Self::ToolDraft(draft) => draft.dynamic_retained_bytes(),
            Self::ToolCall {
                call_id,
                name,
                summary,
                args,
            } => call_id
                .capacity()
                .saturating_add(name.capacity())
                .saturating_add(summary.dynamic_retained_bytes())
                .saturating_add(args.dynamic_retained_bytes()),
            Self::Exec { command, output } => command
                .capacity()
                .saturating_add(output.dynamic_retained_bytes()),
            Self::Compacted { summary, kept } => kept
                .iter()
                .map(KeptHistoryItem::dynamic_retained_bytes)
                .fold(summary.capacity(), usize::saturating_add),
            Self::CompactionPreview { summary } => summary.capacity(),
        }
    }

    fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(self.dynamic_retained_bytes())
    }
}

pub fn block_retained_bytes(block: &Block) -> usize {
    block.retained_bytes()
}

pub fn tool_state_retained_bytes(state: &ToolState) -> usize {
    state.retained_bytes()
}

#[derive(Clone)]
struct ToolStateEntry {
    state: ToolState,
    render_revision: u64,
}

#[derive(Clone, Copy, Default)]
struct BlockMetadata {
    content_hash: u64,
    live_revision: u64,
    navigation_open: bool,
    status: Status,
    origin: Option<BlockOrigin>,
}

/// A complete transcript block held in memory.
struct BlockEntry {
    block: Block,
    metadata: BlockMetadata,
}

fn append_navigation_open(block: &Block) -> bool {
    match block {
        Block::Text { content } | Block::Thinking { content, .. } => !content.contains("\n"),
        _ => false,
    }
}

impl BlockEntry {
    fn new(block: Block, origin: Option<BlockOrigin>, status: Status) -> Self {
        let block = block.normalize_content();
        Self {
            metadata: BlockMetadata {
                content_hash: block.content_hash(),
                live_revision: 0,
                navigation_open: append_navigation_open(&block),
                status,
                origin,
            },
            block,
        }
    }

    fn is_persisted_block(&self) -> bool {
        !matches!(
            self.metadata.origin,
            Some(BlockOrigin::Accepted | BlockOrigin::Pending)
        ) && !matches!(
            self.block,
            Block::ToolDraft(_) | Block::CompactionPreview { .. }
        )
    }

    fn navigation_signature(&self) -> (&'static str, String) {
        (self.block.kind(), self.block.first_line())
    }

    fn bump_live_revision(&mut self) {
        self.metadata.live_revision = self
            .metadata
            .live_revision
            .checked_add(1)
            .expect("live transcript revision overflow");
    }
}

mod change_log;
mod record_journal;
mod residence;
mod search_text;

pub(crate) use change_log::Change;
use change_log::ChangeLog;
use record_journal::RecordJournal;
pub use record_journal::{CapturedRecordChanges, RecordShift};
use residence::{BlockRun, PinnedBlocks};
pub use search_text::{search_text_may_show, transcript_search_text};

/// Where a resident block sits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Residence {
    /// In the run, at this position.
    Run(usize),
    /// Pinned at this record index.
    Pinned(usize),
}

const TRANSCRIPT_PATCH_LOG_BUDGET_BYTES: usize = 64 * 1024;

/// Whether the block of `id` in `entries` is a record.
fn persisted_in(entries: &HashMap<BlockId, BlockEntry>) -> impl Fn(BlockId) -> bool + Copy + '_ {
    move |id| entries.get(&id).is_some_and(BlockEntry::is_persisted_block)
}

/// The resident blocks of a transcript.
///
/// A record is a persisted block, stored or not saved yet. The run holds the
/// blocks up to the end of the transcript, with the ones that are never saved
/// (drafts, previews, accepted input) where they sit; only it displays. Pinned
/// blocks come before the run and stay because they may still change. Every
/// resident block is complete. The other records are in the store.
#[derive(Default)]
pub struct BlockHistory {
    run: BlockRun,
    entries: HashMap<BlockId, BlockEntry>,
    content_store: ContentStore,
    pub(crate) next_id: u64,
    tool_states: HashMap<BlockId, ToolStateEntry>,
    /// How many blocks stopped streaming since the last
    /// [`Self::take_finished_blocks`].
    finished_blocks: usize,
    /// Bumped on every mutation; used by `TranscriptSnapshot` to detect staleness.
    generation: u64,
    /// High-water mark for payload-independent tool presentation revisions.
    tool_render_revision_clock: u64,
    /// Bumped only when transcript order changes, so projections can reuse
    /// block-to-node structure across content and sidecar updates.
    order_generation: u64,
    /// Bumped when semantic navigation coordinates, roles, or labels may change.
    navigation_generation: u64,
    /// Resident blocks before the run, by record index.
    pinned: PinnedBlocks,
    /// Records of the transcript, stored or not.
    record_count: usize,
    journal: RecordJournal,
    changes: ChangeLog,
    patch_floor_revision: u64,
    patch_revision: u64,
    patch_retained_bytes: usize,
    patches: VecDeque<TranscriptPatch>,
    /// Calls whose background work still runs. They stay resident, so their
    /// state can change when the work ends.
    running_background: HashSet<BlockId>,
}

impl BlockHistory {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn order_generation(&self) -> u64 {
        self.order_generation
    }

    pub fn navigation_generation(&self) -> u64 {
        self.navigation_generation
    }

    pub fn patch_revision(&self) -> u64 {
        self.patch_revision
    }

    pub fn patches_since(&self, revision: u64) -> Option<impl Iterator<Item = &TranscriptPatch>> {
        if revision > self.patch_revision || revision < self.patch_floor_revision {
            return None;
        }
        Some(
            self.patches
                .iter()
                .skip_while(move |patch| patch.revision <= revision),
        )
    }

    /// Counts every change to the transcript.
    pub fn change_revision(&self) -> u64 {
        self.changes.revision()
    }

    /// The changes after `revision`. `None` when a reader has to start over.
    pub(crate) fn changes_since(&self, revision: u64) -> Option<impl Iterator<Item = Change> + '_> {
        self.changes.since(revision)
    }

    /// Records a change to the transcript, and its patch of what displays.
    fn record_patch(
        &mut self,
        operations: Vec<TranscriptPatchOperation>,
        navigation_changed: bool,
        search_changed: bool,
        persistable_changed: bool,
    ) {
        for change in operations.iter().filter_map(Change::of) {
            self.changes.push(change);
        }
        self.push_patch(
            operations,
            navigation_changed,
            search_changed,
            persistable_changed,
        );
    }

    /// Records a patch of what displays. Pinned blocks don't, so changes to them
    /// record nothing.
    fn push_patch(
        &mut self,
        operations: Vec<TranscriptPatchOperation>,
        navigation_changed: bool,
        search_changed: bool,
        persistable_changed: bool,
    ) {
        let operations = operations
            .into_iter()
            .filter(|operation| {
                operation.is_structural()
                    || operation
                        .block_id()
                        .is_none_or(|id| self.position(id).is_some())
            })
            .collect::<Vec<_>>();
        if operations.is_empty() {
            return;
        }
        self.patch_revision = self
            .patch_revision
            .checked_add(1)
            .expect("transcript patch revision overflow");
        let patch = TranscriptPatch {
            revision: self.patch_revision,
            operations,
            navigation_changed,
            search_changed,
            persistable_changed,
        };
        self.patch_retained_bytes = self
            .patch_retained_bytes
            .saturating_add(patch.retained_bytes());
        self.patches.push_back(patch);
        if self.patch_retained_bytes > TRANSCRIPT_PATCH_LOG_BUDGET_BYTES {
            self.compact_patches();
        }
    }

    fn install_patches(&mut self, patches: VecDeque<TranscriptPatch>) {
        self.patch_retained_bytes = patches.iter().map(TranscriptPatch::retained_bytes).sum();
        self.patches = patches;
    }

    fn compact_patches(&mut self) {
        let Some(last_structural_index) = self.patches.iter().rposition(|patch| {
            patch
                .operations
                .iter()
                .any(TranscriptPatchOperation::is_structural)
        }) else {
            let compacted = TranscriptPatch::coalesce(self.patch_revision, self.patches.iter());
            self.install_patches(VecDeque::from([compacted]));
            return;
        };

        let structural_revision = self.patches[last_structural_index].revision;
        let mut compacted = VecDeque::new();
        compacted.push_back(TranscriptPatch::coalesce(
            structural_revision,
            self.patches.iter().take(last_structural_index + 1),
        ));
        if last_structural_index + 1 < self.patches.len() {
            compacted.push_back(TranscriptPatch::coalesce(
                self.patch_revision,
                self.patches.iter().skip(last_structural_index + 1),
            ));
        }
        self.patch_floor_revision = structural_revision.saturating_sub(1);
        self.install_patches(compacted);
    }

    pub(crate) fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    fn next_tool_render_revision(&mut self) -> u64 {
        self.tool_render_revision_clock = self
            .tool_render_revision_clock
            .checked_add(1)
            .expect("tool render revision overflow");
        self.tool_render_revision_clock
    }

    pub(crate) fn bump_order_generation(&mut self) {
        self.bump_generation();
        self.order_generation = self.order_generation.wrapping_add(1);
        self.bump_navigation_generation();
    }

    fn bump_navigation_generation(&mut self) {
        self.navigation_generation = self.navigation_generation.wrapping_add(1);
    }

    /// Whether resident block `id` is a record of the session.
    pub fn is_persisted(&self, id: BlockId) -> bool {
        self.entries
            .get(&id)
            .is_some_and(BlockEntry::is_persisted_block)
    }

    /// Stores `entry` under `id`, keeping the content store in step. The caller
    /// keeps the record bookkeeping.
    fn insert_entry(&mut self, id: BlockId, entry: BlockEntry) -> Option<BlockEntry> {
        for content in entry.block.registered_contents() {
            self.content_store.register(content);
        }
        let previous = self.entries.insert(id, entry);
        if let Some(previous) = previous.as_ref() {
            for content in previous.block.registered_contents() {
                self.content_store.remove(content.id());
            }
        }
        previous
    }

    fn remove_entry(&mut self, id: BlockId) -> Option<BlockEntry> {
        let entry = self.entries.remove(&id)?;
        for content in entry.block.registered_contents() {
            self.content_store.remove(content.id());
        }
        Some(entry)
    }

    pub fn record_count(&self) -> usize {
        self.record_count
    }

    /// Index of the first record in the run, or the record count when it has
    /// none.
    pub fn first_record(&self) -> usize {
        self.record_count - self.run.records()
    }

    pub fn is_empty(&self) -> bool {
        self.record_count == 0 && self.run.is_empty()
    }

    /// Whether the record counts and lookup indexes of the run and the pins
    /// match the blocks they hold. A check for tests: it recounts every
    /// resident block.
    pub fn residence_is_consistent(&self) -> bool {
        self.run.is_consistent(persisted_in(&self.entries)) && self.pinned.is_consistent()
    }

    /// Position of block `id` in [`Self::blocks`].
    pub fn position(&self, id: BlockId) -> Option<usize> {
        self.run.position(id)
    }

    fn residence(&self, id: BlockId) -> Option<Residence> {
        let run = self.position(id).map(Residence::Run);
        run.or_else(|| self.pinned.record_of(id).map(Residence::Pinned))
    }

    /// Persisted records before resident block `id`. For a persisted block,
    /// its record index.
    fn records_before(&self, id: BlockId) -> Option<usize> {
        Some(match self.residence(id)? {
            Residence::Run(position) => self.record_at(position),
            Residence::Pinned(record) => record,
        })
    }

    /// Record index and block of every persisted resident block, in record
    /// order.
    pub fn resident_records(&self) -> impl Iterator<Item = (usize, BlockId)> + '_ {
        self.resident_blocks()
            .filter(|(_, _, persisted)| *persisted)
            .map(|(record, id, _)| (record, id))
    }

    /// Every resident block in transcript order, with the records before it
    /// and whether it is a record.
    pub(crate) fn resident_blocks(&self) -> impl Iterator<Item = (usize, BlockId, bool)> + '_ {
        let pinned = self.pinned.iter().map(|(record, id)| (record, id, true));
        pinned.chain(self.run.sequence(self.first_record()))
    }

    /// Record index of resident block `id`, when it is persisted.
    pub fn record_index(&self, id: BlockId) -> Option<usize> {
        self.is_persisted(id)
            .then(|| self.records_before(id))
            .flatten()
    }

    /// Index of the record at `position` of [`Self::blocks`], or of the next one
    /// when a block that is never saved is there.
    pub fn record_at(&self, position: usize) -> usize {
        self.first_record() + self.run.records_before(position)
    }

    /// Whether every record of `range` has its block in memory.
    fn records_resident(&self, mut range: std::ops::Range<usize>) -> bool {
        let first = self.first_record();
        range.all(|record| record >= first || self.pinned.contains_record(record))
    }

    /// The resident block of record `record`.
    pub fn block_at_record(&self, record: usize) -> Option<BlockId> {
        match record.checked_sub(self.first_record()) {
            Some(nth) => self
                .run
                .position_of_record(nth)
                .map(|position| self.run[position]),
            None => self.pinned.get(record),
        }
    }

    fn mark_record_dirty(&mut self, id: BlockId) {
        if self.is_persisted(id) {
            self.journal.record_changed(id);
        }
    }

    /// Stamp of the store's record layout while its record indices match the
    /// ones in memory, or `None` while a record shift is not durable. A store
    /// read taken under a stamp lines up with memory for as long as the stamp
    /// stays current.
    pub fn stored_layout(&self) -> Option<u64> {
        self.journal.stored_layout()
    }

    /// A record now sits at `idx`; the records from `idx` on moved one later.
    /// `id` is its resident block, already placed, or the block whose capture
    /// the save writes when it is not resident.
    fn note_record_insert(&mut self, idx: usize, id: BlockId) {
        self.record_count += 1;
        self.pinned.record_inserted(idx, id);
        let record = self.journal.insert_shifts_records(idx).then(|| {
            self.capture_block_record_with_id(id)
                .expect("an inserted record is captured from its block")
        });
        self.journal.record_inserted(idx, id, record);
    }

    /// The record at `idx` is gone; the later ones moved one earlier. Its
    /// block, if resident, already left.
    fn note_record_remove(&mut self, idx: usize, id: Option<BlockId>) {
        self.record_count -= 1;
        self.pinned.record_removed(idx);
        self.journal.record_removed(idx, id);
    }

    /// Adds a stored record as a resident block and returns its id.
    fn install_record(&mut self, record: TranscriptBlockRecordWithId) -> BlockId {
        let TranscriptBlockRecordWithId {
            block_id: id,
            record,
        } = record;
        self.next_id = self.next_id.max(id.0.saturating_add(1));
        let mut entry = BlockEntry::new(record.block, record.origin, Status::Done);
        if record.content_hash != 0 {
            entry.metadata.content_hash = record.content_hash;
        }
        self.insert_entry(id, entry);
        if let Some(state) = record.tool_state {
            self.set_tool_state_entry(
                id,
                ToolStateEntry {
                    state,
                    render_revision: record.tool_render_revision,
                },
            );
        }
        id
    }

    /// Whether block `id` may leave memory: the store holds it whole and
    /// nothing will change it.
    fn is_evictable(&self, id: BlockId) -> bool {
        self.entries.get(&id).is_some_and(|entry| {
            entry.is_persisted_block() && entry.metadata.status == Status::Done
        }) && !self.is_unsaved(id)
            && !self.running_background.contains(&id)
            && self.tool_state(id).is_none_or(|state| {
                !matches!(state.status, ToolStatus::Pending | ToolStatus::Confirm)
            })
    }

    /// Whether the store may lack the record of `id` or hold an older one.
    pub fn is_unsaved(&self, id: BlockId) -> bool {
        self.journal.is_unsaved(id)
    }

    /// Lets the durable blocks before the latest `bytes` leave memory, once
    /// the transcript holds twice as much.
    pub fn keep_latest(&mut self, bytes: usize) {
        if self.resident_retained_bytes() < bytes.saturating_mul(2) {
            return;
        }
        let mut kept = 0_usize;
        let older = self.run.iter().rposition(|id| {
            let enough = kept >= bytes;
            kept = kept.saturating_add(self.retained_bytes(*id));
            enough
        });
        // Only records can be pinned or read back, and the last block stays.
        let last = self.last_transcript_block_id();
        let mut run = self.run.iter();
        let bound = run.position(|id| !self.is_persisted(*id) || last == Some(*id));
        let start = older
            .map_or(0, |older| older + 1)
            .min(bound.unwrap_or(self.run.len()));
        let first = self.first_record();
        self.pinned
            .extend((first..).zip(self.run.drain_front(start)));
        let mut pinned = std::mem::take(&mut self.pinned);
        pinned.retain(|id| {
            let stays = !self.is_evictable(id);
            if !stays {
                self.drop_resident(id);
            }
            stays
        });
        self.pinned = pinned;
        if start > 0 {
            self.bump_order_generation();
            self.push_patch(vec![TranscriptPatchOperation::Reset], true, true, false);
        }
    }

    fn drop_resident(&mut self, id: BlockId) {
        self.remove_entry(id);
        self.remove_tool_state_entry(id);
    }

    /// Bytes the resident blocks and their tool states hold.
    pub fn resident_retained_bytes(&self) -> usize {
        self.entries.keys().map(|id| self.retained_bytes(*id)).sum()
    }

    fn retained_bytes(&self, id: BlockId) -> usize {
        self.block(id).map_or(0, block_retained_bytes)
            + self.tool_state(id).map_or(0, tool_state_retained_bytes)
    }

    /// Whether some change is not captured into a save yet.
    pub fn has_record_changes(&self) -> bool {
        self.journal.has_changes()
    }

    /// Whether every record change is durable.
    pub fn records_durable(&self) -> bool {
        self.journal.durable()
    }

    pub fn record_change_generation(&self) -> u64 {
        self.journal.change_generation()
    }

    /// Takes every record change since the previous capture. Records whose
    /// origin is history item `origins_rewritten_from` or later are written
    /// again: their stored origin depends on history the save rewrites.
    pub fn capture_records(
        &mut self,
        origins_rewritten_from: Option<usize>,
    ) -> CapturedRecordChanges {
        let ids = self.changed_record_ids(origins_rewritten_from);
        let (generation, shifts) = self.journal.capture(self.record_count, &ids);
        CapturedRecordChanges {
            generation,
            shifts,
            puts: self.record_puts(ids),
        }
    }

    /// The record changes the next capture would take, leaving them in place.
    pub fn pending_record_changes(
        &self,
        origins_rewritten_from: Option<usize>,
    ) -> CapturedRecordChanges {
        CapturedRecordChanges {
            generation: self.journal.capture_generation(),
            shifts: self.journal.shifts().to_vec(),
            puts: self.record_puts(self.changed_record_ids(origins_rewritten_from)),
        }
    }

    fn changed_record_ids(&self, origins_rewritten_from: Option<usize>) -> HashSet<BlockId> {
        let mut ids = self.journal.dirty().clone();
        if let Some(history_index) = origins_rewritten_from {
            ids.extend(
                self.entries
                    .iter()
                    .filter(|(_, entry)| {
                        entry.is_persisted_block()
                            && matches!(
                                entry.metadata.origin,
                                Some(BlockOrigin::History(index)) if index >= history_index
                            )
                    })
                    .map(|(id, _)| *id),
            );
        }
        ids
    }

    fn record_puts(&self, ids: HashSet<BlockId>) -> Vec<(usize, CapturedTranscriptBlockRecord)> {
        let mut puts = ids
            .into_iter()
            .filter_map(|id| {
                Some((
                    self.record_index(id)?,
                    self.capture_block_record_with_id(id)?,
                ))
            })
            .collect::<Vec<_>>();
        puts.sort_unstable_by_key(|(idx, _)| *idx);
        puts
    }

    /// Every capture through `generation` is durable. Returns the first
    /// record those captures wrote, whose stored profile may have changed.
    pub fn acknowledge_records(&mut self, generation: u64) -> Option<usize> {
        self.journal
            .acknowledge(generation)
            .into_iter()
            .filter_map(|id| self.record_index(id))
            .min()
    }

    /// The latest capture, `generation`, was never sent. Its changes go back
    /// to the next capture; the captures before it stay in flight.
    pub fn abandon_capture(&mut self, generation: u64) {
        let entries = &self.entries;
        self.journal.abandon(generation, |id| {
            entries.get(&id).is_some_and(BlockEntry::is_persisted_block)
        });
    }

    /// The captures that are not durable yet were dropped. The next capture
    /// sends their shifts again, before the ones taken since, and writes
    /// their records again.
    pub fn fail_records(&mut self) {
        let entries = &self.entries;
        self.journal
            .fail(|id| entries.get(&id).is_some_and(BlockEntry::is_persisted_block));
    }

    /// The next capture writes every record from the first: the store holds
    /// none of them. Every record must be resident.
    pub fn require_full_record_rewrite(&mut self) {
        debug_assert!(
            self.records_resident(0..self.record_count),
            "a full rewrite needs every record in memory"
        );
        let records = self.resident_records().map(|(_, id)| id).collect();
        self.journal.require_full_rewrite(records);
    }

    /// Records the store holds once every captured save applies.
    pub fn captured_record_count(&self) -> usize {
        self.journal.captured_count()
    }

    /// The store holds `stored` records, more than this history has: the
    /// next capture truncates it to this history's records.
    pub fn truncate_stored_records(&mut self, stored: usize) {
        self.journal.truncate_stored(stored, self.record_count);
    }

    /// Treats every record as durable: nothing is ever saved.
    pub fn clear_record_changes(&mut self) {
        self.journal.clear_changes(self.record_count);
    }

    pub fn take_finished_blocks(&mut self) -> usize {
        std::mem::take(&mut self.finished_blocks)
    }

    pub fn content_hash(&self, id: BlockId) -> u64 {
        self.entries
            .get(&id)
            .map_or(0, |entry| entry.metadata.content_hash)
    }

    fn layout_content_hash(&self, id: BlockId) -> u64 {
        match self.entries.get(&id) {
            Some(entry) if entry.metadata.status == Status::Streaming => {
                entry.metadata.content_hash
                    ^ id.0.wrapping_mul(0x9e37_79b9_7f4a_7c15)
                    ^ entry.metadata.live_revision.wrapping_add(1).rotate_left(17)
            }
            _ => self.content_hash(id),
        }
    }

    pub fn content(&self, id: BlockId, channel: ContentChannel) -> Option<&TranscriptContent> {
        self.block(id)
            .and_then(|block| block.content(channel))
            .or_else(|| self.tool_state(id).and_then(|state| state.content(channel)))
    }

    pub fn content_by_id(&self, id: ContentId) -> Option<&TranscriptContent> {
        self.content_store.get(id)
    }

    fn unregister_tool_state_content(&mut self, state: &ToolState) {
        for content in state.registered_contents() {
            self.content_store.remove(content.id());
        }
    }

    fn index_background(&mut self, id: BlockId, state: &ToolState) {
        if state.background_state() == Some(BackgroundState::Running) {
            self.running_background.insert(id);
        } else {
            self.running_background.remove(&id);
        }
    }

    /// Calls whose background work still runs.
    pub fn running_background_jobs(&self) -> Vec<RunningBackgroundJob> {
        let mut jobs: Vec<_> = self
            .running_background
            .iter()
            .filter_map(|id| {
                let state = self.tool_state(*id)?;
                Some(RunningBackgroundJob {
                    block_id: *id,
                    job_id: state.background_id()?.to_owned(),
                })
            })
            .collect();
        jobs.sort_unstable_by_key(|job| job.block_id);
        jobs
    }

    /// Records that the background work of call `id` ended with `outcome` at
    /// `ended_at_ms`. Returns whether the call still waited for it.
    pub fn end_background_job(
        &mut self,
        id: BlockId,
        outcome: protocol::BackgroundOutcome,
        ended_at_ms: Option<u64>,
    ) -> bool {
        let Some(state) = self
            .tool_state(id)
            .filter(|state| state.background_id().is_some())
        else {
            return false;
        };
        let called_at_ms = state.called_at_ms;
        let elapsed = ended_at_ms
            .zip(called_at_ms)
            .map(|(ended, called)| Duration::from_millis(ended.saturating_sub(called)));
        self.apply_tool_state_mutation(id, ToolStateMutation::EndBackground { outcome, elapsed })
    }

    /// Ends the call that runs job `job` in the background, if one waits for it.
    fn end_background_job_named(
        &mut self,
        job: &str,
        outcome: protocol::BackgroundOutcome,
        ended_at_ms: Option<u64>,
    ) {
        // Native jobs can leave the live list before their end note arrives.
        // Prefer the newest matching launch, even if reconciliation stopped it.
        let call = self
            .tool_states()
            .filter(|(_, state)| state.background_id() == Some(job))
            .max_by_key(|(id, _)| *id)
            .map(|(id, _)| id);
        if let Some(call) = call {
            self.end_background_job(call, outcome, ended_at_ms);
        }
    }

    /// Sets what call `invocation_id` shows besides its output. Returns whether
    /// that call is in memory.
    pub fn set_display_state(
        &mut self,
        invocation_id: protocol::InvocationId,
        display_state: Option<serde_json::Value>,
    ) -> bool {
        let call = self
            .tool_states()
            .find(|(_, state)| state.invocation_id == Some(invocation_id))
            .map(|(id, state)| (id, state.display_state.as_deref() == display_state.as_ref()));
        let Some((id, unchanged)) = call else {
            return false;
        };
        let mutation = ToolStateMutation::SetDisplayState(display_state.map(Arc::new));
        unchanged || self.apply_tool_state_mutation(id, mutation)
    }

    fn set_tool_state_entry(&mut self, id: BlockId, entry: ToolStateEntry) {
        self.tool_render_revision_clock =
            self.tool_render_revision_clock.max(entry.render_revision);
        self.index_background(id, &entry.state);
        let new_contents = entry
            .state
            .registered_contents()
            .cloned()
            .collect::<Vec<_>>();
        if let Some(previous) = self.tool_states.insert(id, entry) {
            self.unregister_tool_state_content(&previous.state);
        }
        for content in new_contents {
            self.content_store.register(&content);
        }
    }

    fn remove_tool_state_entry(&mut self, id: BlockId) -> Option<ToolStateEntry> {
        let entry = self.tool_states.remove(&id)?;
        self.running_background.remove(&id);
        self.unregister_tool_state_content(&entry.state);
        Some(entry)
    }

    pub fn tool_state(&self, id: BlockId) -> Option<&ToolState> {
        self.tool_states.get(&id).map(|entry| &entry.state)
    }

    pub fn tool_status(&self, id: BlockId) -> Option<ToolStatus> {
        self.tool_state(id).map(|state| state.status)
    }

    pub fn tool_states(&self) -> impl Iterator<Item = (BlockId, &ToolState)> {
        self.tool_states
            .iter()
            .map(|(id, entry)| (*id, &entry.state))
    }

    /// The blocks that display, in transcript order, up to its end.
    pub fn blocks(&self) -> &[BlockId] {
        &self.run
    }

    /// The resident block `id`.
    pub fn block(&self, id: BlockId) -> Option<&Block> {
        self.entries.get(&id).map(|entry| &entry.block)
    }

    /// Whether block `id` is resident.
    pub fn contains(&self, id: BlockId) -> bool {
        self.entries.contains_key(&id)
    }

    pub fn group_child_metadata(&self, id: BlockId) -> Option<TranscriptGroupChildMetadata> {
        Some(materialized_group_child_metadata(
            id,
            self.block(id)?,
            self.tool_state(id),
        ))
    }

    pub fn row_estimate_text(&self, id: BlockId) -> Option<BlockText<'_>> {
        self.block(id).and_then(Block::row_estimate_text)
    }

    pub fn raw_text(&self, id: BlockId) -> Option<String> {
        self.block(id).and_then(Block::raw_text)
    }

    pub fn first_line(&self, id: BlockId) -> Option<String> {
        Some(self.block(id)?.first_line())
    }

    pub fn is_stable_scroll_anchor(&self, id: BlockId) -> bool {
        !self.is_pending(id) && self.block(id).is_some_and(Block::is_stable_scroll_anchor)
    }

    pub fn block_kind(&self, id: BlockId) -> Option<&'static str> {
        self.block(id).map(Block::kind)
    }

    pub fn tool_name(&self, id: BlockId) -> Option<&str> {
        self.block(id)?.tool_name()
    }

    pub fn tool_call_id(&self, id: BlockId) -> Option<&str> {
        self.block(id)?.tool_call_id()
    }

    pub fn is_tool_draft(&self, id: BlockId) -> bool {
        matches!(self.block(id), Some(Block::ToolDraft(_)))
    }

    /// What delivery block `id` delivers.
    pub fn delivery_event(&self, id: BlockId) -> Option<&protocol::DeliveryEvent> {
        self.block(id)?.delivery_event()
    }

    /// The complete output block `id` carries: a finished tool call's result,
    /// or its report when it has one, a shell command's output, or what a
    /// delivery brings. `None` for blocks without output.
    pub fn block_output(&self, id: BlockId) -> Option<BlockOutput<'_>> {
        match self.block(id)? {
            Block::ToolCall { name, summary, .. } => {
                let output = self.tool_state(id)?.output.as_deref()?;
                let report = output
                    .content_fields
                    .iter()
                    .find(|field| field.name == "report" && !output.is_error);
                let summary = summary.as_plain_text();
                let title = match summary.lines().next() {
                    Some(line) if !line.is_empty() => format!("{name} {line}"),
                    _ => name.clone(),
                };
                Some(BlockOutput {
                    title,
                    content: report.map_or(&output.content, |field| &field.content),
                    format: if report.is_some() {
                        OutputFormat::Markdown
                    } else {
                        OutputFormat::Ansi
                    },
                })
            }
            Block::Exec { command, output } => Some(BlockOutput {
                title: format!("!{command}"),
                content: output,
                format: OutputFormat::Ansi,
            }),
            Block::Delivery {
                text,
                event,
                body: Some(body),
            } => Some(BlockOutput {
                title: text.clone(),
                content: body,
                format: if event.run() == protocol::history::DeliveryRun::Agent {
                    OutputFormat::Markdown
                } else {
                    OutputFormat::Ansi
                },
            }),
            _ => None,
        }
    }

    pub fn arg_field(&self, id: BlockId, arg: &str) -> Option<&serde_json::Value> {
        self.block(id)?.arg_field(arg)
    }

    /// The records of [`Self::blocks`].
    pub fn block_records_with_ids(&self) -> Vec<TranscriptBlockRecordWithId> {
        self.run
            .iter()
            .filter_map(|id| self.block_record_with_id(*id))
            .collect()
    }

    pub fn block_records(&self) -> Vec<TranscriptBlockRecord> {
        self.block_records_with_ids()
            .into_iter()
            .map(|record| record.record)
            .collect()
    }

    fn block_record_with_id(&self, id: BlockId) -> Option<TranscriptBlockRecordWithId> {
        let (mut record, hash_pending) = self.record_snapshot_with_id(id)?;
        if hash_pending {
            record.record.content_hash = record.record.block.content_hash();
        }
        Some(record)
    }

    fn capture_block_record_with_id(&self, id: BlockId) -> Option<CapturedTranscriptBlockRecord> {
        let (record, hash_pending) = self.record_snapshot_with_id(id)?;
        Some(CapturedTranscriptBlockRecord::capture(record, hash_pending))
    }

    fn record_snapshot_with_id(&self, id: BlockId) -> Option<(TranscriptBlockRecordWithId, bool)> {
        let entry = self.entries.get(&id)?;
        if !entry.is_persisted_block() {
            return None;
        }
        Some((
            TranscriptBlockRecordWithId {
                block_id: id,
                record: TranscriptBlockRecord {
                    block: entry.block.clone(),
                    content_hash: entry.metadata.content_hash,
                    origin: entry.metadata.origin,
                    tool_state: self.tool_state(id).cloned(),
                    tool_render_revision: self.sidecar_hash(id),
                },
            },
            entry.metadata.live_revision != 0,
        ))
    }

    pub fn from_block_records(records: Vec<TranscriptBlockRecord>) -> Self {
        let records = records
            .into_iter()
            .enumerate()
            .map(|(index, record)| TranscriptBlockRecordWithId {
                block_id: BlockId::new(index as u64),
                record,
            })
            .collect();
        Self::from_block_records_with_ids(records)
    }

    /// An empty transcript for blocks that follow a copy of this one. Ids
    /// identify blocks in the store, so theirs start after the ones here.
    pub fn following(&self) -> Self {
        Self {
            next_id: self.next_id,
            ..Self::default()
        }
    }

    /// The records as store rows.
    pub fn stored_rows(&self) -> serde_json::Result<Vec<smelt_store::StoredTranscriptBlock>> {
        let records = self.block_records_with_ids();
        records
            .iter()
            .map(TranscriptBlockRecordWithId::to_stored)
            .collect()
    }

    /// A transcript of `records`, all resident and durable.
    pub fn from_block_records_with_ids(records: Vec<TranscriptBlockRecordWithId>) -> Self {
        Self::from_latest(records.len(), records)
    }

    /// A transcript of `count` durable records, of which `latest` are resident.
    fn from_latest(count: usize, latest: Vec<TranscriptBlockRecordWithId>) -> Self {
        let mut history = Self {
            record_count: count,
            ..Self::default()
        };
        for record in latest {
            let id = history.install_record(record);
            history.run.push(id, true);
        }
        history.clear_record_changes();
        history
    }

    /// A transcript of `count` stored records, of which `latest` are resident.
    pub fn from_stored(
        count: usize,
        latest: Vec<smelt_store::StoredTranscriptBlock>,
    ) -> Result<Self, smelt_store::StoreError> {
        let records = latest
            .into_iter()
            .map(TranscriptBlockRecordWithId::try_from)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::from_latest(count.max(records.len()), records))
    }

    pub fn block_id_at(&self, i: usize) -> Option<BlockId> {
        self.run.get(i).copied()
    }

    pub fn block_at(&self, i: usize) -> Option<&Block> {
        self.block(self.block_id_at(i)?)
    }

    /// The id the next new block gets. Blocks created later get larger ids,
    /// and blocks read from the store keep the smaller ids they had.
    pub fn next_block_id(&self) -> BlockId {
        BlockId(self.next_id)
    }

    /// The resident blocks created since `first`, a `next_block_id`, oldest
    /// first.
    pub fn blocks_created_since(&self, first: BlockId) -> impl Iterator<Item = BlockId> + '_ {
        (first.0..self.next_id)
            .map(BlockId)
            .filter(|id| self.contains(*id))
    }

    /// Whether resident block `a` comes before resident block `b` in the
    /// transcript.
    pub fn is_before(&self, a: BlockId, b: BlockId) -> bool {
        match (self.residence(a), self.residence(b)) {
            (Some(Residence::Run(a)), Some(Residence::Run(b)))
            | (Some(Residence::Pinned(a)), Some(Residence::Pinned(b))) => a < b,
            (Some(Residence::Pinned(_)), Some(Residence::Run(_))) => true,
            _ => false,
        }
    }

    /// The block right after resident block `id` in the transcript, when it
    /// is resident too.
    pub fn block_after(&self, id: BlockId) -> Option<BlockId> {
        match self.residence(id)? {
            Residence::Run(position) => self.block_id_at(position + 1),
            Residence::Pinned(record) if record + 1 == self.first_record() => self.block_id_at(0),
            Residence::Pinned(record) => self.pinned.get(record + 1),
        }
    }

    /// The last block of the transcript before the pending blocks, when it is
    /// resident. It stays resident until a removal or truncation drops the
    /// blocks after it.
    pub fn last_transcript_block_id(&self) -> Option<BlockId> {
        self.run.iter().rfind(|id| !self.is_pending(**id)).copied()
    }

    /// Position of block `id` in [`Self::blocks`], and the block before it:
    /// `Some(None)` for the first of the transcript, `None` when the one before
    /// is not in memory.
    pub(crate) fn placement(&self, id: BlockId) -> Option<(usize, Option<BlockId>)> {
        let position = self.position(id)?;
        let previous = match position.checked_sub(1) {
            Some(previous) => self.block_id_at(previous),
            None => match self.first_record().checked_sub(1) {
                Some(record) => Some(self.block_at_record(record)?),
                None => None,
            },
        };
        Some((position, previous))
    }

    /// The blocks that wait to join history, in transcript order. They end
    /// the transcript.
    pub fn pending_ids(&self) -> &[BlockId] {
        let mut run = self.run.iter();
        let start = run.rposition(|id| !self.is_pending(*id));
        &self.run[start.map_or(0, |last| last + 1)..]
    }

    pub fn is_pending(&self, id: BlockId) -> bool {
        self.block_origin(id) == Some(BlockOrigin::Pending)
    }

    /// Makes `blocks` the blocks that wait to join history.
    pub(crate) fn set_pending(&mut self, blocks: impl IntoIterator<Item = Block>) {
        for id in self.pending_ids().to_vec() {
            self.remove_block(id);
        }
        for block in blocks {
            self.add_block(Insertion::End, block, Some(BlockOrigin::Pending));
        }
    }

    pub fn block_origin(&self, id: BlockId) -> Option<BlockOrigin> {
        self.entries
            .get(&id)
            .and_then(|entry| entry.metadata.origin)
    }

    pub fn block_origin_at(&self, i: usize) -> Option<BlockOrigin> {
        self.block_origin(self.block_id_at(i)?)
    }

    pub fn first_block_index_for_history_origin_at_or_after(
        &self,
        before_history_index: usize,
    ) -> Option<usize> {
        self.run.iter().position(|id| {
            matches!(
                self.block_origin(*id),
                Some(BlockOrigin::History(history_index)) if history_index >= before_history_index
            )
        })
    }

    pub fn status(&self, id: BlockId) -> Option<Status> {
        self.entries.get(&id).map(|entry| entry.metadata.status)
    }

    /// Status changes do not invalidate the layout cache (style concern only).
    pub(crate) fn set_status(&mut self, id: BlockId, status: Status) {
        let Some(entry) = self.entries.get_mut(&id) else {
            panic!("status can only change on a resident transcript block: {id:?}");
        };
        let was_streaming = matches!(entry.metadata.status, Status::Streaming);
        let committed = matches!(status, Status::Done) && was_streaming;
        entry.metadata.status = status;
        if committed && entry.metadata.live_revision != 0 {
            entry.metadata.content_hash = entry.block.content_hash();
            entry.metadata.live_revision = 0;
        }
        if committed {
            self.finished_blocks += 1;
        }
        self.bump_generation();
        let mut operations = vec![TranscriptPatchOperation::SetStatus { id }];
        if committed {
            operations.push(TranscriptPatchOperation::Commit { id });
        }
        self.record_patch(operations, false, false, committed);
    }

    fn add_block(&mut self, at: Insertion, block: Block, origin: Option<BlockOrigin>) -> BlockId {
        self.add_entry(BlockId(self.next_id), at, block, origin)
    }

    fn add_entry(
        &mut self,
        id: BlockId,
        at: Insertion,
        block: Block,
        origin: Option<BlockOrigin>,
    ) -> BlockId {
        let entry = BlockEntry::new(block, origin, Status::default());
        let ended_job = entry.block.ended_background_job();
        let persisted = entry.is_persisted_block();
        let pending = origin == Some(BlockOrigin::Pending);
        self.next_id = self.next_id.max(id.0 + 1);
        self.insert_entry(id, entry);
        let (placed, record) = self.place_block(id, at, persisted, pending);
        if persisted {
            self.note_record_insert(record, id);
        }
        self.changes.push(Change::Inserted(id));
        match placed {
            Residence::Run(index) => {
                self.bump_order_generation();
                self.record_patch(
                    vec![TranscriptPatchOperation::Insert { id, index }],
                    true,
                    true,
                    true,
                );
            }
            Residence::Pinned(record) => {
                self.pinned.insert(record, id);
                self.bump_generation();
            }
        }
        if let Some((job, outcome, ended_at_ms)) = ended_job {
            self.end_background_job_named(&job, outcome, ended_at_ms);
        }
        id
    }

    /// Puts new block `id` where `at` says, and returns where that is and how
    /// many records come before. A block for a record before the run is pinned
    /// once its record is counted. The end of the transcript is before the
    /// pending blocks, unless `id` is one of them.
    fn place_block(
        &mut self,
        id: BlockId,
        at: Insertion,
        persisted: bool,
        pending: bool,
    ) -> (Residence, usize) {
        let at = match at {
            Insertion::Before(before) => match self.residence(before) {
                Some(Residence::Run(position)) => Insertion::Position(position),
                Some(Residence::Pinned(record)) if persisted => Insertion::Record(record),
                _ => Insertion::End,
            },
            Insertion::Record(record) => match record
                .checked_sub(self.first_record())
                .map(|nth| self.run.position_of_record(nth))
            {
                Some(Some(position)) => Insertion::Position(position),
                Some(None) => Insertion::End,
                None => at,
            },
            at => at,
        };
        let position = match at {
            Insertion::Position(position) => position,
            Insertion::Record(record) => {
                debug_assert!(persisted, "only a record is placed by its index");
                return (Residence::Pinned(record), record);
            }
            _ if pending => self.run.len(),
            _ => self.run.len() - self.pending_ids().len(),
        };
        let record = self.record_at(position);
        self.run.insert(position, id, persisted);
        (Residence::Run(position), record)
    }

    pub(crate) fn push(&mut self, block: Block) -> BlockId {
        self.add_block(Insertion::End, block, None)
    }

    pub(crate) fn insert_before(&mut self, before: BlockId, block: Block) -> Option<BlockId> {
        self.contains(before)
            .then(|| self.add_block(Insertion::Before(before), block, None))
    }

    pub(crate) fn push_with_origin(&mut self, block: Block, origin: BlockOrigin) -> BlockId {
        self.add_block(Insertion::End, block, Some(origin))
    }

    /// Adds block `id` of another history right behind `after`, or before every
    /// other block.
    pub(crate) fn insert_copy(
        &mut self,
        id: BlockId,
        after: Option<BlockId>,
        block: Block,
        origin: Option<BlockOrigin>,
    ) {
        let before = match after {
            Some(after) => self.block_after(after),
            None => self.resident_blocks().next().map(|(_, id, _)| id),
        };
        let at = before.map_or(Insertion::End, Insertion::Before);
        self.add_entry(id, at, block, origin);
    }

    /// Adds `records`, read from where this history was copied from, after
    /// block `after`, or before every block.
    pub fn insert_records(
        &mut self,
        mut after: Option<BlockId>,
        records: Vec<TranscriptBlockRecordWithId>,
    ) {
        for TranscriptBlockRecordWithId { block_id, record } in records {
            let TranscriptBlockRecord {
                block,
                origin,
                tool_state,
                ..
            } = record;
            self.insert_copy(block_id, after, block.clone(), origin);
            if tool_state.is_some() {
                self.replace_copy(block_id, block, origin, tool_state);
            }
            after = Some(block_id);
        }
    }

    /// Makes block `id` what it is in the history it was copied from.
    pub(crate) fn replace_copy(
        &mut self,
        id: BlockId,
        block: Block,
        origin: Option<BlockOrigin>,
        tool: Option<ToolState>,
    ) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        let was_persisted = entry.is_persisted_block();
        entry.metadata.origin = origin;
        self.persistence_changed(id, was_persisted);
        match tool {
            Some(tool) => self.rewrite_with_tool_state(id, block, tool),
            None => {
                self.remove_tool_state_entry(id);
                self.rewrite(id, block);
            }
        }
    }

    /// Promote the accepted display in place, preserving its block identity.
    pub fn promote_accepted(&mut self, id: BlockId, history_index: usize) -> bool {
        if self.block_origin(id) != Some(BlockOrigin::Accepted) {
            return false;
        }
        let entry = self
            .entries
            .get_mut(&id)
            .expect("an accepted block is resident");
        entry.metadata.origin = Some(BlockOrigin::History(history_index));
        // The block becomes a record where it sits.
        let record = self
            .records_before(id)
            .expect("an accepted block is resident");
        self.run.set_persisted(id, self.is_persisted(id));
        self.note_record_insert(record, id);
        self.bump_generation();
        self.bump_navigation_generation();
        self.record_patch(
            vec![TranscriptPatchOperation::Replace { id }],
            true,
            true,
            true,
        );
        true
    }

    pub fn remove_accepted(&mut self, id: BlockId) -> bool {
        if self.block_origin(id) != Some(BlockOrigin::Accepted) {
            return false;
        }
        self.remove_block(id);
        true
    }

    /// Remove a staged user display without truncating later callback blocks.
    pub fn remove_submitted_user(&mut self, id: BlockId, history_index: usize) -> bool {
        if self.block_origin(id) != Some(BlockOrigin::History(history_index))
            || !matches!(self.block(id), Some(Block::User { .. }))
        {
            return false;
        }
        self.remove_block(id);
        true
    }

    /// Inserts a checkpoint marker before the first block from
    /// history item `before_history_index` on, or at the end.
    pub(crate) fn insert_checkpoint_marker(
        &mut self,
        before_history_index: usize,
        block: Block,
    ) -> BlockId {
        let at = self
            .first_block_index_for_history_origin_at_or_after(before_history_index)
            .map_or(Insertion::End, Insertion::Position);
        self.add_block(
            at,
            block,
            Some(BlockOrigin::Checkpoint {
                history_index: before_history_index,
            }),
        )
    }

    /// Inserts a checkpoint marker as record `record`, resident or not.
    pub(crate) fn insert_checkpoint_marker_at_record(
        &mut self,
        record: usize,
        history_index: usize,
        block: Block,
    ) -> BlockId {
        self.add_block(
            Insertion::Record(record),
            block,
            Some(BlockOrigin::Checkpoint { history_index }),
        )
    }

    pub(crate) fn push_with_state(&mut self, block: Block, state: ToolState) -> BlockId {
        let id = self.push(block);
        let render_revision = self.next_tool_render_revision();
        self.set_tool_state_entry(
            id,
            ToolStateEntry {
                state,
                render_revision,
            },
        );
        id
    }

    pub(crate) fn push_with_state_and_origin(
        &mut self,
        block: Block,
        state: ToolState,
        origin: BlockOrigin,
    ) -> BlockId {
        let id = self.push_with_origin(block, origin);
        let render_revision = self.next_tool_render_revision();
        self.set_tool_state_entry(
            id,
            ToolStateEntry {
                state,
                render_revision,
            },
        );
        id
    }

    /// Shows how long the call `id` runs by now, in steps of a tenth of a
    /// second.
    pub fn sync_elapsed(&mut self, id: BlockId, elapsed: Duration) {
        let step = |elapsed: Duration| elapsed.as_millis() / 100;
        let known = self.tool_state(id).filter(|state| state.elapsed_active);
        if known.is_some_and(|state| state.elapsed.map(step) != Some(step(elapsed))) {
            self.apply_tool_state_mutation(id, ToolStateMutation::SyncElapsed(elapsed));
        }
    }

    pub fn apply_tool_state_mutation(&mut self, id: BlockId, mutation: ToolStateMutation) -> bool {
        if !self.tool_states.contains_key(&id) {
            return false;
        }

        if mutation.is_animation_only() {
            let entry = self
                .tool_states
                .get_mut(&id)
                .expect("tool state was checked");
            mutation.apply(&mut entry.state);
            self.bump_generation();
            self.record_patch(
                vec![TranscriptPatchOperation::SetAnimationState { id }],
                false,
                false,
                false,
            );
            return true;
        }

        let search_changed = mutation.search_changed();
        let next_render_revision = self.next_tool_render_revision();
        let (old_content_ids, new_contents) = {
            let entry = self
                .tool_states
                .get_mut(&id)
                .expect("tool state was checked");
            let old_content_ids = entry
                .state
                .registered_contents()
                .map(TranscriptContent::id)
                .collect::<Vec<_>>();
            mutation.apply(&mut entry.state);
            entry.render_revision = next_render_revision;
            let new_contents = entry
                .state
                .registered_contents()
                .cloned()
                .collect::<Vec<_>>();
            (old_content_ids, new_contents)
        };
        if self.tool_states[&id].state.background_state() == Some(BackgroundState::Running) {
            self.running_background.insert(id);
        } else {
            self.running_background.remove(&id);
        }
        for content_id in old_content_ids {
            self.content_store.remove(content_id);
        }
        for content in new_contents {
            self.content_store.register(&content);
        }
        self.bump_generation();
        self.mark_record_dirty(id);
        self.record_patch(
            vec![TranscriptPatchOperation::SetSideState { id }],
            false,
            search_changed,
            true,
        );
        true
    }

    pub(crate) fn append_tool_draft(
        &mut self,
        id: BlockId,
        call_id: Option<String>,
        name: Option<String>,
        delta: String,
    ) -> Option<ToolDraftAppend> {
        let (mut append, identity_changed) = {
            let entry = self.entries.get_mut(&id)?;
            let Block::ToolDraft(draft) = &mut entry.block else {
                return None;
            };
            let identity_changed = draft.update_identity(call_id, name);
            let append = draft.append(delta);
            entry.bump_live_revision();
            (append, identity_changed)
        };
        append.presentation_changed |= identity_changed;
        let mut operations = self.register_draft_append(id, &append);
        if append.presentation_changed {
            operations.push(TranscriptPatchOperation::Replace { id });
        }
        if operations.is_empty() {
            return Some(append);
        }
        self.bump_generation();
        self.record_patch(operations, false, true, false);
        Some(append)
    }

    pub(crate) fn finish_tool_draft(
        &mut self,
        id: BlockId,
        call_id: String,
        name: String,
        arguments: String,
    ) -> Option<ToolDraftAppend> {
        let (mut append, identity_changed) = {
            let entry = self.entries.get_mut(&id)?;
            let Block::ToolDraft(draft) = &mut entry.block else {
                return None;
            };
            let identity_changed = draft.update_identity(Some(call_id), Some(name));
            let append = draft.finish(arguments);
            entry.bump_live_revision();
            (append, identity_changed)
        };
        append.presentation_changed |= identity_changed;
        let mut operations = self.register_draft_append(id, &append);
        operations.push(TranscriptPatchOperation::Replace { id });
        self.bump_generation();
        self.record_patch(operations, false, true, false);
        Some(append)
    }

    /// Registers the contents a draft append added and returns its patch.
    fn register_draft_append(
        &mut self,
        id: BlockId,
        append: &ToolDraftAppend,
    ) -> Vec<TranscriptPatchOperation> {
        for content in &append.new_fields {
            self.content_store.register(content);
        }
        for content_id in &append.removed_field_ids {
            self.content_store.remove(*content_id);
        }
        let mut operations = Vec::with_capacity(append.field_appends.len().saturating_add(2));
        if !append.raw_range.is_empty() {
            operations.push(TranscriptPatchOperation::Append {
                id,
                content_id: append.raw_content_id,
                channel: ContentChannel::DraftArguments,
                byte_range: append.raw_range.clone(),
            });
        }
        operations.extend(append.field_appends.iter().map(|field| {
            TranscriptPatchOperation::Append {
                id,
                content_id: field.content.id(),
                channel: ContentChannel::DraftField,
                byte_range: field.byte_range.clone(),
            }
        }));
        operations
    }

    /// Says what the call that the model still writes does, and why smelt will
    /// reject it.
    pub fn describe_tool_draft(
        &mut self,
        id: BlockId,
        summary: protocol::StyledLines,
        error: Option<String>,
    ) -> bool {
        let Some(Block::ToolDraft(draft)) = self.entries.get_mut(&id).map(|entry| &mut entry.block)
        else {
            return false;
        };
        if draft.summary == summary && draft.error == error {
            return false;
        }
        draft.summary = summary;
        draft.error = error;
        self.bump_generation();
        self.record_patch(
            vec![TranscriptPatchOperation::Replace { id }],
            false,
            true,
            false,
        );
        true
    }

    pub(crate) fn append_live_output_line(
        &mut self,
        id: BlockId,
        channel: ContentChannel,
        line: String,
    ) -> Option<std::ops::Range<usize>> {
        self.append_live_output_slice(
            id,
            channel,
            crate::transcript_content::SharedContentSlice::from_owned(line),
            true,
        )
    }

    pub(crate) fn append_live_output_slice(
        &mut self,
        id: BlockId,
        channel: ContentChannel,
        chunk: crate::transcript_content::SharedContentSlice,
        line_start: bool,
    ) -> Option<std::ops::Range<usize>> {
        if chunk.is_empty() {
            return None;
        }

        let mut attached = false;
        let content = match channel {
            ContentChannel::ToolOutput => {
                let next_render_revision = self.next_tool_render_revision();
                let entry = self.tool_states.get_mut(&id)?;
                attached = entry.state.output.is_none();
                let output = entry.state.output.get_or_insert_with(|| {
                    Box::new(ToolOutput {
                        content: TranscriptContent::new(),
                        is_error: false,
                        metadata: None,
                        content_fields: Vec::new(),
                    })
                });
                if attached {
                    entry.render_revision = next_render_revision;
                }
                output.content.clone()
            }
            ContentChannel::ExecOutput => {
                let Some(Block::Exec { output, .. }) = self.block(id) else {
                    return None;
                };
                output.clone()
            }
            _ => return None,
        };

        let start = content.len();
        let needs_separator = line_start
            && start != 0
            && match channel {
                ContentChannel::ToolOutput => content.joining_grapheme_prefix_len(&chunk) == 0,
                ContentChannel::ExecOutput => !content.ends_with('\n'),
                _ => unreachable!("output line channels were validated"),
            };
        if needs_separator {
            content.append_owned("\n".to_owned());
        }
        content.append_shared(chunk);
        let byte_range = start..content.len();

        if channel == ContentChannel::ExecOutput {
            self.entries
                .get_mut(&id)
                .expect("exec output target disappeared during append")
                .bump_live_revision();
        }
        if attached {
            self.content_store.register(&content);
        }
        self.bump_generation();
        self.mark_record_dirty(id);
        self.record_patch(
            vec![TranscriptPatchOperation::Append {
                id,
                content_id: content.id(),
                channel,
                byte_range: byte_range.clone(),
            }],
            false,
            true,
            true,
        );
        Some(byte_range)
    }

    pub(crate) fn append_live_text_segments<'a>(
        &mut self,
        id: BlockId,
        segments: impl IntoIterator<Item = &'a str>,
    ) -> Option<std::ops::Range<usize>> {
        let (content_id, start, end, navigation_changed) = {
            let entry = self.entries.get_mut(&id)?;
            let content = match &mut entry.block {
                Block::Text { content } | Block::Thinking { content, .. } => content,
                _ => return None,
            };
            let start = content.len();
            let navigation_changed = entry.metadata.navigation_open;
            for segment in segments {
                if entry.metadata.navigation_open && segment.contains('\n') {
                    entry.metadata.navigation_open = false;
                }
                content.push_str(segment);
            }
            let end = content.len();
            if start == end {
                return None;
            }
            let content_id = content.id();
            entry.bump_live_revision();
            (content_id, start, end, navigation_changed)
        };

        self.bump_generation();
        if navigation_changed {
            self.bump_navigation_generation();
        }
        self.mark_record_dirty(id);
        let byte_range = start..end;
        self.record_patch(
            vec![TranscriptPatchOperation::Append {
                id,
                content_id,
                channel: ContentChannel::Primary,
                byte_range: byte_range.clone(),
            }],
            navigation_changed,
            true,
            true,
        );
        Some(byte_range)
    }

    pub(crate) fn trim_live_exec_output(&mut self, id: BlockId) -> bool {
        let Some(entry) = self.entries.get_mut(&id) else {
            return false;
        };
        let Block::Exec { output, .. } = &mut entry.block else {
            return false;
        };
        let trimmed_len = output.trimmed_end_len();
        if trimmed_len == output.len() {
            return false;
        }
        output.truncate(trimmed_len);
        entry.bump_live_revision();
        self.bump_generation();
        self.mark_record_dirty(id);
        self.record_patch(
            vec![TranscriptPatchOperation::Replace { id }],
            false,
            true,
            true,
        );
        true
    }

    /// Replace block content in place. Preserves `BlockId`, `Status`, and
    /// `ViewState`. No-ops when the block doesn't exist (e.g. truncated during
    /// a stream). The same content skips the generation bump.
    pub fn rewrite(&mut self, id: BlockId, block: Block) {
        let Some(previous) = self.entries.get(&id) else {
            return;
        };
        let previous_navigation = previous.navigation_signature();
        let was_persisted = previous.is_persisted_block();
        let entry = BlockEntry::new(block, previous.metadata.origin, previous.metadata.status);
        // The hash of a block that grew in place is the one it started with.
        let unchanged = previous.metadata.live_revision == 0
            && previous.metadata.content_hash == entry.metadata.content_hash;
        let navigation_changed = entry.navigation_signature() != previous_navigation;
        self.insert_entry(id, entry);
        self.persistence_changed(id, was_persisted);
        if unchanged {
            return;
        }
        self.bump_generation();
        if navigation_changed {
            self.bump_navigation_generation();
        }
        self.mark_record_dirty(id);
        self.record_patch(
            vec![TranscriptPatchOperation::Replace { id }],
            navigation_changed,
            true,
            true,
        );
    }

    /// Counts resident block `id` as a record, or stops counting it, when a
    /// change made it start or stop being saved.
    fn persistence_changed(&mut self, id: BlockId, was_persisted: bool) {
        let persisted = self.is_persisted(id);
        if persisted == was_persisted {
            return;
        }
        let record = self
            .records_before(id)
            .expect("a changed block is resident");
        self.run.set_persisted(id, self.is_persisted(id));
        if persisted {
            self.note_record_insert(record, id);
        } else {
            self.note_record_remove(record, Some(id));
        }
    }

    pub(crate) fn rewrite_with_tool_state(&mut self, id: BlockId, block: Block, state: ToolState) {
        self.rewrite(id, block);
        let render_revision = self
            .generation
            .checked_add(1)
            .expect("tool render revision overflow");
        self.set_tool_state_entry(
            id,
            ToolStateEntry {
                state,
                render_revision,
            },
        );
        self.bump_generation();
        self.mark_record_dirty(id);
        self.record_patch(
            vec![TranscriptPatchOperation::SetSideState { id }],
            false,
            true,
            true,
        );
    }

    pub(crate) fn remove_block(&mut self, id: BlockId) {
        let Some(residence) = self.residence(id) else {
            return;
        };
        let record = self.record_index(id);
        match residence {
            Residence::Run(position) => {
                self.run.remove(position);
            }
            Residence::Pinned(record) => {
                self.pinned.remove(record);
            }
        }
        self.drop_resident(id);
        self.changes.push(Change::Removed(id));
        if let Some(record) = record {
            self.note_record_remove(record, Some(id));
        }
        if let Residence::Run(index) = residence {
            self.bump_order_generation();
            self.record_patch(
                vec![TranscriptPatchOperation::Remove { id, index }],
                true,
                true,
                true,
            );
        } else {
            self.bump_generation();
        }
    }

    pub fn clear(&mut self) {
        let had_blocks = !self.run.is_empty();
        self.run.clear();
        self.entries.clear();
        self.content_store.clear();
        self.pinned.clear();
        self.next_id = 0;
        self.tool_states.clear();
        self.running_background.clear();
        self.tool_render_revision_clock = 0;
        self.journal.forget_all();
        self.journal.records_truncated(0, self.record_count);
        self.record_count = 0;
        self.changes.reset();
        if had_blocks {
            self.bump_order_generation();
            self.record_patch(vec![TranscriptPatchOperation::Reset], true, true, true);
        }
    }

    /// Blank rows above the block at position `i`.
    pub fn block_gap(&self, i: usize) -> u16 {
        let above = i.checked_sub(1).and_then(|above| self.block_at(above));
        above
            .zip(self.block_at(i))
            .map_or(0, |(above, below)| gap_between(above, below))
    }

    pub fn sidecar_hash(&self, id: BlockId) -> u64 {
        self.tool_states
            .get(&id)
            .map_or(0, |entry| entry.render_revision)
    }

    /// Substitute the actual per-block content and sidecar hash into a base
    /// `LayoutKey` so cache lookups and layout passes agree.
    pub fn resolve_key(&self, id: BlockId, base: LayoutKey) -> LayoutKey {
        LayoutKey {
            content_hash: self.layout_content_hash(id),
            sidecar_hash: self.layout_sidecar_hash(id),
            ..base
        }
    }

    /// The renderer inputs besides content: the tool state's revision and,
    /// while the block streams, that it streams. A streaming block may render
    /// on a native fast path, so finishing must change its key for renderers
    /// to see it.
    fn layout_sidecar_hash(&self, id: BlockId) -> u64 {
        let revision = self.sidecar_hash(id);
        if self.status(id) == Some(Status::Streaming) {
            crate::hash::hash_serializable(&(revision, Status::Streaming))
        } else {
            revision
        }
    }

    /// Removes the records from `len` on, and the blocks that are never saved
    /// after them. Keeping every record changes nothing.
    pub(crate) fn truncate_records(&mut self, len: usize) {
        if len >= self.record_count {
            return;
        }
        let nth = len.checked_sub(self.first_record());
        let index = nth.map_or(0, |nth| {
            let position = self.run.position_of_record(nth);
            position.expect("a record of the run has a block")
        });
        let mut dropped = self.run.truncate(index);
        let operations = dropped
            .iter()
            .map(|id| TranscriptPatchOperation::Remove { id: *id, index })
            .collect::<Vec<_>>();
        dropped.extend(self.pinned.split_off(len));
        let resident = dropped.iter().filter(|id| self.is_persisted(**id)).count();
        if resident == self.record_count - len {
            for id in &dropped {
                self.changes.push(Change::Removed(*id));
            }
        } else {
            // A reader may know the dropped blocks that are not in memory.
            self.changes.reset();
        }
        for id in dropped {
            self.journal.forget(id);
            self.drop_resident(id);
        }
        self.journal.records_truncated(len, self.record_count);
        self.record_count = len;
        self.bump_order_generation();
        if !operations.is_empty() {
            self.record_patch(operations, true, true, true);
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Insertion {
    /// After every block of the transcript.
    End,
    /// Before a resident block.
    Before(BlockId),
    /// As this record, before the one there now.
    Record(usize),
    /// At this position of the run.
    Position(usize),
}

/// Blank row gap before `below` given the preceding block. Most block
/// transitions are separated by one blank row. Adjacent code lines collapse,
/// and markdown headings sit directly on top of their following content.
pub fn gap_between(above: &Block, below: &Block) -> u16 {
    gap_between_parts(
        above.kind(),
        below.kind(),
        starts_with_thinking_title(below),
        ends_with_heading(above),
    )
}

fn gap_between_parts(
    above_kind: &str,
    below_kind: &str,
    below_starts_thinking_title: bool,
    above_ends_heading: bool,
) -> u16 {
    if above_kind == "code" && below_kind == "code" {
        return 0;
    }
    if above_kind == "thinking" && below_kind == "thinking" {
        return if below_starts_thinking_title { 1 } else { 0 };
    }
    if matches!(below_kind, "assistant" | "code") && above_ends_heading {
        return 0;
    }
    1
}

fn starts_with_thinking_title(block: &Block) -> bool {
    match block {
        Block::Thinking { title, content, .. } => has_thinking_title(title.as_deref(), content),
        _ => false,
    }
}

fn has_thinking_title(title: Option<&str>, content: &TranscriptContent) -> bool {
    title.is_some()
        || crate::content::markdown_stream::thinking_title(&content.read().first_nonempty_line())
            .is_some()
}

fn ends_with_heading(block: &Block) -> bool {
    let Block::Text { content } = block else {
        return false;
    };
    content.ends_with_markdown_heading()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepted_origin_cannot_enter_serialized_transcript_records() {
        assert!(serde_json::to_value(BlockOrigin::Accepted).is_err());
        assert!(serde_json::from_str::<BlockOrigin>(r#""Accepted""#).is_err());
    }

    #[test]
    fn checkpoint_marker_origin_round_trips_with_history_boundary() {
        let origin = BlockOrigin::Checkpoint { history_index: 7 };
        let encoded = serde_json::to_value(origin).unwrap();

        assert_eq!(
            serde_json::from_value::<BlockOrigin>(encoded).unwrap(),
            origin
        );
    }

    #[test]
    fn persisted_block_identity_excludes_transient_blocks() {
        let mut history = BlockHistory::default();
        let persisted = history.push(Block::Text {
            content: "persisted".into(),
        });
        let preview = history.push(Block::CompactionPreview {
            summary: "preview".into(),
        });
        let tool_draft = history.push(Block::ToolDraft(ToolDraft::new(
            "stream".into(),
            None,
            "read_file".into(),
        )));

        assert!(history.is_persisted(persisted));
        assert!(!history.is_persisted(preview));
        assert!(!history.is_persisted(tool_draft));
        assert!(!history.is_persisted(BlockId::new(u64::MAX)));
    }

    #[test]
    fn content_store_follows_block_and_tool_lifecycles() {
        let block_content: TranscriptContent = "assistant".into();
        let block_content_id = block_content.id();
        let mut history = BlockHistory::default();
        let block_id = history.push(Block::Text {
            content: block_content,
        });
        assert_eq!(
            history
                .content_by_id(block_content_id)
                .map(TranscriptContent::snapshot),
            Some("assistant".into())
        );

        let replacement: TranscriptContent = "replacement".into();
        let replacement_id = replacement.id();
        let replacement_owner = replacement.clone();
        history.rewrite(
            block_id,
            Block::Text {
                content: replacement,
            },
        );
        let _replacement_owner_id = history.push(Block::Text {
            content: replacement_owner,
        });
        history.remove_block(block_id);
        assert!(history.content_by_id(block_content_id).is_none());
        assert!(history.content_by_id(replacement_id).is_some());

        let output: TranscriptContent = "output".into();
        let output_id = output.id();
        let preview: TranscriptContent = "preview".into();
        let preview_id = preview.id();
        let tool_id = history.push_with_state(
            Block::ToolCall {
                call_id: "call-1".into(),
                name: "bash".into(),
                summary: protocol::StyledLines::from_plain("run"),
                args: HashMap::new().into(),
            },
            ToolState {
                output: Some(Box::new(ToolOutput {
                    content: output,
                    is_error: false,
                    metadata: None,
                    content_fields: Vec::new(),
                })),
                preview_output: Some(Box::new(ToolOutput {
                    content: preview,
                    is_error: false,
                    metadata: None,
                    content_fields: Vec::new(),
                })),
                ..ToolState::new(ToolStatus::Pending)
            },
        );
        assert!(history.content_by_id(output_id).is_some());
        assert!(history.content_by_id(preview_id).is_some());

        let next_output: TranscriptContent = "next output".into();
        let next_output_id = next_output.id();
        assert!(history.apply_tool_state_mutation(
            tool_id,
            ToolStateMutation::Finish {
                status: ToolStatus::Err,
                output: Some(Box::new(ToolOutput {
                    content: next_output,
                    is_error: true,
                    metadata: Some(serde_json::json!({ "exit_code": 1 })),
                    content_fields: Vec::new(),
                })),
                elapsed: None,
            },
        ));
        assert!(history.content_by_id(output_id).is_none());
        assert!(history.content_by_id(preview_id).is_none());
        assert!(history.content_by_id(next_output_id).is_some());
        let state = history.tool_state(tool_id).expect("finished tool state");
        let output = state.output.as_ref().expect("final output");
        assert_eq!(state.status, ToolStatus::Err);
        assert_eq!(output.content.id(), next_output_id);
        assert_eq!(output.content.snapshot(), "next output");
        assert!(output.is_error);
        assert_eq!(output.metadata, Some(serde_json::json!({ "exit_code": 1 })));

        history.remove_block(tool_id);
        assert!(history.content_by_id(next_output_id).is_none());
        assert!(history.content_by_id(replacement_id).is_some());

        history.clear();
        assert!(history.content_by_id(replacement_id).is_none());
    }

    #[test]
    fn retained_tool_display_content_reuses_the_protocol_allocation() {
        let source = Arc::new("display payload".repeat(1_024));
        let source_ptr = source.as_ptr();
        let output = ToolOutput::from_display_content(
            "edited file",
            false,
            None,
            vec![protocol::ToolDisplayContent {
                name: "new_content".into(),
                content: Arc::clone(&source),
            }],
        );

        let content = output
            .content_field("new_content")
            .expect("display content");
        assert_eq!(content.read().chunks()[0].as_ptr(), source_ptr);
    }

    #[test]
    fn retained_accounting_tracks_reserved_payload_capacity() {
        let mut block_text = String::with_capacity(1024 * 1024);
        block_text.push_str("short code line");
        let block_capacity = block_text.capacity();
        let block = Block::CodeLine {
            content: block_text,
            lang: "rust".into(),
        };
        assert!(
            block_retained_bytes(&block)
                >= std::mem::size_of::<Block>().saturating_add(block_capacity)
        );

        let mut output_text = String::with_capacity(2 * 1024 * 1024);
        output_text.push_str("short output");
        let output_capacity = output_text.capacity();
        let state = ToolState {
            output: Some(Box::new(ToolOutput::new(output_text, false, None))),
            ..ToolState::new(ToolStatus::Ok)
        };
        assert!(
            tool_state_retained_bytes(&state)
                >= std::mem::size_of::<ToolState>()
                    .saturating_add(std::mem::size_of::<ToolOutput>())
                    .saturating_add(output_capacity)
        );

        let mut process_id = String::with_capacity(4 * 1024);
        process_id.push_str("42");
        let process_capacity = process_id.capacity();
        let process = Block::Delivery {
            text: "complete".into(),
            body: Some("output\n".repeat(2_000).into()),
            event: protocol::DeliveryEvent::process_ended(
                process_id,
                Some(0),
                protocol::JobTermination::Exited,
            ),
        };
        let output_bytes = process
            .content(ContentChannel::Primary)
            .unwrap()
            .dynamic_retained_bytes();
        assert!(
            block_retained_bytes(&process)
                >= std::mem::size_of::<Block>()
                    .saturating_add(process_capacity)
                    .saturating_add(output_bytes)
        );
    }

    #[test]
    fn retained_tool_display_content_is_registered_by_name_and_id() {
        let output = ToolOutput::from_display_content(
            "edited file",
            false,
            Some(serde_json::json!({ "path": "src/lib.rs" })),
            vec![
                protocol::ToolDisplayContent::new("old_content", "before".into()),
                protocol::ToolDisplayContent::new("new_content", "after".into()),
            ],
        );
        let old_id = output.content_field("old_content").unwrap().id();
        let new_id = output.content_field("new_content").unwrap().id();
        let mut history = BlockHistory::default();
        let block_id = history.push_with_state(
            Block::ToolCall {
                call_id: "edit-1".into(),
                name: "edit_file".into(),
                summary: protocol::StyledLines::from_plain("src/lib.rs"),
                args: HashMap::new().into(),
            },
            ToolState {
                output: Some(Box::new(output)),
                ..ToolState::new(ToolStatus::Ok)
            },
        );

        assert_eq!(
            history
                .content_by_id(old_id)
                .map(TranscriptContent::snapshot),
            Some("before".into())
        );
        assert_eq!(
            history
                .content_by_id(new_id)
                .map(TranscriptContent::snapshot),
            Some("after".into())
        );
        history.remove_block(block_id);
        assert!(history.content_by_id(old_id).is_none());
        assert!(history.content_by_id(new_id).is_none());
    }

    #[test]
    fn delivery_body_is_registered_copyable_and_searchable() {
        let block = Block::Delivery {
            text: "finished".into(),
            event: protocol::DeliveryEvent::Notice,
            body: Some("stdout\nstderr".into()),
        };
        assert_eq!(
            block.raw_text().as_deref(),
            Some("finished\nstdout\nstderr")
        );
        let output = block.content(ContentChannel::Primary).unwrap();
        assert_eq!(block.registered_contents(), vec![output]);
        let text = transcript_search_text(&block, None).unwrap();
        assert!(text.contains("stdout\nstderr"));
    }

    #[test]
    fn rewrite_preserves_id_and_bumps_generation() {
        let mut history = BlockHistory::default();
        let id = history.push(Block::Text {
            content: "hello".into(),
        });

        let h0 = history.content_hash(id);
        let g0 = history.generation();

        history.rewrite(
            id,
            Block::Text {
                content: "hello world".into(),
            },
        );
        let h1 = history.content_hash(id);
        assert_ne!(h0, h1, "content hash must update on rewrite");
        assert_eq!(
            history.blocks().to_vec(),
            vec![id],
            "rewrite must not change order"
        );
        assert_ne!(history.generation(), g0, "rewrite must bump generation");
    }

    #[test]
    fn record_projection_of_unchanged_live_content_has_body_independent_allocations() {
        smelt_perf::alloc::enable();
        for body_bytes in [128, 32_768, 1_048_576] {
            let mut history = BlockHistory::default();
            let id = history.push(Block::Text {
                content: "x".repeat(body_bytes).into(),
            });
            let before = smelt_perf::alloc::thread_snapshot().1;
            let record = history.block_record_with_id(id).unwrap();
            let allocated = smelt_perf::alloc::thread_snapshot().1 - before;
            assert!(
                allocated < 65_536,
                "capturing {body_bytes} bytes allocated {allocated} bytes"
            );
            assert_eq!(record.record.content_hash, history.content_hash(id));
        }
    }

    #[test]
    fn record_capture_freezes_tool_arguments_output_fields_and_preview_channels() {
        let mut arguments = HashMap::new();
        arguments.insert("command".into(), serde_json::json!("captured command 界"));
        let output = || {
            Box::new(ToolOutput::from_display_content(
                "captured output é",
                false,
                Some(serde_json::json!({"count": 7})),
                vec![protocol::ToolDisplayContent {
                    name: "detail".into(),
                    content: Arc::new("captured detail".to_owned()),
                }],
            ))
        };
        let mut original = TranscriptBlockRecordWithId {
            block_id: BlockId::new(1),
            record: TranscriptBlockRecord {
                block: Block::ToolCall {
                    call_id: "call-1".into(),
                    name: "bash".into(),
                    summary: protocol::StyledLines::default(),
                    args: arguments.into(),
                },
                content_hash: 0,
                origin: Some(BlockOrigin::History(1)),
                tool_state: Some(ToolState {
                    output: Some(output()),
                    user_message: Some("captured message".into()),
                    preview_output: Some(output()),
                    ..ToolState::new(ToolStatus::Pending)
                }),
                tool_render_revision: 3,
            },
        };
        let capture = CapturedTranscriptBlockRecord::capture(original.clone(), true);
        let expected = capture.clone().prepare();
        visit_record_contents_mut(&mut original.record, |content| {
            content.push_str(" later append");
            content.truncate(1);
            content.push_str(" replacement");
        });
        assert_eq!(capture.clone().prepare(), expected);
        assert_eq!(capture.prepare(), expected);
        assert_ne!(
            original.record.block.content_hash(),
            expected.record.content_hash
        );
    }

    #[test]
    fn streaming_record_capture_is_body_independent_and_freezes_content_for_hashing() {
        smelt_perf::alloc::enable();
        for body_bytes in [128, 32_768, 1_048_576] {
            let mut history = BlockHistory::default();
            let id = history.push(Block::Text {
                content: "start".into(),
            });
            history.set_status(id, Status::Streaming);
            history.append_live_text_segments(id, ["x".repeat(body_bytes).as_str()]);
            let before = smelt_perf::alloc::thread_snapshot().1;
            let capture = history.capture_block_record_with_id(id).unwrap();
            let allocated = smelt_perf::alloc::thread_snapshot().1 - before;
            assert!(
                allocated < 65_536,
                "capturing {body_bytes} streaming bytes allocated {allocated} bytes"
            );
            assert!(capture.hash_pending);
            history.append_live_text_segments(id, ["newer output"]);
            let record = capture.prepare();
            assert_eq!(
                record.record.block.raw_text().unwrap(),
                format!("start{}", "x".repeat(body_bytes))
            );
            assert_eq!(
                record.record.content_hash,
                record.record.block.content_hash()
            );
            assert_ne!(
                record.record.content_hash,
                history.block(id).unwrap().content_hash()
            );
        }
    }

    #[test]
    fn append_live_text_emits_precise_patch_and_hashes_on_commit() {
        let mut history = BlockHistory::default();
        let id = history.push(Block::Text {
            content: "hello".into(),
        });
        history.set_status(id, Status::Streaming);
        let canonical_before = history.content_hash(id);
        let layout_before = history.resolve_key(
            id,
            LayoutKey {
                width: 80,
                view_state: ViewState::Expanded,
                content_hash: 0,
                sidecar_hash: 0,
            },
        );
        let revision = history.patch_revision();

        assert_eq!(
            history.append_live_text_segments(id, [" world"]),
            Some(5..11)
        );
        assert_eq!(
            history.block(id).and_then(Block::raw_text),
            Some("hello world".into())
        );
        assert_eq!(history.content_hash(id), canonical_before);
        let streaming_record = history.block_record_with_id(id).unwrap();
        assert_eq!(
            streaming_record.record.content_hash,
            streaming_record.record.block.content_hash()
        );
        assert_ne!(streaming_record.record.content_hash, canonical_before);
        assert_ne!(
            history.resolve_key(
                id,
                LayoutKey {
                    width: 80,
                    view_state: ViewState::Expanded,
                    content_hash: 0,
                    sidecar_hash: 0,
                },
            ),
            layout_before
        );

        let patches = history
            .patches_since(revision)
            .expect("append revision is retained")
            .collect::<Vec<_>>();
        assert_eq!(patches.len(), 1);
        assert_eq!(
            patches[0].operations,
            vec![TranscriptPatchOperation::Append {
                id,
                content_id: history
                    .content(id, ContentChannel::Primary)
                    .expect("primary content")
                    .id(),
                channel: ContentChannel::Primary,
                byte_range: 5..11,
            }]
        );

        history.set_status(id, Status::Done);
        assert_eq!(
            history.content_hash(id),
            history.block(id).expect("live block").content_hash()
        );
        let commit = history.patches.back().expect("commit patch");
        assert_eq!(
            commit.operations,
            vec![
                TranscriptPatchOperation::SetStatus { id },
                TranscriptPatchOperation::Commit { id },
            ]
        );
    }

    #[test]
    fn tool_output_append_changes_structure_only_when_attaching_the_channel() {
        let mut history = BlockHistory::default();
        let id = history.push_with_state(
            Block::ToolCall {
                call_id: "call-1".to_string(),
                name: "bash".to_string(),
                summary: protocol::StyledLines::default(),
                args: HashMap::new().into(),
            },
            ToolState::new(ToolStatus::Pending),
        );
        let before_attach = history.sidecar_hash(id);
        let revision = history.patch_revision();

        assert_eq!(
            history.append_live_output_line(id, ContentChannel::ToolOutput, "hello".to_string(),),
            Some(0..5)
        );
        let after_attach = history.sidecar_hash(id);
        assert_ne!(after_attach, before_attach);

        assert_eq!(
            history.append_live_output_line(id, ContentChannel::ToolOutput, "world".to_string(),),
            Some(5..11)
        );
        assert_eq!(history.sidecar_hash(id), after_attach);
        let content = history
            .content(id, ContentChannel::ToolOutput)
            .expect("tool output");
        assert_eq!(content.snapshot(), "hello\nworld");
        let content_id = content.id();
        assert_eq!(
            history
                .patches_since(revision)
                .expect("tool output patches")
                .flat_map(|patch| patch.operations.iter())
                .cloned()
                .collect::<Vec<_>>(),
            vec![
                TranscriptPatchOperation::Append {
                    id,
                    content_id,
                    channel: ContentChannel::ToolOutput,
                    byte_range: 0..5,
                },
                TranscriptPatchOperation::Append {
                    id,
                    content_id,
                    channel: ContentChannel::ToolOutput,
                    byte_range: 5..11,
                },
            ]
        );

        let revision = history.patch_revision();
        assert_eq!(
            history.append_live_output_line(id, ContentChannel::ToolOutput, String::new()),
            None
        );
        assert_eq!(history.patch_revision(), revision);
    }

    #[test]
    fn final_tool_output_replaces_a_large_streamed_preview() {
        let mut history = BlockHistory::default();
        let id = history.push_with_state(
            Block::ToolCall {
                call_id: "call-1".to_string(),
                name: "bash".to_string(),
                summary: protocol::StyledLines::default(),
                args: HashMap::new().into(),
            },
            ToolState::new(ToolStatus::Pending),
        );
        for index in 0..3_000 {
            history.append_live_output_line(
                id,
                ContentChannel::ToolOutput,
                format!("streamed-{index}"),
            );
        }
        let streamed_id = history
            .content(id, ContentChannel::ToolOutput)
            .expect("streamed output")
            .id();

        assert!(history.apply_tool_state_mutation(
            id,
            ToolStateMutation::Finish {
                status: ToolStatus::Ok,
                output: Some(Box::new(ToolOutput::new("bounded final", false, None,))),
                elapsed: Some(Duration::from_secs(1)),
            },
        ));

        let state = history.tool_state(id).expect("finished tool state");
        assert_eq!(state.status, ToolStatus::Ok);
        assert_eq!(
            state.output.as_ref().unwrap().content.snapshot(),
            "bounded final"
        );
        assert!(state.preview_output.is_none());
        assert!(history.content_by_id(streamed_id).is_none());
    }

    #[test]
    fn exec_output_appends_owned_utf8_lines_to_the_stable_content_channel() {
        let mut history = BlockHistory::default();
        let id = history.push(Block::Exec {
            command: "printf".to_string(),
            output: TranscriptContent::new(),
        });
        let content_id = history
            .content(id, ContentChannel::ExecOutput)
            .expect("exec output")
            .id();
        let revision = history.patch_revision();

        assert_eq!(
            history.append_live_output_line(id, ContentChannel::ExecOutput, "hello".to_string(),),
            Some(0..5)
        );
        assert_eq!(
            history.append_live_output_line(id, ContentChannel::ExecOutput, "β".to_string()),
            Some(5..8)
        );
        let content = history
            .content(id, ContentChannel::ExecOutput)
            .expect("exec output");
        assert_eq!(content.id(), content_id);
        assert_eq!(content.snapshot(), "hello\nβ");
        assert_eq!(
            history
                .patches_since(revision)
                .expect("exec output patches")
                .flat_map(|patch| patch.operations.iter())
                .cloned()
                .collect::<Vec<_>>(),
            vec![
                TranscriptPatchOperation::Append {
                    id,
                    content_id,
                    channel: ContentChannel::ExecOutput,
                    byte_range: 0..5,
                },
                TranscriptPatchOperation::Append {
                    id,
                    content_id,
                    channel: ContentChannel::ExecOutput,
                    byte_range: 5..8,
                },
            ]
        );

        let revision = history.patch_revision();
        assert_eq!(
            history.append_live_output_line(id, ContentChannel::ExecOutput, String::new()),
            None
        );
        assert_eq!(history.patch_revision(), revision);
    }

    #[test]
    fn lookups_follow_inserts_promotions_removes_and_truncates() {
        let text = |content: &str| Block::Text {
            content: content.into(),
        };
        let mut history = BlockHistory::default();
        let a = history.push(text("a"));
        let accepted = history.push_with_origin(text("accepted"), BlockOrigin::Accepted);
        let c = history.push(text("c"));
        let b = history.add_block(Insertion::Position(1), text("b"), None);
        let records = |history: &BlockHistory| {
            (0..history.record_count())
                .map(|record| history.block_at_record(record))
                .collect::<Vec<_>>()
        };
        assert_eq!(history.blocks(), vec![a, b, accepted, c]);
        assert_eq!(records(&history), vec![Some(a), Some(b), Some(c)]);
        assert_eq!(history.record_index(c), Some(2));
        assert_eq!(history.record_index(accepted), None);

        assert!(history.promote_accepted(accepted, 0));
        assert_eq!(
            records(&history),
            vec![Some(a), Some(b), Some(accepted), Some(c)]
        );
        assert_eq!(history.record_index(c), Some(3));

        history.remove_block(b);
        assert_eq!(records(&history), vec![Some(a), Some(accepted), Some(c)]);
        assert_eq!(history.record_at(2), 2);

        history.truncate_records(1);
        assert_eq!(history.blocks(), vec![a]);
        assert_eq!(records(&history), vec![Some(a)]);
        assert_eq!(history.record_index(a), Some(0));
    }

    #[test]
    fn a_full_rewrite_moves_the_stored_layout() {
        let mut history = BlockHistory::default();
        history.push(Block::Text {
            content: "a".into(),
        });
        let changes = history.capture_records(None);
        history.acknowledge_records(changes.generation);
        let before = history.stored_layout().expect("every save is durable");

        history.require_full_record_rewrite();
        assert_eq!(history.stored_layout(), None);
        let changes = history.capture_records(None);
        history.acknowledge_records(changes.generation);

        let after = history.stored_layout().expect("every save is durable");
        assert_ne!(after, before);
    }

    #[test]
    fn transcript_patches_replay_to_an_equivalent_replica() {
        #[derive(Default)]
        struct Replica {
            order: Vec<BlockId>,
            blocks: HashMap<BlockId, Block>,
            statuses: HashMap<BlockId, Status>,
        }

        fn detached_block(block: &Block) -> Block {
            serde_json::from_value(serde_json::to_value(block).expect("serialize block"))
                .expect("deserialize block")
        }

        fn apply_since(source: &BlockHistory, revision: &mut u64, replica: &mut Replica) {
            for patch in source
                .patches_since(*revision)
                .expect("replica revision is retained")
            {
                for operation in &patch.operations {
                    match operation {
                        TranscriptPatchOperation::Insert { id, index } => {
                            replica.order.insert(*index, *id);
                            replica.blocks.insert(
                                *id,
                                detached_block(source.block(*id).expect("inserted block")),
                            );
                        }
                        TranscriptPatchOperation::Append {
                            id,
                            content_id,
                            channel,
                            byte_range,
                        } => {
                            assert_eq!(*channel, ContentChannel::Primary);
                            let source_content = source
                                .content(*id, *channel)
                                .expect("appended content channel");
                            assert_eq!(source_content.id(), *content_id);
                            let suffix =
                                source_content.read().slice(byte_range.clone()).into_owned();
                            let replica_content = match replica.blocks.get_mut(id) {
                                Some(Block::Text { content })
                                | Some(Block::Thinking { content, .. }) => content,
                                _ => panic!("replica append target is text"),
                            };
                            assert_eq!(replica_content.len(), byte_range.start);
                            replica_content.append_owned(suffix);
                        }
                        TranscriptPatchOperation::Replace { id } => {
                            replica.blocks.insert(
                                *id,
                                detached_block(source.block(*id).expect("replaced block")),
                            );
                        }
                        TranscriptPatchOperation::SetStatus { id } => {
                            replica
                                .statuses
                                .insert(*id, source.status(*id).expect("block status"));
                        }
                        TranscriptPatchOperation::Remove { id, index } => {
                            assert_eq!(replica.order.remove(*index), *id);
                            replica.blocks.remove(id);
                            replica.statuses.remove(id);
                        }
                        TranscriptPatchOperation::SetSideState { .. }
                        | TranscriptPatchOperation::SetAnimationState { .. }
                        | TranscriptPatchOperation::Commit { .. } => {}
                        TranscriptPatchOperation::Reset => {
                            replica.order.clone_from(&source.blocks().to_vec());
                            replica.blocks = source
                                .blocks()
                                .iter()
                                .filter_map(|id| {
                                    source.block(*id).map(|block| (*id, detached_block(block)))
                                })
                                .collect();
                        }
                    }
                }
                *revision = patch.revision;
            }
        }

        let mut source = BlockHistory::default();
        let mut replica = Replica::default();
        let mut revision = 0;
        let first = source.push(Block::Text {
            content: "one".into(),
        });
        apply_since(&source, &mut revision, &mut replica);
        source.set_status(first, Status::Streaming);
        apply_since(&source, &mut revision, &mut replica);
        source.append_live_text_segments(first, [" β"]);
        apply_since(&source, &mut revision, &mut replica);
        source.rewrite(
            first,
            Block::Text {
                content: "replaced".into(),
            },
        );
        apply_since(&source, &mut revision, &mut replica);
        let second = source.push(Block::Text {
            content: "two".into(),
        });
        apply_since(&source, &mut revision, &mut replica);
        source.remove_block(first);
        apply_since(&source, &mut revision, &mut replica);

        assert_eq!(replica.order, source.blocks());
        assert_eq!(replica.order, vec![second]);
        assert_eq!(replica.blocks.get(&second), source.block(second));
        assert_eq!(revision, source.patch_revision());
    }

    #[test]
    fn transcript_patch_compaction_preserves_streaming_suffix_after_structural_prefix() {
        let mut history = BlockHistory::default();
        let id = history.push(Block::Text {
            content: String::new().into(),
        });
        let scene_revision = history.patch_revision();
        let mut mid_stream_revision = scene_revision;

        for index in 0..=2048 {
            let segment = format!("{index},");
            history.append_live_text_segments(id, [segment.as_str()]);
            if index == 10 {
                mid_stream_revision = history.patch_revision();
            }
        }

        assert!(
            history.patch_retained_bytes <= TRANSCRIPT_PATCH_LOG_BUDGET_BYTES,
            "patch compaction should return retained patch bytes to budget: {}",
            history.patch_retained_bytes
        );
        let patches = history
            .patches_since(scene_revision)
            .expect("streaming suffix remains replayable after compaction")
            .collect::<Vec<_>>();
        assert!(
            patches
                .iter()
                .flat_map(|patch| &patch.operations)
                .all(|operation| !matches!(operation, TranscriptPatchOperation::Reset)),
            "up-to-date transcript scenes should not rebuild after streaming compaction: {patches:?}"
        );
        assert!(
            patches
                .iter()
                .flat_map(|patch| &patch.operations)
                .any(|operation| matches!(operation, TranscriptPatchOperation::Replace { id: patch_id } if *patch_id == id)),
            "streaming compaction should preserve a block-local replacement for the visible block: {patches:?}"
        );
        let mid_stream_patches = history
            .patches_since(mid_stream_revision)
            .expect("mid-stream revision remains replayable after compaction")
            .collect::<Vec<_>>();
        let mut mid_stream_operations = mid_stream_patches
            .iter()
            .flat_map(|patch| &patch.operations);
        assert!(
            mid_stream_operations
                .all(|operation| !matches!(operation, TranscriptPatchOperation::Reset)),
            "mid-stream consumers should not need a full rebuild after streaming compaction: {mid_stream_patches:?}"
        );
        assert!(
            mid_stream_patches
                .iter()
                .flat_map(|patch| &patch.operations)
                .any(|operation| matches!(operation, TranscriptPatchOperation::Replace { id: patch_id } if *patch_id == id)),
            "mid-stream consumers need a revision-independent block replacement before later appends: {mid_stream_patches:?}"
        );
        assert!(
            history.patches_since(scene_revision - 1).is_some(),
            "the structural-prefix reset remains available for older revisions"
        );
    }

    #[test]
    fn animation_patches_coalesce_and_yield_to_presentation_state() {
        let presentation_id = BlockId::new(1);
        let animation_id = BlockId::new(2);
        let patches = [
            TranscriptPatch {
                revision: 1,
                operations: vec![TranscriptPatchOperation::SetAnimationState {
                    id: presentation_id,
                }],
                navigation_changed: false,
                search_changed: false,
                persistable_changed: false,
            },
            TranscriptPatch {
                revision: 2,
                operations: vec![
                    TranscriptPatchOperation::SetAnimationState {
                        id: presentation_id,
                    },
                    TranscriptPatchOperation::SetAnimationState { id: animation_id },
                ],
                navigation_changed: false,
                search_changed: false,
                persistable_changed: false,
            },
            TranscriptPatch {
                revision: 3,
                operations: vec![
                    TranscriptPatchOperation::SetAnimationState { id: animation_id },
                    TranscriptPatchOperation::SetSideState {
                        id: presentation_id,
                    },
                ],
                navigation_changed: false,
                search_changed: true,
                persistable_changed: true,
            },
        ];

        let compacted = TranscriptPatch::coalesce(3, patches.iter());

        assert_eq!(
            compacted.operations,
            vec![
                TranscriptPatchOperation::SetSideState {
                    id: presentation_id,
                },
                TranscriptPatchOperation::SetAnimationState { id: animation_id },
            ]
        );
        assert!(!compacted.navigation_changed);
        assert!(compacted.search_changed);
        assert!(compacted.persistable_changed);
    }

    #[test]
    fn status_changes_do_not_change_records() {
        let mut history = BlockHistory::default();
        let id = history.push(Block::Text {
            content: "hello".into(),
        });
        history.clear_record_changes();
        let generation = history.generation();
        let record_generation = history.record_change_generation();

        history.set_status(id, Status::Streaming);

        assert_ne!(history.generation(), generation);
        assert_eq!(history.record_change_generation(), record_generation);
        assert!(!history.has_record_changes());
    }

    #[test]
    fn identical_blocks_get_distinct_ids() {
        // Each push mints a fresh monotonic `BlockId`. Identical content
        // at two positions no longer shares a slot in `blocks`.
        let mut history = BlockHistory::default();
        let a = history.push(Block::Text {
            content: "same".into(),
        });
        let b = history.push(Block::Text {
            content: "same".into(),
        });
        assert_ne!(a, b);
        assert_eq!(history.blocks().len(), 2);
        assert_eq!(history.entries.len(), 2);
        assert_eq!(history.content_hash(a), history.content_hash(b));
    }

    #[test]
    fn block_records_skip_transient_tool_drafts() {
        let mut history = BlockHistory::default();
        history.push(Block::Text {
            content: "before".into(),
        });
        let mut draft = ToolDraft::new("stream-1".into(), Some("call-1".into()), "bash".into());
        draft.summary = protocol::StyledLines::from_plain("echo hi");
        draft.append("{\"command\":\"echo hi\"}".into());
        history.push(Block::ToolDraft(draft));
        history.push(Block::Text {
            content: "after".into(),
        });

        let records = history.block_records();

        assert_eq!(records.len(), 2);
        assert!(records
            .iter()
            .all(|record| !matches!(record.block, Block::ToolDraft(_))));
        assert_eq!(records[0].block.raw_text().as_deref(), Some("before"));
        assert_eq!(records[1].block.raw_text().as_deref(), Some("after"));
    }

    #[test]
    fn block_records_skip_compaction_previews() {
        let mut history = BlockHistory::default();
        history.push(Block::Text {
            content: "before".into(),
        });
        history.push(Block::CompactionPreview {
            summary: "streaming summary".into(),
        });
        history.push(Block::Text {
            content: "after".into(),
        });

        let records = history.block_records();

        assert_eq!(records.len(), 2);
        assert!(records
            .iter()
            .all(|record| !matches!(record.block, Block::CompactionPreview { .. })));
        assert_eq!(records[0].block.raw_text().as_deref(), Some("before"));
        assert_eq!(records[1].block.raw_text().as_deref(), Some("after"));
    }

    #[test]
    fn block_record_index_counts_only_persisted_prefix() {
        let mut history = BlockHistory::default();
        history.push(Block::Text {
            content: "before".into(),
        });
        let mut tool_draft =
            ToolDraft::new("stream-1".into(), Some("call-1".into()), "bash".into());
        tool_draft.summary = protocol::StyledLines::from_plain("echo hi");
        tool_draft.append("{\"command\":\"echo hi\"}".into());
        let draft = history.push_with_origin(Block::ToolDraft(tool_draft), BlockOrigin::History(1));
        history.push(Block::CompactionPreview {
            summary: "streaming summary".into(),
        });
        history.push(Block::Text {
            content: "after".into(),
        });
        history.push(Block::Text {
            content: "tail".into(),
        });

        assert_eq!(history.record_at(0), 0);
        assert_eq!(history.record_at(1), 1);
        assert_eq!(history.record_at(2), 1);
        assert_eq!(history.record_at(3), 1);
        assert_eq!(history.record_at(4), 2);
        assert_eq!(history.record_at(5), 3);

        history.rewrite(
            draft,
            Block::Text {
                content: "finished tool".into(),
            },
        );
        assert_eq!(history.record_at(5), 4);
        history.remove_block(draft);
        assert_eq!(history.record_at(4), 3);
        history.truncate_records(3);
        assert_eq!(history.record_at(3), 2);
    }

    #[test]
    fn record_changes_follow_block_history_mutations() {
        let mut history = BlockHistory::default();
        assert!(!history.has_record_changes());

        let first = history.push(Block::Text {
            content: "first".into(),
        });
        let second = history.push(Block::Text {
            content: "second".into(),
        });
        let changes = history.capture_records(None);
        assert!(changes.shifts.is_empty());
        assert_eq!(written(&changes), [(0, first), (1, second)]);
        assert!(!history.has_record_changes());
        assert!(!history.records_durable());
        history.acknowledge_records(changes.generation);
        assert!(history.records_durable());

        history.rewrite(
            first,
            Block::Text {
                content: "changed".into(),
            },
        );
        assert_eq!(written(&history.capture_records(None)), [(0, first)]);

        history.truncate_records(1);
        let changes = history.capture_records(None);
        assert_eq!(changes.shifts, [RecordShift::Truncate { len: 1 }]);
        assert!(changes.puts.is_empty());

        let restored = BlockHistory::from_block_records(history.block_records());
        assert!(restored.records_durable());
    }

    #[test]
    fn structural_changes_shift_saved_records_and_append_unsaved_ones() {
        let mut history = BlockHistory::default();
        let text = |text: &str| Block::Text {
            content: text.into(),
        };
        let a = history.push(text("a"));
        let b = history.push(text("b"));
        history.capture_records(None);
        let c = history.push(text("c"));
        // Before a saved record: the save moves the records after it.
        let marker = history.insert_checkpoint_marker_at_record(1, 0, text("marker"));
        // After the saved records: written with the unsaved ones.
        let late = history.insert_checkpoint_marker_at_record(3, 0, text("late"));
        assert_eq!(history.blocks(), [a, marker, b, late, c]);
        let changes = history.capture_records(None);
        assert!(matches!(
            changes.shifts.as_slice(),
            [RecordShift::Insert { idx: 1, record }] if record.block_id() == marker
        ));
        assert_eq!(written(&changes), [(3, late), (4, c)]);

        history.remove_block(a);
        history.remove_block(late);
        let changes = history.capture_records(None);
        assert_eq!(
            changes.shifts,
            [
                RecordShift::Remove { idx: 0 },
                RecordShift::Remove { idx: 2 }
            ]
        );
        assert!(changes.puts.is_empty());
        assert_eq!(history.blocks(), [marker, b, c]);
        assert_eq!(history.record_count(), 3);
    }

    fn text_records(range: std::ops::Range<usize>) -> Vec<TranscriptBlockRecordWithId> {
        range
            .map(|index| TranscriptBlockRecordWithId {
                block_id: BlockId::new(index as u64),
                record: TranscriptBlockRecord {
                    block: Block::Text {
                        content: format!("record {index}").into(),
                    },
                    content_hash: 0,
                    origin: None,
                    tool_state: None,
                    tool_render_revision: 0,
                },
            })
            .collect()
    }

    fn ids(range: std::ops::Range<u64>) -> Vec<BlockId> {
        range.map(BlockId::new).collect()
    }

    #[test]
    fn older_blocks_stay_in_memory_while_they_may_change() {
        let mut history = BlockHistory::from_latest(8, text_records(2..8));
        let edited = BlockId::new(3);
        history.rewrite(edited, text("edited"));
        let streaming = history.push(text("streaming"));
        history.set_status(streaming, Status::Streaming);
        let last = history.push(text("last"));

        history.keep_latest(1);
        assert_eq!(history.blocks(), [last]);
        assert_eq!(
            history.resident_records().collect::<Vec<_>>(),
            [(3, edited), (8, streaming), (9, last)]
        );
        assert_eq!(history.block_at_record(4), None);
        assert_eq!(history.block_after(streaming), Some(last));
        assert_eq!(history.placement(last), Some((0, Some(streaming))));
        assert!(history.is_before(edited, streaming) && history.is_before(streaming, last));

        history.set_status(streaming, Status::Done);
        let changes = history.capture_records(None);
        assert_eq!(written(&changes), [(3, edited), (8, streaming), (9, last)]);
        history.acknowledge_records(changes.generation);
        history.keep_latest(1);
        assert_eq!(history.resident_records().collect::<Vec<_>>(), [(9, last)]);
        assert!(history.residence_is_consistent());

        history.truncate_records(5);
        assert!(history.blocks().is_empty());
        let pushed = history.push(text("pushed"));
        assert_eq!(history.record_index(pushed), Some(5));
    }

    #[test]
    fn pending_blocks_end_the_transcript_until_replaced() {
        let mut history = BlockHistory::from_latest(4, text_records(2..4));
        history.set_pending([text("pending a"), text("pending b")]);
        let pending = history.pending_ids().to_vec();
        assert_eq!(history.blocks(), [ids(2..4), pending.clone()].concat());

        let pushed = history.push(text("pushed"));
        assert_eq!(
            history.blocks(),
            [ids(2..4), vec![pushed], pending.clone()].concat()
        );
        assert_eq!(history.pending_ids(), pending);
        assert_eq!(history.last_transcript_block_id(), Some(pushed));
        assert_eq!(history.record_count(), 5);
        assert!(pending.iter().all(|id| !history.is_persisted(*id)));

        assert!(history.residence_is_consistent());

        history.set_pending([text("pending c")]);
        let replaced = history.pending_ids().to_vec();
        assert_eq!(replaced.len(), 1);
        assert_eq!(
            history.blocks(),
            [ids(2..4), vec![pushed], replaced].concat()
        );
        history.set_pending([]);
        assert!(history.pending_ids().is_empty());
        assert_eq!(history.last_transcript_block_id(), Some(pushed));
    }

    #[test]
    fn failed_captures_write_their_records_again() {
        let mut history = BlockHistory::default();
        let a = history.push(Block::Text {
            content: "a".into(),
        });
        history.capture_records(None);
        history.fail_records();
        assert!(history.has_record_changes());
        assert_eq!(written(&history.capture_records(None)), [(0, a)]);
    }

    #[test]
    fn an_abandoned_capture_returns_its_changes_and_keeps_earlier_ones_in_flight() {
        let mut history = BlockHistory::default();
        let a = history.push(Block::Text {
            content: "a".into(),
        });
        let first = history.capture_records(None);
        let b = history.push(Block::Text {
            content: "b".into(),
        });
        let second = history.capture_records(None);
        assert_eq!(written(&second), [(1, b)]);

        history.abandon_capture(second.generation);

        assert!(history.is_unsaved(a));
        assert_eq!(written(&history.capture_records(None)), [(1, b)]);
        history.acknowledge_records(first.generation);
        assert!(!history.is_unsaved(a));
    }

    #[test]
    fn failed_captures_send_their_shifts_again() {
        let text = |text: &str| Block::Text {
            content: text.into(),
        };
        let mut history = BlockHistory::from_block_records(
            ["a", "b", "c"]
                .into_iter()
                .map(|content| TranscriptBlockRecord {
                    block: text(content),
                    content_hash: 0,
                    origin: None,
                    tool_state: None,
                    tool_render_revision: 0,
                })
                .collect(),
        );
        let b = history.blocks()[1];
        let x = history.insert_before(b, text("x")).unwrap();
        let first = history.capture_records(None);
        assert!(matches!(
            first.shifts.as_slice(),
            [RecordShift::Insert { idx: 1, .. }]
        ));
        let d = history.push(text("d"));
        let e = history.push(text("e"));
        history.capture_records(None);
        // Inserted between the two unsaved appends: past the durable records.
        let y = history.insert_before(e, text("y")).unwrap();
        history.fail_records();

        let resent = history.capture_records(None);
        assert!(matches!(
            resent.shifts.as_slice(),
            [RecordShift::Insert { idx: 1, record }] if record.block_id() == x
        ));
        // Every record of the failed captures is written again from its block.
        assert_eq!(written(&resent), [(1, x), (4, d), (5, y), (6, e)]);
    }

    #[test]
    fn raw_text_preserves_markdown_markers() {
        // Whole-block yank must round-trip every inline / block
        // markdown construct - bold, italic, inline code, fenced code,
        // tables, horizontal rules - because the cell-walked fallback
        // strips the markers.
        let md = concat!(
            "**bold** and *italic* and `inline code`\n",
            "\n",
            "```rust\n",
            "let x = 1;\n",
            "```\n",
            "\n",
            "| col | val |\n",
            "| --- | --- |\n",
            "| a   | 1   |\n",
            "\n",
            "---\n",
        );
        let block = Block::Text { content: md.into() };
        assert_eq!(block.raw_text().as_deref(), Some(md));
    }

    #[test]
    fn raw_text_returns_user_text_verbatim() {
        let block = Block::User {
            text: "Explain **this** in detail.".into(),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        };
        // Image labels are a render-time annotation, not part of the
        // user's typed message.
        assert_eq!(
            block.raw_text().as_deref(),
            Some("Explain **this** in detail.")
        );
    }

    #[test]
    fn raw_text_is_none_for_structured_blocks() {
        // Tool blocks don't have a single markdown source - yank falls back
        // to cell-walking for them.
        assert!(Block::ToolCall {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "ls".into(),
            args: HashMap::new().into(),
        }
        .raw_text()
        .is_none());
    }

    fn written(changes: &CapturedRecordChanges) -> Vec<(usize, BlockId)> {
        changes
            .puts
            .iter()
            .map(|(idx, record)| (*idx, record.block_id()))
            .collect()
    }

    #[test]
    fn tool_state_is_terminal_for_ok_err_denied_only() {
        for status in [ToolStatus::Ok, ToolStatus::Err, ToolStatus::Denied] {
            let s = ToolState {
                status,
                ..ToolState::new(ToolStatus::Pending)
            };
            assert!(s.is_terminal());
        }
        assert!(!ToolState::new(ToolStatus::Pending).is_terminal());
    }

    #[test]
    fn tool_presentation_revision_ignores_elapsed_and_persists() {
        let mut state = ToolState::new(ToolStatus::Pending);
        state.output = Some(Box::new(ToolOutput {
            content: "visible output".repeat(4_096).into(),
            is_error: false,
            metadata: Some(serde_json::json!({ "payload": "metadata".repeat(4_096) })),
            content_fields: Vec::new(),
        }));
        let mut history = BlockHistory::default();
        let id = history.push_with_state(
            Block::ToolCall {
                call_id: "call-1".into(),
                name: "bash".into(),
                summary: protocol::StyledLines::default(),
                args: HashMap::new().into(),
            },
            state,
        );
        let initial_revision = history.sidecar_hash(id);
        history.clear_record_changes();
        assert!(history.apply_tool_state_mutation(
            id,
            ToolStateMutation::SyncElapsed(std::time::Duration::from_millis(1_100)),
        ));
        assert_eq!(history.sidecar_hash(id), initial_revision);
        assert!(!history.has_record_changes());
        assert!(history.apply_tool_state_mutation(
            id,
            ToolStateMutation::SetElapsedActive {
                elapsed: std::time::Duration::from_millis(1_100),
                active: true,
            },
        ));
        let updated_revision = history.sidecar_hash(id);
        assert_ne!(updated_revision, initial_revision);

        let record = history
            .block_record_with_id(id)
            .expect("persisted tool record");
        assert_eq!(record.record.tool_render_revision, updated_revision);
        let loaded = TranscriptBlockRecordWithId::try_from(record.to_stored().unwrap()).unwrap();
        assert_eq!(loaded, record);

        let mut restored = BlockHistory::from_block_records_with_ids(vec![loaded]);
        assert_eq!(restored.sidecar_hash(id), updated_revision);
        assert!(restored.apply_tool_state_mutation(
            id,
            ToolStateMutation::SetUserMessage("still running".into()),
        ));
        assert!(restored.sidecar_hash(id) > updated_revision);
    }

    #[test]
    fn background_call_runs_until_a_note_reports_how_its_job_ended() {
        let mut history = BlockHistory::default();
        let id = history.push_with_state(
            Block::ToolCall {
                call_id: "call-1".into(),
                name: "bash".into(),
                summary: protocol::StyledLines::default(),
                args: HashMap::new().into(),
            },
            ToolState {
                called_at_ms: Some(1_000),
                ..ToolState::new(ToolStatus::Pending)
            },
        );
        assert!(history.apply_tool_state_mutation(
            id,
            ToolStateMutation::Finish {
                status: ToolStatus::Ok,
                output: Some(Box::new(ToolOutput::new(
                    "started proc_1",
                    false,
                    Some(serde_json::json!({"background": true, "background_id": "proc_1"})),
                ))),
                elapsed: Some(Duration::from_millis(40)),
            },
        ));
        let state = |history: &BlockHistory| history.tool_state(id).unwrap().background_state();
        assert_eq!(state(&history), Some(BackgroundState::Running));
        assert!(history.running_background.contains(&id));
        assert_eq!(
            history.running_background_jobs(),
            [RunningBackgroundJob {
                block_id: id,
                job_id: "proc_1".into(),
            }]
        );

        let note = |job: &str, exit_code| Block::Delivery {
            text: format!("background process {job} exited"),
            event: protocol::DeliveryEvent::process_ended(
                job,
                Some(exit_code),
                protocol::JobTermination::Exited,
            )
            .ended_at(4_000),
            body: None,
        };
        history.push(note("proc_2", 0));
        assert_eq!(state(&history), Some(BackgroundState::Running));

        let group_state =
            |history: &BlockHistory| history.group_child_metadata(id).unwrap().background_state;
        assert_eq!(group_state(&history), Some("running"));
        history.push(note("proc_1", 1));
        assert_eq!(group_state(&history), Some("failed"));
        assert_eq!(
            state(&history),
            Some(BackgroundState::Ended(protocol::BackgroundOutcome::Failed))
        );
        assert_eq!(
            history.tool_state(id).unwrap().elapsed,
            Some(Duration::from_secs(3))
        );
        assert!(!history.running_background.contains(&id));
        assert!(history.running_background_jobs().is_empty());
    }

    #[test]
    fn display_state_changes_during_and_after_a_call_whose_id_repeats() {
        let mut history = BlockHistory::default();
        let mut call = |invocation| {
            let block = Block::ToolCall {
                call_id: "call-1".into(),
                name: "deploy".into(),
                summary: protocol::StyledLines::default(),
                args: HashMap::new().into(),
            };
            let state = ToolState {
                invocation_id: Some(invocation),
                ..ToolState::new(ToolStatus::Pending)
            };
            history.push_with_state(block, state)
        };
        let [first, second, unknown] = [1, 2, 3].map(protocol::InvocationId::new);
        let (id, newer) = (call(first), call(second));
        let shown = |history: &BlockHistory, id| {
            let state = history.tool_state(id).unwrap().display_state.as_deref();
            state.cloned()
        };
        let running = Some(serde_json::json!({"done": 1}));
        assert!(history.set_display_state(first, running.clone()));
        assert!(history.apply_tool_state_mutation(
            id,
            ToolStateMutation::Finish {
                status: ToolStatus::Ok,
                output: None,
                elapsed: None,
            },
        ));
        assert_eq!(shown(&history, id), running);
        assert_eq!(shown(&history, newer), None);

        let revision = history.sidecar_hash(id);
        assert!(history.set_display_state(first, running));
        assert_eq!(history.sidecar_hash(id), revision);
        let ended = Some(serde_json::json!({"done": 2}));
        assert!(history.set_display_state(first, ended.clone()));
        assert!(history.sidecar_hash(id) > revision);
        let saved = serde_json::to_value(history.tool_state(id).unwrap()).unwrap();
        let loaded: ToolState = serde_json::from_value(saved).unwrap();
        assert_eq!(loaded.display_state.as_deref(), ended.as_ref());
        assert!(!history.set_display_state(unknown, None));
    }

    #[test]
    fn tool_presentation_revision_tracks_structural_state_not_payload_appends() {
        let mut history = BlockHistory::default();
        let id = history.push_with_state(
            Block::ToolCall {
                call_id: "call-1".into(),
                name: "bash".into(),
                summary: protocol::StyledLines::default(),
                args: HashMap::new().into(),
            },
            ToolState::new(ToolStatus::Pending),
        );

        let initial_revision = history.sidecar_hash(id);
        assert!(history.apply_tool_state_mutation(
            id,
            ToolStateMutation::SyncElapsed(std::time::Duration::from_secs(1)),
        ));
        assert_eq!(history.sidecar_hash(id), initial_revision);

        assert!(history
            .append_live_output_line(id, ContentChannel::ToolOutput, "first".into())
            .is_some());
        let attached_revision = history.sidecar_hash(id);
        assert!(attached_revision > initial_revision);
        assert!(history
            .append_live_output_line(id, ContentChannel::ToolOutput, "second".into())
            .is_some());
        assert_eq!(history.sidecar_hash(id), attached_revision);

        assert!(history
            .apply_tool_state_mutation(id, ToolStateMutation::SetUserMessage("working".into()),));
        let message_revision = history.sidecar_hash(id);
        assert!(message_revision > attached_revision);

        assert!(history.apply_tool_state_mutation(
            id,
            ToolStateMutation::SetStatus {
                status: ToolStatus::Confirm,
                elapsed: Some(std::time::Duration::from_secs(2)),
            },
        ));
        let status_revision = history.sidecar_hash(id);
        assert!(status_revision > message_revision);

        assert!(history.apply_tool_state_mutation(
            id,
            ToolStateMutation::Finish {
                status: ToolStatus::Err,
                output: Some(Box::new(ToolOutput {
                    content: "replacement".into(),
                    is_error: true,
                    metadata: Some(serde_json::json!({ "result": "changed" })),
                    content_fields: Vec::new(),
                })),
                elapsed: Some(std::time::Duration::from_secs(3)),
            },
        ));
        assert!(history.sidecar_hash(id) > status_revision);
    }

    #[test]
    fn raw_text_returns_block_source_for_simple_blocks() {
        let thinking = Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            kind: protocol::ReasoningKind::Raw,
            content: "ponder".into(),
        };
        let compacted = Block::Compacted {
            summary: "earlier session compacted".into(),
            kept: Vec::new(),
        };
        let code_line = Block::CodeLine {
            content: "let x = 1;".into(),
            lang: "rust".into(),
        };
        let exec = Block::Exec {
            command: "ls".into(),
            output: "foo\nbar".into(),
        };
        assert_eq!(thinking.raw_text().as_deref(), Some("ponder"));
        assert_eq!(
            compacted.raw_text().as_deref(),
            Some("earlier session compacted")
        );
        assert_eq!(code_line.raw_text().as_deref(), Some("let x = 1;"));
        assert_eq!(exec.raw_text().as_deref(), Some("$ ls\nfoo\nbar"));
    }

    #[test]
    fn reasoning_summary_raw_text_includes_title_history_and_real_body() {
        let block = Block::Thinking {
            title: Some("Latest title".into()),
            summary_titles: vec!["First title".into(), "Latest title".into()],
            content: "real body".into(),
            kind: protocol::ReasoningKind::Summary,
        };

        assert_eq!(
            block.raw_text().as_deref(),
            Some("**First title**\n**Latest title**\nreal body")
        );
    }

    #[test]
    fn block_history_normalizes_thinking_title_spacing() {
        let mut history = BlockHistory::default();
        let id = history.push(Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            kind: protocol::ReasoningKind::Raw,
            content: "**Plan**\n\nbody".into(),
        });

        assert_eq!(
            history.block(id),
            Some(&Block::Thinking {
                title: None,
                summary_titles: Vec::new(),
                kind: protocol::ReasoningKind::Raw,
                content: "**Plan**\nbody".into(),
            })
        );
    }

    #[test]
    fn content_hash_returns_zero_for_unknown_id() {
        let history = BlockHistory::default();
        assert_eq!(history.content_hash(BlockId(9999)), 0);
        assert_eq!(history.status(BlockId(9999)), None);
    }

    #[test]
    #[should_panic(expected = "status can only change on a resident transcript block")]
    fn set_status_rejects_missing_blocks() {
        let mut history = BlockHistory::default();
        history.set_status(BlockId(9999), Status::Streaming);
    }

    #[test]
    fn a_block_that_stops_streaming_counts_as_finished() {
        let mut history = BlockHistory::default();
        let id = history.push(Block::Text {
            content: "x".into(),
        });
        history.set_status(id, Status::Streaming);
        assert_eq!(history.status(id), Some(Status::Streaming));
        history.set_status(id, Status::Done);
        assert_eq!(history.status(id), Some(Status::Done));
        assert_eq!(history.take_finished_blocks(), 1);
    }

    #[test]
    fn a_block_that_never_streamed_does_not_count_as_finished() {
        let mut history = BlockHistory::default();
        let id = history.push(Block::Text {
            content: "x".into(),
        });
        history.set_status(id, Status::Done);
        assert_eq!(history.take_finished_blocks(), 0);
    }

    #[test]
    fn metadata_updates_preserve_other_block_metadata() {
        let mut history = BlockHistory::default();
        let id = history.push_with_origin(
            Block::Text {
                content: "before".into(),
            },
            BlockOrigin::History(7),
        );
        let original_hash = history.content_hash(id);

        history.set_status(id, Status::Streaming);

        assert_eq!(history.content_hash(id), original_hash);
        assert_eq!(history.block_origin(id), Some(BlockOrigin::History(7)));

        history.rewrite(
            id,
            Block::Text {
                content: "after".into(),
            },
        );

        assert_ne!(history.content_hash(id), original_hash);
        assert_eq!(history.status(id), Some(Status::Streaming));
        assert_eq!(history.block_origin(id), Some(BlockOrigin::History(7)));
    }

    #[test]
    fn rewrite_with_same_hash_skips_generation_bump() {
        let mut history = BlockHistory::default();
        let id = history.push(Block::Text {
            content: "same".into(),
        });
        let g = history.generation();
        history.rewrite(
            id,
            Block::Text {
                content: "same".into(),
            },
        );
        assert_eq!(history.generation(), g);
    }

    #[test]
    fn rewrite_unknown_id_is_noop() {
        let mut history = BlockHistory::default();
        let g = history.generation();
        history.rewrite(
            BlockId(9999),
            Block::Text {
                content: "x".into(),
            },
        );
        assert_eq!(history.generation(), g);
    }

    #[test]
    fn clear_resets_everything() {
        let mut history = BlockHistory::default();
        let id = history.push(Block::Text {
            content: "a".into(),
        });
        history.push(Block::Text {
            content: "b".into(),
        });
        history.set_status(id, Status::Streaming);
        let g = history.generation();
        history.clear();
        assert!(history.blocks().is_empty());
        assert_eq!(history.next_id, 0);
        assert!(history.entries.is_empty());
        assert!(history.tool_states.is_empty());
        assert_ne!(history.generation(), g);
    }

    #[test]
    fn truncating_drops_the_tail_with_its_tool_states() {
        let mut history = BlockHistory::default();
        history.push(Block::Text {
            content: "a".into(),
        });
        let tool_id = history.push_with_state(
            Block::ToolCall {
                call_id: "tc1".into(),
                name: "x".into(),
                summary: "s".into(),
                args: HashMap::new().into(),
            },
            ToolState::new(ToolStatus::Pending),
        );
        history.push(Block::Text {
            content: "c".into(),
        });
        assert_eq!(history.blocks().len(), 3);
        assert!(history.tool_states.contains_key(&tool_id));
        // Truncate to before the ToolCall - the tool_state entry should be GC'd.
        history.truncate_records(1);
        assert_eq!(history.blocks().len(), 1);
        assert!(!history.tool_states.contains_key(&tool_id));
    }

    #[test]
    fn truncate_user_tail_invalidates_navigation() {
        let mut history = BlockHistory::default();
        history.push(Block::Text {
            content: "assistant".into(),
        });
        history.push(Block::User {
            text: "user".into(),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        });
        let navigation_generation = history.navigation_generation();

        history.truncate_records(1);

        assert_ne!(history.navigation_generation(), navigation_generation);
    }

    #[test]
    fn non_user_navigation_changes_invalidate_snapshots() {
        let mut history = BlockHistory::default();
        let first = history.push(Block::Text {
            content: "first assistant".into(),
        });
        let navigation_generation = history.navigation_generation();

        history.push(Block::Text {
            content: "second assistant".into(),
        });
        assert_ne!(history.navigation_generation(), navigation_generation);

        let navigation_generation = history.navigation_generation();
        history.rewrite(
            first,
            Block::Text {
                content: "rewritten assistant".into(),
            },
        );
        assert_ne!(history.navigation_generation(), navigation_generation);

        let navigation_generation = history.navigation_generation();
        history.rewrite(
            first,
            Block::Text {
                content: "rewritten assistant\ncontinued output".into(),
            },
        );
        assert_eq!(history.navigation_generation(), navigation_generation);

        let navigation_generation = history.navigation_generation();
        history.truncate_records(1);
        assert_ne!(history.navigation_generation(), navigation_generation);
    }

    #[test]
    fn accepted_display_promotion_and_removal_preserve_persistence_bookkeeping() {
        let mut history = BlockHistory::default();
        let accepted = history.push_with_origin(
            Block::User {
                text: "accepted input".into(),
                image_labels: Vec::new(),
                command: false,
                sent_at_ms: Some(7),
            },
            BlockOrigin::Accepted,
        );
        let callback = history.push(Block::Text {
            content: "callback display".into(),
        });
        assert_eq!(history.record_count(), 1);
        assert!(!history.is_persisted(accepted));
        assert_eq!(history.block_records().len(), 1);
        let generation = history.generation();
        let navigation = history.navigation_generation();
        assert!(history.promote_accepted(accepted, 3));
        assert_ne!(history.generation(), generation);
        assert_ne!(history.navigation_generation(), navigation);
        assert_eq!(history.blocks(), vec![accepted, callback]);
        assert_eq!(history.record_count(), 2);
        assert!(history.is_persisted(accepted));
        assert_eq!(history.block_records().len(), 2);
        assert!(!history.promote_accepted(accepted, 4));
        assert!(!history.remove_accepted(accepted));
        assert!(!history.remove_submitted_user(accepted, 4));
        assert!(!history.remove_submitted_user(callback, 3));
        assert!(history.remove_submitted_user(accepted, 3));
        assert_eq!(history.blocks(), vec![callback]);
        assert_eq!(history.record_count(), 1);
        assert_eq!(history.block_records().len(), 1);
    }

    #[test]
    fn following_blocks_reuse_no_stored_id() {
        let text = |text: &str| Block::Text {
            content: text.into(),
        };
        let mut history = BlockHistory::default();
        let dropped = history.push(text("dropped"));
        history.push(text("kept"));
        history.remove_block(dropped);
        let mut next = history.following();
        next.push(text("next"));

        let mut rows = history.stored_rows().unwrap();
        rows.extend(next.stored_rows().unwrap());
        let ids: Vec<_> = rows.iter().map(|row| row.block_idx).collect();
        assert_eq!(ids, [1, 2]);
    }

    #[test]
    fn removing_a_block_drops_its_tool_state() {
        let mut history = BlockHistory::default();
        let tool_id = history.push_with_state(
            Block::ToolCall {
                call_id: "tc1".into(),
                name: "x".into(),
                summary: "s".into(),
                args: HashMap::new().into(),
            },
            ToolState::new(ToolStatus::Pending),
        );
        assert!(history.tool_states.contains_key(&tool_id));

        history.remove_block(tool_id);
        assert!(history.blocks().is_empty());
        assert!(!history.tool_states.contains_key(&tool_id));
    }

    #[test]
    fn truncate_past_end_is_noop() {
        let mut history = BlockHistory::default();
        history.push(Block::Text {
            content: "a".into(),
        });
        let g = history.generation();
        history.truncate_records(99);
        assert_eq!(history.blocks().len(), 1);
        assert_eq!(history.generation(), g);
    }

    #[test]
    fn block_gap_is_zero_for_first_block() {
        let mut history = BlockHistory::default();
        history.push(Block::Text {
            content: "a".into(),
        });
        assert_eq!(history.block_gap(0), 0);
    }

    #[test]
    fn block_gap_consults_gap_between_for_subsequent_blocks() {
        let mut history = BlockHistory::default();
        history.push(Block::Text {
            content: "a".into(),
        });
        history.push(Block::User {
            text: "q".into(),
            image_labels: vec![],
            command: false,
            sent_at_ms: None,
        });
        // Text -> User: 1
        assert_eq!(history.block_gap(1), 1);
    }

    #[test]
    fn resolve_key_substitutes_content_and_sidecar_hashes() {
        let mut history = BlockHistory::default();
        let id = history.push(Block::Text {
            content: "x".into(),
        });
        let base = LayoutKey {
            width: 80,
            view_state: ViewState::Collapsed,
            content_hash: 0,
            sidecar_hash: 0,
        };
        let resolved = history.resolve_key(id, base);
        assert_eq!(resolved.view_state, ViewState::Collapsed);
        assert_eq!(resolved.content_hash, history.content_hash(id));
        assert_eq!(resolved.sidecar_hash, 0);
        assert_eq!(resolved.width, 80);
    }

    // ── gap_between coverage ──────────────────────────────────────────

    fn text(s: &str) -> Block {
        Block::Text { content: s.into() }
    }
    fn code(s: &str) -> Block {
        Block::CodeLine {
            content: s.into(),
            lang: "rust".into(),
        }
    }
    fn user(s: &str) -> Block {
        Block::User {
            text: s.into(),
            image_labels: vec![],
            command: false,
            sent_at_ms: None,
        }
    }
    fn thinking(s: &str) -> Block {
        Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            content: s.into(),
            kind: protocol::ReasoningKind::Raw,
        }
    }
    fn reasoning_summary(title: &str, content: &str) -> Block {
        Block::Thinking {
            title: Some(title.into()),
            summary_titles: vec![title.into()],
            content: content.into(),
            kind: protocol::ReasoningKind::Summary,
        }
    }
    fn tool(call_id: &str) -> Block {
        Block::ToolCall {
            call_id: call_id.into(),
            name: "x".into(),
            summary: "s".into(),
            args: HashMap::new().into(),
        }
    }
    fn exec() -> Block {
        Block::Exec {
            command: "ls".into(),
            output: "out".into(),
        }
    }
    fn compacted() -> Block {
        Block::Compacted {
            summary: "sum".into(),
            kept: Vec::new(),
        }
    }
    fn mode() -> Block {
        Block::Mode {
            text: "now in write mode".into(),
            icon: "● ".into(),
            hl_group: "SmeltModeWrite".into(),
        }
    }

    #[test]
    fn gap_between_separates_blocks_except_code_runs_and_heading_bodies() {
        let thinking_titled = reasoning_summary("Assessing directory exclusions", "body");
        let cases = [
            (code("a"), code("b"), 0),
            (code("a"), text("b"), 1),
            (text("# heading"), code("a"), 0),
            (text("   ## sub"), code("a"), 0),
            (text("plain"), code("a"), 1),
            (user("q"), code("a"), 1),
            (text("# heading"), text("body"), 0),
            (user("a"), text("b"), 1),
            (text("a"), user("b"), 1),
            (exec(), text("a"), 1),
            (text("a"), exec(), 1),
            (thinking("a"), thinking("b"), 0),
            (thinking("a"), thinking_titled, 1),
            (
                reasoning_summary("First title", "body"),
                thinking("body"),
                0,
            ),
            (thinking("a"), text("b"), 1),
            (text("a"), thinking("b"), 1),
            (tool("a"), tool("b"), 1),
            (text("a"), tool("b"), 1),
            (tool("a"), text("b"), 1),
            (text("a"), compacted(), 1),
            (compacted(), text("a"), 1),
            (text("a"), mode(), 1),
            (mode(), text("b"), 1),
            (mode(), tool("b"), 1),
        ];
        for (prev, next, gap) in cases {
            assert_eq!(gap_between(&prev, &next), gap, "{prev:?} -> {next:?}");
        }
    }
}
