//! What the session waits for its user to decide. It settles every request,
//! whoever answered it.

use super::Viewer;
use protocol::ask::{Ask, ToolRequest};
use serde_json::Value;
use smelt_control::Action;
use std::sync::Arc;

/// A request of the session that this UI shows.
pub enum RequestView {
    /// An approval, open or waiting for its turn.
    Tool(Arc<ToolRequest>),
    Question,
    /// The session heard the user's answer, or is about to.
    Answered,
}

/// How the requests of the session changed.
pub struct Asks {
    /// The ones that this UI showed and that are settled.
    pub settled: Vec<(String, RequestView)>,
    /// The ones to show from now on.
    pub new: Vec<(String, NewAsk)>,
}

/// A request that this UI does not show yet.
pub enum NewAsk {
    Tool(Arc<ToolRequest>),
    /// See [`Ask::Question`].
    Question {
        name: String,
        data: Value,
    },
}

impl Viewer {
    /// Sends `answer`. If it does not arrive, the session's state says that the
    /// request is still open.
    pub fn answer(&mut self, request: String, answer: Value) {
        self.known
            .asked
            .insert(request.clone(), RequestView::Answered);
        let action = Action::Answer {
            request: request.clone(),
            answer,
        };
        self.ask("send the answer", action, None, Some(request));
    }

    /// The session waits for `asks` now.
    pub(super) fn take_asks(&mut self, asks: Vec<Ask>) -> Asks {
        let known = std::mem::take(&mut self.known.asked);
        let (kept, settled): (Vec<_>, Vec<_>) = known
            .into_iter()
            .partition(|(request, _)| asks.iter().any(|ask| ask.request() == request));
        self.known.asked.extend(kept);
        let mut new = Vec::new();
        for ask in asks {
            if self.shown_request(ask.request()).is_some() {
                continue;
            }
            let (request, shown, ask) = match ask {
                Ask::Tool { request, call } => {
                    let call = Arc::<ToolRequest>::from(call);
                    (request, RequestView::Tool(call.clone()), NewAsk::Tool(call))
                }
                Ask::Question {
                    request,
                    name,
                    data,
                } => (
                    request,
                    RequestView::Question,
                    NewAsk::Question { name, data },
                ),
                // Its approver decides, with a key.
                Ask::Change { .. } => continue,
            };
            self.known.asked.insert(request.clone(), shown);
            new.push((request, ask));
        }
        Asks { settled, new }
    }

    /// How this UI shows `request`, if it does.
    pub fn shown_request(&self, request: &str) -> Option<&RequestView> {
        self.known.asked.get(request)
    }
}
