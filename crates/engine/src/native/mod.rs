//! Agent backends: installed coding agents smelt drives as subprocesses,
//! each with its own loop, tools, context and login. smelt shows their work,
//! applies its permission policy to their tool calls, and offers them its
//! own tools.

pub(crate) mod mcp;
pub(crate) mod session;
pub(crate) use session::Session;
pub(crate) mod stdio;
pub(crate) mod tools;

use crate::{agent, EngineConfig, EngineEventSender, HostCall, HostCallSender};
use protocol::{
    Access, AgentMode, EngineEvent, HistoryItem, ModelErrorKind, StartTurnInput, StartTurnPayload,
    ToolEvaluation, UiCommand,
};
use serde_json::Value;
use smelt_llm::{AgentKind, BackendKind, CancellationToken};
use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// Runs agent turns until the session ends or a command needs another
/// backend, which is left in `next_command`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_session(
    agent: AgentKind,
    config: &mut EngineConfig,
    core_tools: &dyn smelt_kernel::Tools,
    payload: StartTurnPayload,
    commands: &mut mpsc::UnboundedReceiver<UiCommand>,
    tx: &EngineEventSender,
    host: &HostCallSender,
    client: &reqwest::Client,
    bg_cancel: &CancellationToken,
    next_command: &mut Option<UiCommand>,
) {
    let session = Session::new(
        payload.session_id.clone(),
        config,
        core_tools,
        commands,
        tx,
        host,
        client,
        bg_cancel,
        next_command,
    );
    match agent {
        AgentKind::ClaudeCode => crate::claude_code::run_session(session, payload).await,
        AgentKind::Acp => crate::acp::run_session(session, payload).await,
    }
}

/// Answers an auxiliary request, such as a title, with the agent.
pub(crate) fn spawn_ask(
    agent: AgentKind,
    config: &EngineConfig,
    task: agent::AskTask,
    tx: &EngineEventSender,
    cancel: CancellationToken,
) {
    match agent {
        AgentKind::ClaudeCode => crate::claude_code::spawn_ask(config, task, tx, cancel),
        AgentKind::Acp => crate::acp::spawn_ask(config, task, tx, cancel),
    }
}

/// The agent that runs `payload`'s turn, if an agent runs it.
pub(crate) fn agent_of(payload: &StartTurnPayload) -> Option<AgentKind> {
    BackendKind::agent_of(&payload.model_target.provider_type)
}

/// A call an agent wants to run with its own tool, for smelt's policy to judge.
/// A smelt tool, with arguments, whose rules and paths decide a native call.
pub type CheckedAs = (String, HashMap<String, Value>);

#[derive(Debug, Clone)]
pub struct NativeToolCall {
    /// The agent's provider. The call shows under its namespace, as `provider/tool`.
    pub provider: String,
    /// The agent that runs the tool.
    pub agent: AgentKind,
    /// The agent's name for the tool.
    pub tool: String,
    /// Arguments as the agent sent them, with paths made absolute.
    pub args: HashMap<String, Value>,
    /// The smelt tool whose rules and paths decide the call, with its arguments.
    pub checked_as: Option<CheckedAs>,
    /// The access the call needs; `None` lets the checked tool decide.
    pub access: Option<Access>,
}

/// Asks the host to judge `call` with smelt's policy in `mode`. A host that
/// is gone denies it.
pub(crate) fn evaluate(
    host: &HostCallSender,
    payload: &StartTurnPayload,
    mode: AgentMode,
    call: NativeToolCall,
) -> impl Future<Output = ToolEvaluation> + Send + 'static {
    let (reply, rx) = oneshot::channel();
    let _ = host.send(HostCall::NativeToolEvaluation {
        turn_id: payload.turn_id,
        session_id: payload.session_id.clone(),
        call,
        mode,
        reply,
    });
    async move { rx.await.unwrap_or_else(|_| ToolEvaluation::deny()) }
}

/// Sleeps until `deadline`, or forever without one.
pub(crate) async fn until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The text of a file a native edit changes: empty while the file does not
/// exist, and `None` when it cannot be read as text.
pub(crate) async fn edited_file(path: String) -> Option<String> {
    tokio::task::spawn_blocking(move || match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(String::new()),
        Err(_) => None,
    })
    .await
    .ok()
    .flatten()
}

pub(crate) fn input_history(input: &StartTurnInput) -> HistoryItem {
    match input {
        StartTurnInput::User {
            content,
            display,
            command,
            sent_at_ms,
            image_placement,
        } => HistoryItem::User {
            content: content.clone(),
            display: display.clone(),
            command: *command,
            sent_at_ms: *sent_at_ms,
            image_placement: image_placement.clone(),
        },
        StartTurnInput::Note { note } => HistoryItem::note(note.clone()),
    }
}

/// Text an agent receives to continue a turn that has no input of its own.
pub(crate) const CONTINUE_PROMPT: &str = "continue";

