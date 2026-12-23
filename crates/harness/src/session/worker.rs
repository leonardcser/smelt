//! A supervised session without a terminal. It lives until something
//! stops it or it stays idle for too long, whichever controllers come and go.
use super::work::Work;
use super::{Session, SessionEvent, SessionEvents, SessionHandle};
use crate::control::{Access, Endpoint};
use crate::session_host::SessionFrontend;
use smelt_control::public_status::StatusPublisher;
use smelt_core::host::TurnReply;
use std::sync::Arc;
use std::time::Duration;

impl Session {
    /// Returns the session to restart, when a controller asked for that.
    pub async fn run_worker(
        mut self,
        handle: SessionHandle,
        mut events: SessionEvents,
        resume: Option<String>,
        prompt: Option<String>,
        stop: Arc<tokio::sync::Notify>,
        idle_exit: Option<Duration>,
    ) -> Result<Option<(String, smelt_core::RuntimeState)>, String> {
        if let Some(id) = resume {
            self.open(super::Open::Resume(id)).await?;
        }
        self.idle_exit = idle_exit;
        let approver = self.core.config.settings.control_approver.clone();
        Endpoint::sync(
            &mut self.runtime.control,
            Some(Access::Control { approver }),
        )?;
        self.publisher = Some(StatusPublisher::new().map_err(|e| e.to_string())?);
        if let Some(text) = prompt {
            self.runtime.queue.push_turn(Work::Prompt {
                prompt: protocol::Content::text(text).into(),
                reply: Some(TurnReply::default()),
                from_client: true,
            });
        }
        self.publish_status()?;
        let deny_unattended = self.core.config.settings.control_approver.is_empty();
        let observe = async move {
            loop {
                tokio::select! {
                    _ = stop.notified() => break,
                    event = events.next() => match event {
                        None => break,
                        Some(SessionEvent::Notice { body, .. }) => eprintln!("{body}"),
                        Some(SessionEvent::Output(protocol::EngineEvent::Turn(protocol::TurnEvent::TurnError {message,..}))) => eprintln!("turn failed: {message}"),
                        Some(SessionEvent::Approval(request)) if deny_unattended => handle.answer(request.request_id, super::Approval::denied("no approver configured")),
                        _ => {}
                    }
                }
            }
            drop(handle);
        };
        let (closed, ()) = tokio::join!(self.serve_until_closed(), observe);
        closed
    }

    pub(super) fn publish_status(&mut self) -> Result<(), String> {
        if self.publisher.is_none() {
            return Ok(());
        }
        let report = self.status_report();
        let publisher = self.publisher.as_mut().expect("checked above");
        publisher
            .publish(report)
            .map_err(|e| format!("session status: {e}"))
    }
}
