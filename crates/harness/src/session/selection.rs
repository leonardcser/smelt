//! The model, mode, reasoning effort and fast mode that the session runs with.

use super::context_window::ContextWindowRequest;
use super::Session;
use protocol::{AgentMode, ReasoningEffort, UiCommand};
use smelt_core::part::Part;
use smelt_core::signals::NotificationOperation;

enum ModeNotePolicy {
    Append,
    Suppress,
}

impl Session {
    fn warn_if_recent_write_failed(&mut self, choice: &str, result: std::io::Result<()>) {
        if let Err(error) = result {
            self.notify_warn(format!("failed to remember {choice}: {error}"));
        }
    }

    /// Restoring a session must not overwrite the user's last explicit pick.
    pub fn apply_resolved_model(&mut self, mut active: smelt_core::ActiveModel, record: bool) {
        self.dismiss_operation_notification(NotificationOperation::ModelCredentials);
        let api_key = self
            .resolve_api_key_for_env(&active.api_key_env, NotificationOperation::ModelCredentials);
        if api_key.is_none() {
            active.availability = smelt_core::ModelAvailability::Unavailable {
                reason: smelt_core::ModelUnavailableReason::MissingCredentials,
            };
        }
        if self.core.config.active_model() == Some(&active)
            && self.core.config.model_selection.requested_key.as_deref()
                == Some(active.key.as_str())
        {
            return;
        }
        if record && self.block_read_only_mutation("change read-only session settings") {
            return;
        }
        let old_reasoning = self.core.config.reasoning_effort.clone();
        self.core.config.revision = self.core.config.revision.wrapping_add(1);
        let key = active.key.clone();
        self.core.select_model(
            active,
            if record {
                smelt_core::ModelSelectionSource::User
            } else {
                smelt_core::ModelSelectionSource::Session
            },
        );
        if record {
            self.save_choices();
        }
        if record && self.core.config.remember.model {
            let result = self.core.recent.set_selected_model(key);
            self.warn_if_recent_write_failed("model selection", result);
        }
        self.warn_if_api_base_normalized();
        if self.active_agent_turn_id().is_some() {
            if let Some(api_key) = api_key {
                let target = self
                    .core
                    .config
                    .active_model()
                    .expect("model selection was just installed")
                    .target(api_key);
                self.core.engine.send(UiCommand::SetTurnModel {
                    target: Box::new(target),
                    system_prompt: self.system_prompt_sections().join(),
                });
            }
        }
        if self.core.config.reasoning_effort != old_reasoning {
            self.publish_reasoning_effort_change(old_reasoning.clone());
            if record {
                self.notify(format!(
                    "reasoning: {} ({} unavailable on this model)",
                    self.core.config.reasoning_effort.label(),
                    old_reasoning.label(),
                ));
            }
        }
        self.core.engine.send(UiCommand::SetFastMode {
            enabled: self.fast_mode_active(),
        });
        self.publish_selection_signals();
        let identity = self.active_context_token_identity();
        if record {
            self.conversation.clear_token_baseline(identity);
        } else {
            self.conversation
                .document_mut()
                .clear_token_baseline_for_loaded_model(identity);
        }
        self.request_context_window(ContextWindowRequest::Reconcile);
    }

    pub fn fast_mode(&self) -> bool {
        self.conversation
            .session()
            .fast_mode
            .unwrap_or(self.core.config.settings.fast_mode)
    }

    pub fn fast_mode_supported(&self) -> bool {
        self.core.config.fast_mode_supported()
    }

    pub(crate) fn fast_mode_active(&self) -> bool {
        self.fast_mode_supported() && self.fast_mode()
    }

    pub fn set_fast_mode(&mut self, enabled: bool) {
        self.conversation.set_fast_mode(enabled);
        self.schedule_session_save();
        self.core.engine.send(UiCommand::SetFastMode {
            enabled: self.fast_mode_active(),
        });
    }

