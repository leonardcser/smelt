use super::transcript::LoadedTranscript;
use smelt_session::writer::ClosePolicy;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

type SessionOperation = Box<dyn FnOnce(SessionOperationToken) + Send>;

pub(super) struct SessionOperationToken {
    latest: Arc<AtomicU64>,
    pub(super) generation: u64,
}

impl SessionOperationToken {
    pub(super) fn cancelled(&self) -> bool {
        self.latest.load(Ordering::Acquire) != self.generation
    }
}

#[derive(Default)]
struct SessionOperationInbox {
    pending: Option<(SessionOperationToken, SessionOperation)>,
    stopped: bool,
}

/// Two workers and one replaceable waiting request. A new operation can pass one
/// stalled read; supersession invalidates running work between reads. Dropping never
/// joins a storage worker on UI.
#[derive(Default)]
pub(super) struct SessionOperationRuntime {
    latest: Arc<AtomicU64>,
    inbox: Option<Arc<(Mutex<SessionOperationInbox>, Condvar)>>,
    #[cfg(test)]
    hold: Option<OperationHold>,
}

#[cfg(test)]
struct OperationHold {
    started: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

impl SessionOperationRuntime {
    /// Hold the next operation after it takes a worker slot. Dropping the sender releases it.
    #[cfg(test)]
    pub(super) fn hold_next(
        &mut self,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (started, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release) = std::sync::mpsc::channel();
        self.hold = Some(OperationHold { started, release });
        (started_rx, release_tx)
    }

    pub(super) fn request(
        &mut self,
        operation: impl FnOnce(SessionOperationToken) + Send + 'static,
    ) -> Result<u64, String> {
        if self.inbox.is_none() {
            let inbox = Arc::new((Mutex::new(SessionOperationInbox::default()), Condvar::new()));
            for index in 0..2 {
                let worker = Arc::clone(&inbox);
                if let Err(error) = thread::Builder::new()
                    .name(format!("smelt-session-operation-{index}"))
                    .spawn(move || loop {
                        let (lock, ready) = &*worker;
                        let mut inbox = lock.lock().unwrap_or_else(|error| error.into_inner());
                        while inbox.pending.is_none() && !inbox.stopped {
                            inbox = ready.wait(inbox).unwrap_or_else(|error| error.into_inner());
                        }
                        if inbox.stopped {
                            return;
                        }
                        let (token, operation) =
                            inbox.pending.take().expect("pending session operation");
                        drop(inbox);
                        if !token.cancelled() {
                            operation(token);
                        }
                    })
                {
                    inbox
                        .0
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .stopped = true;
                    inbox.1.notify_all();
                    return Err(format!("failed to start session operation: {error}"));
                }
            }
            self.inbox = Some(inbox);
        }
        let generation = self.latest.fetch_add(1, Ordering::AcqRel) + 1;
        let token = SessionOperationToken {
            latest: Arc::clone(&self.latest),
            generation,
        };
        #[cfg(test)]
        let operation = {
            let hold = self.hold.take();
            move |token: SessionOperationToken| {
                if let Some(hold) = hold {
                    let _ = hold.started.send(());
                    let _ = hold.release.recv();
                }
                if !token.cancelled() {
                    operation(token);
                }
            }
        };
        let (lock, ready) = &**self.inbox.as_ref().expect("session worker started");
        lock.lock()
            .unwrap_or_else(|error| error.into_inner())
            .pending = Some((token, Box::new(operation)));
        ready.notify_one();
        Ok(generation)
    }

    pub(super) fn cancel(&self) -> u64 {
        let generation = self.latest.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(inbox) = &self.inbox {
            inbox
                .0
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .pending = None;
        }
        generation
    }

