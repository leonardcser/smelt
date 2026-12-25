//! Transcript domain model: content-addressed block store, layout cache,
//! and mutable sidecar state (tool output, exec output). Held inside
//! `app::transcript::Transcript`, which adds streaming and paint orchestration.

use crate::content::tool_draft::{ToolArguments, ToolDraft, ToolDraftAppend};
use crate::image_label::ImageLabel;
use crate::paused_timer::PausedTimer;
use crate::transcript_content::{ContentId, ContentStore, SharedContentSlice, TranscriptContent};
use std::collections::{HashMap, HashSet, VecDeque};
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
        }
    }
}

/// Mutable side state for a committed `Block::ToolCall`, keyed by its `BlockId`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ToolState {
    pub status: ToolStatus,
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

    pub fn raw_text_len(&self) -> Option<usize> {
        match self {
            Block::User { text, .. }
            | Block::Compacted { summary: text, .. }
            | Block::CompactionPreview { summary: text }
            | Block::CodeLine { content: text, .. } => Some(text.len()),
            Block::Delivery {
                text, body: output, ..
            } => Some(
                text.len()
                    .saturating_add(output.as_ref().map_or(0, |output| 1 + output.len())),
            ),
            Block::Mode { text, icon, .. } => Some(icon.len().saturating_add(text.len())),
            Block::Text { content } => Some(content.len()),
            Block::Thinking {
                title,
                summary_titles,
                content,
                ..
            } => Some(thinking_markdown_source_len(
                title.as_deref(),
                summary_titles,
                content.len(),
            )),
            Block::Exec { command, output } => Some(
                2usize
                    .saturating_add(command.len())
                    .saturating_add(1)
                    .saturating_add(output.len()),
            ),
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

fn thinking_markdown_source_len(
    title: Option<&str>,
    summary_titles: &[String],
    content_len: usize,
) -> usize {
    let (title_bytes, title_count) = if summary_titles.is_empty() {
        title.map_or((0, 0), |title| (title.len().saturating_add(4), 1))
    } else {
        (
            summary_titles.iter().fold(0usize, |total, title| {
                total.saturating_add(title.len().saturating_add(4))
            }),
            summary_titles.len(),
        )
    };
    let section_count = title_count.saturating_add(usize::from(content_len > 0));
    title_bytes
        .saturating_add(content_len)
        .saturating_add(section_count.saturating_sub(1))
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

const TRANSCRIPT_INDEXED_TEXT_MAX_BYTES: usize = 128 * 1024;
const TOOL_ARG_INDEXED_TEXT_MAX_BYTES: usize = 4 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TranscriptIndexedText {
    pub indexed_text: String,
    pub estimated_text_bytes: u64,
}

struct BoundedIndexedText {
    max_bytes: usize,
    total_bytes: usize,
    head: String,
    tail: String,
    tail_offset: usize,
    last_byte: Option<u8>,
}

impl BoundedIndexedText {
    fn new(max_bytes: usize) -> Self {
        // A zero budget counts bytes and separators without building search text.
        Self {
            max_bytes,
            total_bytes: 0,
            head: String::new(),
            tail: String::new(),
            tail_offset: 0,
            last_byte: None,
        }
    }

    fn append_line(&mut self, text: Option<&str>) {
        let Some(text) = text.filter(|text| !text.is_empty()) else {
            return;
        };
        self.ensure_line_separator();
        self.append(text);
    }

    fn ensure_line_separator(&mut self) {
        if self.total_bytes != 0 && self.last_byte != Some(b'\n') {
            self.append("\n");
        }
    }

    fn append(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }

        let previous_total = self.total_bytes;
        self.total_bytes = previous_total.saturating_add(text.len());
        self.last_byte = text.as_bytes().last().copied();
        if self.max_bytes == 0 {
            return;
        }
        if previous_total < self.max_bytes {
            let remaining = self.max_bytes - previous_total;
            let end = if text.len() <= remaining {
                text.len()
            } else {
                smelt_buffer::text::snap(text, remaining)
            };
            self.head.push_str(smelt_buffer::text::slice(text, 0..end));
        }

        if text.len() >= self.max_bytes {
            let minimum = text.len() - self.max_bytes;
            let start = next_char_boundary_at_or_after(text, minimum);
            self.tail.clear();
            self.tail
                .push_str(smelt_buffer::text::slice(text, start..text.len()));
            self.tail_offset = previous_total.saturating_add(start);
        } else {
            self.tail.push_str(text);
            if self.tail.len() > self.max_bytes {
                let minimum = self.tail.len() - self.max_bytes;
                let start = next_char_boundary_at_or_after(&self.tail, minimum);
                smelt_buffer::text::replace_range(&mut self.tail, 0..start, "");
                self.tail_offset = self.tail_offset.saturating_add(start);
            }
        }
    }

    fn finish(self) -> TranscriptIndexedText {
        let estimated_text_bytes = self.total_bytes as u64;
        if self.total_bytes <= self.max_bytes {
            return TranscriptIndexedText {
                indexed_text: self.head,
                estimated_text_bytes,
            };
        }

        let head_end = smelt_buffer::text::snap(&self.head, self.max_bytes / 2);
        let tail_minimum = self
            .total_bytes
            .saturating_sub(self.max_bytes.saturating_sub(head_end));
        let local_minimum = tail_minimum.saturating_sub(self.tail_offset);
        let local_start = next_char_boundary_at_or_after(&self.tail, local_minimum);
        let tail_start = self.tail_offset.saturating_add(local_start);
        let omitted_bytes = tail_start.saturating_sub(head_end);
        let marker = format!("\n… {omitted_bytes} bytes omitted from persistent search index …\n");
        let mut indexed_text = String::with_capacity(
            head_end
                .saturating_add(marker.len())
                .saturating_add(self.tail.len().saturating_sub(local_start)),
        );
        indexed_text.push_str(smelt_buffer::text::slice(&self.head, 0..head_end));
        indexed_text.push_str(&marker);
        indexed_text.push_str(smelt_buffer::text::slice(
            &self.tail,
            local_start..self.tail.len(),
        ));
        TranscriptIndexedText {
            indexed_text,
            estimated_text_bytes,
        }
    }
}

fn next_char_boundary_at_or_after(text: &str, minimum: usize) -> usize {
    let snapped = smelt_buffer::text::snap(text, minimum);
    if snapped == minimum {
        snapped
    } else {
        smelt_buffer::text::next_char_boundary(text, minimum)
    }
}

pub fn transcript_indexed_text(
    block: &Block,
    tool_state: Option<&ToolState>,
) -> TranscriptIndexedText {
    index_block(block, tool_state, TRANSCRIPT_INDEXED_TEXT_MAX_BYTES).finish()
}

fn index_block(block: &Block, tool_state: Option<&ToolState>, budget: usize) -> BoundedIndexedText {
    let mut text = BoundedIndexedText::new(budget);
    if block.tool_name().is_some() {
        append_tool_indexed_text(&mut text, block, tool_state);
    } else {
        append_block_raw_indexed_text(&mut text, block);
        text.append_line(thinking_summary(block).as_deref());
        text.append_line(compacted_label(block));
        text.append_line(compacted_separator(block));
    }
    text
}

fn append_block_raw_indexed_text(text: &mut BoundedIndexedText, block: &Block) {
    match block {
        Block::User { text: source, .. }
        | Block::Compacted {
            summary: source, ..
        }
        | Block::CompactionPreview { summary: source }
        | Block::CodeLine {
            content: source, ..
        } => text.append(source),
        Block::Mode {
            text: source, icon, ..
        } => {
            text.append(icon);
            text.append(source);
        }
        Block::Delivery {
            text: source,
            body: output,
            ..
        } => {
            text.append(source);
            if let Some(output) = output {
                text.append("\n");
                append_raw_indexed_content(text, output);
            }
        }
        Block::Text { content } => append_raw_indexed_content(text, content),
        Block::Thinking {
            title,
            summary_titles,
            content,
            ..
        } => append_thinking_indexed_text(text, title.as_deref(), summary_titles, content),
        Block::Exec { command, output } => {
            text.append("$ ");
            text.append(command);
            text.append("\n");
            append_raw_indexed_content(text, output);
        }
        Block::ToolDraft(_) | Block::ToolCall { .. } => {}
    }
}

fn append_thinking_indexed_text(
    text: &mut BoundedIndexedText,
    title: Option<&str>,
    summary_titles: &[String],
    content: &TranscriptContent,
) {
    let mut has_section = false;
    if summary_titles.is_empty() {
        if let Some(title) = title {
            append_thinking_title(text, title, has_section);
            has_section = true;
        }
    } else {
        for title in summary_titles {
            append_thinking_title(text, title, has_section);
            has_section = true;
        }
    }
    if !content.is_empty() {
        if has_section {
            text.append("\n");
        }
        append_raw_indexed_content(text, content);
    }
}

fn append_thinking_title(text: &mut BoundedIndexedText, title: &str, separate: bool) {
    if separate {
        text.append("\n");
    }
    text.append("**");
    text.append(title);
    text.append("**");
}

fn append_tool_indexed_text(
    text: &mut BoundedIndexedText,
    block: &Block,
    tool_state: Option<&ToolState>,
) {
    text.append_line(block.tool_name());
    text.append_line(tool_state.map(|state| state.status.label()));
    text.append_line(tool_summary_text(block).as_deref());
    text.append_line(tool_arg_indexed_text(block).as_deref());
    text.append_line(tool_state.and_then(|state| state.user_message.as_deref()));
    if let Some(output) = tool_state.and_then(|state| state.preview_output.as_ref()) {
        append_indexed_content(text, Some(&output.content));
    }
    if let Some(output) = tool_state.and_then(|state| state.output.as_ref()) {
        append_indexed_content(text, Some(&output.content));
    }
    append_edit_file_indexed_text(text, block, tool_state);
    if let Some(display_count) = tool_state.and_then(display_count_indexed_text) {
        text.append_line(Some(&display_count));
    }
}

pub(crate) fn tool_summary_text(block: &Block) -> Option<String> {
    match block {
        Block::ToolDraft(draft) => Some(draft.summary.as_plain_text()),
        Block::ToolCall { summary, .. } => Some(summary.as_plain_text()),
        _ => None,
    }
    .filter(|summary| !summary.is_empty())
}

fn tool_arg_indexed_text(block: &Block) -> Option<String> {
    let (tool_name, args) = match block {
        Block::ToolDraft(draft) => (draft.name.as_str(), draft.arguments.preview()),
        Block::ToolCall { name, args, .. } => (name.as_str(), args.preview()),
        _ => return None,
    };
    if tool_name == "edit_file" {
        return None;
    }

    let mut fields = args.iter().collect::<Vec<_>>();
    fields.sort_by_key(|(key, _)| *key);
    let mut text = String::new();
    for (key, value) in fields {
        if !searchable_tool_arg_key(key) || bulky_tool_arg_key(key) {
            continue;
        }
        let Some(value) = tool_arg_value_text(value) else {
            continue;
        };
        if value.len() > TOOL_ARG_INDEXED_TEXT_MAX_BYTES {
            continue;
        }
        append_indexed_line(&mut text, Some(&format!("{key}: {value}")));
    }
    (!text.is_empty()).then_some(text)
}

pub(crate) const REFERENCE_ARGUMENTS: &[&str] = &["file_path", "path", "notebook_path", "url"];

fn searchable_tool_arg_key(key: &str) -> bool {
    REFERENCE_ARGUMENTS.contains(&key)
        || matches!(
            key,
            "base"
                | "cell_number"
                | "cell_type"
                | "command"
                | "description"
                | "edit_mode"
                | "format"
                | "glob"
                | "name"
                | "output_mode"
                | "pattern"
                | "prompt"
                | "query"
                | "type"
        )
}

fn bulky_tool_arg_key(key: &str) -> bool {
    matches!(
        key,
        "content"
            | "new_content"
            | "new_source"
            | "new_string"
            | "old_content"
            | "old_string"
            | "source"
    )
}

fn tool_arg_value_text(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        serde_json::Value::Bool(value) => Some(value.to_string()),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            serde_json::to_string(value).ok()
        }
        serde_json::Value::Null => None,
    }
}

