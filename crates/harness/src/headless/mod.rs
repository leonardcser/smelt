//! Headless frontend (`smelt --headless`): one prompt, its output on stdout
//! and stderr.

use protocol::TurnEvent;
use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::Arc;

use crate::session::SessionOutput;

mod sink;

use crate::session::{
    Approval, ApprovalRequest, Prompt, SessionEvent, SessionEvents, SessionHandle, TurnEnd,
};
pub use sink::{ColorMode, HeadlessSink, OutputFormat};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadlessExit {
    Success,
    Error,
    TurnError,
    Interrupted,
    Command(i32),
}

impl HeadlessExit {
    pub fn code(self) -> i32 {
        match self {
            Self::Success => 0,
            Self::Error => 1,
            Self::TurnError => 3,
            Self::Interrupted => 130,
            Self::Command(code) => code,
        }
    }
}

/// Prints a run: JSON events, or text with the answer at the end.
pub struct HeadlessClient {
    pub(crate) sink: HeadlessSink,
    cancel: Arc<tokio::sync::Notify>,
    final_message: String,
    draft_text_start: usize,
    total_usage: protocol::TokenUsage,
    last_tps: Option<f64>,
    total_cost: f64,
    /// Name, summary and output lines of each running tool.
    pending_tools: HashMap<protocol::InvocationId, (String, String, Vec<String>)>,
}

impl HeadlessClient {
    /// A client the run stops for once `cancel` is notified.
    pub fn new(sink: HeadlessSink, cancel: Arc<tokio::sync::Notify>) -> Self {
        Self {
            sink,
            cancel,
            final_message: String::new(),
            draft_text_start: 0,
            total_usage: protocol::TokenUsage::default(),
            last_tps: None,
            total_cost: 0.0,
            pending_tools: HashMap::new(),
        }
    }

    /// Runs `message` - a prompt, or a `!` shell command - on the session
    /// `handle` reaches, then closes the session and prints the answer.
    pub async fn run(
        mut self,
        handle: SessionHandle,
        mut events: SessionEvents,
        message: String,
    ) -> HeadlessExit {
        let trimmed = smelt_text::trim_whitespace(&message);

        if let Some(cmd) = trimmed.strip_prefix('!') {
            self.show_started(&handle, &mut events);
            let cmd = smelt_text::trim_whitespace(cmd);
            let exit = if cmd.is_empty() {
                HeadlessExit::Success
            } else {
                tokio::select! {
                    exit = shell(&handle, cmd) => exit,
                    () = self.cancel.notified() => HeadlessExit::Interrupted,
                }
            };
            return self.close(handle, exit).await;
        }

        if smelt_core::commands::command_name(trimmed).is_some() {
            self.show_started(&handle, &mut events);
            eprintln!("\"{}\" requires interactive mode", trimmed);
            return self.close(handle, HeadlessExit::Error).await;
        }

        // The session leads the output of a turn; what the session emitted
        // while it started follows with the turn's events.
        match handle.info().await {
            Ok(info) if !info.ephemeral => self.sink.report_session(&info.id),
            Ok(_) => {}
            Err(error) => {
                self.show_started(&handle, &mut events);
                self.turn_error(&error);
                return HeadlessExit::Error;
            }
        }
        handle.send(Prompt::Typed(message));
        let end = self.follow_turn(&handle, &mut events).await;
        let exit = match end {
            TurnEnd::Complete => HeadlessExit::Success,
            TurnEnd::Cancelled => HeadlessExit::Interrupted,
            TurnEnd::NotStarted => HeadlessExit::Error,
            TurnEnd::Errored { .. } => HeadlessExit::TurnError,
        };
        let exit = self.close(handle, exit).await;
        self.finish();
        if exit == HeadlessExit::Interrupted {
            let _ = io::stderr().flush();
        }
        exit
    }

    /// Shows what the running turn does until it ends, cancelling it once
    /// the run is stopped.
    async fn follow_turn(&mut self, handle: &SessionHandle, events: &mut SessionEvents) -> TurnEnd {
        let mut cancelled = false;
        loop {
            let event = tokio::select! {
                event = events.next() => event,
                () = self.cancel.notified(), if !cancelled => {
                    cancelled = true;
                    handle.cancel();
                    continue;
                }
            };
            match event {
                Some(SessionEvent::TurnEnded(end)) => return end,
                Some(event) => self.show(handle, event),
                None => {
                    self.turn_error("the session ended before the turn did");
                    return TurnEnd::Errored {
                        kind: None,
                        retry_at_ms: None,
                    };
                }
            }
        }
    }

