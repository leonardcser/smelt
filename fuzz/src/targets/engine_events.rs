//! Focused engine-event lifecycle state machine. It generates complete reasoning,
//! draft-tool, tool, permission, ask, and canonical-history transitions while an
//! independent model checks active-turn identity and canonical suffix semantics.

use crate::runtime::with_app_runtime;
use arbitrary::Arbitrary;
use crossterm::event::{KeyCode, KeyModifiers};
use protocol::{
    AgentMode, Content, EngineEvent, HistoryDelta, HistoryItem, ModelError, ModelErrorKind,
    ReasoningKind, StartTurnInput, SteerId, TokenUsage, ToolOutcome, UiCommand,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tui::app::test_harness::{Action, SourceEvent, TestApp};

const MAX_OPS: usize = 96;
const MAX_HISTORY_ITEMS: usize = 8;
const MAX_TEXT_CHARS: usize = 128;
const MAX_STEERS: usize = 3;

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct Input {
    ops: Vec<Op>,
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
enum Op {
    /// Submit `text` through the production turn-start path.
    StartTurn {
        text: String,
    },
    Ready,
    TextRoundTrip {
        deltas: Vec<String>,
        final_text: String,
    },
    /// Queue `texts` from the prompt as steers of the active turn, commit the
    /// first `commit` of them, then commit or withdraw the rest.
    Steered {
        texts: Vec<String>,
        commit: u8,
        withdraw: bool,
    },
    Retrying {
        delay_ms: u16,
        attempt: u8,
    },
    TokenUsage {
        prompt: u16,
        completion: u16,
        cost_cents: u16,
        background: bool,
    },
    ToolEvaluation {
        name: String,
    },
    ToolDispatch {
        name: String,
    },
    CoreToolResult {
        content: String,
        is_error: bool,
    },
    Shutdown {
        reason: Option<String>,
    },
    ReasoningRoundTrip {
        kind: u8,
        title: Option<String>,
        deltas: Vec<String>,
        final_text: String,
    },
    ToolDraftRoundTrip {
        name: String,
        deltas: Vec<String>,
        arguments: String,
    },
    ToolRoundTrip {
        name: String,
        output: String,
        is_error: bool,
    },
    ToolRejected {
        name: String,
        message: String,
        is_error: bool,
    },
    Permission {
        name: String,
        approve: bool,
    },
    AskRoundTrip {
        question: String,
        delta: String,
        response: String,
        fail: bool,
    },
    AppendHistory {
        items: Vec<HistoryEntry>,
    },
    ReplaceHistory {
        first: u8,
        items: Vec<HistoryEntry>,
    },
    Complete {
        first: u8,
        items: Option<Vec<HistoryEntry>>,
    },
    Error {
        message: String,
    },
    AuditError {
        message: String,
    },
    MismatchedHistory {
        id: u8,
        items: Vec<HistoryEntry>,
    },
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
enum HistoryEntry {
    User(String),
    Assistant(String),
}

#[derive(Default)]
struct Model {
    active_turn: Option<u64>,
    submitted_history_idx: usize,
    history: Vec<HistoryItem>,
    sequence: u64,
}

impl Model {
    /// A completed turn keeps the item it submitted verbatim when the incoming
    /// history replaces it with a different one.
    fn complete_history(&mut self, first: usize, items: &[HistoryItem]) {
        let submitted = self.history.get(self.submitted_history_idx).cloned();
        self.history.truncate(first);
        self.history.extend(items.iter().cloned());
        if let (Some(relative), Some(submitted)) =
            (self.submitted_history_idx.checked_sub(first), submitted)
        {
            if let Some(slot) = self
                .history
                .get_mut(first + relative)
                .filter(|_| relative < items.len())
            {
                *slot = submitted;
            }
        }
    }
}

pub fn run(input: Input) {
    with_app_runtime("engine_events", || run_with_app(input));
}

fn run_with_app(input: Input) {
    let mut app = crate::app::app_builder().build();
    app.run_lua_result(
        r#"
        smelt.tools.register({
          name = "fuzz_engine_dispatch",
          description = "engine lifecycle fuzz tool",
          parameters = { type = "object", properties = { value = { type = "string" } } },
          execute = function(args) return args.value or "" end,
        })
        "#,
    )
    .expect("register engine lifecycle fuzz tool");
    let mut model = Model::default();

    for op in input.ops.into_iter().take(MAX_OPS) {
        model.sequence = model.sequence.saturating_add(1);
        apply(&mut app, &mut model, op);
        app.render_silent();
        app.assert_invariants();
        assert_eq!(app.current_turn_id(), model.active_turn);
        assert_eq!(app.session_history(), model.history.as_slice());
    }
}

fn apply(app: &mut TestApp, model: &mut Model, op: Op) {
    match op {
        Op::StartTurn { text } => {
            if model.active_turn.is_none() {
                submit_turn(app, model, &prompt_text("turn", text));
            }
        }
        Op::Ready => feed(app, EngineEvent::Ready),
        Op::TextRoundTrip { deltas, final_text } => {
            ensure_turn(app, model);
            for delta in deltas.into_iter().take(8) {
                feed(
                    app,
                    EngineEvent::Turn(protocol::TurnEvent::TextDelta {
                        delta: small_text(delta),
                    }),
                );
            }
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::Text {
                    content: small_text(final_text),
                }),
            );
            assert!(!app.streaming_state().text);
        }
        Op::Steered {
            texts,
            commit,
            withdraw,
        } => {
            ensure_turn(app, model);
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::TextDelta {
                    delta: "partial".to_string(),
                }),
            );
            let mut steers = Vec::new();
            for text in texts.into_iter().take(MAX_STEERS) {
                steers.extend(queue_steer(app, &prompt_text("steer", text)));
            }
            if steers.is_empty() {
                return;
            }
            let rest = steers.split_off(usize::from(commit) % steers.len() + 1);
            commit_steers(app, model, steers);
            assert_eq!(
                app.queued_steer_ids(),
                rest.iter().map(|steer| steer.id).collect::<Vec<_>>()
            );
            if withdraw && !rest.is_empty() {
                withdraw_steers(app, &rest);
            } else if !rest.is_empty() {
                commit_steers(app, model, rest);
            }
            assert!(app.queue_is_empty());
            let streaming = app.streaming_state();
            assert!(!streaming.text && !streaming.thinking);
        }
        Op::Retrying { delay_ms, attempt } => {
            ensure_turn(app, model);
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::TextDelta {
                    delta: "partial".to_string(),
                }),
            );
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::Retrying {
                    delay_ms: u64::from(delay_ms),
                    attempt: u32::from(attempt),
                }),
            );
            let streaming = app.streaming_state();
            assert!(!streaming.text && !streaming.thinking);
            assert!(app.working_state().animating);
        }
        Op::TokenUsage {
            prompt,
            completion,
            cost_cents,
            background,
        } => {
            ensure_turn(app, model);
            let before_cost = app.session_cost_usd();
            let prompt = u32::from(prompt);
            let cost_usd = f64::from(cost_cents) / 100.0;
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::TokenUsage(protocol::RequestUsage {
                    provider: "test".into(),
                    usage: TokenUsage {
                        context_tokens: None,
                        prompt_tokens: Some(prompt),
                        completion_tokens: Some(u32::from(completion)),
                        cache_read_tokens: None,
                        cache_write_tokens: None,
                        reasoning_tokens: None,
                    },
                    model: String::new(),
                    tokens_per_sec: None,
                    cost_usd: Some(cost_usd),
                    background,
                })),
            );
            assert!((app.session_cost_usd() - (before_cost + cost_usd)).abs() < 1e-6);
            if !background && prompt > 0 {
                assert_eq!(app.context_tokens(), Some(prompt));
            }
        }
        Op::ToolEvaluation { name } => {
            ensure_turn(app, model);
            let action_index = app.actions().len();
            feed(
                app,
                EngineEvent::ToolEvaluationRequest {
                    invocation_id: protocol::InvocationId::new(model.sequence),
                    request_id: model.sequence,
                    call_id: format!("evaluation-{}", model.sequence),
                    tool_name: small_text(name),
                    args: HashMap::new(),
                    mode: AgentMode::read(),
                },
            );
            assert_eq!(
                count_commands_since(app, action_index, |command| matches!(
                    command,
                    UiCommand::ToolEvaluationResponse { .. }
                )),
                1
            );
        }
        Op::ToolDispatch { name } => {
            ensure_turn(app, model);
            let request_id = model.sequence;
            let call_id = format!("dispatch-{request_id}");
            let value = small_text(name);
            let mut args = HashMap::new();
            args.insert("value".to_string(), serde_json::json!(value));
            let action_index = app.actions().len();
            feed(
                app,
                EngineEvent::ToolDispatch {
                    invocation_id: protocol::InvocationId::new(request_id),
                    request_id,
                    call_id: call_id.clone(),
                    tool_name: "fuzz_engine_dispatch".to_string(),
                    args,
                },
            );
            let results: Vec<_> = app
                .actions_since(action_index)
                .iter()
                .filter_map(|action| match action {
                    Action::EngineSend(command) => match command.as_ref() {
                        UiCommand::ToolResult {
                            request_id,
                            call_id,
                            content,
                            is_error,
                            ..
                        } => Some((*request_id, call_id.as_str(), content.as_str(), *is_error)),
                        _ => None,
                    },
                    Action::Quit => None,
                })
                .collect();
            assert_eq!(
                results,
                vec![(request_id, call_id.as_str(), value.as_str(), false)]
            );
        }
        Op::CoreToolResult { content, is_error } => feed(
            app,
            EngineEvent::CoreToolResult {
                request_id: model.sequence,
                content: small_text(content),
                is_error,
                metadata: None,
            },
        ),
        Op::Shutdown { reason } => {
            ensure_turn(app, model);
            feed(
                app,
                EngineEvent::Shutdown {
                    reason: reason.map(small_text),
                },
            );
            model.active_turn = None;
        }
        Op::ReasoningRoundTrip {
            kind,
            title,
            deltas,
            final_text,
        } => {
            ensure_turn(app, model);
            let id = format!("reasoning-{}", model.sequence);
            let kind = reasoning_kind(kind);
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::ReasoningPartStarted {
                    id: id.clone(),
                    kind,
                }),
            );
            for delta in deltas.into_iter().take(8) {
                feed(
                    app,
                    EngineEvent::Turn(protocol::TurnEvent::ReasoningPartDelta {
                        id: id.clone(),
                        kind,
                        delta: small_text(delta),
                        title: title.clone().map(small_text),
                    }),
                );
            }
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::ReasoningPartFinished {
                    id,
                    kind,
                    title: title.map(small_text),
                    content: small_text(final_text),
                }),
            );
        }
        Op::ToolDraftRoundTrip {
            name,
            deltas,
            arguments,
        } => {
            ensure_turn(app, model);
            let stream_id = format!("stream-{}", model.sequence);
            let call_id = format!("draft-call-{}", model.sequence);
            let name = small_text(name);
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::ToolCallDraftStarted {
                    stream_id: stream_id.clone(),
                    call_id: Some(call_id.clone()),
                    tool_name: Some(name.clone()),
                    native: false,
                }),
            );
            for delta in deltas.into_iter().take(8) {
                feed(
                    app,
                    EngineEvent::Turn(protocol::TurnEvent::ToolCallDraftDelta {
                        stream_id: stream_id.clone(),
                        call_id: Some(call_id.clone()),
                        tool_name: Some(name.clone()),
                        delta: small_text(delta),
                    }),
                );
            }
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::ToolCallDraftFinished {
                    stream_id,
                    call_id,
                    tool_name: name,
                    arguments: small_text(arguments),
                }),
            );
        }
        Op::ToolRoundTrip {
            name,
            output,
            is_error,
        } => {
            ensure_turn(app, model);
            let invocation_id = protocol::InvocationId::new(model.sequence);
            let call_id = format!("call-{}", model.sequence);
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::ToolStarted {
                    invocation_id,
                    call_id: call_id.clone(),
                    tool_name: small_text(name.clone()),
                    args: HashMap::new(),
                    called_at_ms: model.sequence,
                }),
            );
            assert!(app.pending_tool_invocation_ids().contains(&invocation_id));
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::ToolOutput {
                    invocation_id,
                    call_id: call_id.clone(),
                    line: small_text(output.clone()),
                }),
            );
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::ToolFinished {
                    tool_name: small_text(name),
                    invocation_id,
                    call_id: call_id.clone(),
                    result: ToolOutcome::new(small_text(output), is_error, None),
                    elapsed_ms: Some(model.sequence),
                }),
            );
            assert!(!app.pending_tool_invocation_ids().contains(&invocation_id));
        }
        Op::ToolRejected {
            name,
            message,
            is_error,
        } => {
            ensure_turn(app, model);
            let name = small_text(name);
            let message = small_text(message);
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::ToolRejected {
                    invocation_id: protocol::InvocationId::new(model.sequence),
                    call_id: format!("rejected-{}", model.sequence),
                    tool_name: name,
                    args: HashMap::new(),
                    result: ToolOutcome::new(message, is_error, None),
                    elapsed_ms: Some(model.sequence),
                    called_at_ms: model.sequence,
                }),
            );
        }
        Op::Permission { name, approve } => {
            ensure_turn(app, model);
            let request_id = model.sequence;
            let action_index = app.actions().len();
            feed(
                app,
                EngineEvent::RequestPermission {
                    invocation_id: protocol::InvocationId::new(request_id),
                    request_id,
                    call_id: format!("permission-{request_id}"),
                    tool_name: small_text(name),
                    provider: None,
                    native: None,
                    args: HashMap::new(),
                    access: protocol::Access::Write,
                    summary: protocol::style::StyledLines::from_plain("permission".to_string()),
                    called_at_ms: model.sequence,
                },
            );
            assert_eq!(app.pending_confirm_count(), 1);
            assert!(app.resolve_first_confirm(approve, None));
            assert_eq!(app.pending_confirm_count(), 0);
            if !approve {
                // Denying without a message stops the agent and ends the turn.
                model.active_turn = None;
            }
            let decisions: Vec<_> = app
                .actions_since(action_index)
                .iter()
                .filter_map(|action| match action {
                    Action::EngineSend(command) => match command.as_ref() {
                        UiCommand::PermissionDecision {
                            request_id,
                            approved,
                            ..
                        } => Some((*request_id, *approved)),
                        _ => None,
                    },
                    Action::Quit => None,
                })
                .collect();
            assert_eq!(decisions, vec![(request_id, approve)]);
        }
        Op::AskRoundTrip {
            question,
            delta,
            response,
            fail,
        } => ask_round_trip(app, question, delta, response, fail),
        Op::AppendHistory { items } => {
            ensure_turn(app, model);
            let items = history_items(items);
            let first = model.history.len();
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::HistoryAppended {
                    turn_id: model.active_turn.unwrap(),
                    delta: HistoryDelta::new(first, items.clone()),
                }),
            );
            model.history.extend(items);
        }
        Op::ReplaceHistory { first, items } => {
            ensure_turn(app, model);
            let first = usize::from(first) % (model.history.len() + 1);
            let items = history_items(items);
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::HistoryUpdated {
                    turn_id: model.active_turn.unwrap(),
                    update: HistoryDelta::new(first, items.clone()),
                }),
            );
            model.history.truncate(first);
            model.history.extend(items);
        }
        Op::Complete { first, items } => {
            ensure_turn(app, model);
            let history = items.map(|items| {
                let first = usize::from(first) % (model.history.len() + 1);
                let items = history_items(items);
                model.complete_history(first, &items);
                HistoryDelta::new(first, items)
            });
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::TurnComplete {
                    turn_id: model.active_turn.unwrap(),
                    history,
                    meta: None,
                }),
            );
            model.active_turn = None;
        }
        Op::Error { message } => {
            ensure_turn(app, model);
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::TurnError {
                    message: small_text(message),
                    kind: None,
                    retry_at_ms: None,
                }),
            );
            model.active_turn = None;
        }
        Op::AuditError { message } => feed(
            app,
            EngineEvent::RequestAuditError {
                message: small_text(message),
            },
        ),
        Op::MismatchedHistory { id, items } => {
            ensure_turn(app, model);
            let mut wrong = u64::from(id);
            if Some(wrong) == model.active_turn {
                wrong = wrong.wrapping_add(1);
            }
            feed(
                app,
                EngineEvent::Turn(protocol::TurnEvent::HistoryUpdated {
                    turn_id: wrong,
                    update: HistoryDelta::new(0, history_items(items)),
                }),
            );
        }
    }
}

