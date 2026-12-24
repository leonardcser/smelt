//! Custom-command data shared by queued and immediately submitted turns.

use super::queue::PreparingCommand;
use super::{PromptWorkState, QueueStage, QueuedInput, TuiApp};
use smelt_harness::session_host::schedule;

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct CommandOverrides {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub top_k: Option<u32>,
    pub min_p: Option<f64>,
    pub repeat_penalty: Option<f64>,
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CustomCommand {
    pub name: String,
    pub display: String,
    pub body: String,
    pub overrides: CommandOverrides,
}

impl CustomCommand {
    pub(super) fn into_turn_parts(self) -> (String, String, super::CommandScope) {
        let scope = super::CommandScope {
            name: Some(self.name),
            overrides: self.overrides,
        };
        (format!("/{}", self.display), self.body, scope)
    }
}

impl TuiApp {
    fn command_sent_at_ms(&self) -> u64 {
        smelt_core::lua::current_command_sent_at_ms()
            .unwrap_or_else(|| protocol::clock::unix_time_ms(self.core.clock.as_ref()))
    }

    pub(crate) fn submit_custom_command(&mut self, command: CustomCommand) {
        let sent_at_ms = self.command_sent_at_ms();
        if self.prompt_work_state() == PromptWorkState::Idle {
            self.begin_custom_command_turn(command, sent_at_ms);
        } else {
            self.queue_command_input(QueuedInput::custom_command_request(command, sent_at_ms));
        }
    }

    pub(crate) fn prepare_command(
        &mut self,
        display: String,
    ) -> Option<tokio_util::sync::CancellationToken> {
        let preparation = smelt_core::lua::current_task_cancel()?;
        let command = PreparingCommand {
            display: format!("/{display}"),
            sent_at_ms: self.command_sent_at_ms(),
            preparation: preparation.clone(),
        };
        if self.prompt_work_state() == PromptWorkState::Idle {
            self.begin_preparing_command_turn(command, false);
        } else if !self.queue_command_input(QueuedInput::PreparingCommand(command)) {
            return None;
        }
        Some(preparation)
    }

    fn queue_command_input(&mut self, queued: QueuedInput) -> bool {
        let target = smelt_core::lua::current_command_queue_target().unwrap_or(QueueStage::Turn);
        schedule::enqueue(self, target, queued)
    }

    pub(crate) fn submit_custom_command_continuation(
        &mut self,
        command: CustomCommand,
        continuation_token: u64,
    ) -> bool {
        if self.prompt_input_is_busy()
            || self.modal_blocks_agent()
            || self.conversation.runtime.turns.pause.is_some()
            || self.queue().has_waiting()
            || !self
                .conversation
                .runtime
                .turns
                .consume_continuation(continuation_token)
        {
            return false;
        }
        let sent_at_ms = self.command_sent_at_ms();
        self.begin_custom_command_continuation(command, sent_at_ms)
            .is_accepted()
    }
}