    /// Shows what the session emitted while it started, such as notices
    /// from config.
    fn show_started(&mut self, handle: &SessionHandle, events: &mut SessionEvents) {
        while let Some(event) = events.try_next() {
            // Engine readiness belongs to the turn stream, not startup notices.
            if !matches!(event, SessionEvent::Output(SessionOutput::Ready)) {
                self.show(handle, event);
            }
        }
    }

    /// Shows `event`, answering what it asks.
    fn show(&mut self, handle: &SessionHandle, event: SessionEvent) {
        match event {
            SessionEvent::Output(event) => self.event(&event),
            SessionEvent::Approval(request) => {
                handle.answer(request.request_id, cannot_ask(&request));
            }
            SessionEvent::Notice { kind, body } => self.sink.log_notice(kind, &body),
            SessionEvent::TurnEnded(_) => {}
        }
    }

    /// Closes the session; an unsaved session fails a run that succeeded.
    async fn close(&mut self, handle: SessionHandle, exit: HeadlessExit) -> HeadlessExit {
        match handle.close().await {
            Ok(()) => exit,
            Err(error) => {
                self.turn_error(&format!("session not saved: {error}"));
                if exit == HeadlessExit::Success {
                    HeadlessExit::Error
                } else {
                    exit
                }
            }
        }
    }

    fn event(&mut self, event: &SessionOutput) {
        let text = self.sink.format == OutputFormat::Text;
        if !text {
            self.sink.emit_json(event);
        }
        match event {
            SessionOutput::Turn(TurnEvent::Reasoning { content, .. }) if text => {
                self.sink.log_thinking(content);
            }
            SessionOutput::Turn(TurnEvent::ResponseDraftAccepted) => {
                self.draft_text_start = self.final_message.len();
            }
            SessionOutput::Turn(TurnEvent::ResponseDraftRejected) => {
                let end = self.final_message.len();
                smelt_text::replace_range(&mut self.final_message, self.draft_text_start..end, "");
            }
            SessionOutput::Turn(TurnEvent::TextDelta { delta }) => {
                self.final_message.push_str(delta);
            }
            SessionOutput::Turn(TurnEvent::Text { content }) => {
                self.final_message = content.clone();
            }
            SessionOutput::Turn(TurnEvent::ToolStarted {
                invocation_id,
                tool_name,
                args,
                ..
            }) => {
                let mut arg_keys: Vec<String> = args.keys().cloned().collect();
                arg_keys.sort();
                let summary = format!("{tool_name}({})", arg_keys.join(", "));
                self.pending_tools
                    .insert(*invocation_id, (tool_name.clone(), summary, Vec::new()));
            }
            SessionOutput::Turn(TurnEvent::ToolOutput {
                invocation_id,
                line,
                ..
            }) if text && self.sink.verbose => {
                if let Some((_, _, output)) = self.pending_tools.get_mut(invocation_id) {
                    output.push(line.clone());
                }
            }
            SessionOutput::Turn(TurnEvent::ToolFinished {
                invocation_id,
                result,
                elapsed_ms,
                ..
            }) => {
                let (name, summary, output) =
                    self.pending_tools.remove(invocation_id).unwrap_or_default();
                if text {
                    let display_output = if !self.sink.verbose {
                        String::new()
                    } else if result.is_error {
                        result.content.clone()
                    } else {
                        output.join("\n")
                    };
                    self.sink.log_tool(
                        &name,
                        &summary,
                        &display_output,
                        result.is_error,
                        *elapsed_ms,
                    );
                }
            }
            SessionOutput::Turn(TurnEvent::TokenUsage(call)) => {
                self.total_cost += call.cost_usd.unwrap_or(0.0);
                self.total_usage.accumulate(&call.usage);
                self.last_tps = call.tokens_per_sec.or(self.last_tps);
            }
            SessionOutput::Turn(TurnEvent::Retrying { delay_ms, attempt }) if text => {
                self.sink.log_retry(*attempt, *delay_ms);
            }
            SessionOutput::RequestAuditError { message }
            | SessionOutput::TurnPreparationError { message, .. }
            | SessionOutput::Turn(TurnEvent::TurnError { message, .. })
                if text =>
            {
                self.sink.log_error(message);
            }
            _ => {}
        }
    }