fn ensure_turn(app: &mut TestApp, model: &mut Model) {
    if model.active_turn.is_none() {
        submit_turn(app, model, &format!("turn {}", model.sequence));
    }
}

/// Submit `text` as a user turn. The app records it as the newest history
/// item, which the turn's final history must keep.
fn submit_turn(app: &mut TestApp, model: &mut Model, text: &str) {
    let id = app.next_turn_id();
    app.start_submitted_turn(text);
    model.active_turn = Some(id);
    let history = app.session_history();
    assert!(
        history.starts_with(&model.history),
        "turn submission rewrote earlier history"
    );
    let submitted = &history[model.history.len()..];
    assert!(
        matches!(
            submitted.last(),
            Some(HistoryItem::User { content, .. }) if content.text_content() == text
        ),
        "turn submission did not record {text:?}: {submitted:?}"
    );
    model.history = history;
    model.submitted_history_idx = model.history.len() - 1;
}

/// A steer the app sent the engine, with the history item the engine records
/// for it.
struct Steer {
    id: SteerId,
    text: String,
    item: HistoryItem,
}

/// Type `text` into the prompt and steer it into the active turn with
/// Ctrl+Enter. Input the app queued without sending returns to the prompt.
fn queue_steer(app: &mut TestApp, text: &str) -> Option<Steer> {
    let before = app.actions().len();
    app.type_text(text);
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
    let mut sent: Vec<Steer> = app
        .actions_since(before)
        .iter()
        .filter_map(|action| match action {
            Action::EngineSend(command) => match command.as_ref() {
                UiCommand::Steer { id, input } => Some(Steer {
                    id: *id,
                    text: input.provider_content().text_content().into_owned(),
                    item: input_history(input),
                }),
                _ => None,
            },
            Action::Quit => None,
        })
        .collect();
    assert!(sent.len() <= 1, "one submission sent {} steers", sent.len());
    if sent.is_empty() && !app.queue_is_empty() {
        return_queue_to_prompt(app);
    }
    clear_prompt(app);
    sent.pop()
}

