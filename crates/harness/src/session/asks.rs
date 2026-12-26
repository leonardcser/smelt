//! Requests to the model beside the conversation: the asks of plugins, and the
//! private questions of controllers.

use super::Session;
use smelt_core::host::QuestionReply;
use smelt_core::lua::ask::{AskContext, AskRequest};
use std::collections::HashMap;
use std::sync::atomic::Ordering;

/// The questions the model has not answered yet, by the ID of their ask.
#[derive(Default)]
pub struct Questions(HashMap<u64, QuestionReply>);

impl Questions {
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    /// Asks share their IDs with those of plugins. Only consume a response to
    /// one of these questions.
    pub(super) fn answer(&mut self, event: &protocol::EngineEvent) -> bool {
        let protocol::EngineEvent::EngineAskResponse { id, message, error } = event else {
            return false;
        };
        let Some(done) = self.0.remove(id) else {
            return false;
        };
        done(match error {
            Some(error) => Err(error.message.clone()),
            None => Ok(message
                .as_ref()
                .and_then(|m| m.content.as_ref())
                .map(|c| c.text_content().into_owned())
                .unwrap_or_default()),
        });
        true
    }

    /// Releases the waiters and their admission permits once no more responses
    /// can arrive.
    pub(super) fn fail(&mut self, reason: &str) {
        for (_, done) in self.0.drain() {
            done(Err(reason.into()));
        }
    }
}

impl Session {
    /// Sends `request`. With `system`, it stands alone; without, it inherits the
    /// session's system prompt, the tools it can run, its reasoning effort, and
    /// its history when `request.messages` is empty.
    pub(super) fn ask(
        &mut self,
        system: Option<String>,
        mut request: AskRequest,
    ) -> Result<(), String> {
        let open = self.conversation.open();
        let session_id = open.session().id.clone();
        let context = match system {
            Some(system) => AskContext::standalone(system, session_id),
            None => {
                request
                    .inherit_history(open.document().model_history_read(), open.artifact_dir())?;
                let audience = self.audience();
                let project = self.agent_project_context();
                let tools = project.tools.into_iter();
                let config = &self.core.config;
                AskContext {
                    system: project.system_prompt,
                    tools: tools.filter(|tool| audience.includes(tool)).collect(),
                    mode: config.mode.clone(),
                    reasoning_effort: config.reasoning_effort.clone(),
                    fast_mode: self.fast_mode(),
                    session_id,
                }
            }
        };
        smelt_core::lua::ask::send(&mut self.core, context, request)
    }

    /// A private question inherits the settled prefix, never writes a turn and
    /// never calls tools. The completion owns any admission permit until the
    /// backend answers, even when the caller has disconnected.
    pub(crate) fn ask_question(&mut self, text: String, done: QuestionReply) {
        if text.trim().is_empty() {
            return done(Err("expected a nonblank question".into()));
        }
        let ids = &self.lua.shared().services.next_callback_id;
        let id = ids.fetch_add(1, Ordering::Relaxed);
        let model = self.core.config.active_model();
        let request = AskRequest {
            id,
            question: Some(text),
            reply: protocol::AskReply::Text,
            model: model.map(|model| model.key.clone()),
            ..Default::default()
        };
        match self.ask(None, request) {
            Ok(()) => {
                self.clients.questions.0.insert(id, done);
            }
            Err(error) => done(Err(error)),
        }
    }
}