    pub(super) fn is_current(&self, generation: u64) -> bool {
        self.latest.load(Ordering::Acquire) == generation
    }
}

impl Drop for SessionOperationRuntime {
    fn drop(&mut self) {
        self.cancel();
        if let Some(inbox) = &self.inbox {
            inbox
                .0
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .stopped = true;
            inbox.1.notify_all();
        }
    }
}

/// A stored session, read and ready to become the open one. Its history stays
/// in the store.
/// What a stored session shows.
pub(crate) enum StoredTranscript {
    /// A window of the records saved with it.
    Records(Box<LoadedTranscript>),
    /// The session with its history, when a frontend without a transcript saved
    /// it. Lua words its tool calls, so the app builds the transcript.
    History(Box<smelt_session::Session>),
}

pub(super) struct PreparedSessionLoad {
    pub(super) session: smelt_session::Session,
    pub(super) projects: smelt_core::projects::SavedProjects,
    pub(super) history: smelt_session::history::SessionHistory,
    pub(super) head: smelt_store::StoreHead,
    pub(super) transcript: StoredTranscript,
    layout: (u16, u16),
}

impl PreparedSessionLoad {
    /// Reuses this load when the layout and the stored session are unchanged.
    fn refresh(
        self: Box<Self>,
        sessions: &smelt_session::SessionStorage,
        width: u16,
        target_rows: u16,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        if cancelled() {
            return Err("session load cancelled".into());
        }
        if self.layout == (width, target_rows) {
            let head = sessions
                .reader(&self.session.id)
                .map_err(|error| format!("open resume destination: {error}"))?
                .head()
                .map_err(|error| format!("refresh resume destination: {error}"))?;
            if head == self.head {
                smelt_perf::perf::record_value("session:resume:reused", 1);
                return Ok(*self);
            }
        }
        prepare_session_load(sessions, &self.session.id, width, target_rows, cancelled)
    }
}

enum SessionPreparation {
    Load,
    Refresh(Box<PreparedSessionLoad>),
    Archive(Box<super::history_archive::HistoryArchiveRequest>),
}

/// The session a load's destination was forked from.
struct ForkSource {
    id: String,
    /// The revision of the source document that the fork copied.
    revision: u64,
}

struct SessionLoadRequest {
    sessions: smelt_session::SessionStorage,
    id: String,
    width: u16,
    target_rows: u16,
    preparation: SessionPreparation,
    forked_from: Option<ForkSource>,
}

pub struct SessionLoadWorkerResult {
    generation: u64,
    id: String,
    outcome: Result<PreparedSessionLoad, String>,
    forked_from: Option<ForkSource>,
    continuation: Option<String>,
}

/// The copy `/fork` switches to, or why it was not saved.
pub struct SessionForkResult {
    generation: u64,
    source: ForkSource,
    outcome: Result<String, String>,
}

impl std::fmt::Debug for SessionForkResult {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionForkResult")
            .field("generation", &self.generation)
            .field("outcome", &self.outcome)
            .finish()
    }
}

impl std::fmt::Debug for SessionLoadWorkerResult {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionLoadWorkerResult")
            .field("generation", &self.generation)
            .field("id", &self.id)
            .field("outcome", &self.outcome.as_ref().map(|_| "loaded"))
            .finish()
    }
}

struct SessionAdoption {
    generation: u64,
    /// The source document revision; a change cancels the adoption.
    source_revision: u64,
    busy: super::BusyToken,
    target_id: String,
    preparation: Option<SessionPreparation>,
    forked_from: Option<ForkSource>,
    stage: SessionAdoptionStage,
}

enum SessionAdoptionStage {
    /// Waiting to save and close the source session.
    Settling,
    /// Waiting for the source's saves to become durable. The writer stays open,
    /// so a cancel or a failed save leaves the source as it was.
    Flushing {
        deadline: std::time::Instant,
    },
    Closing {
        close: Option<Box<smelt_session::writer::PendingPersistenceClose>>,
    },
    Reloading,
}

pub(super) struct SessionLoadRuntime {
    operations: SessionOperationRuntime,
    pending: std::cell::Cell<bool>,
    adoption: Option<SessionAdoption>,
    ready: Option<SessionLoadWorkerResult>,
    continuation: Option<(u64, String, String)>,
}

