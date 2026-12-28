//! The commands of the session, and shell commands that users run in it.

use super::queue::QueuedInput;
use super::Session;
use smelt_control::Prompt;
use smelt_core::commands::{parse_command_line, ParsedCommand};
use smelt_core::lua::CommandBusyBehavior;
use smelt_core::part::Part;
use smelt_kernel::queue::QueueStage;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_util::sync::CancellationToken;

pub enum ExecEvent {
    Output(String),
    Done(String),
}

/// A shell command of the user, whose output goes to the transcript.
pub(super) struct Exec {
    events: UnboundedReceiver<ExecEvent>,
    kill: CancellationToken,
}

impl Exec {
    /// Ends the command with everything it started.
    pub(super) fn cancel(&self) {
        self.kill.cancel();
    }

    pub(super) async fn next(exec: &mut Option<Self>) -> Option<ExecEvent> {
        match exec {
            Some(exec) => exec.events.recv().await,
            None => std::future::pending().await,
        }
    }
}

impl Session {
    /// The command line that `prompt` runs, if it is one. A `!` that was pasted is
    /// just text, and so is anything with images, which no command takes.
    pub(super) fn command_line<'a>(&self, prompt: &'a Prompt) -> Option<&'a str> {
        let line = smelt_buffer::text::trim_whitespace(&prompt.text);
        let runs = match parse_command_line(line) {
            ParsedCommand::Slash { name, .. } => !name.is_empty() && self.lua.has_command(name),
            ParsedCommand::Shell { .. } => !prompt.pasted,
            _ => false,
        };
        (runs && prompt.images.is_empty()).then_some(line)
    }

    pub(super) fn run_command_line(&mut self, line: &str, stage: QueueStage, sent_at_ms: u64) {
        let _perf = smelt_perf::perf::begin("cmd:dispatch");
        match parse_command_line(line) {
            ParsedCommand::Shell { script } => self.start_shell_escape(script),
            ParsedCommand::Slash { name, arg } => self.run_command(name, arg, stage, sent_at_ms),
            _ => {}
        }
    }

    /// Runs, queues or refuses a command during other work, as it asks for.
    pub(super) fn run_command_line_while_busy(
        &mut self,
        line: &str,
        stage: QueueStage,
        sent_at_ms: u64,
    ) {
        let ParsedCommand::Slash { name, arg } = parse_command_line(line) else {
            self.run_command_line(line, stage, sent_at_ms);
            return;
        };
        match self.with_lua(|lua| lua.command_busy_behavior(name, arg)) {
            Ok(Some(CommandBusyBehavior::QueueCommand)) => {
                self.enqueue_typed(stage, QueuedInput::command(line, sent_at_ms));
            }
            Ok(Some(CommandBusyBehavior::Reject)) => {
                self.notify_error(format!("cannot run /{name} while agent is working"));
            }
            Ok(_) => self.run_command_line(line, stage, sent_at_ms),
            Err(error) => {
                self.notify_error(format!("cannot resolve /{name} busy behavior: {error}"));
            }
        }
    }

    fn run_command(&mut self, name: &str, arg: Option<&str>, stage: QueueStage, sent_at_ms: u64) {
        let next_turn_id = self.conversation.turns.next_id();
        let arg = arg.map(str::to_owned);
        let found = self
            .with_lua(|lua| lua.run_command_with_queue_target(name, arg, stage, Some(sent_at_ms)));
        if !found {
            self.notify_error(format!("unknown command: /{name}"));
        }
        self.drain_signals_pending();
        self.flush_lua_callbacks();
        if self.conversation.turns.next_id() == next_turn_id {
            self.bump_epoch("input_epoch");
        }
    }

    /// Runs a shell command as a job of the supervisor, which bounds its
    /// output.
    pub fn start_shell_escape(&mut self, script: &str) {
        let command = smelt_buffer::text::trim_whitespace(script).to_owned();
        if command.is_empty() {
            return;
        }
        if self.exec.is_some() {
            self.notify_error("a shell command is already running".into());
            return;
        }
        self.conversation.start_exec(command.clone());
        self.publish_input_submit(format!("!{command}"));

        let (output, events) = tokio::sync::mpsc::unbounded_channel();
        let kill = CancellationToken::new();
        let config = smelt_tools::process::JobRunConfig {
            description: None,
            timeout: None,
            shell: smelt_tools::process::ShellSpec::default(),
            cwd: self.lifecycle.workspace.cwd_path().to_owned(),
            started_at: self.core.clock.instant_now(),
            cancel: Some(kill.clone()),
            background_on_timeout: false,
            waiting_call: None,
        };
        let supervisor = self.core.jobs.clone();
        tokio::spawn(async move {
            let ended = supervisor
                .run(&command, config, |line| {
                    let _ = output.send(ExecEvent::Output(line));
                })
                .await;
            let content = if ended.termination.is_none() && ended.is_error {
                format!("error: {}", ended.content)
            } else {
                ended.content
            };
            let _ = output.send(ExecEvent::Done(content));
        });
        self.exec = Some(Exec { events, kill });
    }

    pub(super) fn handle_exec_event(&mut self, event: ExecEvent) {
        match event {
            ExecEvent::Output(line) => self.conversation.append_exec_output(line),
            ExecEvent::Done(output) => {
                self.exec = None;
                self.conversation.finish_exec(Some(output));
            }
        }
    }
}