/// The engine's `Steered` for `steers`, which commits their items.
fn commit_steers(app: &mut TestApp, model: &mut Model, steers: Vec<Steer>) {
    let (ids, items): (Vec<_>, Vec<_>) = steers.into_iter().map(|s| (s.id, s.item)).unzip();
    feed(
        app,
        EngineEvent::Turn(protocol::TurnEvent::Steered {
            turn_id: model.active_turn.expect("active turn"),
            ids,
            delta: HistoryDelta::new(model.history.len(), items.clone()),
        }),
    );
    model.history.extend(items);
}

/// Escape twice sends the queued input back toward the prompt.
fn return_queue_to_prompt(app: &mut TestApp) {
    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);
}

/// Queued steers return to the prompt once the engine withdraws them.
fn withdraw_steers(app: &mut TestApp, steers: &[Steer]) {
    let before = app.actions().len();
    return_queue_to_prompt(app);
    let withdrawn: Vec<SteerId> = app
        .actions_since(before)
        .iter()
        .filter_map(|action| match action {
            Action::EngineSend(command) => match command.as_ref() {
                UiCommand::Withdraw { ids } => Some(ids.clone()),
                _ => None,
            },
            Action::Quit => None,
        })
        .flatten()
        .collect();
    assert_eq!(
        withdrawn,
        steers.iter().map(|steer| steer.id).collect::<Vec<_>>()
    );
    app.answer_withdraw();
    let prompt = app.prompt_source();
    for steer in steers {
        assert!(
            prompt.contains(&steer.text),
            "withdrawn steer {:?} did not return to the prompt {prompt:?}",
            steer.text
        );
    }
    clear_prompt(app);
}

