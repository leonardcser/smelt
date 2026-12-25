use super::prompt_runtime::PendingPromptRecovery;
use crate::input::{PromptReplay, PromptState, PromptSubmission};
use protocol::Content;
use smelt_core::host::TurnReply;
use smelt_harness::session_host::schedule::{Literal, SessionInput};
use smelt_kernel::queue::InputQueue;
pub(crate) use smelt_kernel::queue::QueueStage;
#[cfg(any(test, feature = "harness"))]
pub(crate) use smelt_kernel::queue::MAX_QUEUED_MESSAGES;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(crate) struct QueuedRow {
    pub(crate) stage: QueueStage,
    pub(crate) text: String,
}

pub(crate) enum InputSource {
    Prompt(Option<protocol::history::ImagePlacement>),
    Literal(Option<TurnReply>),
}

pub(crate) enum QueuedTurnOptions {
    Default,
    CustomCommand { scope: Box<super::CommandScope> },
}

pub struct QueuedRequest {
    pub(crate) display: String,
    pub(crate) content: Content,
    pub(crate) sent_at_ms: u64,
    pub(crate) turn_options: QueuedTurnOptions,
    replay: Option<PromptReplay>,
}

impl QueuedRequest {
    pub(crate) fn image_placement(&self) -> Option<protocol::history::ImagePlacement> {
        self.replay.as_ref().map(PromptReplay::image_placement)
    }

    pub(crate) fn prompt(display: impl Into<String>, content: Content, sent_at_ms: u64) -> Self {
        assert_eq!(
            content.image_count(),
            0,
            "image requests require prompt replay"
        );
        Self {
            display: display.into(),
            content,
            sent_at_ms,
            turn_options: QueuedTurnOptions::Default,
            replay: None,
        }
    }
}

/// A custom command whose prompt is still being read and expanded.
#[derive(Clone)]
pub struct PreparingCommand {
    pub(crate) display: String,
    pub(crate) sent_at_ms: u64,
    /// Identifies the preparation, and cancels it.
    pub(crate) preparation: CancellationToken,
}

impl PreparingCommand {
    pub(super) fn prompt_recovery(&self, from_queue: bool) -> PendingPromptRecovery {
        PendingPromptRecovery::for_request(display_replay(&self.display), from_queue)
    }
}

pub enum QueuedInput {
    Literal(Literal),
    Request(Box<QueuedRequest>),
    PreparingCommand(PreparingCommand),
    Command {
        display: String,
        line: String,
        sent_at_ms: u64,
    },
    Delivery(protocol::HistoryNote),
}

impl QueuedInput {
    pub(crate) fn request(display: impl Into<String>, content: Content, sent_at_ms: u64) -> Self {
        QueuedInput::Request(Box::new(QueuedRequest::prompt(
            display, content, sent_at_ms,
        )))
    }

    pub(crate) fn from_prompt(submission: PromptSubmission, sent_at_ms: u64) -> Self {
        let request = QueuedRequest {
            display: submission.display,
            content: submission.content,
            sent_at_ms,
            turn_options: QueuedTurnOptions::Default,
            replay: submission.replay,
        };
        if request.content.image_count() > 0 {
            let replay = request
                .replay
                .as_ref()
                .expect("image requests require prompt replay");
            assert_eq!(
                replay
                    .source
                    .matches(crate::input::ATTACHMENT_MARKER)
                    .count(),
                replay.attachments.len()
            );
            assert_eq!(replay.attachments.len(), replay.image_indices.len());
            assert!(replay
                .image_indices
                .iter()
                .all(|&index| index < request.content.image_count()));
        }
        Self::Request(Box::new(request))
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn request_from_text(
        display: impl Into<String>,
        text: impl Into<String>,
        sent_at_ms: u64,
    ) -> Self {
        QueuedInput::request(display, Content::text(text.into()), sent_at_ms)
    }

    pub(crate) fn custom_command_request(
        command: super::custom_commands::CustomCommand,
        sent_at_ms: u64,
    ) -> Self {
        let (display, body, scope) = command.into_turn_parts();
        QueuedInput::Request(Box::new(QueuedRequest {
            display,
            content: Content::text(body),
            sent_at_ms,
            turn_options: QueuedTurnOptions::CustomCommand {
                scope: Box::new(scope),
            },
            replay: None,
        }))
    }

    pub(crate) fn command(line: impl Into<String>, sent_at_ms: u64) -> Self {
        let line = line.into();
        let display = if line.starts_with('/') {
            line.clone()
        } else {
            format!("/{line}")
        };
        QueuedInput::Command {
            display,
            line,
            sent_at_ms,
        }
    }

    pub(crate) fn display(&self) -> String {
        match self {
            QueuedInput::Request(req) => req.display.clone(),
            Self::Literal(literal) => literal.content.text_content().into_owned(),
            Self::Command { display, .. }
            | Self::PreparingCommand(PreparingCommand { display, .. }) => display.clone(),
            QueuedInput::Delivery(note) => note.text().to_string(),
        }
    }

    pub(crate) fn sent_at_ms(&self) -> Option<u64> {
        match self {
            Self::Request(req) => Some(req.sent_at_ms),
            Self::Literal(literal) => Some(literal.sent_at_ms),
            Self::Command { sent_at_ms, .. }
            | Self::PreparingCommand(PreparingCommand { sent_at_ms, .. }) => Some(*sent_at_ms),
            Self::Delivery(_) => None,
        }
    }
}

impl smelt_kernel::queue::QueueInput for QueuedInput {
    fn is_ready(&self) -> bool {
        !matches!(self, Self::PreparingCommand(_))
    }

