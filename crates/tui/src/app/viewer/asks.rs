//! What the session waits for its user to decide, shown here.
//!
//! The session settles every request. This side only opens a dialog for each
//! one, sends what the user chose, and closes the dialog once the request is
//! gone, whoever answered it.

use super::{News, Viewer};
use crate::app::TuiApp;
use protocol::ask::{Approval, Ask, ToolRequest};
use serde_json::{json, Value};
use smelt_control::Action;
use smelt_core::part::Part;
use smelt_core::signals::ConfirmRequested;
use smelt_edit::ModalOwner;
use smelt_transcript::transcript_model::ConfirmChoice;
use std::rc::Rc;
use std::sync::Arc;

pub(super) enum Shown {
    /// An approval, open or waiting for its turn.
    Tool(Arc<ToolRequest>),
    Question,
    /// The session heard the user's answer, or is about to.
    Answered,
}

impl Viewer {
    /// Sends `answer`. If it does not arrive, the session's state says that the
    /// request is still open.
    fn answer(&mut self, request: String, answer: Value) {
        self.known.asked.insert(request.clone(), Shown::Answered);
        let action = Action::Answer {
            request: request.clone(),
            answer,
        };
        self.ask(action, move |key, acted| match acted {
            Ok(acted) => News::Acted { key, acted },
            Err(error) => News::Unanswered {
                key,
                request,
                error,
            },
        });
    }
}

impl TuiApp {
    pub(super) fn show_asks(&mut self, asks: Vec<Ask>) {
        let Some(viewer) = self.viewer_mut() else {
            return;
        };
        let known = std::mem::take(&mut viewer.known.asked);
        let (kept, settled): (Vec<_>, Vec<_>) = known
            .into_iter()
            .partition(|(request, _)| asks.iter().any(|ask| ask.request() == request));
        viewer.known.asked.extend(kept);
        for (request, shown) in settled {
            match shown {
                Shown::Tool(_) => {
                    self.overlays.settle_approval(&request);
                    self.core.announce_confirm(request, "elsewhere");
                }
                Shown::Question => self.with_lua(|lua| lua.hide_question(&request)),
                Shown::Answered => {}
            }
        }
        for ask in asks {
            if self
                .viewer()
                .is_none_or(|viewer| viewer.known.asked.contains_key(ask.request()))
            {
                continue;
            }
            self.show_ask(ask);
        }
        self.pump_lua();
        self.open_deferred_dialogs();
    }

    fn show_ask(&mut self, ask: Ask) {
        let request = ask.request().to_owned();
        let shown = match ask {
            Ask::Tool { call, .. } => {
                let call = Arc::<ToolRequest>::from(call);
                self.overlays
                    .deferred_dialogs_mut()
                    .push_confirm(Rc::new(ConfirmRequested {
                        request: request.clone(),
                        call: call.clone(),
                    }));
                Shown::Tool(call)
            }
            Ask::Question { name, data, .. } => {
                let question = request.clone();
                self.with_lua(move |lua| lua.show_question(&question, &name, &data));
                Shown::Question
            }
            // Its approver decides, with a key.
            Ask::Change { .. } => return,
        };
        if let Some(viewer) = self.viewer_mut() {
            viewer.known.asked.insert(request, shown);
        }
    }

    /// The call that approval `request` is about, while it is pending.
    pub(crate) fn asked(&self, request: &str) -> Option<Arc<ToolRequest>> {
        match self.viewer()?.known.asked.get(request)? {
            Shown::Tool(call) => Some(call.clone()),
            Shown::Question | Shown::Answered => None,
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
        if matches!(viewer.known.asked.get(&request), Some(Shown::Question)) {
            viewer.answer(request, answer);
        }
    }
}