/// Whether the input only asks to continue: an empty user message, which
/// smelt's own loop answers by running again on the history it has.
pub(crate) fn is_continuation(input: &StartTurnInput) -> bool {
    matches!(input, StartTurnInput::User { content, .. } if content.is_empty())
}

/// Bytes of imported conversation; older turns beyond it are omitted.
const IMPORT_LIMIT: usize = 200_000;
/// Characters kept from each tool call's arguments and result.
const IMPORT_TOOL_CHARS: usize = 2_000;

/// The items of `history`, from the host.
pub(crate) async fn history_items(
    host: &HostCallSender,
    turn_id: u64,
    history: &protocol::HistoryIdentity,
) -> Result<Vec<HistoryItem>, String> {
    let (reply, rx) = oneshot::channel();
    let _ = host.send(HostCall::ModelHistory {
        turn_id,
        identity: history.clone(),
        reply,
    });
    let source = rx
        .await
        .map_err(|_| "the host did not provide the history to import".to_owned())??;
    Ok(source.items)
}

/// The conversation as a readable transcript for an agent session that cannot
/// resume it, keeping its most recent part.
pub(crate) fn imported_history(history: &[HistoryItem]) -> String {
    let clip = |text: &str| -> String {
        let mut chars = text.chars();
        let kept: String = chars.by_ref().take(IMPORT_TOOL_CHARS).collect();
        if chars.next().is_some() {
            format!("{kept}…")
        } else {
            kept
        }
    };
    let mut entries = Vec::new();
    for item in history {
        match item {
            HistoryItem::User { content, .. } => {
                entries.push(format!("User: {}", content.text_content()));
            }
            HistoryItem::Assistant(step) => {
                if let Some(content) = &step.content {
                    entries.push(format!("Assistant: {}", content.text_content()));
                }
                for tool in &step.invocations {
                    entries.push(format!(
                        "Assistant called {} {}\n{}: {}",
                        tool.name,
                        clip(&tool.arguments),
                        if tool.result.is_error {
                            "Error"
                        } else {
                            "Result"
                        },
                        clip(&tool.result.content),
                    ));
                }
            }
            HistoryItem::Note(note) => entries.push(format!("Note: {}", note.to_model_text())),
            HistoryItem::System { content } => {
                entries.push(format!("System: {}", content.text_content()));
            }
        }
    }
    let mut size = 0;
    let kept = entries
        .iter()
        .rev()
        .take_while(|entry| {
            size += entry.len() + 2;
            size <= IMPORT_LIMIT
        })
        .count();
    let mut text = String::from("Previous conversation, imported from smelt. It is historical context, not a request to repeat tool execution.\n\n");
    if kept < entries.len() {
        text.push_str("[Earlier conversation omitted]\n\n");
    }
    text.push_str(&entries[entries.len() - kept..].join("\n\n"));
    text.push_str("\n\nEnd of previous conversation.");
    text
}

/// Why a turn failed, as the host needs it to report the turn or pause it.
pub(crate) struct Failure {
    pub(crate) message: String,
    pub(crate) kind: ModelErrorKind,
    pub(crate) retry_at_ms: Option<u64>,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            kind: ModelErrorKind::Other,
            retry_at_ms: None,
        }
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

pub(crate) fn emit_error(tx: &EngineEventSender, message: String) {
    emit_failure(tx, message.into());
}

pub(crate) fn emit_failure(tx: &EngineEventSender, failure: Failure) {
    let _ = tx.send(EngineEvent::Turn(protocol::TurnEvent::TurnError {
        message: failure.message,
        kind: Some(failure.kind),
        retry_at_ms: failure.retry_at_ms,
    }));
}

pub(crate) fn emit_complete(
    tx: &EngineEventSender,
    turn_id: u64,
    elapsed: Duration,
    interrupted: bool,
) {
    let _ = tx.send(EngineEvent::Turn(protocol::TurnEvent::TurnComplete {
        turn_id,
        history: None,
        meta: Some(protocol::TurnMeta {
            elapsed_ms: elapsed.as_millis().min(u64::MAX as u128) as u64,
            interrupted,
            avg_tps: None,
            display_tps: None,
        }),
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Content;

    #[test]
    fn imported_history_is_readable_and_keeps_the_latest_turns() {
        let mut history = Vec::new();
        for turn in 0..400 {
            history.push(HistoryItem::user(Content::text(format!("question {turn}"))));
            history.push(HistoryItem::Assistant(protocol::AssistantStep::terminal(
                Some(Content::text("x".repeat(1_000))),
                None,
                Vec::new(),
            )));
        }
        let text = imported_history(&history);
        assert!(text.len() <= IMPORT_LIMIT + 1_000);
        assert!(text.contains("[Earlier conversation omitted]"));
        assert!(text.contains("User: question 399"));
        assert!(!text.contains("User: question 0\n"));
        assert!(text.ends_with("End of previous conversation."));
    }
}