/// Delete the prompt's lines, so later dialogs do not wait for a typing user.
fn clear_prompt(app: &mut TestApp) {
    for _ in 0..=MAX_STEERS * 2 {
        if app.prompt_source().is_empty() {
            return;
        }
        app.press_mod(KeyCode::Char('u'), KeyModifiers::CONTROL);
        app.press(KeyCode::Backspace);
    }
    panic!("prompt kept {:?}", app.prompt_source());
}

/// The history item the engine records for a turn input.
fn input_history(input: &StartTurnInput) -> HistoryItem {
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

fn ask_round_trip(
    app: &mut TestApp,
    question: String,
    delta: String,
    response: String,
    fail: bool,
) {
    let before = app.actions_since(0).len();
    app.start_engine_ask_probe(&small_text(question));
    let id = app
        .actions_since(before)
        .iter()
        .find_map(|action| match action {
            Action::EngineSend(command) => match command.as_ref() {
                UiCommand::EngineAsk { id, .. } => Some(*id),
                _ => None,
            },
            Action::Quit => None,
        })
        .expect("engine ask probe did not send a request");
    feed(
        app,
        EngineEvent::EngineAskDelta {
            id,
            delta: small_text(delta),
        },
    );
    let (message, error) = if fail {
        (
            None,
            Some(ModelError {
                kind: ModelErrorKind::Other,
                message: small_text(response),
            }),
        )
    } else {
        (
            Some(protocol::Message::assistant(
                Some(Content::text(small_text(response))),
                None,
                None,
            )),
            None,
        )
    };
    feed(app, EngineEvent::EngineAskResponse { id, message, error });
    assert!(
        !app.ask_is_pending(id),
        "engine ask callback survived its terminal response"
    );
}

fn count_commands_since(
    app: &TestApp,
    action_index: usize,
    predicate: impl Fn(&UiCommand) -> bool,
) -> usize {
    app.actions_since(action_index)
        .iter()
        .filter(
            |action| matches!(action, Action::EngineSend(command) if predicate(command.as_ref())),
        )
        .count()
}

fn feed(app: &mut TestApp, event: EngineEvent) {
    app.feed_one(SourceEvent::engine(event));
}

fn reasoning_kind(value: u8) -> ReasoningKind {
    if value & 1 == 0 {
        ReasoningKind::Raw
    } else {
        ReasoningKind::Summary
    }
}

fn history_items(items: Vec<HistoryEntry>) -> Vec<HistoryItem> {
    items
        .into_iter()
        .take(MAX_HISTORY_ITEMS)
        .map(|item| match item {
            HistoryEntry::User(text) => HistoryItem::user(Content::text(small_text(text))),
            HistoryEntry::Assistant(text) => {
                HistoryItem::Assistant(protocol::AssistantStep::terminal(
                    Some(Content::text(small_text(text))),
                    None,
                    Vec::new(),
                ))
            }
        })
        .collect()
}

/// Prompt text that types as itself: letters, digits and spaces after a word
/// open no completer, run no command, and survive trimming.
fn prompt_text(prefix: &str, value: String) -> String {
    let text: String = value
        .chars()
        .filter(|ch| ch.is_alphanumeric() || *ch == ' ')
        .take(32)
        .collect();
    format!("{prefix} {text}").trim_end().to_string()
}

fn small_text(value: String) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control() || *ch == '\n' || *ch == '\t')
        .take(MAX_TEXT_CHARS)
        .collect()
}
