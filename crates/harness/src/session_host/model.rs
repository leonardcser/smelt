//! The model a turn runs on.

/// How the backend of `provider_type` receives a turn's history.
pub fn history_form(provider_type: &str) -> smelt_session::history::TurnHistoryForm {
    if smelt_llm::BackendKind::is_agent(provider_type) {
        smelt_session::history::TurnHistoryForm::Identity
    } else {
        smelt_session::history::TurnHistoryForm::Items
    }
}
