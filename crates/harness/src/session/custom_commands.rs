//! Custom-command data shared by queued and immediately submitted turns.

use super::agent::{CommandScope, CommandTurnStart, TurnStart};
use super::queue::{PreparingCommand, QueuedInput};
use super::status::Intake;
use super::Session;
use lua_doc_derive::LuaOpts;
use smelt_kernel::queue::QueueStage;
use tokio_util::sync::CancellationToken;

/// Request settings of a command. Plugin commands set them in the header of
/// their Markdown file.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize, LuaOpts)]
#[serde(default)]
#[lua(name = "smelt.engine.CommandOverrides")]
pub struct CommandOverrides {
    /// Force a specific provider for this command's turn.
    pub provider: Option<String>,
    /// Force a specific model id.
    pub model: Option<String>,
    /// Sampling temperature override.
    pub temperature: Option<f64>,
    /// Nucleus-sampling cutoff override.
    pub top_p: Option<f64>,
    /// Top-k sampling cutoff override.
    pub top_k: Option<u32>,
    /// Minimum-probability cutoff override.
    pub min_p: Option<f64>,
    /// Repeat-penalty override.
    pub repeat_penalty: Option<f64>,
    /// Reasoning-effort override. Known and provider-defined string labels are accepted.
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
    pub(super) fn into_turn_parts(self) -> (String, String, CommandScope) {
        let scope = CommandScope {
            name: Some(self.name),
            overrides: self.overrides,
        };
        (format!("/{}", self.display), self.body, scope)
    }
}

impl Session {
    /// Runs `command` once nothing else does.
    pub(crate) fn submit_custom_command(&mut self, command: CustomCommand) {
        let sent_at_ms = self.command_sent_at_ms();
        if self.intake() == Intake::Idle {
            self.begin_custom_command(command, CommandTurnStart::Fresh, sent_at_ms);
        } else {
            self.queue_command_input(QueuedInput::custom_command_request(command, sent_at_ms));
        }
    }

    /// Runs `command` as what the last turn goes on with, if that still waits
    /// for it.
    pub(crate) fn submit_custom_command_continuation(
        &mut self,
        command: CustomCommand,
        continuation_token: u64,
    ) -> bool {
        if self.input_is_busy()
            || self.awaits_answer()
            || self.conversation.turns.pause.is_some()
            || self.queue().has_waiting()
            || !self
                .conversation
                .turns
                .consume_continuation(continuation_token)
        {
            return false;
        }
        let sent_at_ms = self.command_sent_at_ms();
        self.begin_custom_command(command, CommandTurnStart::ContinueFromLast, sent_at_ms)
            .is_accepted()
    }

    fn begin_custom_command(
        &mut self,
        command: CustomCommand,
        start: CommandTurnStart,
        sent_at_ms: u64,
    ) -> TurnStart {
        let (display, body, scope) = command.into_turn_parts();
        self.begin_command_request_turn(display, body, scope, start, sent_at_ms)
    }

    fn command_sent_at_ms(&self) -> u64 {
        smelt_core::lua::current_command_sent_at_ms().unwrap_or_else(|| self.now_ms())
    }

    /// Shows `/display` while the running task reads its command. Returns what
    /// cancels it.
    pub(crate) fn prepare_command(&mut self, display: String) -> Option<CancellationToken> {
        let preparation = smelt_core::lua::current_task_cancel()?;
        let command = PreparingCommand {
            display: format!("/{display}"),
            sent_at_ms: self.command_sent_at_ms(),
            preparation: preparation.clone(),
        };
        if self.intake() == Intake::Idle {
            self.begin_preparing_command_turn(QueueStage::Turn, command);
        } else if !self.queue_command_input(QueuedInput::PreparingCommand(command)) {
            return None;
        }
        Some(preparation)
    }

    fn queue_command_input(&mut self, queued: QueuedInput) -> bool {
        let stage = smelt_core::lua::current_command_queue_target().unwrap_or(QueueStage::Turn);
        self.enqueue(stage, queued)
    }
}
