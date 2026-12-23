use super::search::{SearchBackend, SearchSession, SearchState};
use super::transcript::TranscriptSearchMatch;
use super::DeferredDialogs;
use crate::commands::{ExecEvent, ExecHandle};
use crate::smelt_edit::DocRange;

/// Owns transient overlay state and process execution associated with overlays.
///
/// Overlay windows and buffers remain canonical resources in `Ui`. This owner
/// returns their IDs to the coordinator when UI resources must be opened or
/// closed instead of reaching into `Ui` itself.
#[derive(Default)]
pub(crate) struct OverlayRuntime {
    execution: Option<ExecHandle>,
    search: SearchState,
    deferred_dialogs: DeferredDialogs,
    /// The open approval, actionable only from the modal that opened for it.
    pub(crate) open_approval: Option<(crate::smelt_edit::ModalOwner, u64)>,
    /// Alive while a Lua request holds the agent's place on screen, even
    /// between the dialogs it opens. A request the Lua VM drops frees it.
    dialog_reservation: std::rc::Weak<()>,
}

impl OverlayRuntime {
    pub(crate) fn install_execution(&mut self, handle: ExecHandle) {
        self.execution = Some(handle);
    }

    pub(crate) fn execution_is_running(&self) -> bool {
        self.execution.is_some()
    }

    /// Stop the running job, which still delivers its final output.
    pub(crate) fn cancel_execution(&self) {
        if let Some(handle) = &self.execution {
            handle.kill.cancel();
        }
    }

    pub(crate) async fn next_execution_event(&mut self) -> Option<ExecEvent> {
        match self.execution.as_mut() {
            Some(handle) => handle.rx.recv().await,
            None => std::future::pending().await,
        }
    }

    pub(crate) fn finish_execution(&mut self) {
        self.execution = None;
    }

    pub(super) fn search_state(&self) -> &SearchState {
        &self.search
    }

    pub(super) fn search_state_mut(&mut self) -> &mut SearchState {
        &mut self.search
    }

    pub(crate) fn search_session(&self) -> Option<&SearchSession> {
        self.search.session.as_ref()
    }

    pub(crate) fn take_search_session(&mut self) -> Option<SearchSession> {
        self.search.session.take()
    }

    pub(crate) fn install_search_session(&mut self, session: SearchSession) {
        self.search.session = Some(session);
    }

    /// The match of a search outside the transcript and the buffer tick it was
    /// found at.
    pub(super) fn document_search_mut(&mut self) -> Option<(&mut Option<DocRange>, &mut u64)> {
        match &mut self.search.session.as_mut()?.backend {
            SearchBackend::Document {
                current,
                changedtick,
            } => Some((current, changedtick)),
            SearchBackend::Transcript(_) => None,
        }
    }

    pub(crate) fn replace_current_transcript_search_match(
        &mut self,
        matched: TranscriptSearchMatch,
    ) {
        let Some(SearchSession {
            backend: SearchBackend::Transcript(transcript),
            ..
        }) = self.search.session.as_mut()
        else {
            return;
        };
        let Some(current) = transcript.current else {
            return;
        };
        let Some(active) = transcript.matches.get_mut(current) else {
            return;
        };
        *active = matched;
    }

    pub(super) fn transcript_search_store(
        &self,
    ) -> Option<&super::transcript_search::TranscriptSearchStore> {
        self.search.transcript_store.as_ref()
    }

    pub(super) fn install_transcript_search_store(
        &mut self,
        store: super::transcript_search::TranscriptSearchStore,
    ) {
        self.search.transcript_store = Some(store);
    }

    pub(crate) fn deferred_dialogs(&self) -> &DeferredDialogs {
        &self.deferred_dialogs
    }

    pub(crate) fn reserve_dialog(&mut self) -> std::rc::Rc<()> {
        let reservation = std::rc::Rc::new(());
        self.dialog_reservation = std::rc::Rc::downgrade(&reservation);
        reservation
    }

    pub(crate) fn dialog_is_reserved(&self) -> bool {
        self.dialog_reservation.strong_count() > 0
    }

    pub(crate) fn deferred_dialogs_mut(&mut self) -> &mut DeferredDialogs {
        &mut self.deferred_dialogs
    }
}
