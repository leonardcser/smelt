//! Prepare a turn from a stable history snapshot. Workers can read files
//! and stored history but cannot change a live session or its read cache.

use protocol::{Content, ContentPart};
use smelt_session::history::{ModelHistoryRead, TurnHistoryForm};
use smelt_tools::workspace::Workspace;
use std::sync::Arc;

/// How the backend of `provider_type` receives a turn's history.
pub(crate) fn history_form(provider_type: &str) -> TurnHistoryForm {
    if smelt_llm::BackendKind::is_agent(provider_type) {
        TurnHistoryForm::Identity
    } else {
        TurnHistoryForm::Items
    }
}

pub(crate) struct RequestInput {
    content: Content,
    history: ModelHistoryRead,
    form: TurnHistoryForm,
    expand: Option<(Arc<dyn Workspace>, String)>,
}

pub(crate) struct PreparedRequestInput {
    pub history: protocol::TurnHistory,
    pub content: Content,
    pub observations: Vec<(String, smelt_tools::fs::FileState)>,
}

impl RequestInput {
    pub fn new(content: Content, history: ModelHistoryRead, provider: &str) -> Self {
        Self {
            content,
            history,
            form: history_form(provider),
            expand: None,
        }
    }

    pub(crate) fn expand_files(&mut self, workspace: Arc<dyn Workspace>, cwd: String) {
        self.expand = Some((workspace, cwd));
    }

    pub(crate) fn needs_io(&self) -> bool {
        self.expand.is_some() || self.history.needs_storage(self.form)
    }

    pub fn prepare(self, cancelled: impl Fn() -> bool) -> Result<PreparedRequestInput, String> {
        if cancelled() {
            return Err("request preparation cancelled".into());
        }
        let mut observations = Vec::new();
        let mut content = self.content;
        if let Some((workspace, cwd)) = self.expand {
            let mut expand = |text: &mut String| {
                let expanded =
                    super::file_ref::prepare_at_file_refs(workspace.as_ref(), text, &cwd);
                observations.extend(expanded.observations);
                *text = expanded.text;
            };
            match &mut content {
                Content::Text(text) => expand(text),
                Content::Parts(parts) => {
                    for part in parts {
                        if cancelled() {
                            return Err("request preparation cancelled".into());
                        }
                        if let ContentPart::Text { text } = part {
                            expand(text);
                        }
                    }
                }
            }
        }
        if cancelled() {
            return Err("request preparation cancelled".into());
        }
        let history = self.history.read_turn(self.form)?;
        Ok(PreparedRequestInput {
            history,
            content,
            observations,
        })
    }
}