    fn can_queue_for_request(&self) -> bool {
        match self {
            Self::Literal(literal) => literal.reply.is_none(),
            Self::Request(_) | Self::Command { .. } | Self::PreparingCommand { .. } => true,
            Self::Delivery(_) => false,
        }
    }

    fn steer_input(&self) -> Option<protocol::StartTurnInput> {
        let input = match self {
            QueuedInput::Request(req) if self.is_command() => {
                protocol::StartTurnInput::user_command(req.content.clone(), req.display.clone())
            }
            QueuedInput::Request(req) if req.content.image_count() > 0 => {
                protocol::StartTurnInput::user_with_display(
                    req.content.clone(),
                    req.display.clone(),
                )
                .with_image_placement(req.image_placement())
            }
            QueuedInput::Request(req) => protocol::StartTurnInput::user(req.content.clone()),
            Self::Literal(literal) => protocol::StartTurnInput::user(literal.content.clone()),
            QueuedInput::Command { display, line, .. } => {
                protocol::StartTurnInput::user_command(Content::text(line.clone()), display.clone())
            }
            Self::PreparingCommand(_) | Self::Delivery(_) => return None,
        };
        if input.provider_content().is_empty() {
            return None;
        }
        Some(input.with_sent_at_ms(self.sent_at_ms()?))
    }

    fn returns_to_user(&self) -> bool {
        !matches!(self, Self::Literal(_) | Self::Delivery(_))
    }
}

impl From<Literal> for QueuedInput {
    fn from(literal: Literal) -> Self {
        Self::Literal(literal)
    }
}

impl SessionInput for QueuedInput {
    fn reply(&self) -> Option<&TurnReply> {
        match self {
            Self::Literal(literal) => literal.reply.as_ref(),
            _ => None,
        }
    }

    fn text(&self) -> String {
        self.display()
    }

    fn sent_at_ms(&self) -> Option<u64> {
        self.sent_at_ms()
    }

    const KEPT: bool = true;

    fn save(&self) -> Option<serde_json::Value> {
        serde_json::to_value(Saved::from(self)).ok()
    }

    fn restore(saved: serde_json::Value, reply: TurnReply) -> Option<Self> {
        let saved: Saved = serde_json::from_value(saved).ok()?;
        Some(saved.into_input(reply))
    }
}

/// An input as its session keeps it for a later process.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Saved {
    Literal {
        content: Content,
        sent_at_ms: u64,
        /// It starts a turn of its own.
        turn: bool,
    },
    Request {
        display: String,
        content: Content,
        sent_at_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<Box<super::CommandScope>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        images: Option<protocol::history::ImagePlacement>,
    },
    Command {
        display: String,
        line: String,
        sent_at_ms: u64,
    },
    Delivery {
        note: protocol::HistoryNote,
    },
}

impl From<&QueuedInput> for Saved {
    fn from(input: &QueuedInput) -> Self {
        match input {
            QueuedInput::Literal(literal) => Self::Literal {
                content: literal.content.clone(),
                sent_at_ms: literal.sent_at_ms,
                turn: literal.reply.is_some(),
            },
            QueuedInput::Request(request) => Self::Request {
                display: request.display.clone(),
                content: request.content.clone(),
                sent_at_ms: request.sent_at_ms,
                command: match &request.turn_options {
                    QueuedTurnOptions::Default => None,
                    QueuedTurnOptions::CustomCommand { scope } => Some(scope.clone()),
                },
                images: request.image_placement(),
            },
            // The later process prepares it again.
            QueuedInput::PreparingCommand(command) => Self::Command {
                display: command.display.clone(),
                line: command.display.clone(),
                sent_at_ms: command.sent_at_ms,
            },
            QueuedInput::Command {
                display,
                line,
                sent_at_ms,
            } => Self::Command {
                display: display.clone(),
                line: line.clone(),
                sent_at_ms: *sent_at_ms,
            },
            QueuedInput::Delivery(note) => Self::Delivery { note: note.clone() },
        }
    }
}