    /// Reports a failure the session did not, as a turn error.
    fn turn_error(&mut self, message: &str) {
        if self.sink.format == OutputFormat::Json {
            self.sink
                .emit_json(&SessionOutput::Turn(TurnEvent::TurnError {
                    message: message.into(),
                    kind: None,
                    retry_at_ms: None,
                }));
        } else {
            self.sink.log_error(message);
        }
    }

    /// Prints the usage summary and the answer, in text mode.
    fn finish(&mut self) {
        if self.sink.format != OutputFormat::Text {
            return;
        }
        self.sink
            .log_token_usage(&self.total_usage, self.last_tps, self.total_cost);
        let message = &self.final_message;
        if message.is_empty() {
            return;
        }
        use std::io::IsTerminal;
        if io::stdout().is_terminal() && io::stderr().is_terminal() {
            // Both TTY: print to stderr so the answer appears after tool output.
            eprintln!();
            eprint!("{message}");
            if !message.ends_with('\n') {
                eprintln!();
            }
        } else {
            print!("{message}");
            if !message.ends_with('\n') {
                println!();
            }
            let _ = io::stdout().flush();
        }
    }
}

/// A headless run never prompts: calls the policy leaves to the user are
/// denied, and the model is told why.
fn cannot_ask(request: &ApprovalRequest) -> Approval {
    Approval::denied(format!(
        "`{}` needs approval in this mode, and a headless run cannot ask",
        request.tool_name
    ))
}

/// Runs a `!` command where the session works, passing its output through.
async fn shell(handle: &SessionHandle, command: &str) -> HeadlessExit {
    match handle
        .shell(command, tokio::io::stdout(), tokio::io::stderr())
        .await
    {
        Ok(Some(0)) => HeadlessExit::Success,
        Ok(Some(code)) => HeadlessExit::Command(code),
        Ok(None) => HeadlessExit::Error,
        Err(error) => {
            eprintln!("error: {error}");
            HeadlessExit::Error
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::{answer_turn, saving, Fixture};
    use crate::session::Open;

    fn client() -> HeadlessClient {
        HeadlessClient::new(
            HeadlessSink::new(OutputFormat::Json, ColorMode::Never, false),
            Arc::new(tokio::sync::Notify::new()),
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_headless_run_saves_a_session_a_later_run_resumes() {
        let root = tempfile::tempdir().unwrap();

        let Fixture {
            session,
            handle,
            events,
            mut engine,
            engine_out,
        } = saving(root.path());
        let id = crate::session_host::SessionFrontend::session_id(&session);
        let ((), exit, _) = tokio::join!(
            session.run(),
            client().run(handle, events, "first".into()),
            answer_turn(&mut engine, &engine_out, "first", "one"),
        );
        assert_eq!(exit, HeadlessExit::Success);
        let saved = smelt_session::SessionStorage::new(root.path().to_path_buf())
            .load_full(&id)
            .unwrap();
        assert_eq!(saved.history.len(), 3, "cwd note, prompt and reply");

        let Fixture {
            session,
            handle,
            events,
            mut engine,
            engine_out,
        } = saving(root.path());
        let run = async {
            handle.open(Open::Resume(id.clone())).await.unwrap();
            client().run(handle, events, "second".into()).await
        };
        let ((), exit, resumed_history) = tokio::join!(
            session.run(),
            run,
            answer_turn(&mut engine, &engine_out, "second", "two"),
        );
        assert_eq!(exit, HeadlessExit::Success);
        assert_eq!(
            resumed_history.len(),
            3,
            "the first run; the cwd is unchanged"
        );
        let saved = smelt_session::SessionStorage::new(root.path().to_path_buf())
            .load_full(&id)
            .unwrap();
        assert_eq!(saved.history.len(), 5);
    }
}
