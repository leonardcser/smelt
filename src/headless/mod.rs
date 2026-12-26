//! `smelt --headless`: prints what a session does with its one message.

mod output;

pub use output::{ColorMode, OutputFormat};

use output::Output;
use protocol::{EngineEvent, TurnEvent};
use smelt_core::host::ExitStatus;
use smelt_core::signals::{NoticeEvent, NotificationScope};
use smelt_harness::session::Report;
use std::collections::HashMap;
use std::io::Write;
use tokio::sync::mpsc::UnboundedReceiver;

/// Prints a run: JSON events, or text with the answer at the end.
pub struct Printer {
    output: Output,
    answer: Option<String>,
    usage: protocol::TokenUsage,
    tokens_per_sec: Option<f64>,
    cost: f64,
    tools: HashMap<protocol::InvocationId, RunningTool>,
    /// Whether the engine reported why the turn failed.
    turn_failed: bool,
}

#[derive(Default)]
struct RunningTool {
    name: String,
    summary: String,
    lines: Vec<String>,
}

impl Printer {
    pub fn new(format: OutputFormat, color: ColorMode, verbose: bool) -> Self {
        Self {
            output: Output::new(format, color, verbose),
            answer: None,
            usage: protocol::TokenUsage::default(),
            tokens_per_sec: None,
            cost: 0.0,
            tools: HashMap::new(),
            turn_failed: false,
        }
    }

    /// Prints what the session reports until it ends.
    pub async fn follow(mut self, mut reports: UnboundedReceiver<Report>) -> Self {
        while let Some(report) = reports.recv().await {
            match report {
                Report::Session(id) => self.output.report_session(&id),
                Report::Event(event) => self.event(&event),
                Report::Notice(notice) => self.notice(notice),
            }
        }
        self
    }

    fn json(&self) -> bool {
        self.output.format == OutputFormat::Json
    }

    /// The session also tells as a notice why its turn failed, which is news
    /// only if the engine did not report it.
    fn notice(&mut self, NoticeEvent { notice, scope, .. }: NoticeEvent) {
        if !matches!(scope, NotificationScope::Turn) {
            self.output.log_notice(notice.kind, &notice.body);
        } else if !self.turn_failed {
            self.event(&EngineEvent::Turn(TurnEvent::TurnError {
                message: notice.body,
                kind: None,
                retry_at_ms: None,
            }));
        }
    }

    fn event(&mut self, event: &EngineEvent) {
        self.turn_failed |= matches!(
            event,
            EngineEvent::TurnPreparationError { .. }
                | EngineEvent::Turn(TurnEvent::TurnError { .. })
        );
        if self.json() {
            self.output.emit_json(event);
            return;
        }
        match event {
            EngineEvent::Turn(TurnEvent::Reasoning { content, .. }) => {
                self.output.log_thinking(content);
            }
            EngineEvent::Turn(
                TurnEvent::HistoryAppended { delta, .. }
                | TurnEvent::HistoryUpdated { update: delta, .. }
                | TurnEvent::TurnComplete {
                    history: Some(delta),
                    ..
                },
            ) => {
                // Notes can arrive after the answer. Tool steps are progress only.
                let Some(item) = delta.items.iter().rfind(|item| item.as_note().is_none()) else {
                    return;
                };
                self.answer = item
                    .as_assistant()
                    .filter(|step| step.invocations.is_empty())
                    .and_then(|step| step.content.as_ref())
                    .map(|content| content.as_text().to_owned());
            }
            EngineEvent::Turn(TurnEvent::ToolStarted {
                invocation_id,
                tool_name,
                args,
                ..
            }) => {
                let mut names: Vec<&str> = args.keys().map(String::as_str).collect();
                names.sort_unstable();
                let tool = RunningTool {
                    name: tool_name.clone(),
                    summary: format!("{tool_name}({})", names.join(", ")),
                    lines: Vec::new(),
                };
                self.tools.insert(*invocation_id, tool);
            }
            EngineEvent::Turn(TurnEvent::ToolOutput {
                invocation_id,
                line,
                ..
            }) if self.output.verbose => {
                if let Some(tool) = self.tools.get_mut(invocation_id) {
                    tool.lines.push(line.clone());
                }
            }
            EngineEvent::Turn(TurnEvent::ToolFinished {
                invocation_id,
                result,
                elapsed_ms,
                ..
            }) => {
                let tool = self.tools.remove(invocation_id).unwrap_or_default();
                let shown = if !self.output.verbose {
                    String::new()
                } else if result.is_error {
                    result.content.clone()
                } else {
                    tool.lines.join("\n")
                };
                self.output.log_tool(
                    &tool.name,
                    &tool.summary,
                    &shown,
                    result.is_error,
                    *elapsed_ms,
                );
            }
            EngineEvent::Turn(TurnEvent::TokenUsage(call)) => {
                self.cost += call.cost_usd.unwrap_or(0.0);
                self.usage.accumulate(&call.usage);
                self.tokens_per_sec = call.tokens_per_sec.or(self.tokens_per_sec);
            }
            EngineEvent::RequestSpeed { tokens_per_sec } => {
                self.tokens_per_sec = Some(*tokens_per_sec);
            }
            EngineEvent::Turn(TurnEvent::Retrying { delay_ms, attempt }) => {
                self.output.log_retry(*attempt, *delay_ms);
            }
            EngineEvent::TurnPreparationError { message, .. }
            | EngineEvent::Turn(TurnEvent::TurnError { message, .. }) => {
                self.output.log_error(message);
            }
            _ => {}
        }
    }

    /// Prints the usage and the answer, in text mode.
    pub fn finish(&self, status: &ExitStatus) {
        if self.json() {
            return;
        }
        self.output
            .log_token_usage(&self.usage, self.tokens_per_sec, self.cost);
        let answer = self.answer.as_deref().filter(|answer| !answer.is_empty());
        let Some(answer) = answer.filter(|_| status.code == 0) else {
            return;
        };
        let end = if answer.ends_with('\n') { "" } else { "\n" };
        use std::io::IsTerminal;
        if std::io::stdout().is_terminal() && std::io::stderr().is_terminal() {
            // The answer goes where the rest is, to stay below it.
            eprint!("\n{answer}{end}");
        } else {
            print!("{answer}{end}");
            let _ = std::io::stdout().flush();
        }
    }
}
