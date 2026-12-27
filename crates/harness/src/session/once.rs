//! A session that runs one message for the process around it, such as
//! `smelt --headless`, and ends with it.

use super::turn::TurnEnd;
use super::{Event, Session};
use protocol::session::{Actor, EndedHow};
use protocol::EngineEvent;
use smelt_core::part::Part;
use smelt_core::signals::NoticeEvent;
use smelt_lifecycle::exit::ExitStatus;
use smelt_tools::workspace::{ProcessKind, ProcessOutput, ProcessSpec};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::task::AbortOnDropHandle;

/// What the process hears of the session, in order. The end of the session
/// closes the channel.
pub enum Report {
    /// The ID of the session, which is saved.
    Session(String),
    /// What the agent did.
    Event(Box<EngineEvent>),
    Notice(NoticeEvent),
}

const FAILED: i32 = 1;
const TURN_FAILED: i32 = 3;
const INTERRUPTED: i32 = 130;

pub(super) struct Once {
    reports: UnboundedSender<Report>,
    /// Runs the message, if it is a shell command.
    shell: Option<AbortOnDropHandle<()>>,
}

impl Once {
    pub(super) fn new(reports: UnboundedSender<Report>) -> Self {
        Self {
            reports,
            shell: None,
        }
    }

    pub(super) fn runs_shell(&self) -> bool {
        self.shell.is_some()
    }
}

fn quits_with(code: i32) -> Option<ExitStatus> {
    Some(ExitStatus {
        code,
        message: None,
    })
}

/// `event` as whoever watches the agent sees it: without what passes only
/// between the engine and its host.
fn shown(event: &EngineEvent) -> Option<&EngineEvent> {
    match event {
        EngineEvent::NativeSessionEvent { event, .. } => shown(event),
        EngineEvent::AgentOutput { event: output, .. } => shown(output).map(|_| event),
        EngineEvent::Ready
        | EngineEvent::ToolDispatch { .. }
        | EngineEvent::ToolEvaluationRequest { .. }
        | EngineEvent::ToolExecutionCancelled { .. }
        | EngineEvent::RequestPermission { .. } => None,
        event => Some(event),
    }
}

impl Session {
    fn report(&self, report: impl FnOnce() -> Report) {
        if let Some(once) = &self.lifetime.once {
            let _ = once.reports.send(report());
        }
    }

    pub(super) fn report_event(&self, event: &EngineEvent) {
        if let Some(event) = shown(event) {
            self.report(|| Report::Event(Box::new(event.clone())));
        }
    }

    pub(super) fn report_notice(&self, notice: &NoticeEvent) {
        self.report(|| Report::Notice(notice.clone()));
    }

    /// Runs the message that the session is there for: a prompt, or a shell
    /// command after `!`.
    pub(super) fn run_once(&mut self, message: String) {
        let line = smelt_buffer::text::trim_whitespace(&message);
        if let Some(command) = line.strip_prefix('!') {
            self.run_shell_once(smelt_buffer::text::trim_whitespace(command).to_owned());
        } else if smelt_core::commands::command_name(line).is_some() {
            self.notify_error(format!("\"{line}\" requires interactive mode"));
        } else {
            if self.conversation.is_saved() {
                let id = self.conversation.id().to_owned();
                self.report(|| Report::Session(id));
            }
            self.submit_message(message);
        }
    }

    /// The command writes to the output of the process, and ends it with its
    /// own code.
    fn run_shell_once(&mut self, command: String) {
        if command.is_empty() {
            self.request_quit(EndedHow::Done, None);
            return;
        }
        let workspace = self.core.workspace.clone();
        let mut spec = ProcessSpec::new("sh", self.core.env.cwd(), ProcessKind::Task);
        spec.args = vec!["-c".into(), command];
        let events = self.platform.event_sender();
        let run = tokio::spawn(async move {
            let ran = smelt_tools::process::run_task(
                workspace.as_ref(),
                spec,
                |pipe| forward(pipe, tokio::io::stdout()),
                |pipe| forward(pipe, tokio::io::stderr()),
            );
            let status = match ran.await {
                Ok((code, (), ())) => ExitStatus {
                    code: code.unwrap_or(FAILED),
                    message: None,
                },
                Err(error) => ExitStatus::failure(format!("error: {error}")),
            };
            let _ = events.send(Event::ShellEnded(status));
        });
        if let Some(once) = &mut self.lifetime.once {
            once.shell = Some(AbortOnDropHandle::new(run));
        }
    }

    /// Ends the session with the turn of its message.
    pub(super) fn end_once(&mut self, end: &TurnEnd) {
        if self.lifetime.once.is_none() || self.quit_is_pending() {
            return;
        }
        let (code, how) = match end {
            TurnEnd::Complete => (0, EndedHow::Done),
            TurnEnd::Cancelled { by } => {
                let by = by.clone().unwrap_or(Actor::Itself);
                (INTERRUPTED, EndedHow::Stopped { by })
            }
            TurnEnd::NotStarted => (FAILED, EndedHow::Failed),
            TurnEnd::Errored { .. } => (TURN_FAILED, EndedHow::Failed),
        };
        self.request_quit(how, quits_with(code));
    }

    /// The message came to nothing, as a notice told.
    pub(super) fn fail_once(&mut self) {
        self.request_quit(EndedHow::Failed, quits_with(FAILED));
    }

    /// A signal ends the session before its message was dealt with.
    pub(super) fn interrupt_once(&mut self) {
        if self.lifetime.once.is_some() {
            self.request_quit(EndedHow::Signal, quits_with(INTERRUPTED));
        }
    }
}

async fn forward(
    mut pipe: ProcessOutput,
    mut output: impl AsyncWrite + Unpin,
) -> std::io::Result<()> {
    tokio::io::copy(&mut pipe, &mut output).await?;
    output.flush().await
}