impl Default for SessionLoadRuntime {
    fn default() -> Self {
        Self {
            operations: SessionOperationRuntime::default(),
            pending: std::cell::Cell::new(false),
            adoption: None,
            ready: None,
            continuation: None,
        }
    }
}

impl SessionLoadRuntime {
    /// Whether an adoption is waiting for the source session's writer to close.
    #[cfg(test)]
    pub(super) fn is_releasing_source(&self) -> bool {
        self.adoption.as_ref().is_some_and(|adoption| {
            matches!(
                adoption.stage,
                SessionAdoptionStage::Flushing { .. } | SessionAdoptionStage::Closing { .. }
            )
        })
    }

    fn request(
        &mut self,
        event_tx: tokio::sync::mpsc::UnboundedSender<super::AppEvent>,
        request: SessionLoadRequest,
    ) -> Result<u64, String> {
        self.operations
            .request(move |token| {
                let generation = token.generation;
                let cancelled = || token.cancelled();
                if cancelled() {
                    return;
                }
                let mut continuation = None;
                let preparation = match request.preparation {
                    SessionPreparation::Load => Ok(None),
                    SessionPreparation::Refresh(prepared) => Ok(Some(prepared)),
                    SessionPreparation::Archive(archive) => {
                        archive.run(&request.sessions, &cancelled).map(|seed| {
                            continuation = Some(seed);
                            None
                        })
                    }
                };
                let outcome = preparation.and_then(|prepared| match prepared {
                    Some(prepared) => prepared.refresh(
                        &request.sessions,
                        request.width,
                        request.target_rows,
                        &cancelled,
                    ),
                    None => prepare_session_load(
                        &request.sessions,
                        &request.id,
                        request.width,
                        request.target_rows,
                        &cancelled,
                    ),
                });
                if cancelled() {
                    return;
                }
                let _ = event_tx.send(super::AppEvent::SessionLoadCompleted(Box::new(
                    SessionLoadWorkerResult {
                        generation,
                        id: request.id,
                        outcome,
                        forked_from: request.forked_from,
                        continuation,
                    },
                )));
            })
            .inspect(|_| self.pending.set(true))
    }

    fn cancel(&self) {
        self.operations.cancel();
        self.pending.set(false);
    }

    /// Supersedes any operation with one that has yet to request its load.
    fn supersede(&self) -> u64 {
        self.pending.set(true);
        self.operations.cancel()
    }

    pub(super) fn is_pending(&self) -> bool {
        self.pending.get()
            || self.adoption.is_some()
            || self.ready.is_some()
            || self.continuation.is_some()
    }

    pub(super) fn has_handoff(&self) -> bool {
        self.adoption.is_some()
    }

    fn is_current(&self, result: &SessionLoadWorkerResult) -> bool {
        self.operations.is_current(result.generation)
    }

    #[cfg(test)]
    pub(super) fn hold_next(
        &mut self,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        self.operations.hold_next()
    }
}

pub(super) fn prepare_session_load(
    sessions: &smelt_session::SessionStorage,
    id: &str,
    width: u16,
    target_rows: u16,
    cancelled: &dyn Fn() -> bool,
) -> Result<PreparedSessionLoad, String> {
    let _perf = smelt_perf::perf::begin("session:resume:prepare");
    let resume = sessions
        .load_resume(id, width, target_rows)
        .map_err(|error| format!("failed to load session: {error}"))?;
    if cancelled() {
        return Err("session load cancelled".into());
    }
    let history = resume.history();
    let smelt_session::SessionStoreResume {
        session,
        address,
        head,
        transcript_record_tail,
        ..
    } = resume;
    let transcript = if head.transcript_record_count.get() > 0 {
        let loaded = LoadedTranscript::from_record_slice(transcript_record_tail, address)
            .ok_or_else(|| format!("session {id:?} has no stored transcript records"))?;
        StoredTranscript::Records(Box::new(loaded))
    } else if head.history_len.get() > 0 {
        let mut unrecorded = session.clone();
        unrecorded.history = history.range(0..head.history_len.as_usize())?;
        StoredTranscript::History(Box::new(unrecorded))
    } else {
        StoredTranscript::Records(Box::new(LoadedTranscript::empty_from_store(address)))
    };
    Ok(PreparedSessionLoad {
        projects: smelt_core::projects::SavedProjects::find(&session.projects),
        session,
        history,
        head,
        transcript,
        layout: (width, target_rows),
    })
}

