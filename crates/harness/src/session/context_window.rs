//! How much context the active model takes, which its provider tells.

use super::status::ControllerRevisionStatus;
use super::{Event, Session};

#[derive(Clone, Debug, PartialEq)]
pub struct ContextWindowTarget {
    pub model_key: String,
    pub model: String,
    pub api_base: String,
    pub provider_type: String,
    pub config: protocol::ModelConfig,
}

impl ContextWindowTarget {
    pub fn from_active(model: &smelt_core::ActiveModel) -> Self {
        Self {
            model_key: model.key.clone(),
            model: model.model_name.clone(),
            api_base: model.api_base.clone(),
            provider_type: model.provider_type.clone(),
            config: model.config.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextWindowRequest {
    Reconcile,
    Refresh,
}

#[derive(Debug)]
pub struct ContextWindowUpdate {
    pub revision: u64,
    pub target: ContextWindowTarget,
    pub result: Result<Option<u32>, String>,
}

#[derive(Default)]
pub(super) struct ContextWindowController {
    desired: Option<ContextWindowTarget>,
    desired_revision: u64,
    observed_revision: u64,
    error: Option<String>,
}

impl ContextWindowController {
    fn prepare(
        &mut self,
        desired: Option<ContextWindowTarget>,
        request: ContextWindowRequest,
    ) -> Option<u64> {
        if request == ContextWindowRequest::Reconcile && self.desired == desired {
            return None;
        }
        self.desired_revision = self.desired_revision.wrapping_add(1);
        self.desired = desired;
        self.error = None;
        Some(self.desired_revision)
    }

    fn accept(&mut self, update: &ContextWindowUpdate) -> bool {
        if update.revision != self.desired_revision || self.desired.as_ref() != Some(&update.target)
        {
            return false;
        }
        self.observed_revision = update.revision;
        self.error = update.result.as_ref().err().cloned();
        true
    }

    pub(super) fn status(&self) -> ControllerRevisionStatus {
        ControllerRevisionStatus {
            desired_revision: self.desired_revision,
            observed_revision: self.observed_revision,
            error: self.error.clone(),
        }
    }
}

impl Session {
    /// Asks for the context window of the active model in the background.
    /// Reconciling asks once per target; an explicit refresh asks again.
    pub fn request_context_window(&mut self, request: ContextWindowRequest) {
        let Some(active) = self.core.config.active_model() else {
            if self.context_window.prepare(None, request).is_some() {
                self.core.config.context_window = None;
            }
            return;
        };
        // A native agent compacts on its own, and without a user nobody sees
        // how full its context is.
        let native = smelt_llm::BackendKind::agent_of(&active.provider_type).is_some();
        if native && !self.core.frontend.is_interactive() {
            return;
        }
        let Ok(api_key) =
            smelt_core::credentials::lookup_api_key(&active.api_key_env, |key| std::env::var(key))
        else {
            return;
        };
        let target = ContextWindowTarget::from_active(active);
        let Some(revision) = self.context_window.prepare(Some(target.clone()), request) else {
            return;
        };
        let Some(client) = self.platform.http_client() else {
            return;
        };
        let events = self.platform.event_sender();
        tokio::spawn(async move {
            let provider = smelt_llm::Provider::new(
                target.api_base.clone(),
                api_key,
                &target.provider_type,
                client,
            )
            .with_model_config(target.config.clone());
            let result = engine::fetch_context_window(&provider, &target.model).await;
            let update = ContextWindowUpdate {
                revision,
                target,
                result,
            };
            let _ = events.send(Event::ContextWindow(Box::new(update)));
        });
    }

    pub fn apply_context_window_update(&mut self, update: ContextWindowUpdate) {
        if !self.context_window.accept(&update) {
            return;
        }
        if let Ok(value) = update.result {
            if self.core.config.context_window != value {
                self.core.config.revision = self.core.config.revision.wrapping_add(1);
                self.core.config.context_window = value;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(model: &str) -> ContextWindowTarget {
        ContextWindowTarget {
            model_key: model.into(),
            model: model.into(),
            api_base: "https://example.test".into(),
            provider_type: "test".into(),
            config: protocol::ModelConfig::default(),
        }
    }

    #[test]
    fn context_window_controller_rejects_stale_updates() {
        let mut controller = ContextWindowController::default();
        let old_target = target("old");
        let old_revision = controller
            .prepare(Some(old_target.clone()), ContextWindowRequest::Reconcile)
            .unwrap();
        let new_target = target("new");
        let new_revision = controller
            .prepare(Some(new_target.clone()), ContextWindowRequest::Reconcile)
            .unwrap();

        assert!(!controller.accept(&ContextWindowUpdate {
            revision: old_revision,
            target: old_target,
            result: Ok(Some(1)),
        }));
        assert!(controller.accept(&ContextWindowUpdate {
            revision: new_revision,
            target: new_target,
            result: Ok(Some(2)),
        }));
        assert_eq!(controller.status().observed_revision, new_revision);
    }

    #[test]
    fn context_window_reconciliation_deduplicates_but_refresh_starts_one_revision() {
        let mut controller = ContextWindowController::default();
        let target = target("same-model");
        let initial = controller
            .prepare(Some(target.clone()), ContextWindowRequest::Reconcile)
            .unwrap();
        assert!(controller
            .prepare(Some(target.clone()), ContextWindowRequest::Reconcile)
            .is_none());
        let refreshed = controller
            .prepare(Some(target.clone()), ContextWindowRequest::Refresh)
            .unwrap();
        assert_eq!(refreshed, initial + 1);
        assert!(!controller.accept(&ContextWindowUpdate {
            revision: initial,
            target: target.clone(),
            result: Err("stale failure".into()),
        }));
        assert_eq!(controller.status().error, None);
        assert!(controller.accept(&ContextWindowUpdate {
            revision: refreshed,
            target: target.clone(),
            result: Err("discovery failed".into()),
        }));
        assert_eq!(
            controller.status().error.as_deref(),
            Some("discovery failed")
        );
        let retry = controller
            .prepare(Some(target.clone()), ContextWindowRequest::Refresh)
            .unwrap();
        assert_eq!(retry, refreshed + 1);
        assert_eq!(controller.status().error, None);
        assert!(controller.accept(&ContextWindowUpdate {
            revision: retry,
            target,
            result: Ok(Some(65_536)),
        }));
        assert_eq!(controller.status().observed_revision, retry);
        assert_eq!(controller.status().error, None);
    }
}