fn append_indexed_line(out: &mut String, text: Option<&str>) {
    let Some(text) = text.filter(|text| !text.is_empty()) else {
        return;
    };
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(text);
}

fn append_indexed_content(out: &mut BoundedIndexedText, content: Option<&TranscriptContent>) {
    let Some(content) = content else {
        return;
    };
    let read = content.read();
    if read.is_empty() {
        return;
    }
    out.ensure_line_separator();
    for chunk in read.chunks() {
        out.append(chunk);
    }
}

fn append_raw_indexed_content(out: &mut BoundedIndexedText, content: &TranscriptContent) {
    let read = content.read();
    for chunk in read.chunks() {
        out.append(chunk);
    }
}

fn thinking_summary(block: &Block) -> Option<String> {
    let Block::Thinking { title, content, .. } = block else {
        return None;
    };
    let (inferred_label, line_count) = thinking_summary_label(content);
    let label = title.as_deref().unwrap_or(&inferred_label);
    let collapsed_lines = if title.is_some() || inferred_label == "thinking" {
        line_count
    } else {
        line_count.saturating_sub(1)
    };
    Some(format!(
        "{label}\n… {} …",
        pluralize(collapsed_lines, "line collapsed", "lines collapsed")
    ))
}

fn thinking_summary_label(content: &TranscriptContent) -> (String, usize) {
    let read = content.read();
    let mut label = None;
    let mut lines = 0usize;
    for line_index in 0..read.logical_line_count() {
        let Some(line) = read.line(line_index) else {
            continue;
        };
        let trimmed = smelt_buffer::text::trim_whitespace(&line);
        if trimmed.is_empty() {
            continue;
        }
        lines += 1;
        if label.is_none()
            && trimmed.starts_with("**")
            && trimmed.ends_with("**")
            && trimmed.len() > 4
        {
            label = trimmed
                .strip_prefix("**")
                .and_then(|inner| inner.strip_suffix("**"))
                .map(smelt_buffer::text::trim_whitespace)
                .filter(|inner| !inner.is_empty())
                .map(str::to_string);
        }
    }
    (label.unwrap_or_else(|| "thinking".to_string()), lines)
}

fn pluralize(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {plural}")
    }
}

fn compacted_label(block: &Block) -> Option<&'static str> {
    matches!(block, Block::Compacted { .. }).then_some("compacted")
}

fn compacted_separator(block: &Block) -> Option<&'static str> {
    matches!(block, Block::Compacted { .. }).then_some("─")
}

fn append_edit_file_indexed_text(
    text: &mut BoundedIndexedText,
    block: &Block,
    tool_state: Option<&ToolState>,
) {
    let Some(args) = edit_file_args(block) else {
        return;
    };
    let old_string = string_field(args, "old_string").unwrap_or_default();
    let new_string = string_field(args, "new_string").unwrap_or_default();
    text.append_line(Some(&replacement_line_detail(old_string, new_string)));
    text.append_line(string_field(args, "file_path"));

    let output = tool_state.and_then(|state| state.output.as_deref());
    let old_content = output.and_then(|output| output.content_field("old_content"));
    let new_content = output.and_then(|output| output.content_field("new_content"));
    append_indexed_content(text, old_content);
    append_indexed_content(text, new_content);
    if old_content.is_none() && new_content.is_none() {
        text.append_line(Some(old_string));
        text.append_line(Some(new_string));
    }
}

fn edit_file_args(block: &Block) -> Option<&std::collections::HashMap<String, serde_json::Value>> {
    match block {
        Block::ToolDraft(draft) if draft.name == "edit_file" => Some(draft.arguments.preview()),
        Block::ToolCall { name, args, .. } if name == "edit_file" => Some(args.preview()),
        _ => None,
    }
}

fn string_field<'a>(
    fields: &'a std::collections::HashMap<String, serde_json::Value>,
    key: &str,
) -> Option<&'a str> {
    fields.get(key).and_then(serde_json::Value::as_str)
}

fn replacement_line_detail(old_text: &str, new_text: &str) -> String {
    format!(
        "{}, {}",
        line_label(line_count(old_text), "old line"),
        line_label(line_count(new_text), "new line")
    )
}

fn line_count(text: &str) -> usize {
    text.lines().count()
}

fn line_label(count: usize, label: &str) -> String {
    format!("{} {}{}", count, label, if count == 1 { "" } else { "s" })
}

fn display_count_indexed_text(state: &ToolState) -> Option<String> {
    let metadata = state.output.as_ref()?.metadata.as_ref()?;
    let display_count = metadata.get("display_count")?.as_object()?;
    let (count, count_text) = display_count_count_text(display_count.get("value"));
    let unit = display_count
        .get("unit")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("item");
    let plural = display_count
        .get("plural")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            if unit == "match" {
                "matches".to_string()
            } else {
                format!("{unit}s")
            }
        });
    let label = if count == 1.0 { unit } else { &plural };
    Some(format!("{count_text} {label}"))
}

fn display_count_count_text(value: Option<&serde_json::Value>) -> (f64, String) {
    let count = value.and_then(display_count_count).unwrap_or(0.0);
    (count, format_lua_number(count))
}

fn display_count_count(value: &serde_json::Value) -> Option<f64> {
    match value {
        serde_json::Value::Number(number) => number.as_f64(),
        serde_json::Value::String(text) => text.parse::<f64>().ok(),
        _ => None,
    }
    .filter(|value| value.is_finite())
}

fn format_lua_number(value: f64) -> String {
    if value.fract() == 0.0 {
        (value as i64).to_string()
    } else {
        value.to_string()
    }
}

pub fn transcript_block_row(
    record_idx: usize,
    record: &TranscriptBlockRecord,
) -> Result<smelt_store::StoredTranscriptBlock, smelt_store::StoreError> {
    transcript_block_row_with_block_idx(record_idx, record_idx as u64, record)
}

pub fn transcript_block_row_with_block_idx(
    _record_idx: usize,
    block_idx: u64,
    record: &TranscriptBlockRecord,
) -> Result<smelt_store::StoredTranscriptBlock, smelt_store::StoreError> {
    let indexed_text = transcript_indexed_text(&record.block, record.tool_state.as_ref());
    let block_json = serde_json::to_string(&record.block)?;
    let origin_json = record
        .origin
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let tool_state_json = record
        .tool_state
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let history_idx = match record.origin {
        Some(BlockOrigin::History(idx)) => Some(idx as u64),
        _ => None,
    };
    Ok(smelt_store::StoredTranscriptBlock {
        block_idx,
        history_idx,
        kind: record.block.kind().to_string(),
        tool_call_id: record.block.tool_call_id().map(str::to_string),
        tool_name: record.block.tool_name().map(str::to_string),
        content_hash: record.content_hash.to_string(),
        estimated_text_bytes: indexed_text.estimated_text_bytes,
        indexed_text: indexed_text.indexed_text,
        block_json,
        origin_json,
        tool_state_json,
        tool_render_revision: record.tool_render_revision,
    })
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

/// The first nonblank line of `block`, as navigation lists show it.
pub fn block_first_line(block: &Block, tool_state: Option<&ToolState>) -> String {
    // Tool calls have no raw text; their indexed text leads with the call.
    let text = block
        .raw_text()
        .unwrap_or_else(|| transcript_indexed_text(block, tool_state).indexed_text);
    text.lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .to_string()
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
        (
            self.block.kind(),
            self.block
                .row_estimate_text()
                .map(BlockText::first_source_line)
                .unwrap_or_default(),
        )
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

pub(crate) use change_log::Change;
use change_log::ChangeLog;
use record_journal::RecordJournal;
pub use record_journal::{CapturedRecordChanges, RecordShift};
use residence::{BlockRun, PinnedBlocks};

/// Where a resident block sits among the transcript records.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Residence {
    /// In the window at this order index.
    Window(usize),
    /// In the tail at this index.
    Tail(usize),
    /// Pinned at this record index.
    Pinned(usize),
}

const TRANSCRIPT_PATCH_LOG_BUDGET_BYTES: usize = 64 * 1024;

/// `a` and `b`, each sorted by `key` ascending, or descending when not
/// `ascending`, as one run sorted the same way. On equal keys `a` goes first.
fn merge_by<T, K: Ord>(
    a: impl Iterator<Item = T>,
    b: impl Iterator<Item = T>,
    key: impl Fn(&T) -> K,
    ascending: bool,
) -> impl Iterator<Item = T> {
    let (mut a, mut b) = (a.peekable(), b.peekable());
    std::iter::from_fn(move || match (a.peek(), b.peek()) {
        (Some(x), Some(y)) => {
            let (x, y) = (key(x), key(y));
            let a_first = if ascending { x <= y } else { x >= y };
            if a_first {
                a.next()
            } else {
                b.next()
            }
        }
        (Some(_), None) => a.next(),
        (None, _) => b.next(),
    })
}

/// Whether the block of `id` in `entries` is a record.
fn persisted_in(entries: &HashMap<BlockId, BlockEntry>) -> impl Fn(BlockId) -> bool + Copy + '_ {
    move |id| entries.get(&id).is_some_and(BlockEntry::is_persisted_block)
}

/// The resident blocks of a transcript.
///
/// A record is a persisted block, stored or not saved yet. The window
/// (`window`) is one contiguous run of records, plus the blocks that are never
/// saved (drafts, previews, accepted input) where they sit; only it displays.
/// The tail holds resident blocks after the window up to the end, and pinned
/// blocks are other resident ones outside it that may still change. Every
/// resident block is complete. Records outside are read from the store.
pub struct BlockHistory {
    window: BlockRun,
    entries: HashMap<BlockId, BlockEntry>,
    content_store: ContentStore,
    pub(crate) next_id: u64,
    tool_states: HashMap<BlockId, ToolStateEntry>,
    /// Blocks that transitioned `Streaming` → `Done` since last drain;
    /// drained by the app loop to emit `block_done` autocmds.
    pub finished_blocks: Vec<BlockId>,
    /// Bumped on every mutation; used by `TranscriptSnapshot` to detect staleness.
    generation: u64,
    /// High-water mark for payload-independent tool presentation revisions.
    tool_render_revision_clock: u64,
    /// Bumped only when transcript order changes, so projections can reuse
    /// block-to-node structure across content and sidecar updates.
    order_generation: u64,
    /// Bumped when semantic navigation coordinates, roles, or labels may change.
    navigation_generation: u64,
    /// Record index of the first persisted block in `window`.
    window_start: usize,
    /// Resident blocks after the window. They run to the end of the transcript.
    tail: BlockRun,
    /// Other resident blocks outside the window, by record index.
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
    pub(crate) fn new() -> Self {
        Self {
            window: BlockRun::default(),
            entries: HashMap::new(),
            content_store: ContentStore::default(),
            next_id: 0,
            tool_states: HashMap::new(),
            finished_blocks: Vec::new(),
            generation: 0,
            tool_render_revision_clock: 0,
            order_generation: 0,
            navigation_generation: 0,
            window_start: 0,
            tail: BlockRun::default(),
            pinned: PinnedBlocks::default(),
            record_count: 0,
            journal: RecordJournal::default(),
            changes: ChangeLog::default(),
            patch_floor_revision: 0,
            patch_revision: 0,
            patch_retained_bytes: 0,
            patches: VecDeque::new(),
            running_background: HashSet::new(),
        }
    }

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

