//! A session that runs one message for the process around it, such as
//! `smelt --headless`, and ends with it.

use super::turn::TurnEnd;
use super::Session;
use protocol::session::{Actor, EndedHow};
use protocol::EngineEvent;
use smelt_core::part::Part;
use smelt_core::signals::NoticeEvent;
use smelt_lifecycle::exit::ExitStatus;
use tokio::sync::mpsc::UnboundedSender;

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
}

impl Once {
    pub(super) fn new(reports: UnboundedSender<Report>) -> Self {
        Self { reports }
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

    /// Runs the message that the session is there for. Commands of the prompt
    /// are refused, so that the model does not get them as text.
    pub(super) fn run_once(&mut self, message: String) {
        let line = smelt_buffer::text::trim_whitespace(&message);
        if line.starts_with('!') || smelt_core::commands::command_name(line).is_some() {
            self.notify_error(format!("\"{line}\" requires interactive mode"));
        } else {
            if self.conversation.is_saved() {
                let id = self.conversation.id().to_owned();
                self.report(|| Report::Session(id));
            }
            self.submit_message(message);
        }
    }

    /// Ends the session with the turn of its message.
    pub(super) fn end_once(&mut self, end: &TurnEnd) {
        if self.lifetime.once.is_none() || self.quit_is_pending() {
            return;
        }
        let (code, how) = match end {
            TurnEnd::Complete => (0, EndedHow::Finished),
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
            let by = Actor::Program;
            self.request_quit(EndedHow::Stopped { by }, quits_with(INTERRUPTED));
        }
    }
}