pub(super) struct RecoveredSession {
    prepared: PreparedSessionLoad,
    writer: smelt_store::SessionWriter,
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OwnershipRecoveryEvent {
    Waiting,
    Ready,
    Stopped,
}

#[derive(Default)]
pub(super) struct OwnershipRecovery {
    operations: SessionOperationRuntime,
    result: Option<std::sync::mpsc::Receiver<Result<RecoveredSession, String>>>,
    #[cfg(test)]
    observer: Option<std::sync::mpsc::Receiver<OwnershipRecoveryEvent>>,
}

impl OwnershipRecovery {
    pub(super) fn request(
        &mut self,
        sessions: smelt_session::SessionStorage,
        id: String,
        width: u16,
        target_rows: u16,
        events: tokio::sync::mpsc::UnboundedSender<super::AppEvent>,
    ) -> Result<(), String> {
        self.cancel();
        let (send, receive) = std::sync::mpsc::channel();
        #[cfg(test)]
        let (observe, observer) = std::sync::mpsc::channel();
        self.operations.request(move |token| {
            let cancelled = || token.cancelled();
            let outcome = (|| {
                while !cancelled() {
                    match sessions.store().writer(&id) {
                        Ok(writer) => {
                            let prepared = prepare_session_load(
                                &sessions,
                                &id,
                                width,
                                target_rows,
                                &cancelled,
                            )?;
                            return Ok(RecoveredSession { prepared, writer });
                        }
                        Err(smelt_store::StoreError::Owned { .. }) => {
                            #[cfg(test)]
                            let _ = observe.send(OwnershipRecoveryEvent::Waiting);
                            thread::sleep(std::time::Duration::from_millis(250));
                        }
                        Err(error) => return Err(format!("recover session writer: {error}")),
                    }
                }
                Err("session ownership recovery cancelled".into())
            })();
            if !cancelled() && send.send(outcome).is_ok() {
                #[cfg(test)]
                let _ = observe.send(OwnershipRecoveryEvent::Ready);
                let _ = events.send(super::AppEvent::OwnershipRecoveryReady);
            }
            #[cfg(test)]
            let _ = observe.send(OwnershipRecoveryEvent::Stopped);
        })?;
        self.result = Some(receive);
        #[cfg(test)]
        {
            self.observer = Some(observer);
        }
        Ok(())
    }

    pub(super) fn cancel(&mut self) {
        self.operations.cancel();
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

    #[cfg(test)]
    pub(super) fn take_observer(&mut self) -> std::sync::mpsc::Receiver<OwnershipRecoveryEvent> {
        self.observer.take().expect("ownership recovery observer")
    }
}

/// Whether another process of this machine runs the session `id` for a UI.
fn runs_elsewhere(id: &str) -> bool {
    let running = smelt_control::public_status::read_all_statuses().unwrap_or_default();
    let status = running.session(id).ok().flatten();
    status.is_some_and(|status| status.report.attachable == Some(true))
}

impl super::TuiApp {
    pub(super) fn poll_ownership_recovery(&mut self) {
        if self.session_load.is_pending() {
            return;
        }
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
                if !self.replace_session(recovered.prepared, Some(recovered.writer)) {
                    self.conversation
                        .mark_read_only("failed to restore session writer".into());
                }
            }
            Err(error) => {
                self.conversation.mark_read_only(error.clone());
                self.notify_session_error_sticky(error);
            }
        }
    }