    /// Counts every change to the transcript, in the window or not.
    pub fn change_revision(&self) -> u64 {
        self.changes.revision()
    }

    /// The changes after `revision`. `None` when a reader has to start over.
    pub(crate) fn changes_since(&self, revision: u64) -> Option<impl Iterator<Item = Change> + '_> {
        self.changes.since(revision)
    }

    /// Records a change to the transcript, and its patch of the window.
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
        self.record_window_patch(
            operations,
            navigation_changed,
            search_changed,
            persistable_changed,
        );
    }

    /// Records a patch of the window. Changes to blocks outside it are not
    /// displayed, so they record nothing.
    fn record_window_patch(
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
                        .is_none_or(|id| self.window_position(id).is_some())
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

    /// Resident block `id` started or stopped being a record where it sits.
    fn persistence_flipped(&mut self, id: BlockId) {
        let persisted = self.is_persisted(id);
        self.window.set_persisted(id, persisted);
        self.tail.set_persisted(id, persisted);
    }

    fn insert_order_id(&mut self, index: usize, id: BlockId) {
        self.window.insert(index, id, self.is_persisted(id));
    }

    fn remove_order_index(&mut self, index: usize) -> BlockId {
        self.window.remove(index)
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

    fn is_persisted(&self, id: BlockId) -> bool {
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

    /// Records in the window.
    pub fn persisted_block_count(&self) -> usize {
        self.window.records()
    }

    pub fn record_count(&self) -> usize {
        self.record_count
    }

    /// Record index of the first persisted block in the window.
    pub fn window_start(&self) -> usize {
        self.window_start
    }

    /// Record index after the last persisted block in the window.
    pub fn window_end(&self) -> usize {
        self.window_start + self.persisted_block_count()
    }

    /// Whether the window reaches the end of the transcript.
    pub fn window_at_end(&self) -> bool {
        self.tail.is_empty() && self.window_end() == self.record_count
    }

    fn tail_start(&self) -> usize {
        self.record_count - self.tail.records()
    }

    /// Whether the record counts and lookup indexes of the window, the tail
    /// and the pins match the blocks they hold. A check for tests: it
    /// recounts every resident block.
    pub fn residence_is_consistent(&self) -> bool {
        let persisted = persisted_in(&self.entries);
        self.window.is_consistent(persisted)
            && self.tail.is_consistent(persisted)
            && self.pinned.is_consistent()
    }

    /// Order index of block `id` in the window.
    pub fn window_position(&self, id: BlockId) -> Option<usize> {
        self.window.position(id)
    }

    fn residence(&self, id: BlockId) -> Option<Residence> {
        if !self.entries.contains_key(&id) {
            return None;
        }
        if let Some(index) = self.window_position(id) {
            return Some(Residence::Window(index));
        }
        if let Some(index) = self.tail.position(id) {
            return Some(Residence::Tail(index));
        }
        self.pinned.record_of(id).map(Residence::Pinned)
    }

    /// Persisted records before resident block `id`. For a persisted block,
    /// its record index.
    fn records_before(&self, id: BlockId) -> Option<usize> {
        Some(match self.residence(id)? {
            Residence::Window(index) => self.record_index_for_order_index(index),
            Residence::Tail(index) => self.tail_start() + self.tail.records_before(index),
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
    /// and whether it is a record. The window, the tail and the pins each
    /// run in that order already, so merging them is linear.
    pub(crate) fn resident_blocks(&self) -> impl Iterator<Item = (usize, BlockId, bool)> + '_ {
        // A block that is never saved sits before the record it precedes.
        let order = |(record, _, persisted): &(usize, BlockId, bool)| (*record, *persisted);
        merge_by(
            merge_by(
                self.window.sequence(self.window_start),
                self.tail.sequence(self.tail_start()),
                order,
                true,
            ),
            self.pinned.iter().map(|(record, id)| (record, id, true)),
            order,
            true,
        )
    }

    /// Persisted resident blocks after record `record` when `forward`, else
    /// before it, nearest first. Lazy: a search that stops early reads only
    /// the blocks up to its match.
    pub fn resident_records_from(
        &self,
        record: usize,
        forward: bool,
    ) -> impl Iterator<Item = (usize, BlockId)> + '_ {
        let window = self
            .window
            .records_toward(self.window_start, record, forward);
        let tail = self.tail.records_toward(self.tail_start(), record, forward);
        let by_record = |(record, _): &(usize, BlockId)| *record;
        merge_by(
            merge_by(window, tail, by_record, forward),
            self.pinned.toward(record, forward),
            by_record,
            forward,
        )
    }

    /// Record index of resident block `id`, when it is persisted.
    pub fn record_index(&self, id: BlockId) -> Option<usize> {
        self.is_persisted(id)
            .then(|| self.records_before(id))
            .flatten()
    }

    /// Record index of the block at window order index `index`, or of the
    /// record after the window when `index` is the window length.
    pub fn record_index_for_order_index(&self, index: usize) -> usize {
        if index >= self.window.len() {
            return self.window_end();
        }
        self.window_start + self.window.records_before(index)
    }

    /// Whether every record of `range` has its block in memory.
    pub fn records_resident(&self, range: std::ops::Range<usize>) -> bool {
        let tail_start = self.tail_start();
        range.clone().all(|record| {
            (self.window_start..self.window_end()).contains(&record)
                || (tail_start..self.record_count).contains(&record)
                || self.pinned.contains_record(record)
        })
    }

    /// The resident block of record `idx`.
    pub fn block_at_record(&self, idx: usize) -> Option<BlockId> {
        if let Some(id) = self.pinned.get(idx) {
            return Some(id);
        }
        if (self.window_start..self.window_end()).contains(&idx) {
            return Some(self.window[self.window_index_of_record(idx)]);
        }
        if !self.tail.is_empty() && idx >= self.tail_start() {
            return self.tail_index_of_record(idx).map(|index| self.tail[index]);
        }
        None
    }

    /// Every resident block in transcript order, with the records before it.
    fn resident_sequence(&self) -> Vec<(usize, BlockId)> {
        self.resident_blocks()
            .map(|(record, id, _)| (record, id))
            .collect()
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

    /// The first record whose index moved since the last call: records were
    /// inserted, removed or truncated there. What was learned about the
    /// records from there on by index no longer applies.
    pub fn take_records_moved_from(&mut self) -> Option<usize> {
        self.journal.take_records_moved_from()
    }

    /// Whether records moved since the last [`Self::take_records_moved_from`].
    pub fn records_moved_pending(&self) -> bool {
        self.journal.records_moved_pending()
    }

    /// A record now sits at `idx`; the records from `idx` on moved one later.
    /// `id` is its resident block, already placed, or the block whose capture
    /// the save writes when it is not resident.
    fn note_record_insert(&mut self, idx: usize, id: BlockId) {
        self.record_count += 1;
        let in_window = self.window_position(id).is_some();
        if idx < self.window_start || (idx == self.window_start && !in_window) {
            self.window_start += 1;
        }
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
        if idx < self.window_start {
            self.window_start -= 1;
        }
        self.pinned.record_removed(idx);
        self.journal.record_removed(idx, id);
    }

    /// Makes the records of `range` the window, from the resident blocks and
    /// from `records`, read for the records from `range.start` on. Resident
    /// blocks win over the records read for them. Blocks that are never saved
    /// stay in the window or the tail, which keeps them, so the window grows
    /// back over the resident records before one of them. `above` is the
    /// record before `range.start`; it stays resident outside the window, for
    /// the gap above the window's first block.
    pub fn install_window(
        &mut self,
        range: std::ops::Range<usize>,
        records: Vec<TranscriptBlockRecordWithId>,
        above: Option<TranscriptBlockRecordWithId>,
    ) {
        let above_record = range.start.checked_sub(1);
        let start = range.start;
        let end = range.end.min(self.record_count);
        let mut loaded = records
            .into_iter()
            .enumerate()
            .map(|(offset, record)| (start + offset, record))
            .collect::<HashMap<_, _>>();
        let sequence = self.resident_sequence();
        let start = sequence
            .iter()
            .filter(|(_, id)| !self.is_persisted(*id))
            .map(|(record, _)| *record)
            .fold(start.min(end), usize::min);
        let unsaved = sequence
            .iter()
            .filter(|(_, id)| !self.is_persisted(*id))
            .copied()
            .collect::<Vec<_>>();
        let mut unsaved = unsaved.into_iter().peekable();
        let mut order = Vec::with_capacity(end - start);
        for record in start..end {
            while let Some((_, id)) = unsaved.next_if(|(before, _)| *before <= record) {
                order.push(id);
            }
            if let Some(id) = self.block_at_record(record) {
                order.push(id);
            } else if let Some(loaded) = loaded.remove(&record) {
                order.push(self.install_record(loaded));
            } else {
                break;
            }
        }
        let end = start + order.iter().filter(|id| self.is_persisted(**id)).count();
        if end == self.record_count {
            order.extend(unsaved.map(|(_, id)| id));
        }
        self.replace_window(start, order, sequence);
        if let Some((record, above)) = above_record
            .filter(|record| Some(*record) == self.window_above_record())
            .zip(above)
            .filter(|(record, _)| self.block_at_record(*record).is_none())
        {
            let id = self.install_record(above);
            self.pinned.insert(record, id);
        }
    }

    /// The record before the window. Its block stays resident while it is
    /// there: it decides the gap above the window's first block.
    fn window_above_record(&self) -> Option<usize> {
        self.window_start.checked_sub(1)
    }

    /// Makes `order`, a run of resident blocks from record `start`, the window,
    /// and files the other resident blocks of `sequence`, every resident block
    /// in transcript order, into the tail or the pinned set.
    fn replace_window(
        &mut self,
        start: usize,
        order: Vec<BlockId>,
        sequence: Vec<(usize, BlockId)>,
    ) {
        let in_window = order.iter().copied().collect::<HashSet<_>>();
        let outside = sequence
            .into_iter()
            .filter(|(_, id)| !in_window.contains(id))
            .collect::<Vec<_>>();
        let end = start + order.iter().filter(|id| self.is_persisted(**id)).count();
        // The tail is the run of resident records that reaches the end.
        let mut tail_start = self.record_count;
        for (record, id) in outside.iter().rev() {
            if *record < end || (*record + usize::from(self.is_persisted(*id)) < tail_start) {
                break;
            }
            tail_start = *record;
        }
        let mut tail = Vec::new();
        let mut pinned = PinnedBlocks::default();
        for (record, id) in outside {
            if record >= tail_start && record >= end {
                tail.push(id);
            } else {
                debug_assert!(
                    self.is_persisted(id),
                    "a block that is never saved stays in the window or the tail"
                );
                pinned.insert(record, id);
            }
        }
        let patches = window_patches(&self.window, &order);
        self.window_start = start;
        self.window = BlockRun::new(order, persisted_in(&self.entries));
        self.tail = BlockRun::new(tail, persisted_in(&self.entries));
        self.pinned = pinned;
        if !patches.is_empty() {
            self.bump_order_generation();
            self.record_window_patch(patches, true, true, false);
        }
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

    /// Whether block `id` may leave memory: the store holds it whole,
    /// nothing will change it, and no window needs it.
    fn is_evictable(&self, id: BlockId, keep: &std::ops::Range<usize>) -> bool {
        let Some(entry) = self.entries.get(&id) else {
            return false;
        };
        entry.is_persisted_block()
            && entry.metadata.status == Status::Done
            && !self.is_unsaved(id)
            && !self.running_background.contains(&id)
            && self.tool_state(id).is_none_or(|state| {
                !matches!(state.status, ToolStatus::Pending | ToolStatus::Confirm)
            })
            && self.last_transcript_block_id() != Some(id)
            && self.record_index(id).is_none_or(|record| {
                !keep.contains(&record) && Some(record) != self.window_above_record()
            })
    }

    /// Whether the store may lack the record of `id` or hold an older one.
    pub fn is_unsaved(&self, id: BlockId) -> bool {
        self.journal.is_unsaved(id)
    }

    /// Whether every record is resident and unsaved, so memory holds the
    /// only copy of each.
    pub fn every_record_unsaved(&self) -> bool {
        self.entries
            .keys()
            .filter(|id| self.is_persisted(**id) && self.is_unsaved(**id))
            .count()
            == self.record_count
    }

    /// Resident persisted blocks whose record the store may lack or hold an
    /// older version of, in record order.
    pub fn unsaved_block_ids(&self) -> Vec<BlockId> {
        self.resident_records()
            .map(|(_, id)| id)
            .filter(|id| self.is_unsaved(*id))
            .collect()
    }

    /// Drops the resident blocks outside the window that may leave memory.
    /// Records in `keep` stay: a store read of them may be in flight.
    pub fn evict_outside_window(&mut self, keep: std::ops::Range<usize>) {
        let evicted = self
            .pinned
            .iter()
            .filter(|(_, id)| self.is_evictable(*id, &keep))
            .map(|(record, _)| record)
            .collect::<Vec<_>>();
        for record in evicted {
            let id = self.pinned.remove(record).expect("an evicted pinned block");
            self.drop_resident(id);
        }
        // A block that is never saved has to reach the tail when the window
        // leaves it, so nothing behind it may go.
        if self.window.records() < self.window.len() {
            return;
        }
        // The tail must stay a run to the end, so it loses blocks from its
        // front. A front block that must stay is pinned instead.
        let mut cut = 0;
        let mut dropped = Vec::new();
        let mut pins = Vec::new();
        for (index, (record, id, persisted)) in self.tail.sequence(self.tail_start()).enumerate() {
            if self.is_evictable(id, &keep) {
                dropped.push(id);
            } else if persisted && index + 1 < self.tail.len() {
                pins.push((record, id));
            } else {
                break;
            }
            cut = index + 1;
        }
        self.tail.drain_front(cut);
        self.pinned.extend(pins);
        for id in dropped {
            self.drop_resident(id);
        }
    }

    fn drop_resident(&mut self, id: BlockId) {
        self.remove_entry(id);
        self.remove_tool_state_entry(id);
    }

    /// Bytes the resident blocks and their tool states hold.
    pub fn resident_retained_bytes(&self) -> usize {
        let blocks: usize = self
            .entries
            .values()
            .map(|entry| block_retained_bytes(&entry.block))
            .sum();
        let tool_states: usize = self
            .tool_states
            .values()
            .map(|entry| tool_state_retained_bytes(&entry.state))
            .sum();
        blocks + tool_states
    }

    /// Text bytes of resident block `id` as its saved record counts them,
    /// tool output included.
    pub fn record_text_bytes(&self, id: BlockId) -> usize {
        self.block(id).map_or(0, |block| match block {
            Block::Text { content } => content.len(),
            _ => index_block(block, self.tool_state(id), 0).total_bytes,
        })
    }

    /// Resident blocks outside the window.
    pub fn offstage_block_count(&self) -> usize {
        self.tail.len() + self.pinned.len()
    }

    /// Whether some change is not captured into a save yet.
    pub fn has_record_changes(&self) -> bool {
        self.journal.has_changes()
    }

    /// Whether every record change is durable.
    pub fn records_durable(&self) -> bool {
        self.journal.durable()
    }

    /// Whether a structural change is not durable yet. Until it is, record
    /// indices in the store differ from the ones in memory.
    pub fn record_shifts_pending(&self) -> bool {
        self.journal.shifts_pending()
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
            self.window_start == 0 && self.offstage_block_count() == 0,
            "a full rewrite needs every record in memory"
        );
        let records = self
            .window
            .iter()
            .copied()
            .filter(|id| self.is_persisted(*id))
            .collect();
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

    pub fn drain_finished_blocks(&mut self) -> Vec<BlockId> {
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

    fn rebuild_content_store(&mut self) {
        let mut contents = self
            .entries
            .values()
            .flat_map(|entry| entry.block.registered_contents())
            .cloned()
            .collect::<Vec<_>>();
        for entry in self.tool_states.values() {
            contents.extend(entry.state.registered_contents().cloned());
        }
        self.content_store.clear();
        for content in contents {
            self.content_store.register(&content);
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

    /// The blocks the window displays, in transcript order. Blocks after the
    /// window and pinned blocks are resident but not here, so the window's
    /// end is not the transcript's end.
    pub fn window(&self) -> &[BlockId] {
        &self.window
    }

    /// The resident block `id`, in the window or outside it.
    pub fn block(&self, id: BlockId) -> Option<&Block> {
        self.entries.get(&id).map(|entry| &entry.block)
    }

    /// Whether block `id` is resident.
    pub fn contains(&self, id: BlockId) -> bool {
        self.entries.contains_key(&id)
    }

    /// Whether block `id` is in the window.
    pub fn in_window(&self, id: BlockId) -> bool {
        self.window_position(id).is_some()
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

    pub fn estimated_text_bytes(&self, id: BlockId) -> u64 {
        self.block(id)
            .and_then(Block::raw_text_len)
            .unwrap_or_default() as u64
    }

    pub fn raw_text(&self, id: BlockId) -> Option<String> {
        self.block(id).and_then(Block::raw_text)
    }

    pub fn first_line(&self, id: BlockId) -> Option<String> {
        Some(block_first_line(self.block(id)?, self.tool_state(id)))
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

    pub fn is_persisted_block(&self, id: BlockId) -> bool {
        self.is_persisted(id)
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

    pub fn block_records(&self) -> Vec<TranscriptBlockRecord> {
        self.block_records_from(0)
    }

    pub fn block_records_with_ids(&self) -> Vec<TranscriptBlockRecordWithId> {
        self.block_records_with_ids_from(0)
    }

    pub fn block_records_from(&self, start: usize) -> Vec<TranscriptBlockRecord> {
        self.block_records_with_ids_from(start)
            .into_iter()
            .map(|record| record.record)
            .collect()
    }

    /// The records of the window from order index `start` on.
    pub fn block_records_with_ids_from(&self, start: usize) -> Vec<TranscriptBlockRecordWithId> {
        self.window
            .iter()
            .skip(start.min(self.window.len()))
            .filter_map(|id| self.block_record_with_id(*id))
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
            ..Self::new()
        }
    }

    /// The records of the window as store rows.
    pub fn stored_rows(
        &self,
    ) -> Result<Vec<smelt_store::StoredTranscriptBlock>, smelt_store::StoreError> {
        self.block_records_with_ids()
            .iter()
            .enumerate()
            .map(|(index, row)| {
                transcript_block_row_with_block_idx(index, row.block_id.get(), &row.record)
            })
            .collect()
    }

    /// A transcript of `records`, all resident and durable.
    pub fn from_block_records_with_ids(records: Vec<TranscriptBlockRecordWithId>) -> Self {
        let mut history = Self::new();
        history.record_count = records.len();
        history.install_window(0..records.len(), records, None);
        history.clear_record_changes();
        history
    }

    /// A transcript of `record_count` stored records with `records` resident
    /// as its window from `start`, and `above` as the record before it.
    pub fn from_record_window(
        record_count: usize,
        start: usize,
        records: Vec<TranscriptBlockRecordWithId>,
        above: Option<TranscriptBlockRecordWithId>,
    ) -> Self {
        let mut history = Self::new();
        history.record_count = record_count;
        history.window_start = start;
        history.install_window(start..start + records.len(), records, above);
        history.clear_record_changes();
        history
    }

    pub fn block_id_at(&self, i: usize) -> Option<BlockId> {
        self.window.get(i).copied()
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
    /// first. Where the window is does not matter.
    pub fn blocks_created_since(&self, first: BlockId) -> impl Iterator<Item = BlockId> + '_ {
        (first.0..self.next_id)
            .map(BlockId)
            .filter(|id| self.contains(*id))
    }

    /// Whether resident block `a` comes before resident block `b` in the
    /// transcript.
    pub fn is_before(&self, a: BlockId, b: BlockId) -> bool {
        match (self.position_key(a), self.position_key(b)) {
            (Some(a), Some(b)) => a < b,
            _ => false,
        }
    }

    /// Orders resident blocks as the transcript does: by the records before
    /// them, then the window before the tail, then their index.
    fn position_key(&self, id: BlockId) -> Option<(usize, u8, usize)> {
        let records = self.records_before(id)?;
        Some(match self.residence(id)? {
            Residence::Pinned(_) => (records, 0, 0),
            Residence::Window(index) => (records, 1, index),
            Residence::Tail(index) => (records, 2, index),
        })
    }

    /// The block right after resident block `id` in the transcript, when it
    /// is resident too.
    pub fn block_after(&self, id: BlockId) -> Option<BlockId> {
        let first_outside_window = |record| {
            let tail = self.tail.first().filter(|_| self.tail_start() == record);
            tail.copied().or_else(|| self.pinned.get(record))
        };
        match self.residence(id)? {
            Residence::Window(index) => {
                let next = self.window.get(index + 1).copied();
                next.or_else(|| first_outside_window(self.window_end()))
            }
            Residence::Tail(index) => self.tail.get(index + 1).copied(),
            Residence::Pinned(record) => {
                let window = self.window.first();
                let window = window.filter(|_| self.window_start == record + 1);
                window.copied().or_else(|| first_outside_window(record + 1))
            }
        }
    }

    /// The last block of the transcript before the pending blocks, when it is
    /// resident. It stays resident until a removal or truncation drops the
    /// blocks after it.
    pub fn last_transcript_block_id(&self) -> Option<BlockId> {
        let window = (self.window_end() == self.tail_start()).then_some(&self.window);
        self.tail
            .iter()
            .rev()
            .chain(window.into_iter().flat_map(|window| window.iter().rev()))
            .copied()
            .find(|id| !self.is_pending(*id))
    }

    /// The blocks in memory from the end of the transcript back to the first
    /// one that is not.
    pub(crate) fn latest_blocks(&self) -> impl Iterator<Item = BlockId> + '_ {
        let window: &[BlockId] = if self.tail_start() == self.window_end() {
            &self.window
        } else {
            &[]
        };
        self.tail.iter().rev().chain(window.iter().rev()).copied()
    }

    /// Where block `id` sits among the blocks in the window and after it, in
    /// transcript order, and the block before it: `Some(None)` for the first
    /// of the transcript, `None` when the one before is not in memory.
    pub(crate) fn placement(&self, id: BlockId) -> Option<(usize, Option<BlockId>)> {
        let window = self.window.len();
        let (order, run_start, previous) = match self.residence(id)? {
            Residence::Window(index) => {
                let previous = index.checked_sub(1).map(|index| self.window[index]);
                (index, self.window_start, previous)
            }
            Residence::Tail(index) => {
                let previous = index.checked_sub(1).map(|index| self.tail[index]);
                let previous = previous.or_else(|| {
                    let joined = self.tail_start() == self.window_end();
                    self.window.last().copied().filter(|_| joined)
                });
                (window + index, self.tail_start(), previous)
            }
            Residence::Pinned(_) => return None,
        };
        if previous.is_some() {
            return Some((order, previous));
        }
        match run_start.checked_sub(1) {
            None => Some((order, None)),
            Some(above) => Some((order, Some(self.block_at_record(above)?))),
        }
    }

    /// The blocks that wait to join history, in transcript order. They end
    /// the transcript.
    pub fn pending_ids(&self) -> &[BlockId] {
        let run: &[BlockId] = if !self.tail.is_empty() {
            &self.tail
        } else if self.window_at_end() {
            &self.window
        } else {
            &[]
        };
        let start = run
            .iter()
            .rposition(|id| !self.is_pending(*id))
            .map_or(0, |last| last + 1);
        &run[start..]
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
        self.window.get(i).and_then(|id| self.block_origin(*id))
    }

    pub fn first_block_index_for_history_origin_at_or_after(
        &self,
        before_history_index: usize,
    ) -> Option<usize> {
        self.window.iter().position(|id| {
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
            self.finished_blocks.push(id);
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
        let placed = self.place_block(id, at, persisted, pending);
        if persisted {
            self.note_record_insert(placed.record, id);
        }
        self.changes.push(Change::Inserted(id));
        match placed.residence {
            Residence::Window(index) => {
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
            Residence::Tail(_) => self.bump_generation(),
        }
        if let Some((job, outcome, ended_at_ms)) = ended_job {
            self.end_background_job_named(&job, outcome, ended_at_ms);
        }
        id
    }

    /// Puts new block `id` where `at` says, in the window or the tail. A
    /// block for a record outside both is pinned once its record is counted,
    /// so its placement only names the record. The end of the transcript is
    /// before the pending blocks, unless `id` is one of them.
    fn place_block(
        &mut self,
        id: BlockId,
        at: Insertion,
        persisted: bool,
        pending: bool,
    ) -> Placement {
        let at = match at {
            Insertion::Before(before) => {
                if !persisted {
                    self.show_pinned(before);
                }
                self.insertion_before(before, persisted)
            }
            Insertion::Record(record) if record >= self.record_count => Insertion::End,
            Insertion::Record(record)
                if (self.window_start..self.window_end()).contains(&record) =>
            {
                Insertion::WindowIndex(self.window_index_of_record(record))
            }
            Insertion::Record(record) if !self.tail.is_empty() && record >= self.tail_start() => {
                Insertion::TailIndex(
                    self.tail_index_of_record(record)
                        .expect("a tail record has a block"),
                )
            }
            at => at,
        };
        let at = match (at, self.pending_ids().first()) {
            (Insertion::End, Some(&first)) if !pending => self.insertion_before(first, persisted),
            (at, _) => at,
        };
        match at {
            Insertion::End if self.window_at_end() => {
                let index = self.window.len();
                self.place_in_window(id, index)
            }
            Insertion::End => {
                let record = self.record_count;
                self.tail.push(id, persisted);
                Placement {
                    residence: Residence::Tail(self.tail.len() - 1),
                    record,
                }
            }
            Insertion::WindowIndex(index) => self.place_in_window(id, index),
            Insertion::TailIndex(index) => {
                let record = self.tail_start() + self.tail.records_before(index);
                self.tail.insert(index, id, persisted);
                Placement {
                    residence: Residence::Tail(index),
                    record,
                }
            }
            Insertion::Record(record) => {
                debug_assert!(persisted, "only a record is placed by its index");
                Placement {
                    residence: Residence::Pinned(record),
                    record,
                }
            }
            Insertion::Before(_) => unreachable!("resolved above"),
        }
    }

    /// Grows the window to block `id` if that is pinned and memory has every
    /// record in between. A block that is never saved can go next to it then.
    fn show_pinned(&mut self, id: BlockId) {
        let Some(Residence::Pinned(record)) = self.residence(id) else {
            return;
        };
        let range = self.window_start.min(record)..self.window_end().max(record + 1);
        if self.records_resident(range.clone()) {
            self.install_window(range, Vec::new(), None);
        }
    }

    fn insertion_before(&self, before: BlockId, persisted: bool) -> Insertion {
        match self.residence(before) {
            Some(Residence::Window(index)) => Insertion::WindowIndex(index),
            Some(Residence::Tail(index)) => Insertion::TailIndex(index),
            Some(Residence::Pinned(record)) if persisted => Insertion::Record(record),
            _ => Insertion::End,
        }
    }

    fn place_in_window(&mut self, id: BlockId, index: usize) -> Placement {
        let record = self.record_index_for_order_index(index);
        self.insert_order_id(index, id);
        Placement {
            residence: Residence::Window(index),
            record,
        }
    }

    /// Window order index of the block of `record`, a window record.
    fn window_index_of_record(&self, record: usize) -> usize {
        self.window
            .position_of_record(record - self.window_start)
            .expect("a window record has a block")
    }

    /// Tail index of the block of `record`, when it is a tail record.
    fn tail_index_of_record(&self, record: usize) -> Option<usize> {
        let nth = record.checked_sub(self.tail_start())?;
        self.tail.position_of_record(nth)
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
        self.persistence_flipped(id);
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

    /// Inserts a checkpoint marker before the first window block from
    /// history item `before_history_index` on, or at the end.
    pub(crate) fn insert_checkpoint_marker(
        &mut self,
        before_history_index: usize,
        block: Block,
    ) -> BlockId {
        let at = self
            .first_block_index_for_history_origin_at_or_after(before_history_index)
            .map_or(Insertion::End, Insertion::WindowIndex);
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

    pub(crate) fn set_tool_draft_summary(
        &mut self,
        id: BlockId,
        summary: protocol::StyledLines,
    ) -> bool {
        let Some(Block::ToolDraft(draft)) = self.entries.get_mut(&id).map(|entry| &mut entry.block)
        else {
            return false;
        };
        if draft.summary == summary {
            return false;
        }
        draft.summary = summary;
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
        self.persistence_flipped(id);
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
            Residence::Window(index) => {
                self.remove_order_index(index);
            }
            Residence::Tail(index) => {
                self.tail.remove(index);
            }
            Residence::Pinned(record) => {
                self.pinned.remove(record);
            }
        }
        self.remove_entry(id);
        self.remove_tool_state_entry(id);
        self.changes.push(Change::Removed(id));
        if let Some(record) = record {
            self.note_record_remove(record, Some(id));
        }
        if let Residence::Window(index) = residence {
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
        self.gc_tool_states();
    }

    pub fn clear(&mut self) {
        let had_blocks = !self.window.is_empty();
        self.window.clear();
        self.entries.clear();
        self.content_store.clear();
        self.window_start = 0;
        self.tail.clear();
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

    /// Blank rows above the block at order index `i`. Above the window's
    /// first block sits the record before the window.
    pub fn block_gap(&self, i: usize) -> u16 {
        let above = match i.checked_sub(1) {
            Some(above) => self.window.get(above).copied(),
            None => self
                .window_above_record()
                .and_then(|record| self.block_at_record(record)),
        };
        let Some(above) = above.and_then(|id| self.block(id)) else {
            return 0;
        };
        let Some(below) = self.window.get(i).and_then(|id| self.block(*id)) else {
            return 0;
        };
        gap_between(above, below)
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

    /// Removes the records from `len` on, and the blocks never saved after
    /// the last one kept. Keeping every record changes nothing.
    pub(crate) fn truncate_records(&mut self, len: usize) {
        if len >= self.record_count {
            return;
        }
        let tail_start = self.tail_start();
        let (idx, tail_keep) = if !self.tail.is_empty() && len > tail_start {
            (
                self.window.len(),
                self.tail_index_of_record(len - 1)
                    .expect("a tail record has a block")
                    + 1,
            )
        } else if len < self.window_start {
            (0, 0)
        } else if len >= self.window_end() {
            let kept = self
                .window
                .iter()
                .rposition(|id| self.is_persisted(*id))
                .map_or(0, |last| last + 1);
            (kept, 0)
        } else {
            (self.window_index_of_record(len), 0)
        };
        let removed = self.window.truncate(idx);
        let operations = removed
            .iter()
            .copied()
            .map(|id| TranscriptPatchOperation::Remove { id, index: idx })
            .collect::<Vec<_>>();
        let mut dropped = removed;
        dropped.extend(self.tail.truncate(tail_keep));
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
            self.remove_entry(id);
        }
        if len < self.window_start {
            self.window_start = len;
        }
        self.journal.records_truncated(len, self.record_count);
        self.record_count = len;
        self.bump_order_generation();
        if !operations.is_empty() {
            self.record_patch(operations, true, true, true);
        }
        self.gc_tool_states();
    }

    pub(crate) fn gc_tool_states(&mut self) {
        let entries = &self.entries;
        self.tool_states.retain(|id, _| {
            entries
                .get(id)
                .is_some_and(|entry| entry.block.tool_call_id().is_some())
        });
        self.running_background
            .retain(|id| self.tool_states.contains_key(id));
        self.rebuild_content_store();
    }
}

#[derive(Clone, Copy, Debug)]
enum Insertion {
    /// After every block of the transcript.
    End,
    /// Before a resident block.
    Before(BlockId),
    /// As record `idx`, before the record there now.
    Record(usize),
    WindowIndex(usize),
    TailIndex(usize),
}

struct Placement {
    residence: Residence,
    /// Records before the new block.
    record: usize,
}

/// The patch that turns window `old` into `new`: removals and insertions at
/// its edges when the two share one run of blocks, else a reset.
fn window_patches(old: &[BlockId], new: &[BlockId]) -> Vec<TranscriptPatchOperation> {
    if old == new {
        return Vec::new();
    }
    // The shared run starts the new window (blocks left before it) or the old
    // one (blocks came before it).
    let first_of = |ids: &[BlockId], id: Option<&BlockId>| {
        id.and_then(|id| ids.iter().position(|candidate| candidate == id))
    };
    let (old_start, new_start) = match (first_of(old, new.first()), first_of(new, old.first())) {
        (Some(old_start), _) => (old_start, 0),
        (None, Some(new_start)) => (0, new_start),
        (None, None) => return vec![TranscriptPatchOperation::Reset],
    };
    let len = old[old_start..]
        .iter()
        .zip(&new[new_start..])
        .take_while(|(a, b)| a == b)
        .count();
    let run = old[old_start..old_start + len]
        .iter()
        .collect::<HashSet<_>>();
    let old_ids = old.iter().collect::<HashSet<_>>();
    let new_ids = new.iter().collect::<HashSet<_>>();
    let moved = old
        .iter()
        .any(|id| !run.contains(id) && new_ids.contains(id))
        || new
            .iter()
            .any(|id| !run.contains(id) && old_ids.contains(id));
    if moved {
        return vec![TranscriptPatchOperation::Reset];
    }
    let mut operations = Vec::new();
    // Removing from the back first keeps every lower index current.
    for index in (old_start + len..old.len()).rev() {
        operations.push(TranscriptPatchOperation::Remove {
            id: old[index],
            index,
        });
    }
    for index in (0..old_start).rev() {
        operations.push(TranscriptPatchOperation::Remove {
            id: old[index],
            index,
        });
    }
    for (index, id) in new.iter().enumerate() {
        if index < new_start || index >= new_start + len {
            operations.push(TranscriptPatchOperation::Insert { id: *id, index });
        }
    }
    operations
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
    use std::sync::Arc;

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
        let mut history = BlockHistory::new();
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

        assert!(history.is_persisted_block(persisted));
        assert!(!history.is_persisted_block(preview));
        assert!(!history.is_persisted_block(tool_draft));
        assert!(!history.is_persisted_block(BlockId::new(u64::MAX)));
    }

    fn indexed_tool_state_with_content(content: &str, metadata: serde_json::Value) -> ToolState {
        ToolState {
            status: ToolStatus::Ok,
            elapsed: None,
            called_at_ms: None,
            elapsed_active: false,
            output: Some(Box::new(ToolOutput {
                content: content.to_string().into(),
                is_error: false,
                metadata: Some(metadata),
                content_fields: Vec::new(),
            })),
            user_message: None,
            preview_output: None,
            in_background: false,
            background_outcome: None,
        }
    }

    fn indexed_tool_state(metadata: serde_json::Value) -> ToolState {
        indexed_tool_state_with_content("output", metadata)
    }

    #[test]
    fn content_store_follows_block_and_tool_lifecycles() {
        let block_content: TranscriptContent = "assistant".into();
        let block_content_id = block_content.id();
        let mut history = BlockHistory::new();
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
                status: ToolStatus::Pending,
                elapsed: None,
                called_at_ms: None,
                elapsed_active: false,
                output: Some(Box::new(ToolOutput {
                    content: output,
                    is_error: false,
                    metadata: None,
                    content_fields: Vec::new(),
                })),
                user_message: None,
                preview_output: Some(Box::new(ToolOutput {
                    content: preview,
                    is_error: false,
                    metadata: None,
                    content_fields: Vec::new(),
                })),
                in_background: false,
                background_outcome: None,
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
            status: ToolStatus::Ok,
            elapsed: None,
            called_at_ms: None,
            elapsed_active: false,
            output: Some(Box::new(ToolOutput::new(output_text, false, None))),
            user_message: None,
            preview_output: None,
            in_background: false,
            background_outcome: None,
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
        let mut history = BlockHistory::new();
        let block_id = history.push_with_state(
            Block::ToolCall {
                call_id: "edit-1".into(),
                name: "edit_file".into(),
                summary: protocol::StyledLines::from_plain("src/lib.rs"),
                args: HashMap::new().into(),
            },
            ToolState {
                status: ToolStatus::Ok,
                elapsed: None,
                called_at_ms: None,
                elapsed_active: false,
                output: Some(Box::new(output)),
                user_message: None,
                preview_output: None,
                in_background: false,
                background_outcome: None,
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

    fn edit_file_block(old_string: &str, new_string: &str) -> Block {
        let mut args = std::collections::HashMap::new();
        args.insert(
            "file_path".to_string(),
            serde_json::Value::String("/tmp/example.rs".to_string()),
        );
        args.insert(
            "old_string".to_string(),
            serde_json::Value::String(old_string.to_string()),
        );
        args.insert(
            "new_string".to_string(),
            serde_json::Value::String(new_string.to_string()),
        );
        Block::ToolCall {
            call_id: "call-1".to_string(),
            name: "edit_file".to_string(),
            summary: protocol::StyledLines::from_plain("example.rs"),
            args: args.into(),
        }
    }

    #[test]
    fn indexed_text_preserves_full_size_for_extent_estimation() {
        let block = Block::Text {
            content: "alpha λ".to_string().into(),
        };

        let indexed = transcript_indexed_text(&block, None);

        assert_eq!(indexed.indexed_text, "alpha λ");
        assert_eq!(indexed.estimated_text_bytes, "alpha λ".len() as u64);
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
        let indexed = transcript_indexed_text(&block, None);
        assert!(indexed.indexed_text.contains("stdout\nstderr"));
    }

    #[test]
    fn raw_text_length_does_not_materialize_retained_content() {
        for block in [
            Block::Text {
                content: "assistant".into(),
            },
            Block::Thinking {
                title: Some("Reasoning".into()),
                summary_titles: Vec::new(),
                content: "details".into(),
                kind: protocol::ReasoningKind::default(),
            },
            Block::Thinking {
                title: None,
                summary_titles: vec!["First".into(), "Second".into()],
                content: "details".into(),
                kind: protocol::ReasoningKind::default(),
            },
            Block::Exec {
                command: "printf hi".into(),
                output: "hi".into(),
            },
            Block::Delivery {
                text: "finished".into(),
                event: protocol::DeliveryEvent::Notice,
                body: Some("stdout\nstderr".into()),
            },
            Block::Delivery {
                text: "finished".into(),
                event: protocol::DeliveryEvent::Notice,
                body: None,
            },
        ] {
            assert_eq!(
                block.raw_text_len(),
                block.raw_text().map(|text| text.len()),
                "raw text length differs for {block:?}"
            );
        }
    }

    fn cap_indexed_text_reference(text: &str, max_bytes: usize) -> String {
        if text.len() <= max_bytes {
            return text.to_string();
        }
        let head_end = smelt_buffer::text::snap(text, max_bytes / 2);
        let tail_min = text.len().saturating_sub(max_bytes - head_end);
        let tail_start = next_char_boundary_at_or_after(text, tail_min);
        let omitted_bytes = tail_start.saturating_sub(head_end);
        format!(
            "{}\n… {omitted_bytes} bytes omitted from persistent search index …\n{}",
            smelt_buffer::text::slice(text, 0..head_end),
            smelt_buffer::text::slice(text, tail_start..text.len())
        )
    }

    #[test]
    fn bounded_indexed_text_matches_contiguous_utf8_cap() {
        let cases = [
            vec!["short"],
            vec!["α", "日", "本", "語", "ω"],
            vec!["head", "α日本語", "middle", "λ", "tail"],
            vec!["α日本語middleλtail"],
        ];
        for parts in cases {
            let full = parts.concat();
            for max_bytes in [5, 8, 11, 17] {
                let mut bounded = BoundedIndexedText::new(max_bytes);
                for part in &parts {
                    bounded.append(part);
                }
                assert_eq!(
                    bounded.finish().indexed_text,
                    cap_indexed_text_reference(&full, max_bytes),
                    "parts={parts:?}, max_bytes={max_bytes}"
                );
            }
        }
    }

    #[test]
    fn indexed_text_cap_is_utf8_safe_across_retained_chunks() {
        let content = TranscriptContent::new();
        content.append_owned(format!(
            "α{}",
            "a".repeat(TRANSCRIPT_INDEXED_TEXT_MAX_BYTES)
        ));
        content.append_owned("日".repeat(TRANSCRIPT_INDEXED_TEXT_MAX_BYTES));
        content.append_owned(format!(
            "{}ω",
            "b".repeat(TRANSCRIPT_INDEXED_TEXT_MAX_BYTES)
        ));
        let source = content.snapshot();
        let block = Block::Text { content };

        let indexed = transcript_indexed_text(&block, None);

        assert_eq!(
            indexed.indexed_text,
            cap_indexed_text_reference(&source, TRANSCRIPT_INDEXED_TEXT_MAX_BYTES)
        );
        assert_eq!(indexed.estimated_text_bytes, source.len() as u64);
        assert!(indexed.indexed_text.starts_with("α"));
        assert!(indexed.indexed_text.ends_with("ω"));
        assert!(indexed.indexed_text.contains("bytes omitted"));
    }

    #[test]
    fn block_row_computes_indexed_text_from_record() {
        let record = TranscriptBlockRecord {
            block: Block::ToolCall {
                call_id: "call-1".to_string(),
                name: "bash".to_string(),
                summary: protocol::StyledLines::from_plain("bash"),
                args: std::collections::HashMap::new().into(),
            },
            content_hash: 42,
            origin: None,
            tool_state: Some(indexed_tool_state_with_content(
                "alpha λ",
                serde_json::json!({}),
            )),
            tool_render_revision: 17,
        };

        let row = transcript_block_row(7, &record).expect("block row");

        assert_eq!(row.block_idx, 7);
        let expected = "bash\nok\nbash\nalpha λ";
        assert_eq!(row.indexed_text, expected);
        assert_eq!(row.estimated_text_bytes, expected.len() as u64);
    }

    /// Saved sessions keep these bytes. A change here needs a store schema
    /// version bump, or existing summaries stop decoding.

    #[test]
    fn indexed_text_includes_tool_identity_args_and_bounded_output() {
        let mut args = std::collections::HashMap::new();
        args.insert(
            "command".to_string(),
            serde_json::Value::String("printf needle".to_string()),
        );
        args.insert(
            "api_key".to_string(),
            serde_json::Value::String("secret needle".to_string()),
        );
        let block = Block::ToolCall {
            call_id: "call-1".to_string(),
            name: "bash".to_string(),
            summary: protocol::StyledLines::from_plain("printf needle"),
            args: args.into(),
        };
        let output = format!(
            "visible head\n{}\nhidden needle\n{}\nvisible tail",
            "a".repeat(TRANSCRIPT_INDEXED_TEXT_MAX_BYTES * 2),
            "b".repeat(TRANSCRIPT_INDEXED_TEXT_MAX_BYTES * 2)
        );
        let state = indexed_tool_state_with_content(&output, serde_json::json!({}));

        let indexed = transcript_indexed_text(&block, Some(&state));

        assert!(indexed.indexed_text.contains("bash"));
        assert!(indexed.indexed_text.contains("command: printf needle"));
        assert!(!indexed.indexed_text.contains("secret needle"));
        assert!(indexed.indexed_text.contains("visible head"));
        assert!(indexed.indexed_text.contains("visible tail"));
        assert!(indexed.indexed_text.contains("bytes omitted"));
        assert!(!indexed.indexed_text.contains("hidden needle"));
        assert!((indexed.indexed_text.len() as u64) < indexed.estimated_text_bytes);
        let counted = index_block(&block, Some(&state), 0);
        assert_eq!(counted.total_bytes as u64, indexed.estimated_text_bytes);
        assert_eq!(counted.head.capacity() + counted.tail.capacity(), 0);
    }

    #[test]
    fn display_count_indexed_text_matches_default_lua_plural_rules() {
        let state = indexed_tool_state(serde_json::json!({
            "display_count": { "value": 2, "unit": "match" }
        }));
        assert_eq!(
            display_count_indexed_text(&state).as_deref(),
            Some("2 matches")
        );

        let state = indexed_tool_state(serde_json::json!({
            "display_count": { "value": 1, "unit": "file", "plural": "files" }
        }));
        assert_eq!(
            display_count_indexed_text(&state).as_deref(),
            Some("1 file")
        );
    }

    #[test]
    fn indexed_text_includes_thinking_summary_chrome() {
        let block = Block::Thinking {
            title: Some("Analyzing the bug".to_string()),
            summary_titles: vec![
                "Inspecting the report".to_string(),
                "Analyzing the bug".to_string(),
            ],
            content: "Checking files\nReviewing output".to_string().into(),
            kind: protocol::ReasoningKind::Summary,
        };
        assert_eq!(
            transcript_indexed_text(&block, None).indexed_text,
            "**Inspecting the report**\n**Analyzing the bug**\nChecking files\nReviewing output\nAnalyzing the bug\n… 2 lines collapsed …"
        );

        let block = Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            content: "Checking files\nReviewing output".to_string().into(),
            kind: protocol::ReasoningKind::Raw,
        };
        assert_eq!(
            transcript_indexed_text(&block, None).indexed_text,
            "Checking files\nReviewing output\nthinking\n… 2 lines collapsed …"
        );
    }

    #[test]
    fn indexed_text_includes_default_compacted_chrome() {
        let block = Block::Compacted {
            summary: "archived".to_string(),
            kept: Vec::new(),
        };
        assert_eq!(
            transcript_indexed_text(&block, None).indexed_text,
            "archived\ncompacted\n─"
        );
    }

    #[test]
    fn indexed_text_includes_retained_edit_file_content() {
        let block = edit_file_block("old needle", "new needle");
        let mut state = indexed_tool_state_with_content(
            "edited example.rs",
            serde_json::json!({ "path": "/tmp/example.rs" }),
        );
        state.output.as_mut().unwrap().content_fields = vec![
            ToolOutputContentField {
                name: "old_content".into(),
                content: "fn old_retained() {}\n".into(),
            },
            ToolOutputContentField {
                name: "new_content".into(),
                content: "fn new_retained() {}\n".into(),
            },
        ];

        assert_eq!(
            transcript_indexed_text(&block, Some(&state)).indexed_text,
            "edit_file\nok\nexample.rs\nedited example.rs\n1 old line, 1 new line\n/tmp/example.rs\nfn old_retained() {}\nfn new_retained() {}\n"
        );
    }

    #[test]
    fn indexed_text_includes_edit_file_planned_strings_without_retained_content() {
        let block = edit_file_block("alpha\nbeta", "gamma");

        assert_eq!(
            transcript_indexed_text(&block, None).indexed_text,
            "edit_file\nexample.rs\n2 old lines, 1 new line\n/tmp/example.rs\nalpha\nbeta\ngamma"
        );
    }

    #[test]
    fn rewrite_preserves_id_and_bumps_generation() {
        let mut history = BlockHistory::new();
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
            history.window().to_vec(),
            vec![id],
            "rewrite must not change order"
        );
        assert_ne!(history.generation(), g0, "rewrite must bump generation");
    }

    #[test]
    fn record_projection_of_unchanged_live_content_has_body_independent_allocations() {
        smelt_perf::alloc::enable();
        for body_bytes in [128, 32_768, 1_048_576] {
            let mut history = BlockHistory::new();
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
                    status: ToolStatus::Pending,
                    elapsed: None,
                    called_at_ms: None,
                    elapsed_active: false,
                    output: Some(output()),
                    user_message: Some("captured message".into()),
                    preview_output: Some(output()),
                    in_background: false,
                    background_outcome: None,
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
            let mut history = BlockHistory::new();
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
        let mut history = BlockHistory::new();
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
        let mut history = BlockHistory::new();
        let id = history.push_with_state(
            Block::ToolCall {
                call_id: "call-1".to_string(),
                name: "bash".to_string(),
                summary: protocol::StyledLines::default(),
                args: HashMap::new().into(),
            },
            ToolState {
                status: ToolStatus::Pending,
                elapsed: None,
                called_at_ms: None,
                elapsed_active: false,
                output: None,
                user_message: None,
                preview_output: None,
                in_background: false,
                background_outcome: None,
            },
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
        let mut history = BlockHistory::new();
        let id = history.push_with_state(
            Block::ToolCall {
                call_id: "call-1".to_string(),
                name: "bash".to_string(),
                summary: protocol::StyledLines::default(),
                args: HashMap::new().into(),
            },
            ToolState {
                status: ToolStatus::Pending,
                elapsed: None,
                called_at_ms: None,
                elapsed_active: false,
                output: None,
                user_message: None,
                preview_output: None,
                in_background: false,
                background_outcome: None,
            },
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
        let mut history = BlockHistory::new();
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
    fn window_lookups_follow_inserts_promotions_removes_and_truncates() {
        let text = |content: &str| Block::Text {
            content: content.into(),
        };
        let mut history = BlockHistory::new();
        let a = history.push(text("a"));
        let accepted = history.push_with_origin(text("accepted"), BlockOrigin::Accepted);
        let c = history.push(text("c"));
        let b = history.add_block(Insertion::WindowIndex(1), text("b"), None);
        let records = |history: &BlockHistory| {
            (0..history.record_count())
                .map(|record| history.block_at_record(record))
                .collect::<Vec<_>>()
        };
        assert_eq!(history.window(), vec![a, b, accepted, c]);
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
        assert_eq!(history.record_index_for_order_index(2), 2);

        history.truncate_records(1);
        assert_eq!(history.window(), vec![a]);
        assert_eq!(records(&history), vec![Some(a)]);
        assert_eq!(history.record_index(a), Some(0));
    }

    #[test]
    fn a_full_rewrite_moves_the_stored_layout() {
        let mut history = BlockHistory::new();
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
    fn records_moved_from_reports_the_first_record_that_moved() {
        let text = |content: &str| Block::Text {
            content: content.into(),
        };
        let mut history = BlockHistory::new();
        let a = history.push(text("a"));
        let accepted = history.push_with_origin(text("accepted"), BlockOrigin::Accepted);
        history.push(text("c"));
        history.push(text("d"));
        history.take_records_moved_from();
        assert!(!history.records_moved_pending());

        assert!(history.promote_accepted(accepted, 0));
        assert_eq!(history.take_records_moved_from(), Some(1));

        history.truncate_records(3);
        history.remove_block(a);
        assert_eq!(history.take_records_moved_from(), Some(0));
        assert_eq!(history.take_records_moved_from(), None);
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
                            replica.order.clone_from(&source.window().to_vec());
                            replica.blocks = source
                                .window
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

        let mut source = BlockHistory::new();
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

        assert_eq!(replica.order, source.window());
        assert_eq!(replica.order, vec![second]);
        assert_eq!(replica.blocks.get(&second), source.block(second));
        assert_eq!(revision, source.patch_revision());
    }

    #[test]
    fn transcript_patch_compaction_preserves_streaming_suffix_after_structural_prefix() {
        let mut history = BlockHistory::new();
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
        let mut history = BlockHistory::new();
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
        let mut history = BlockHistory::new();
        let a = history.push(Block::Text {
            content: "same".into(),
        });
        let b = history.push(Block::Text {
            content: "same".into(),
        });
        assert_ne!(a, b);
        assert_eq!(history.window().len(), 2);
        assert_eq!(history.entries.len(), 2);
        assert_eq!(history.content_hash(a), history.content_hash(b));
    }

    #[test]
    fn block_records_skip_transient_tool_drafts() {
        let mut history = BlockHistory::new();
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
        let mut history = BlockHistory::new();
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
        let mut history = BlockHistory::new();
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

        assert_eq!(history.record_index_for_order_index(0), 0);
        assert_eq!(history.record_index_for_order_index(1), 1);
        assert_eq!(history.record_index_for_order_index(2), 1);
        assert_eq!(history.record_index_for_order_index(3), 1);
        assert_eq!(history.record_index_for_order_index(4), 2);
        assert_eq!(history.record_index_for_order_index(5), 3);

        let records = history.block_records_from(3);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].block.raw_text().as_deref(), Some("after"));
        assert_eq!(records[1].block.raw_text().as_deref(), Some("tail"));

        history.rewrite(
            draft,
            Block::Text {
                content: "finished tool".into(),
            },
        );
        assert_eq!(history.record_index_for_order_index(5), 4);
        history.remove_block(draft);
        assert_eq!(history.record_index_for_order_index(4), 3);
        history.truncate_records(3);
        assert_eq!(history.record_index_for_order_index(3), 2);
    }

    #[test]
    fn record_changes_follow_block_history_mutations() {
        let mut history = BlockHistory::new();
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
        let mut history = BlockHistory::new();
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
        assert_eq!(history.window(), [a, marker, b, late, c]);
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
        assert_eq!(history.window(), [marker, b, c]);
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
    fn resident_records_from_walks_window_tail_and_pins_nearest_first() {
        let mut records = text_records(0..20);
        let window = records.split_off(10);
        let mut history = BlockHistory::from_record_window(20, 10, window, None);
        let above = records.remove(3);
        history.install_window(4..8, records.split_off(3), Some(above));
        assert_eq!(history.window(), ids(4..8));
        assert!(history.offstage_block_count() > 1);
        assert!(history.residence_is_consistent());

        let mut resident = history.resident_records().collect::<Vec<_>>();
        resident.sort_unstable();
        for record in 0..=20 {
            let after = resident
                .iter()
                .copied()
                .filter(|(at, _)| *at > record)
                .collect::<Vec<_>>();
            let before = resident
                .iter()
                .rev()
                .copied()
                .filter(|(at, _)| *at < record)
                .collect::<Vec<_>>();
            assert_eq!(
                history
                    .resident_records_from(record, true)
                    .collect::<Vec<_>>(),
                after
            );
            assert_eq!(
                history
                    .resident_records_from(record, false)
                    .collect::<Vec<_>>(),
                before
            );
        }
    }

    #[test]
    fn pending_blocks_end_the_transcript_until_replaced() {
        let mut history = BlockHistory::from_record_window(4, 2, text_records(2..4), None);
        history.set_pending([text("pending a"), text("pending b")]);
        let pending = history.pending_ids().to_vec();
        assert_eq!(history.window(), [ids(2..4), pending.clone()].concat());

        let pushed = history.push(text("pushed"));
        assert_eq!(
            history.window(),
            [ids(2..4), vec![pushed], pending.clone()].concat()
        );
        assert_eq!(history.pending_ids(), pending);
        assert_eq!(history.last_transcript_block_id(), Some(pushed));
        assert_eq!(history.record_count(), 5);
        assert!(pending.iter().all(|id| !history.is_persisted_block(*id)));

        // Away from the end, the pending blocks wait in the tail and new
        // blocks still go before them.
        history.install_window(2..4, Vec::new(), None);
        let tail_push = history.push(text("tail push"));
        assert_eq!(history.window(), ids(2..4));
        assert_eq!(history.pending_ids(), pending);
        assert_eq!(history.last_transcript_block_id(), Some(tail_push));
        history.install_window(2..6, Vec::new(), None);
        assert_eq!(
            history.window(),
            [ids(2..4), vec![pushed, tail_push], pending].concat()
        );
        assert!(history.residence_is_consistent());

        history.set_pending([text("pending c")]);
        let replaced = history.pending_ids().to_vec();
        assert_eq!(replaced.len(), 1);
        assert_eq!(
            history.window(),
            [ids(2..4), vec![pushed, tail_push], replaced].concat()
        );
        history.set_pending([]);
        assert!(history.pending_ids().is_empty());
        assert_eq!(history.last_transcript_block_id(), Some(tail_push));
    }

    #[test]
    fn an_unsaved_block_goes_before_a_block_that_the_window_left() {
        let mut history = BlockHistory::from_record_window(6, 0, text_records(0..6), None);
        history.install_window(3..5, Vec::new(), None);
        let (first, second) = (BlockId::new(0), BlockId::new(1));
        let id = BlockId::new(9);
        let accepted = Some(BlockOrigin::Accepted);
        history.insert_copy(id, Some(first), text("accepted"), accepted);

        let order: Vec<_> = history.resident_blocks().map(|(_, id, _)| id).collect();
        assert_eq!(order[..3], [first, id, second]);
        assert!(history.residence_is_consistent());
    }

    #[test]
    fn installing_a_resident_range_without_records_narrows_the_window() {
        let mut history = BlockHistory::from_record_window(10, 2, text_records(2..10), None);

        history.install_window(6..10, Vec::new(), None);

        assert_eq!(history.window_start(), 6);
        assert_eq!(history.window(), ids(6..10));
        history.evict_outside_window(0..0);
        // The record above the window stays for the window's first gap.
        assert_eq!(history.offstage_block_count(), 1);
        assert!(history.contains(BlockId::new(5)));
        assert!(!history.contains(BlockId::new(4)));
    }

    #[test]
    fn the_first_window_block_gets_its_gap_from_the_record_above() {
        let mut records = text_records(0..4);
        let above = records.remove(1);
        let window = records.split_off(1);
        let history = BlockHistory::from_record_window(4, 2, window, Some(above));

        assert_eq!(history.window(), ids(2..4));
        assert_eq!(history.block_gap(0), 1);
        assert_eq!(history.offstage_block_count(), 1);

        let at_start = BlockHistory::from_record_window(4, 0, text_records(0..2), None);
        assert_eq!(at_start.block_gap(0), 0);
    }

    #[test]
    fn blocks_outside_the_window_stay_only_while_they_may_change() {
        let mut history = BlockHistory::from_record_window(10, 5, text_records(5..10), None);
        assert!(history.window_at_end());
        let streaming = history.push(Block::Text {
            content: "streaming".into(),
        });
        history.set_status(streaming, Status::Streaming);
        assert_eq!(history.record_index(streaming), Some(10));

        history.install_window(0..3, text_records(0..3), None);
        assert_eq!(history.window(), ids(0..3));
        assert!(!history.window_at_end());
        history.evict_outside_window(0..0);
        // The durable records left; the streaming block is not saved yet.
        assert_eq!(*history.tail, [streaming]);
        assert_eq!(history.record_index(streaming), Some(10));
        let late = history.push(Block::Text {
            content: "late".into(),
        });
        assert_eq!(*history.tail, [streaming, late]);
        assert!(history.window().iter().all(|id| *id != late));

        history.set_status(streaming, Status::Done);
        let changes = history.capture_records(None);
        assert_eq!(written(&changes), [(10, streaming), (11, late)]);
        history.acknowledge_records(changes.generation);
        history.evict_outside_window(0..0);
        // The last block of the transcript always stays.
        assert_eq!(*history.tail, [late]);

        history.install_window(9..12, text_records(9..12), None);
        assert_eq!(history.window(), [BlockId::new(9), streaming, late]);
        assert!(history.window_at_end());
        assert!(history.tail.is_empty());
    }

    #[test]
    fn window_moves_patch_its_edges() {
        let mut history = BlockHistory::from_record_window(10, 2, text_records(2..5), None);
        let revision = history.patch_revision();
        history.install_window(0..4, text_records(0..4), None);
        let operations = history
            .patches_since(revision)
            .unwrap()
            .flat_map(|patch| patch.operations.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            operations,
            [
                TranscriptPatchOperation::Remove {
                    id: BlockId::new(4),
                    index: 2,
                },
                TranscriptPatchOperation::Insert {
                    id: BlockId::new(0),
                    index: 0,
                },
                TranscriptPatchOperation::Insert {
                    id: BlockId::new(1),
                    index: 1,
                },
            ]
        );
        assert_eq!(history.window(), ids(0..4));
        // A running background call far back stays pinned at its record.
        history.install_window(6..8, text_records(6..8), None);
        history.evict_outside_window(0..0);
        assert_eq!(history.offstage_block_count(), 0);
        assert_eq!(history.block_at_record(6), Some(BlockId::new(6)));
        assert_eq!(history.block_at_record(1), None);
    }

    #[test]
    fn failed_captures_write_their_records_again() {
        let mut history = BlockHistory::new();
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
        let mut history = BlockHistory::new();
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
        let b = history.window()[1];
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

    fn pending_state() -> ToolState {
        ToolState {
            status: ToolStatus::Pending,
            elapsed: None,
            called_at_ms: None,
            elapsed_active: false,
            output: None,
            user_message: None,
            preview_output: None,
            in_background: false,
            background_outcome: None,
        }
    }

    #[test]
    fn tool_state_is_terminal_for_ok_err_denied_only() {
        for status in [ToolStatus::Ok, ToolStatus::Err, ToolStatus::Denied] {
            let s = ToolState {
                status,
                ..pending_state()
            };
            assert!(s.is_terminal());
        }
        assert!(!pending_state().is_terminal());
    }

    #[test]
    fn tool_presentation_revision_ignores_elapsed_and_persists() {
        let mut state = pending_state();
        state.output = Some(Box::new(ToolOutput {
            content: "visible output".repeat(4_096).into(),
            is_error: false,
            metadata: Some(serde_json::json!({ "payload": "metadata".repeat(4_096) })),
            content_fields: Vec::new(),
        }));
        let mut history = BlockHistory::new();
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
            .expect("persisted tool record")
            .record;
        assert_eq!(record.tool_render_revision, updated_revision);
        let row = transcript_block_row_with_block_idx(0, id.get(), &record).unwrap();
        let loaded = TranscriptBlockRecordWithId::try_from(row).unwrap();
        assert_eq!(loaded.record.tool_render_revision, updated_revision);
        assert_eq!(loaded.record.tool_state, record.tool_state);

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
        let mut history = BlockHistory::new();
        let id = history.push_with_state(
            Block::ToolCall {
                call_id: "call-1".into(),
                name: "bash".into(),
                summary: protocol::StyledLines::default(),
                args: HashMap::new().into(),
            },
            ToolState {
                called_at_ms: Some(1_000),
                ..pending_state()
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
    fn tool_presentation_revision_tracks_structural_state_not_payload_appends() {
        let mut history = BlockHistory::new();
        let id = history.push_with_state(
            Block::ToolCall {
                call_id: "call-1".into(),
                name: "bash".into(),
                summary: protocol::StyledLines::default(),
                args: HashMap::new().into(),
            },
            pending_state(),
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
        let mut history = BlockHistory::new();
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
        let history = BlockHistory::new();
        assert_eq!(history.content_hash(BlockId(9999)), 0);
        assert_eq!(history.status(BlockId(9999)), None);
    }

    #[test]
    #[should_panic(expected = "status can only change on a resident transcript block")]
    fn set_status_rejects_missing_blocks() {
        let mut history = BlockHistory::new();
        history.set_status(BlockId(9999), Status::Streaming);
    }

    #[test]
    fn set_status_streaming_then_done_pushes_finished_block() {
        let mut history = BlockHistory::new();
        let id = history.push(Block::Text {
            content: "x".into(),
        });
        history.set_status(id, Status::Streaming);
        assert_eq!(history.status(id), Some(Status::Streaming));
        history.set_status(id, Status::Done);
        assert_eq!(history.status(id), Some(Status::Done));
        assert!(history.finished_blocks.contains(&id));
    }

    #[test]
    fn set_status_done_without_prior_streaming_does_not_push_finished() {
        let mut history = BlockHistory::new();
        let id = history.push(Block::Text {
            content: "x".into(),
        });
        history.set_status(id, Status::Done);
        assert!(!history.finished_blocks.contains(&id));
    }

    #[test]
    fn metadata_updates_preserve_other_block_metadata() {
        let mut history = BlockHistory::new();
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
        let mut history = BlockHistory::new();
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
        let mut history = BlockHistory::new();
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
        let mut history = BlockHistory::new();
        let id = history.push(Block::Text {
            content: "a".into(),
        });
        history.push(Block::Text {
            content: "b".into(),
        });
        history.set_status(id, Status::Streaming);
        let g = history.generation();
        history.clear();
        assert!(history.window().is_empty());
        assert_eq!(history.next_id, 0);
        assert!(history.entries.is_empty());
        assert!(history.tool_states.is_empty());
        assert_ne!(history.generation(), g);
    }

    #[test]
    fn truncate_drops_tail_and_gcs_tool_states() {
        let mut history = BlockHistory::new();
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
            pending_state(),
        );
        history.push(Block::Text {
            content: "c".into(),
        });
        assert_eq!(history.window().len(), 3);
        assert!(history.tool_states.contains_key(&tool_id));
        // Truncate to before the ToolCall - the tool_state entry should be GC'd.
        history.truncate_records(1);
        assert_eq!(history.window().len(), 1);
        assert!(!history.tool_states.contains_key(&tool_id));
    }

    #[test]
    fn truncate_user_tail_invalidates_navigation() {
        let mut history = BlockHistory::new();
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
        let mut history = BlockHistory::new();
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
        let mut history = BlockHistory::new();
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
        assert_eq!(history.persisted_block_count(), 1);
        assert!(!history.is_persisted_block(accepted));
        assert_eq!(history.block_records().len(), 1);
        let generation = history.generation();
        let navigation = history.navigation_generation();
        assert!(history.promote_accepted(accepted, 3));
        assert_ne!(history.generation(), generation);
        assert_ne!(history.navigation_generation(), navigation);
        assert_eq!(history.window(), vec![accepted, callback]);
        assert_eq!(history.persisted_block_count(), 2);
        assert!(history.is_persisted_block(accepted));
        assert_eq!(history.block_records().len(), 2);
        assert!(!history.promote_accepted(accepted, 4));
        assert!(!history.remove_accepted(accepted));
        assert!(!history.remove_submitted_user(accepted, 4));
        assert!(!history.remove_submitted_user(callback, 3));
        assert!(history.remove_submitted_user(accepted, 3));
        assert_eq!(history.window(), vec![callback]);
        assert_eq!(history.persisted_block_count(), 1);
        assert_eq!(history.block_records().len(), 1);
    }

    #[test]
    fn following_blocks_reuse_no_stored_id() {
        let text = |text: &str| Block::Text {
            content: text.into(),
        };
        let mut history = BlockHistory::new();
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
    fn remove_block_gcs_tool_state() {
        let mut history = BlockHistory::new();
        let tool_id = history.push_with_state(
            Block::ToolCall {
                call_id: "tc1".into(),
                name: "x".into(),
                summary: "s".into(),
                args: HashMap::new().into(),
            },
            pending_state(),
        );
        assert!(history.tool_states.contains_key(&tool_id));

        history.remove_block(tool_id);
        assert!(history.window().is_empty());
        assert!(!history.tool_states.contains_key(&tool_id));
    }

    #[test]
    fn truncate_past_end_is_noop() {
        let mut history = BlockHistory::new();
        history.push(Block::Text {
            content: "a".into(),
        });
        let g = history.generation();
        history.truncate_records(99);
        assert_eq!(history.window().len(), 1);
        assert_eq!(history.generation(), g);
    }

    #[test]
    fn block_gap_is_zero_for_first_block() {
        let mut history = BlockHistory::new();
        history.push(Block::Text {
            content: "a".into(),
        });
        assert_eq!(history.block_gap(0), 0);
    }

    #[test]
    fn block_gap_consults_gap_between_for_subsequent_blocks() {
        let mut history = BlockHistory::new();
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
        let mut history = BlockHistory::new();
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