    /// `record=false` skips the `recent.json` write so session
    /// resume doesn't overwrite the user's last explicit pick.
    pub fn set_mode(&mut self, mode: AgentMode, record: bool) {
        self.apply_mode(mode, record, ModeNotePolicy::Append);
    }

    pub(crate) fn sync_native_mode(&mut self, mode: AgentMode) {
        self.apply_mode(mode, false, ModeNotePolicy::Suppress);
        self.sync_agent_mode_applied();
        self.save_choices();
    }

    pub(crate) fn restore_mode_after_rewind(&mut self, mode: AgentMode) {
        self.apply_mode(mode, false, ModeNotePolicy::Suppress);
    }

    fn apply_mode(&mut self, mode: AgentMode, record: bool, note_policy: ModeNotePolicy) {
        if record && self.block_read_only_mutation("change read-only session mode") {
            return;
        }
        let old = self.core.config.mode.clone();
        if old == mode {
            return;
        }
        self.core.config.revision = self.core.config.revision.wrapping_add(1);
        self.core.config.mode = mode.clone();
        if record && self.core.config.remember.mode {
            let result = self.core.recent.set_mode(self.core.config.mode.clone());
            self.warn_if_recent_write_failed("mode", result);
        }
        // Publish new mode before Lua/tool snapshots for future requests.
        self.publish_selection_signals();
        self.drain_signals_pending();
        match note_policy {
            ModeNotePolicy::Append => self.sync_mode_to_engine(old),
            ModeNotePolicy::Suppress => {
                self.forget_mode_sync();
                self.core.engine.send(UiCommand::SetMode { mode });
                self.recheck_confirms();
            }
        }
        if record {
            self.save_choices();
        }
    }

    /// The note that tells the model it is now in `mode`.
    pub(crate) fn mode_note_text(&mut self, mode: &AgentMode) -> String {
        let mode_name = mode.as_str().to_string();
        // Claude Code brings its own plan mode instructions.
        let native_plan =
            *mode == AgentMode::plan()
                && self.core.config.active_model().is_some_and(|model| {
                    smelt_llm::BackendKind::is_claude_code(&model.provider_type)
                });
        if native_plan {
            format!("now in {mode_name} mode. smelt's permission policy applies; continue using Claude Code's native tools and smelt's complementary tools.")
        } else {
            self.with_lua(|lua| lua.mode_note(&mode_name))
        }
    }

    fn publish_reasoning_effort_change(&mut self, previous: ReasoningEffort) {
        self.publish_selection_signals();
        if !self.agent_is_running() {
            self.sync_reasoning_effort_applied();
        }
        self.sync_reasoning_effort_to_engine(previous);
    }

    /// `record=false` skips the `recent.json` write so session
    /// resume doesn't overwrite the user's last explicit pick.
    pub fn set_reasoning_effort(
        &mut self,
        effort: ReasoningEffort,
        record: bool,
    ) -> Result<(), String> {
        let effort = if record {
            self.core.config.check_reasoning(&effort)?;
            effort
        } else {
            self.core.config.restored_reasoning(effort)
        };
        if self.core.config.reasoning_effort == effort {
            return Ok(());
        }
        if record && self.block_read_only_mutation("change read-only session reasoning effort") {
            return Ok(());
        }
        self.core.config.revision = self.core.config.revision.wrapping_add(1);
        let previous = std::mem::replace(&mut self.core.config.reasoning_effort, effort.clone());
        if record {
            self.save_choices();
        }
        if record && self.core.config.remember.reasoning_effort {
            let result = self.core.recent.set_reasoning_effort(effort.clone());
            self.warn_if_recent_write_failed("reasoning effort", result);
        }
        self.publish_reasoning_effort_change(previous);
        Ok(())
    }

    pub(crate) fn sync_agent_mode_applied(&mut self) {
        self.conversation.applied_mode = self.core.config.mode.clone();
    }

    pub fn sync_reasoning_effort_applied(&mut self) {
        self.conversation.applied_reasoning_effort = self.core.config.reasoning_effort.clone();
    }
}
