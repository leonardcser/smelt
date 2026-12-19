use super::prompt_runtime::PendingPromptRecovery;
use crate::input::{PromptReplay, PromptState, PromptSubmission};
use protocol::Content;
pub(crate) use smelt_harness::queue::QueueStage;
#[cfg(any(test, feature = "harness"))]
pub(crate) use smelt_harness::queue::MAX_QUEUED_MESSAGES;
use tokio_util::sync::CancellationToken;

pub(crate) struct QueuedRow {
    pub(crate) stage: QueueStage,
    pub(crate) text: String,
}

#[derive(Clone)]
pub(crate) enum QueuedTurnOptions {
    Default,
    CustomCommand { scope: Box<super::CommandScope> },
}

#[derive(Clone)]
pub(crate) struct QueuedRequest {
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
pub(crate) struct PreparingCommand {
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

#[derive(Clone)]
pub(crate) enum QueuedInput {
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
            Self::Command { display, .. }
            | Self::PreparingCommand(PreparingCommand { display, .. }) => display.clone(),
            QueuedInput::Delivery(note) => note.text().to_string(),
        }
    }

    pub(crate) fn sent_at_ms(&self) -> Option<u64> {
        match self {
            Self::Request(req) => Some(req.sent_at_ms),
            Self::Command { sent_at_ms, .. }
            | Self::PreparingCommand(PreparingCommand { sent_at_ms, .. }) => Some(*sent_at_ms),
            Self::Delivery(_) => None,
        }
    }
}

impl smelt_harness::queue::QueueInput for QueuedInput {
    fn is_ready(&self) -> bool {
        !matches!(self, Self::PreparingCommand(_))
    }

    fn can_queue_for_request(&self) -> bool {
        !matches!(self, Self::Delivery(_))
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