    /// Show the saved session `id`. The UIs of this session go to one that runs
    /// elsewhere, and leave one in the background as it is.
    pub(crate) fn request_session_load(&mut self, id: &str) {
        let elsewhere = id != self.conversation.session().id
            && (self.lifetime.background() || runs_elsewhere(id));
        if elsewhere && self.send_viewers_to(id.to_owned()).is_ok() {
            return;
        }
        if self.start_session_load(id, None) {
            self.notify(format!("loading session {id}..."));
        }
    }

    fn start_session_load(&mut self, id: &str, forked_from: Option<ForkSource>) -> bool {
        let request = SessionLoadRequest {
            sessions: self.core.sessions.clone(),
            id: id.to_owned(),
            width: self.last_width,
            target_rows: super::transcript::record_tail_target_rows(self.last_height),
            preparation: SessionPreparation::Load,
            forked_from,
        };
        let started = self
            .session_load
            .request(self.platform.app_event_sender(), request);
        if let Err(error) = started {
            self.session_load.cancel();
            self.notify_session_load_error(error);
            return false;
        }
        true
    }

    /// Supersedes a pending load with a fork. The returned callback takes the
    /// fork's outcome on any thread, then the copy loads.
    pub(super) fn expect_session_fork(
        &self,
    ) -> impl FnOnce(Result<String, String>) + Send + 'static {
        let generation = self.session_load.supersede();
        let source = ForkSource {
            id: self.conversation.session().id.clone(),
            revision: self.conversation.document().revision(),
        };
        let events = self.platform.app_event_sender();
        move |outcome| {
            let _ = events.send(super::AppEvent::SessionForked(SessionForkResult {
                generation,
                source,
                outcome,
            }));
        }
    }

    pub(super) fn handle_session_forked(&mut self, fork: SessionForkResult) {
        if !self.session_load.operations.is_current(fork.generation) {
            return;
        }
        match fork.outcome {
            Ok(id) => {
                self.start_session_load(&id, Some(fork.source));
            }
            Err(error) => {
                self.session_load.cancel();
                self.notify_session_error_sticky(format!("failed to fork session: {error}"));
            }
        }
    }

    pub(super) fn request_archived_session(
        &mut self,
        archive: super::history_archive::HistoryArchiveRequest,
    ) {
        self.quiesce_session_bound_work();
        let generation = self.session_load.supersede();
        self.session_load.adoption = Some(SessionAdoption {
            generation,
            source_revision: self.conversation.document().revision(),
            busy: self.busy_stack.push_token("archiving history".into()),
            target_id: archive.session.id.clone(),
            preparation: Some(SessionPreparation::Archive(Box::new(archive))),
            forked_from: None,
            stage: SessionAdoptionStage::Settling,
        });
        self.poll_session_adoption();
    }

    pub(super) fn cancel_pending_session_load(&self) {
        self.session_load.cancel();
    }

    pub(crate) fn cancel_session_handoff(&self) -> bool {
        if !self.session_load.has_handoff() {
            return false;
        }
        self.cancel_pending_session_load();
        true
    }

    pub(super) fn install_prepared_session_load(&mut self, prepared: PreparedSessionLoad) -> bool {
        self.replace_session(prepared, None)
    }

    pub(super) fn handle_session_load_worker_result(&mut self, result: SessionLoadWorkerResult) {
        if !self.session_load.is_current(&result) {
            return;
        }
        if let Some(adoption) = self.session_load.adoption.as_ref() {
            if adoption.generation == result.generation
                && matches!(adoption.stage, SessionAdoptionStage::Reloading)
            {
                let adoption = self.session_load.adoption.take().expect("session adoption");
                adoption.busy.release();
                self.session_load.pending.set(false);
                if adoption.source_revision != self.conversation.document().revision() {
                    self.restore_session_writer();
                    self.notify_session_load_error(
                        "session changed while loading; resume cancelled".into(),
                    );
                    return;
                }
                let forked_from = adoption.forked_from;
                let continuation = result.continuation;
                if continuation.is_some() {
                    if let Err(error) = self.check_archive_continuation_idle() {
                        self.restore_session_writer();
                        self.notify_session_load_error(error);
                        return;
                    }
                }
                match result.outcome {
                    Ok(prepared) => {
                        self.cancel_pending_rewind();
                        self.cancel_live_search(false);
                        self.lua.cancel_session_tasks();
                        self.finish_session_replacement();
                        self.adopt_session(prepared, None);
                        if let Some(source) = forked_from {
                            self.publish_history_delta(super::history::HistoryDeltaKind::Forked);
                            self.notify(format!("forked from {}", source.id));
                        }
                        if let Some(seed) = continuation {
                            self.session_load.continuation = Some((
                                result.generation,
                                self.conversation.session().id.clone(),
                                seed,
                            ));
                        }
                    }
                    Err(error) => {
                        self.restore_session_writer();
                        self.notify_session_load_error(error);
                    }
                }
            } else {
                self.session_load.ready = Some(result);
            }
            return;
        }
        let prepared = match result.outcome {
            Ok(prepared) => Box::new(prepared),
            Err(error) => {
                self.session_load.pending.set(false);
                self.notify_session_load_error(error);
                return;
            }
        };
        self.quiesce_session_bound_work();
        self.invalidate_notices(super::NoticeInvalidation::SessionLoading);
        self.session_load.adoption = Some(SessionAdoption {
            generation: result.generation,
            source_revision: self.conversation.document().revision(),
            busy: self.busy_stack.push_token("loading session".into()),
            target_id: result.id,
            preparation: Some(SessionPreparation::Refresh(prepared)),
            forked_from: result.forked_from,
            stage: SessionAdoptionStage::Settling,
        });
        self.poll_session_adoption();
    }

    fn notify_session_load_error(&mut self, error: String) {
        self.notify_operation_error_sticky(super::NotificationOperation::SessionLoad, error);
    }

    pub(super) fn poll_session_adoption(&mut self) {
        if !self.conversation.open().writer_is_opening() {
            if let Some((generation, id, seed)) = self.session_load.continuation.take() {
                if self.session_load.operations.is_current(generation)
                    && self.conversation.session().id == id
                    && self.check_archive_continuation_idle().is_ok()
                {
                    self.start_archived_continuation(seed);
                }
            }
        }
        let Some(mut adoption) = self.session_load.adoption.take() else {
            return;
        };
        let current = self.session_load.operations.is_current(adoption.generation);
        let changed = !matches!(adoption.stage, SessionAdoptionStage::Settling)
            && adoption.source_revision != self.conversation.document().revision();
        let cancelled = !current || changed;
        // A fork holds the changes a read-only source could not save, up to
        // the revision it copied.
        let forked = adoption
            .forked_from
            .as_ref()
            .is_some_and(|source| source.revision == self.conversation.document().revision());
        let close_policy = if forked && self.session_is_read_only() {
            ClosePolicy::AllowUnsaved
        } else {
            ClosePolicy::RequireDurable
        };
        let outcome = match &mut adoption.stage {
            SessionAdoptionStage::Settling => {
                if cancelled {
                    Ok(())
                } else {
                    self.save_session();
                    adoption.source_revision = self.conversation.document().revision();
                    adoption.stage = SessionAdoptionStage::Flushing {
                        deadline: self.core.clock.instant_now()
                            + smelt_session::writer::DEFAULT_PERSISTENCE_DEADLINE,
                    };
                    self.session_load.adoption = Some(adoption);
                    self.poll_session_adoption();
                    return;
                }
            }
            SessionAdoptionStage::Flushing { deadline } => {
                if cancelled {
                    Ok(())
                } else {
                    match self.conversation.open_mut().poll_settled(close_policy) {
                        Some(Ok(())) => {
                            let close = self.conversation.open().begin_close(
                                self.core.clock.instant_now()
                                    + smelt_session::writer::DEFAULT_PERSISTENCE_DEADLINE,
                            );
                            adoption.stage = SessionAdoptionStage::Closing {
                                close: close.map(Box::new),
                            };
                            self.session_load.adoption = Some(adoption);
                            self.poll_session_adoption();
                            return;
                        }
                        Some(Err(reason)) => Err(reason),
                        None if self.core.clock.instant_now() >= *deadline => {
                            Err("session save did not finish in time".into())
                        }
                        None => {
                            self.session_load.adoption = Some(adoption);
                            return;
                        }
                    }
                }
            }
            SessionAdoptionStage::Closing { close, .. } => {
                if let Some(close) = close {
                    match self.conversation.open_mut().poll_close(
                        close.as_ref(),
                        close_policy,
                        cancelled,
                        self.core.clock.instant_now(),
                    ) {
                        Some(outcome) => outcome,
                        None => {
                            self.session_load.adoption = Some(adoption);
                            return;
                        }
                    }
                } else {
                    Ok(())
                }
            }
            SessionAdoptionStage::Reloading => {
                if !cancelled {
                    self.session_load.adoption = Some(adoption);
                    return;
                }
                Ok(())
            }
        };
        if cancelled || outcome.is_err() {
            adoption.busy.release();
            self.restore_session_writer();
            if current {
                self.session_load.cancel();
                self.notify_session_load_error(if changed {
                    "session changed while loading; resume cancelled".into()
                } else {
                    outcome.expect_err("failed close")
                });
            }
            if let Some(result) = self.session_load.ready.take() {
                self.handle_session_load_worker_result(result);
            }
            return;
        }
        let SessionAdoptionStage::Closing { .. } = adoption.stage else {
            unreachable!("only a closing session starts refresh")
        };
        // The old writer's final save may advance the destination. Revalidate the
        // captured head after physical release before reusing its immutable data.
        let request = SessionLoadRequest {
            sessions: self.core.sessions.clone(),
            id: adoption.target_id.clone(),
            width: self.last_width,
            target_rows: super::transcript::record_tail_target_rows(self.last_height),
            preparation: adoption
                .preparation
                .take()
                .expect("prepared session destination"),
            forked_from: None,
        };
        match self
            .session_load
            .request(self.platform.app_event_sender(), request)
        {
            Ok(generation) => {
                adoption.generation = generation;
                adoption.stage = SessionAdoptionStage::Reloading;
                self.session_load.adoption = Some(adoption);
            }
            Err(error) => {
                adoption.busy.release();
                self.session_load.pending.set(false);
                self.restore_session_writer();
                self.notify_session_load_error(error);
            }
        }
    }
}