impl Saved {
    fn into_input(self, reply: TurnReply) -> QueuedInput {
        match self {
            Self::Literal {
                content,
                sent_at_ms,
                turn,
            } => QueuedInput::Literal(Literal {
                content,
                sent_at_ms,
                reply: turn.then_some(reply),
            }),
            Self::Request {
                display,
                content,
                sent_at_ms,
                command,
                images,
            } => {
                let replay = images.map(|placement| {
                    let image_indices = placement.image_indices.clone();
                    let images = content.images();
                    let images = images.map(|(label, url)| (label.to_owned(), url.to_owned()));
                    let text =
                        crate::input::rewound(display.clone(), images.collect(), Some(placement));
                    let (source, attachments) = text.into_parts();
                    PromptReplay {
                        source,
                        attachments,
                        image_indices,
                    }
                });
                QueuedInput::Request(Box::new(QueuedRequest {
                    display,
                    content,
                    sent_at_ms,
                    turn_options: match command {
                        None => QueuedTurnOptions::Default,
                        Some(scope) => QueuedTurnOptions::CustomCommand { scope },
                    },
                    replay,
                }))
            }
            Self::Command {
                display,
                line,
                sent_at_ms,
            } => QueuedInput::Command {
                display,
                line,
                sent_at_ms,
            },
            Self::Delivery { note } => QueuedInput::Delivery(note),
        }
    }
}

impl QueuedInput {
    pub(crate) fn is_command(&self) -> bool {
        matches!(self, Self::Command { .. } | Self::PreparingCommand(_))
            || matches!(
                self,
                QueuedInput::Request(req)
                    if matches!(&req.turn_options, QueuedTurnOptions::CustomCommand { .. })
            )
    }

    pub(crate) fn into_prompt_replay(self) -> PromptReplay {
        match self {
            Self::Request(req) => req.replay.unwrap_or_else(|| display_replay(&req.display)),
            _ => display_replay(&self.display()),
        }
    }
}

fn display_replay(display: &str) -> PromptReplay {
    PromptReplay {
        source: PromptState::strip_attachment_markers(display),
        attachments: Vec::new(),
        image_indices: Vec::new(),
    }
}

impl super::TuiApp {
    pub(crate) fn queue(&self) -> &InputQueue<QueuedInput> {
        &self.conversation.runtime.queue
    }

    pub(crate) fn queue_mut(&mut self) -> &mut InputQueue<QueuedInput> {
        &mut self.conversation.runtime.queue
    }

    /// Changes whenever [`Self::queued_rows`] do.
    pub(crate) fn queue_revision(&self) -> u64 {
        match self.viewer() {
            Some(viewer) => viewer.queue_revision(),
            None => self.queue().revision(),
        }
    }

    /// What waits in the session shown, which another process may run.
    pub(crate) fn queued_rows(&self) -> Vec<QueuedRow> {
        if let Some(viewer) = self.viewer() {
            return viewer.queued_rows();
        }
        self.queue()
            .pending()
            .map(|(stage, input)| QueuedRow {
                stage,
                text: input.display(),
            })
            .collect()
    }

    /// Replaces the preparing command `preparation` with its expansion, or
    /// drops it. Returns whether it was queued.
    pub(super) fn finish_queued_command(
        &mut self,
        preparation: &CancellationToken,
        mut command: Option<super::custom_commands::CustomCommand>,
    ) -> bool {
        let mut found = false;
        self.queue_mut().update_preparing(|queued| {
            let QueuedInput::PreparingCommand(preparing) = queued else {
                return true;
            };
            if preparing.preparation != *preparation {
                return true;
            }
            found = true;
            let Some(command) = command.take() else {
                return false;
            };
            *queued = QueuedInput::custom_command_request(command, preparing.sent_at_ms);
            true
        });
        found
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn queued_texts(&self) -> Vec<String> {
        self.queued_rows().into_iter().map(|row| row.text).collect()
    }
}
