//! What the session hands to the process that takes over from it after
//! `smelt.restart()`: the state its saved session does not hold.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use smelt_tools::process::UnattendedJob;

use super::actions::Answers;
use super::agent::CommandScope;
use super::working::TurnOutcome;
use super::Session;
use smelt_control::wire::Reply;
use smelt_core::part::Part;

/// How long a restart waits for commands to end before their replacements
/// start.
const JOBS_END_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Handoff {
    /// Servers and other commands the agent left running.
    pub jobs: Vec<UnattendedJob>,
    /// `/control on` or `/control off`, over the setting.
    pub control: Option<bool>,
    /// The session runs in the background from now on.
    pub background: bool,
    /// The session's last turn is not over.
    pub turn: Option<HeldTurn>,
    /// The answers to the latest requests, by their keys. A UI that did not get
    /// its answer asks the new process.
    pub answers: Vec<(String, Reply)>,
}

/// A turn that stopped before a model request.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HeldTurn {
    /// The command it runs for and the settings of its requests.
    command: CommandScope,
    elapsed_ms: u64,
}

impl Session {
    /// Collects what the process that takes over needs, and ends the running
    /// commands so it can start its own.
    pub async fn hand_off(&mut self) -> Handoff {
        let handoff = Handoff {
            jobs: self.core.jobs.unattended(),
            control: self.control_override,
            background: self.lifetime.background(),
            turn: self.turn_to_hand_off(),
            answers: self.clients.answers.hand_over(),
        };
        let _ = tokio::time::timeout(JOBS_END_TIMEOUT, self.core.jobs.clear_and_wait()).await;
        handoff
    }

    pub(super) fn held_turn(&self) -> HeldTurn {
        let elapsed = self.working.elapsed().unwrap_or_default();
        HeldTurn {
            command: self.conversation.command.clone(),
            elapsed_ms: elapsed.as_millis() as u64,
        }
    }

    /// Send the request that the previous process held back, once the session
    /// can start work.
    pub(super) fn go_on_with_held_turn(&mut self) {
        if self.lifetime.held_turn.is_none()
            || self.session_is_read_only()
            || self.wait_for_mcp_tools()
            || self.input_is_busy()
        {
            return;
        }
        let Some(turn) = self.lifetime.held_turn.take() else {
            return;
        };
        self.conversation.command = turn.command;
        self.working.restore(
            TurnOutcome::Cancelled,
            Duration::from_millis(turn.elapsed_ms),
        );
        self.conversation.turns.reopen();
        if !self.continue_from_last() {
            self.notify_warn("the turn stopped for the restart; press enter to go on".into());
        }
    }

    /// Continues from what the previous process of this session handed over.
    pub async fn take_over(&mut self, handoff: Handoff) {
        self.control_override = handoff.control;
        self.lifetime.held_turn = handoff.turn;
        self.clients.answers = Answers::taken_over(handoff.answers);
        if handoff.background {
            self.lifetime.keep_in_background();
        }
        self.sync_control();

        let shell = self.core.shell_spec();
        let mut restarted = Vec::new();
        let mut failed = Vec::new();
        for job in handoff.jobs {
            let command = job.command.lines().next().unwrap_or_default().to_owned();
            let now = self.core.clock.instant_now();
            match self.core.jobs.run_again(job, &shell, now).await {
                Ok(()) => restarted.push(command),
                Err(error) => failed.push(format!("{command}: {error}")),
            }
        }
        if !failed.is_empty() {
            self.notify_error(format!("could not run again: {}", failed.join(", ")));
        } else if !restarted.is_empty() {
            self.notify(format!("running again: {}", restarted.join(", ")));
        }
    }
}