#[cfg(test)]
mod operation_tests {
    use super::*;

    #[test]
    fn superseded_session_operations_keep_a_bounded_pool_and_one_waiting_slot() {
        let mut runtime = SessionOperationRuntime::default();
        let (done, results) = std::sync::mpsc::channel();
        let mut releases = Vec::new();
        for index in 0..2 {
            let (started, start) = std::sync::mpsc::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let done = done.clone();
            runtime
                .request(move |token| {
                    started.send(()).unwrap();
                    wait.recv_timeout(smelt_test_support::wait::WATCHDOG)
                        .unwrap();
                    done.send((index, token.cancelled())).unwrap();
                })
                .unwrap();
            start
                .recv_timeout(smelt_test_support::wait::WATCHDOG)
                .unwrap();
            releases.push(release);
        }
        let superseded_done = done.clone();
        runtime
            .request(move |token| {
                superseded_done.send((2, token.cancelled())).unwrap();
            })
            .unwrap();
        runtime
            .request(move |token| {
                done.send((3, token.cancelled())).unwrap();
            })
            .unwrap();
        for release in releases {
            release.send(()).unwrap();
        }
        let mut completed = (0..3)
            .map(|_| {
                results
                    .recv_timeout(smelt_test_support::wait::WATCHDOG)
                    .unwrap()
            })
            .collect::<Vec<_>>();
        completed.sort();
        assert_eq!(completed, vec![(0, true), (1, true), (3, false)]);
        assert!(results.try_recv().is_err());
    }
}
