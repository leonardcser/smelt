//! An open session: its document and the writer that saves it.

use std::sync::Arc;

use super::document::{RecordLog, RuntimeSessionMetadata, SessionDocument};
use super::writer::{
    ClosePolicy, PendingPersistenceClose, PersistenceCause, PersistenceFailureClass,
    PersistenceFlushOutcome, PersistenceStatus, SessionSaver,
};
use super::{Session, SessionPersistence, SessionStorage};

/// Whether this process may write the session.
#[derive(Clone, Debug)]
pub enum SessionAccess {
    Opening,
    WaitingForOwnership,
    Owned,
    ReadOnly { reason: String },
}

/// What changed in the session writer since the last report.
#[derive(Default)]
pub struct PersistenceReport {
    /// The writer finished opening the session, or failed to.
    pub startup: Option<Result<(), PersistenceCause>>,
    /// More saves became durable.
    pub durable: bool,
    pub failure: Option<PersistenceCause>,
    pub audit_warning: Option<String>,
}

impl PersistenceReport {
    fn is_empty(&self) -> bool {
        self.startup.is_none()
            && !self.durable
            && self.failure.is_none()
            && self.audit_warning.is_none()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SaveStatus {
    SkippedReadOnly,
    DeferredStartup,
    Unchanged,
    DurableEphemeral,
    Submitted,
}

/// A copy of the durable source plus any local changes it could not save.
/// Can be passed to a worker without the live document or its writer.
pub struct SessionFork {
    source_id: String,
    target: super::SessionForkTarget,
    unsaved: Option<super::document::ForkChanges>,
}

impl SessionFork {
    pub fn source_id(&self) -> &str {
        &self.source_id
    }
    pub fn id(&self) -> &str {
        &self.target.id
    }

    pub fn create(self, sessions: &SessionStorage) -> Result<(), String> {
        let store = sessions.store();
        let unsaved = self
            .unsaved
            .map(|changes| changes.into_save())
            .transpose()?;
        let created_at = self.target.created_at_ms.min(i64::MAX as u64) as i64;
        store
            .fork(&self.source_id, &self.target.id, created_at)
            .map_err(|error| format!("failed to fork session store: {error}"))?;
        let Some((identity, unsaved)) = unsaved else {
            return Ok(());
        };
        let saved = store
            .writer(&self.target.id)
            .and_then(|mut writer| writer.commit(&identity, &unsaved));
        if let Err(error) = saved {
            return Err(match store.delete(&self.target.id) {
                Ok(()) => format!("failed to preserve fork state: {error}"),
                Err(cleanup) => format!("failed to preserve fork state: {error}; failed to remove incomplete fork: {cleanup}"),
            });
        }
        Ok(())
    }
}

/// A session this process has open, and the writer that saves it.
pub struct OpenSession<R> {
    document: SessionDocument<R>,
    sessions: SessionStorage,
    storage: SessionPersistence,
    access: SessionAccess,
    saver: Option<SessionSaver>,
    /// Raised by every writer this session spawns, so the owner wakes to
    /// apply their acknowledgements.
    wake: Arc<tokio::sync::Notify>,
    /// The last save failure; automatic saves wait for an explicit retry.
    save_failure: Option<PersistenceCause>,
    observed_audit_warning: Option<String>,
    /// What the writer reported since the owner last drained it.
    pending_report: PersistenceReport,
}

impl<R: RecordLog> OpenSession<R> {
    pub fn new(
        session: Session,
        records: R,
        sessions: SessionStorage,
        storage: SessionPersistence,
    ) -> Self {
        let store = storage.store_address(&sessions, &session);
        Self {
            document: SessionDocument::new(session, records, store),
            sessions,
            storage,
            access: SessionAccess::Owned,
            saver: None,
            wake: Arc::default(),
            save_failure: None,
            observed_audit_warning: None,
            pending_report: PersistenceReport::default(),
        }
    }

    pub fn document(&self) -> &SessionDocument<R> {
        &self.document
    }

    pub fn document_mut(&mut self) -> &mut SessionDocument<R> {
        &mut self.document
    }

    pub fn session(&self) -> &Session {
        self.document.session()
    }

    pub fn sessions(&self) -> &SessionStorage {
        &self.sessions
    }

    pub fn is_ephemeral(&self) -> bool {
        self.storage.is_ephemeral()
    }

    /// The directory that holds the artifacts of every session saved like
    /// this one.
    pub fn artifacts_root(&self) -> std::path::PathBuf {
        self.storage.artifacts_root(&self.sessions)
    }

    pub fn artifact_dir(&self) -> std::path::PathBuf {
        self.storage.artifact_dir(&self.sessions, self.session())
    }

    /// The store the current session saves to, if it is saved.
    pub fn store_address(&self) -> Option<super::SessionStoreAddress> {
        self.storage.store_address(&self.sessions, self.session())
    }

    // Access.

    pub fn is_read_only(&self) -> bool {
        // A writer still opening a session the store does not hold yet
        // cannot be refused it.
        let opening_new_session = self.writer_is_opening()
            && self.document.durable_head() == smelt_store::StoreHead::default();
        !matches!(self.access, SessionAccess::Owned) && !opening_new_session
    }

    pub fn writer_is_opening(&self) -> bool {
        matches!(self.access, SessionAccess::Opening)
    }

    pub fn read_only_reason(&self) -> String {
        match &self.access {
            SessionAccess::Opening => "session writer is opening".into(),
            SessionAccess::WaitingForOwnership => {
                "this session is already open in another window".into()
            }
            SessionAccess::ReadOnly { reason } => reason.clone(),
            SessionAccess::Owned => "session is read-only".into(),
        }
    }

    pub fn mark_read_only(&mut self, reason: String) {
        self.set_access(SessionAccess::ReadOnly { reason });
    }

    pub fn wait_for_ownership(&mut self) {
        self.set_access(SessionAccess::WaitingForOwnership);
    }

    /// Whether the session waits for ownership and its writer has stopped,
    /// so another writer may take over.
    pub fn ownership_wait_settled(&self) -> bool {
        matches!(self.access, SessionAccess::WaitingForOwnership)
            && self.saver.as_ref().is_none_or(SessionSaver::is_finished)
    }

    fn set_access(&mut self, access: SessionAccess) {
        self.document.set_change_tracking(!matches!(
            access,
            SessionAccess::ReadOnly { .. } | SessionAccess::WaitingForOwnership
        ));
        self.access = access;
    }

    // Session lifecycle.

    /// Check before releasing the source writer or cancelling ongoing work.
    pub fn check_fork(&self) -> Result<(), String> {
        if self.is_ephemeral() {
            return Err("cannot fork an ephemeral session".into());
        }
        if self.document.history_is_empty() {
            return Err("nothing to fork".into());
        }
        Ok(())
    }

    /// Prepare after settling writes. A read-only session can fork changes
    /// that its writer could not persist, without modifying the source.
    pub fn prepare_fork(
        &self,
        pid: u32,
        metadata: RuntimeSessionMetadata,
    ) -> Result<SessionFork, String> {
        self.check_fork()?;
        let target = self.session().fork_target(pid);
        let unsaved = if self.has_unflushed_work() {
            Some(self.document.capture_fork(target.clone(), metadata)?)
        } else {
            None
        };
        Ok(SessionFork {
            source_id: self.session().id.clone(),
            target,
            unsaved,
        })
    }

    /// Starts a new, unsaved session in place of the current one.
    pub fn reset(&mut self, session: Session) {
        self.document.replace_session(session);
        let store = self.store_address();
        self.document.set_store(store);
        self.set_access(SessionAccess::Owned);
        self.document.mark_session_unpersisted();
        self.save_failure = None;
    }

    /// Installs a loaded session. The caller installs where its history and
    /// records live.
    pub fn install_loaded(&mut self, session: Session) {
        self.document.replace_session(session);
        let store = self.store_address();
        self.document.set_store(store);
        self.save_failure = None;
    }

    /// Starts the session writer. `writer` is one the caller already opened,
    /// which makes the session this process's now; without one, the writer
    /// opens the session in the background.
    pub fn claim_writer_access(
        &mut self,
        writer: Option<smelt_store::SessionWriter>,
    ) -> Result<(), PersistenceCause> {
        debug_assert!(self.saver.is_none());
        if self.is_ephemeral() {
            self.set_access(SessionAccess::Owned);
            return Ok(());
        }
        let opened = writer.is_some();
        let saver = SessionSaver::spawn(
            self.sessions.store().clone(),
            self.session().id.clone(),
            writer,
            Arc::clone(&self.wake),
        )?;
        self.saver = Some(saver);
        self.observed_audit_warning = None;
        self.set_access(if opened {
            SessionAccess::Owned
        } else {
            SessionAccess::Opening
        });
        Ok(())
    }

    /// Recall is global, including for commands that never start a session writer.
    pub fn record_prompt(&mut self, text: &str) {
        if self
            .saver
            .as_mut()
            .is_some_and(|saver| saver.record_prompt(text))
        {
            return;
        }
        let _ = self.sessions.store().push_prompt(text);
    }

    pub fn has_saver(&self) -> bool {
        self.saver.is_some()
    }

    pub fn persistence_wake(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.wake)
    }

    pub fn has_unflushed_work(&self) -> bool {
        !self.is_ephemeral() && self.document.has_unsaved_work()
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn persistence_status(&self) -> Option<PersistenceStatus> {
        self.saver.as_ref().map(SessionSaver::status)
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn pause_persistence(&self) -> std::sync::mpsc::Sender<()> {
        self.saver
            .as_ref()
            .expect("session writer is running")
            .pause()
    }

    /// Makes the next save fail with `error`.
    #[cfg(any(test, feature = "harness"))]
    pub fn inject_commit_failure(&self, error: smelt_store::StoreError) {
        self.saver
            .as_ref()
            .expect("persistent session writer")
            .fail_next_save(error);
    }

    // Saving.

    /// Everything the writer reported since the last drain.
    pub fn drain_report(&mut self) -> Option<PersistenceReport> {
        if let Some(status) = self
            .saver
            .as_ref()
            .and_then(SessionSaver::take_changed_status)
        {
            self.apply_status(status);
        }
        let report = std::mem::take(&mut self.pending_report);
        (!report.is_empty()).then_some(report)
    }

    /// Applies the writer's status and keeps what changed for the next drain.
    /// Applying the same status again changes nothing.
    fn apply_status(&mut self, status: PersistenceStatus) {
        let startup = match &status.opened {
            Some(opened) if self.writer_is_opening() => {
                match opened {
                    Ok(()) => self.set_access(SessionAccess::Owned),
                    Err(cause) => self.mark_read_only(cause.message.clone()),
                }
                Some(opened.clone())
            }
            _ => None,
        };
        let durable = status
            .durable
            .is_some_and(|durable| self.document.acknowledge(durable));
        if durable {
            self.save_failure = None;
        }
        let failure = status.failure.and_then(|(seq, cause)| {
            if !self.document.fail_save(seq) {
                return None;
            }
            if cause.class == PersistenceFailureClass::Ownership {
                self.mark_read_only(cause.message.clone());
            }
            self.save_failure = Some(cause.clone());
            Some(cause)
        });
        let audit_warning = (status.audit_warning != self.observed_audit_warning)
            .then(|| {
                self.observed_audit_warning = status.audit_warning.clone();
                status.audit_warning
            })
            .flatten();
        let report = &mut self.pending_report;
        report.startup = startup.or(report.startup.take());
        report.durable |= durable;
        report.failure = failure.or(report.failure.take());
        report.audit_warning = audit_warning.or(report.audit_warning.take());
    }

    fn apply_current_status(&mut self) {
        if let Some(status) = self.saver.as_ref().map(SessionSaver::status) {
            self.apply_status(status);
        }
    }

    /// Why closing now would lose changes, if it would.
    fn unsaved_reason(&self, outcome: PersistenceFlushOutcome) -> Option<String> {
        self.document.has_unsaved_work().then(|| {
            self.save_failure.as_ref().map_or_else(
                || {
                    outcome
                        .into_result()
                        .err()
                        .unwrap_or_else(|| "session has unsaved changes".into())
                },
                |cause| cause.message.clone(),
            )
        })
    }

    /// Whether automatic saves wait for an explicit retry.
    pub fn automatic_save_blocked(&self) -> bool {
        self.save_failure.is_some()
    }

    /// Captures the changes since the last save and hands them to the writer.
    pub fn save(&mut self, metadata: RuntimeSessionMetadata) -> Result<SaveStatus, String> {
        if self.writer_is_opening() && self.is_read_only() {
            return Ok(SaveStatus::DeferredStartup);
        }
        if self.is_read_only() {
            return Ok(SaveStatus::SkippedReadOnly);
        }
        if self.is_ephemeral() {
            self.document.mark_ephemeral_persisted(metadata);
            return Ok(SaveStatus::DurableEphemeral);
        }
        let save = match self.document.capture_save(metadata) {
            Ok(Some(save)) => save,
            Ok(None) => return Ok(SaveStatus::Unchanged),
            Err(message) => {
                self.save_failure = Some(PersistenceCause::invariant(message.clone()));
                return Err(message);
            }
        };
        let seq = save.seq;
        if self.saver.is_none() {
            if let Err(cause) = self.claim_writer_access(None) {
                self.document.fail_save(seq);
                self.mark_read_only(cause.message.clone());
                return Err(cause.message);
            }
        }
        let submitted = match self.saver.as_mut() {
            Some(saver) => saver.submit(save),
            None => Err(PersistenceCause::unavailable(
                "persistence actor is unavailable",
            )),
        };
        if let Err(cause) = submitted {
            self.document.fail_save(seq);
            self.save_failure = Some(cause.clone());
            return Err(cause.message);
        }
        Ok(SaveStatus::Submitted)
    }

    /// Clears a save failure and saves again.
    pub fn retry_blocked_save(
        &mut self,
        metadata: RuntimeSessionMetadata,
    ) -> Result<SaveStatus, String> {
        if self.save_failure.take().is_none() {
            return Ok(SaveStatus::Unchanged);
        }
        self.save(metadata)
    }

    /// Waits until every submitted save is durable. A save that failed before
    /// reaching the writer fails the flush too.
    pub fn flush_until(&mut self, deadline: std::time::Instant) -> PersistenceFlushOutcome {
        let Some(saver) = self.saver.as_ref() else {
            return PersistenceFlushOutcome::Failed(self.save_failure.clone().unwrap_or_else(
                || PersistenceCause::unavailable("persistence actor is unavailable"),
            ));
        };
        let outcome = saver.flush(deadline);
        self.apply_current_status();
        match (outcome, &self.save_failure) {
            (PersistenceFlushOutcome::Durable, Some(cause)) => {
                PersistenceFlushOutcome::Failed(cause.clone())
            }
            (outcome, _) => outcome,
        }
    }

    /// Whether the writer may close without losing changes: `None` while saves
    /// are still pending, then `Ok` once they are durable or why not. Without a
    /// writer there is nothing to wait for.
    pub fn poll_settled(&mut self) -> Option<Result<(), String>> {
        let Some(saver) = self.saver.as_ref() else {
            return Some(Ok(()));
        };
        let outcome = saver.try_flush()?;
        self.apply_current_status();
        Some(self.unsaved_reason(outcome).map_or(Ok(()), Err))
    }

    pub fn append_request_audit(
        &mut self,
        entry: protocol::request_log::RequestLogEntry,
        payload_mode: protocol::request_log::RequestAuditPayloadMode,
    ) -> Result<bool, PersistenceCause> {
        if self.is_ephemeral() || self.is_read_only() {
            return Ok(false);
        }
        let Some(saver) = self.saver.as_mut() else {
            return Ok(false);
        };
        saver.append_request_audit(entry, payload_mode)?;
        Ok(true)
    }

    // Closing.

    pub fn begin_close(&self, deadline: std::time::Instant) -> Option<PendingPersistenceClose> {
        self.saver.as_ref().map(|saver| saver.begin_close(deadline))
    }

    /// The close result once the writer stopped. A cancelled close keeps the
    /// session: the stopped writer is dropped and every save it did not confirm
    /// is rewritten by the next writer.
    pub fn poll_close(
        &mut self,
        pending: &PendingPersistenceClose,
        cancelled: bool,
        now: std::time::Instant,
    ) -> Option<Result<Option<String>, String>> {
        let saver = self.saver.as_mut().expect("closing writer remains owned");
        let outcome = saver.poll_close(pending, now)?;
        if !cancelled {
            return Some(self.finish_close(outcome, ClosePolicy::RequireDurable));
        }
        if !saver.is_finished() {
            return Some(Err(
                "persistence writer has not finished releasing ownership".into(),
            ));
        }
        self.apply_current_status();
        self.release_stopped_writer();
        self.save_failure = None;
        Some(Ok(None))
    }

    /// Closes the writer by `deadline`. Returns why changes were lost, if
    /// `policy` allows losing them.
    pub fn close_until(
        &mut self,
        policy: ClosePolicy,
        deadline: std::time::Instant,
    ) -> Result<Option<String>, String> {
        let Some(saver) = self.saver.as_mut() else {
            return match (&self.save_failure, policy) {
                (Some(cause), ClosePolicy::RequireDurable) => Err(cause.message.clone()),
                (cause, _) => Ok(cause.as_ref().map(|cause| cause.message.clone())),
            };
        };
        if policy == ClosePolicy::RequireDurable {
            // Keep the writer when the close would be refused anyway.
            let outcome = saver.flush(deadline);
            self.apply_current_status();
            if let Some(reason) = self.unsaved_reason(outcome) {
                return Err(reason);
            }
        }
        let outcome = self
            .saver
            .as_mut()
            .expect("writer checked above")
            .close(deadline);
        self.finish_close(outcome, policy)
    }

    /// Applies the writer's final status. Unsaved changes fail a close that requires them.
    fn finish_close(
        &mut self,
        outcome: PersistenceFlushOutcome,
        policy: ClosePolicy,
    ) -> Result<Option<String>, String> {
        let released = self.saver.as_ref().expect("closing writer").is_finished();
        self.apply_current_status();
        let unsaved = self.unsaved_reason(outcome);
        if !released {
            return Err(unsaved.unwrap_or_else(|| {
                "persistence writer has not finished releasing ownership".into()
            }));
        }
        self.release_stopped_writer();
        if let (Some(message), ClosePolicy::RequireDurable) = (&unsaved, policy) {
            // The session stays open; the caller gives it a writer again.
            return Err(message.clone());
        }
        self.save_failure = None;
        Ok(unsaved)
    }

    /// Drops a writer that has stopped. Saves it did not confirm are rewritten
    /// by the next writer.
    fn release_stopped_writer(&mut self) {
        self.saver = None;
        self.document.fail_all_in_flight();
    }
}
