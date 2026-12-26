use super::dialog::DeferredDialogs;
use super::search::{SearchBackend, SearchSession, SearchState};
use super::transcript::TranscriptSearchMatch;
use smelt_edit::DocRange;

/// Owns transient overlay state.
///
/// Overlay windows and buffers remain canonical resources in `Ui`. This owner
/// returns their IDs to the coordinator when UI resources must be opened or
/// closed instead of reaching into `Ui` itself.
#[derive(Default)]
pub(crate) struct OverlayRuntime {
    search: SearchState,
    deferred_dialogs: DeferredDialogs,
    /// The open approval, actionable only from the modal that opened for it.
    pub(crate) open_approval: Option<(smelt_edit::ModalOwner, String)>,
    /// Alive while a Lua request holds the agent's place on screen, even
    /// between the dialogs it opens. A request the Lua VM drops frees it.
    dialog_reservation: std::rc::Weak<()>,
}

impl OverlayRuntime {
    pub(super) fn search_state(&self) -> &SearchState {
        &self.search
    }

    pub(super) fn search_state_mut(&mut self) -> &mut SearchState {
        &mut self.search
    }

    pub(crate) fn search_session(&self) -> Option<&SearchSession> {
        self.search.session.as_ref()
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
            SearchBackend::Transcript { .. } => None,
        }
    }

    /// The search in the transcript is at `matched`.
    pub(super) fn set_transcript_search_match(&mut self, matched: TranscriptSearchMatch) {
        let session = self.search.session.as_mut();
        if let Some(SearchBackend::Transcript { current }) = session.map(|it| &mut it.backend) {
            *current = Some(matched);
        }
    }

    /// Approval `request` is settled, whether its dialog was open or waited.
    pub(crate) fn settle_approval(&mut self, request: &str) {
        self.open_approval.take_if(|(_, open)| open == request);
        self.deferred_dialogs.settle_confirm(request);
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
