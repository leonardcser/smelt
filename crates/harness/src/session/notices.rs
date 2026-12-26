//! What the session tells its user besides what every part does.

use super::Session;
use smelt_core::messages::{MessageKind, Notice};
use smelt_core::part::Part;
use smelt_core::signals::{NotificationOperation, NotificationScope};

impl Session {
    pub fn notify_application_error_sticky(&mut self, message: String) {
        self.notify_error_sticky(NotificationScope::Application, message);
    }

    pub(crate) fn notify_session_error_sticky_for(&mut self, session_id: &str, message: String) {
        self.notify_error_sticky(NotificationScope::Session(session_id.to_string()), message);
    }

    pub fn notify_session_error_sticky(&mut self, message: String) {
        let session_id = self.conversation.id().to_owned();
        self.notify_session_error_sticky_for(&session_id, message);
    }

    pub fn notify_turn_error_sticky(&mut self, message: String) {
        self.notify_error_sticky(NotificationScope::Turn, message);
    }

    pub(super) fn notify_save_failure(&mut self, message: &str) {
        let session_id = self.conversation.id().to_owned();
        self.notify_session_save_failure(&session_id, message);
    }

    pub fn notify_session_save_failure(&mut self, session_id: &str, message: &str) {
        protocol::log::entry(
            protocol::log::Level::Error,
            "session_save_failed",
            &serde_json::json!({
                "session_id": session_id,
                "message": message,
            }),
        );
        // A prefix still resumes the session and leaves the one-line notice room for the cause.
        let short_id = session_id.get(..8).unwrap_or(session_id);
        self.notify_operation_error_sticky(
            NotificationOperation::SessionPersistence(session_id.to_string()),
            format!("failed to save session {short_id}: {message}"),
        );
    }

    pub(crate) fn notify_session_persistence_failure(
        &mut self,
        session_id: &str,
        cause: &smelt_session::writer::PersistenceCause,
    ) {
        let message = match cause.class {
            smelt_session::writer::PersistenceFailureClass::Ownership => cause.message.clone(),
            smelt_session::writer::PersistenceFailureClass::Invariant
            | smelt_session::writer::PersistenceFailureClass::Environment
            | smelt_session::writer::PersistenceFailureClass::Unavailable => format!(
                "{}; fix the storage problem, then run /retry-save to continue this session",
                cause.message
            ),
        };
        self.notify_session_save_failure(session_id, &message);
    }

    pub fn dismiss_session_save_failure_notification(&mut self, session_id: &str) {
        self.dismiss_operation_notification(NotificationOperation::SessionPersistence(
            session_id.to_owned(),
        ));
    }

    /// A notice about the session that stays while it is open.
    pub(super) fn notify_session_info_sticky(&mut self, message: String) {
        let notice = Notice {
            kind: MessageKind::Info,
            source: "smelt".into(),
            body: message,
        };
        let scope = NotificationScope::Session(self.conversation.id().to_owned());
        self.record_scoped_notice(notice, true, scope);
    }

    pub fn warn_if_api_base_normalized(&mut self) {
        let Some(active) = self.core.config.active_model() else {
            return;
        };
        let Some(hint) = smelt_llm::api_base_normalization_hint(&active.api_base) else {
            return;
        };
        let key = format!(
            "{}\n{}\n{}",
            active.provider_type, hint.original, hint.normalized
        );
        if !self.api_base_normalization_warnings.insert(key) {
            return;
        }
        self.record_notice(
            MessageKind::Warning,
            "config".into(),
            format!(
                "api_base includes /{}; using {} instead.\nSet api_base to the base URL to avoid ambiguity.",
                hint.endpoint, hint.normalized
            ),
        );
    }
}
