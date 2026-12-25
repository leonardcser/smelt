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
use smelt_harness::session_host::dispatch::Origin;
use smelt_transcript::transcript_model::ConfirmRequest;
use std::sync::Arc;

pub(super) enum Shown {
    /// The approval in this app's registry.
    Tool {
        handle: u64,
        call: Arc<ToolRequest>,
    },
    Question,
    /// The session heard the user's answer, or is about to.
    Answered,
}

impl Viewer {
    fn asked_by(&self, handle: u64) -> Option<(&String, &Arc<ToolRequest>)> {
        self.asked.iter().find_map(|(request, shown)| match shown {
            Shown::Tool { handle: own, call } if *own == handle => Some((request, call)),
            _ => None,
        })
    }

    /// Sends `answer`. If it does not arrive, the session's state says that the
    /// request is still open.
    fn answer(&mut self, request: String, answer: Value) {
        self.asked.insert(request.clone(), Shown::Answered);
        let action = Action::Answer {
            request: request.clone(),
            answer,
        };
        let what = super::status::What::of(&action);
        let (key, acted) = self.session.act_named(action);
        self.status.sent(key.clone(), what);
        let reports = self.reports.clone();
        tokio::spawn(async move {
            let news = match acted.await {
                Ok(acted) => News::Acted { key, acted },
                Err(error) => News::Unanswered { request, error },
            };
            let _ = reports.send(news).await;
        });
    }
}

impl TuiApp {
    pub(super) fn show_asks(&mut self, asks: Vec<Ask>) {
        let Some(viewer) = self.viewer_mut() else {
            return;
        };
        let known = std::mem::take(&mut viewer.asked);
        let (kept, settled): (Vec<_>, Vec<_>) = known
            .into_iter()
            .partition(|(request, _)| asks.iter().any(|ask| ask.request() == request));
        viewer.asked.extend(kept);
        for (request, shown) in settled {
            match shown {
                Shown::Tool { handle, .. } => {
                    self.overlays.open_approval = self
                        .overlays
                        .open_approval
                        .take()
                        .filter(|(_, open)| *open != handle);
                    self.core.settle_confirm(handle, "elsewhere");
                }
                Shown::Question => self.with_lua(|lua| lua.hide_question(&request)),
                Shown::Answered => {}
            }
        }
        for ask in asks {
            if self
                .viewer()
                .is_none_or(|viewer| viewer.asked.contains_key(ask.request()))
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
                let handle = self.core.confirms.wait(ConfirmRequest {
                    invocation_id: protocol::InvocationId::new(0),
                    call_id: String::new(),
                    tool_name: call.tool.clone(),
                    provider: None,
                    native: None,
                    args: call.args.clone(),
                    access: call.access,
                    summary: call.summary.clone(),
                    request_id: 0,
                });
                self.overlays
                    .deferred_dialogs_mut()
                    .push_confirm(handle, Origin::NativeSession);
                Shown::Tool { handle, call }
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
            viewer.asked.insert(request, shown);
        }
    }

    pub(super) fn with_lua(&mut self, run: impl FnOnce(&smelt_core::lua::runtime::LuaExecution)) {
        let lua = smelt_core::lua::LuaRuntime::execution(&self.lua);
        crate::lua::scope_app(self, || run(&lua));
    }

    /// What the session asks in approval `handle`.
    pub(in crate::app) fn asked_elsewhere(&self, handle: u64) -> Option<Arc<ToolRequest>> {
        Some(self.viewer()?.asked_by(handle)?.1.clone())
    }

    /// Sends the user's decision on approval `handle` to the session.
    pub(in crate::app) fn answer_elsewhere(&mut self, handle: u64, approval: Approval) -> bool {
        let Some(viewer) = self.viewer_mut() else {
            return false;
        };
        let Some(request) = viewer.asked_by(handle).map(|(request, _)| request.clone()) else {
            return false;
        };
        viewer.answer(request, json!(approval));
        self.core.settle_confirm(handle, approval.choice.as_str());
        true
    }

    pub(super) fn answer_question(&mut self, request: &str, answer: Value) -> Result<(), String> {
        let viewer = self.viewer_mut().ok_or("no session is shown")?;
        if !matches!(viewer.asked.get(request), Some(Shown::Question)) {
            return Err("the question is no longer pending".into());
        }
        viewer.answer(request.to_owned(), answer);
        Ok(())
    }
}
