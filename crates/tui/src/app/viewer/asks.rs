//! What the session waits for its user to decide, shown here.
//!
//! This side only opens a dialog for each request, sends what the user chose, and
//! closes the dialog once the request is gone, whoever answered it.

use crate::app::TuiApp;
use protocol::ask::{Approval, ToolRequest};
use serde_json::{json, Value};
use smelt_core::part::Part;
use smelt_core::signals::ConfirmRequested;
use smelt_edit::ModalOwner;
use smelt_transcript::transcript_model::ConfirmChoice;
use smelt_viewer::{Asks, NewAsk, RequestView};
use std::rc::Rc;
use std::sync::Arc;

impl TuiApp {
    pub(super) fn show_asks(&mut self, asks: Asks) {
        self.hide_asks(asks.settled);
        for (request, ask) in asks.new {
            match ask {
                NewAsk::Tool(call) => self
                    .overlays
                    .deferred_dialogs_mut()
                    .push_confirm(Rc::new(ConfirmRequested { request, call })),
                NewAsk::Question { name, data } => {
                    self.with_lua(move |lua| lua.show_question(&request, &name, &data));
                }
            }
        }
        self.pump_lua();
        self.open_deferred_dialogs();
    }

    /// Closes what shows the requests that are `settled`.
    pub(super) fn hide_asks(&mut self, settled: Vec<(String, RequestView)>) {
        for (request, shown) in settled {
            match shown {
                RequestView::Tool(_) => {
                    self.overlays.settle_approval(&request);
                    self.core.announce_confirm(request, "elsewhere");
                }
                RequestView::Question => self.with_lua(|lua| lua.hide_question(&request)),
                RequestView::Answered => {}
            }
        }
    }

    /// The call that approval `request` is about, while it is pending.
    pub(crate) fn asked(&self, request: &str) -> Option<Arc<ToolRequest>> {
        match self.viewer()?.shown_request(request)? {
            RequestView::Tool(call) => Some(call.clone()),
            RequestView::Question | RequestView::Answered => None,
        }
    }

    /// The modal `owner` closed. Without an answer to the approval that it asked
    /// about, that is a no.
    pub(in crate::app) fn release_approval(&mut self, owner: ModalOwner) {
        let open = &mut self.overlays.open_approval;
        if let Some((_, request)) = open.take_if(|(open, _)| *open == owner) {
            self.answer_approval(&request, Approval::denied("the user closed the dialog"));
        }
    }

    /// Answers `request` from its open dialog. Returns false unless that dialog
    /// can take an answer now.
    pub(crate) fn answer_confirm(
        &mut self,
        request: &str,
        choice: ConfirmChoice,
        message: Option<String>,
    ) -> bool {
        let Some(owner) = self.ui.active_modal_owner() else {
            return false;
        };
        let open = self.overlays.open_approval.as_ref();
        if open.is_none_or(|(modal, open)| *modal != owner || open != request)
            || self.dialog_keys_guarded()
            || self.lua_candidate_loading()
        {
            return false;
        }
        let Some(call) = self.asked(request) else {
            return false;
        };
        if matches!(choice, ConfirmChoice::SessionPath) && call.scope.is_none() {
            return false;
        }
        self.answer_approval(request, Approval { choice, message })
    }

    /// Sends the user's decision on approval `request` to the session.
    pub(in crate::app) fn answer_approval(&mut self, request: &str, approval: Approval) -> bool {
        if self.asked(request).is_none() {
            return false;
        }
        let Some(viewer) = self.viewer_mut() else {
            return false;
        };
        viewer.answer(request.to_owned(), json!(approval));
        self.overlays.settle_approval(request);
        self.core
            .announce_confirm(request.to_owned(), approval.choice.as_str());
        true
    }

    /// Answers a question from its dialog, unless it is settled.
    pub(crate) fn answer_question(&mut self, request: String, answer: Value) {
        let Some(viewer) = self.viewer_mut() else {
            return;
        };
        if matches!(viewer.shown_request(&request), Some(RequestView::Question)) {
            viewer.answer(request, answer);
        }
    }
}
