use crate::transcript::RESIDENT_BYTES;
use smelt_core::part::Part;
use smelt_core::signals::NotificationOperation;
use smelt_session::latest_work::LatestWork;
use smelt_transcript::transcript_model::BlockHistory;
use std::thread;

/// What a stored session shows.
pub(crate) enum StoredTranscript {
    /// A window of the records saved with it.
    Records(Box<BlockHistory>),
    /// The session with its history, when a frontend without a transcript saved
    /// it. Lua words its tool calls, so the app builds the transcript.
    History(Box<smelt_session::Session>),
}

/// A stored session, read and ready to open. Its history stays in the store.
pub(super) struct PreparedSessionLoad {
    pub(super) session: smelt_session::Session,
    pub(super) projects: smelt_core::projects::SavedProjects,
    pub(super) history: smelt_session::history::SessionHistory,
    pub(super) head: smelt_store::StoreHead,
    pub(super) transcript: StoredTranscript,
}

pub(super) fn prepare_session_load(
    sessions: &smelt_session::SessionStorage,
    id: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<PreparedSessionLoad, String> {
    let _perf = smelt_perf::perf::begin("session:resume:prepare");
    let resume = sessions
        .load_resume(id, RESIDENT_BYTES)
        .map_err(|error| format!("failed to load session: {error}"))?;
    if cancelled() {
        return Err("session load cancelled".into());
    }
    let history = resume.history();
    let smelt_session::SessionStoreResume {
        session,
        head,
        transcript_tail,
        ..
    } = resume;
    let transcript = if head.transcript_record_count.get() > 0 {
        let tail =
            BlockHistory::from_stored(head.transcript_record_count.as_usize(), transcript_tail)
                .map_err(|error| {
                    format!("failed to read the transcript of session {id:?}: {error}")
                })?;
        StoredTranscript::Records(Box::new(tail))
    } else if head.history_len.get() > 0 {
        let mut unrecorded = session.clone();
        unrecorded.history = history.range(0..head.history_len.as_usize())?;
        StoredTranscript::History(Box::new(unrecorded))
    } else {
        StoredTranscript::Records(Box::default())
    };
    Ok(PreparedSessionLoad {
        projects: smelt_core::projects::SavedProjects::find(&session.projects),
        session,
        history,
        head,
        transcript,
    })
}

pub(super) struct RecoveredSession {
    prepared: PreparedSessionLoad,
    writer: smelt_store::SessionWriter,
}

#[cfg(any(test, feature = "harness"))]
#[derive(Debug, PartialEq, Eq)]
pub enum OwnershipRecoveryEvent {
    Waiting,
    Ready,
    Stopped,
}

#[derive(Default)]
pub(super) struct OwnershipRecovery {
    work: LatestWork,
    result: Option<std::sync::mpsc::Receiver<Result<RecoveredSession, String>>>,
    #[cfg(any(test, feature = "harness"))]
    observer: Option<std::sync::mpsc::Receiver<OwnershipRecoveryEvent>>,
}

impl OwnershipRecovery {
    pub(super) fn request(
        &mut self,
        sessions: smelt_session::SessionStorage,
        id: String,
        events: tokio::sync::mpsc::UnboundedSender<super::Event>,
    ) -> Result<(), String> {
        self.cancel();
        let (send, receive) = std::sync::mpsc::channel();
        #[cfg(any(test, feature = "harness"))]
        let (observe, observer) = std::sync::mpsc::channel();
        self.work.start(move |token| {
            let cancelled = || token.cancelled();
            let outcome = (|| {
                while !cancelled() {
                    match sessions.store().writer(&id) {
                        Ok(writer) => {
                            let prepared = prepare_session_load(&sessions, &id, &cancelled)?;
                            return Ok(RecoveredSession { prepared, writer });
                        }
                        Err(smelt_store::StoreError::Owned { .. }) => {
                            #[cfg(any(test, feature = "harness"))]
                            let _ = observe.send(OwnershipRecoveryEvent::Waiting);
                            thread::sleep(std::time::Duration::from_millis(250));
                        }
                        Err(error) => return Err(format!("recover session writer: {error}")),
                    }
                }
                Err("session ownership recovery cancelled".into())
            })();
            if !cancelled() && send.send(outcome).is_ok() {
                #[cfg(any(test, feature = "harness"))]
                let _ = observe.send(OwnershipRecoveryEvent::Ready);
                let _ = events.send(super::Event::OwnershipRecoveryReady);
            }
            #[cfg(any(test, feature = "harness"))]
            let _ = observe.send(OwnershipRecoveryEvent::Stopped);
        })?;
        self.result = Some(receive);
        #[cfg(any(test, feature = "harness"))]
        {
            self.observer = Some(observer);
        }
        Ok(())
    }

    pub(super) fn cancel(&mut self) {
        self.work.cancel();
        self.result = None;
    }

    pub(super) fn take_result(&mut self) -> Option<Result<RecoveredSession, String>> {
        let result = match self.result.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("session ownership recovery stopped unexpectedly".into())
            }
        };
        self.result = None;
        Some(result)
    }

    #[cfg(any(test, feature = "harness"))]
    pub(super) fn take_observer(&mut self) -> std::sync::mpsc::Receiver<OwnershipRecoveryEvent> {
        self.observer.take().expect("ownership recovery observer")
    }
}

impl super::Session {
    /// Goes on with the saved session `id`. Without it, a session that nobody
    /// sees has nothing to run for.
    pub fn resume(&mut self, id: &str) {
        match prepare_session_load(&self.core.sessions, id, &|| false) {
            Ok(prepared) => self.open_loaded(prepared, None),
            Err(error) => {
                self.end_unseen(&error);
                self.announce_session();
                self.notify_operation_error_sticky(NotificationOperation::SessionLoad, error);
            }
        }
    }

    pub fn poll_ownership_recovery(&mut self) {
        let Some(outcome) = self.conversation.take_ownership_recovery() else {
            return;
        };
        match outcome {
            Ok(_) if self.session_document_has_unflushed_work() => {
                let reason = "it has changes this window could not save";
                self.conversation.mark_read_only(reason.into());
                self.notify_session_error_sticky(format!(
                    "session stays read-only: {reason}; /fork keeps them in a new session"
                ));
            }
            Ok(recovered) => {
                self.invalidate_notices(smelt_core::signals::NoticeInvalidation::Session);
                self.open_loaded(recovered.prepared, Some(recovered.writer));
            }
            Err(error) => {
                self.conversation.mark_read_only(error.clone());
                self.notify_session_error_sticky(error);
            }
        }
    }
}
