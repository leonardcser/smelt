//! Post-condition oracles: pre/post `Snapshot` capture and the `PostCheck`
//! assertions each planned op must satisfy.

use super::*;
use protocol::{HistoryAppend, HistoryItem, HistoryNoteKind};
use smelt_test_support::checks;

/// Cheap snapshot of state needed by event-specific post-checks. Captured
/// before dispatch so a `PostCheck` can compare pre/post without re-deriving
/// what it cares about from scratch.
#[cfg_attr(test, derive(Debug))]
pub(crate) struct Snapshot {
    pub(crate) agent_running: bool,
    active_turn: Option<u64>,
    pending: Vec<protocol::InvocationId>,
    streaming: tui::app::test_harness::StreamingState,
    history: Vec<HistoryItem>,
    /// What joins the history at the next request or at the end of the turn.
    deferred: Vec<HistoryAppend>,
    queued: Vec<String>,
    queued_requests: usize,
    queue_empty: bool,
    turn_paused: bool,
    /// The context note that describes the session now.
    context_note: String,
    working: tui::app::test_harness::WorkingSnapshot,
    session_cost_usd: f64,
    context_tokens: Option<u32>,
    pub(crate) checkpoint_first_live_index: Option<usize>,
    submitted_history_idx: Option<usize>,
    transcript_blocks: usize,
    open_confirms: usize,
    deferred_dialogs: usize,
    prompt_source: String,
    prompt_cpos: usize,
    prompt_vim_mode: VimMode,
    prompt_selection_range: Option<(usize, usize)>,
    prompt_text_input_ready: bool,
    prompt_paste_target_ready: bool,
    /// Length of the harness action log at capture time. Post-checks inspect
    /// actions produced after this snapshot.
    pub(crate) action_count: usize,
}

impl Snapshot {
    pub(crate) fn capture(app: &TestApp) -> Self {
        let prompt_selection_range = app.prompt_selection_range();
        Self {
            agent_running: app.agent_running(),
            active_turn: app.active_turn(),
            pending: app.pending_tool_invocation_ids(),
            streaming: app.streaming_state(),
            history: app.session_history(),
            deferred: app.deferred_history_appends(),
            queued: app.queued_texts(),
            queued_requests: app.queued_request_count(),
            queue_empty: app.queue_is_empty(),
            turn_paused: app.turn_is_paused(),
            context_note: app.context_note(),
            working: app.working_state(),
            session_cost_usd: app.session_cost_usd(),
            context_tokens: app.context_tokens(),
            checkpoint_first_live_index: app.checkpoint_first_live_index(),
            submitted_history_idx: app.submitted_history_idx(),
            transcript_blocks: app.transcript_block_count(),
            open_confirms: app.open_confirm_count(),
            deferred_dialogs: app.pending_deferred_dialog_count(),
            prompt_source: app.state().prompt_text,
            prompt_cpos: app.prompt_cpos(),
            prompt_vim_mode: app.state().vim_mode,
            prompt_selection_range,
            prompt_text_input_ready: app.prompt_text_input_ready(),
            prompt_paste_target_ready: app.prompt_paste_target_ready(prompt_selection_range),
            action_count: app.actions().len(),
        }
    }
}

/// The history after a turn reported `incoming` as everything from the
/// checkpoint on.
fn merged_history(pre: &Snapshot, incoming: &[HistoryItem]) -> Vec<HistoryItem> {
    let first = pre.checkpoint_first_live_index.unwrap_or(0);
    [&pre.history[..first], incoming].concat()
}

/// Checks the history that a completed turn leaves: the merged one, then only
/// what the end of the turn adds.
fn check_completed_history(
    pre: &Snapshot,
    post: &Snapshot,
    incoming: &[HistoryItem],
    targeted_active: bool,
    new_actions: &[Action],
) {
    let mut merged = merged_history(pre, incoming);
    // The turn's report cannot rewrite the input it answers.
    if let Some(index) = pre.submitted_history_idx {
        let live = index >= pre.checkpoint_first_live_index.unwrap_or(0);
        if let (true, Some(item), Some(submitted)) =
            (live, merged.get_mut(index), pre.history.get(index))
        {
            *item = submitted.clone();
        }
    }
    let context = || {
        format!(
            "merged {merged:#?}\npost {:#?}\ndeferred {:#?}\nqueued {:?}\nbusy {}",
            post.history, pre.deferred, pre.queued, pre.working.busy
        )
    };
    if !targeted_active {
        assert!(
            post.history == merged,
            "a cancelled turn's report did not become the history\n{}",
            context()
        );
        return;
    }

    // A mode change at the end of the turn replaces a mode note at the tail.
    let mode_changed = mode_changed_at_turn_end(new_actions);
    let replaced = mode_changed
        && merged.last().and_then(HistoryItem::note_kind) == Some(HistoryNoteKind::ModeChange)
        && post.history.get(merged.len() - 1) != merged.last();
    let kept = merged.len() - usize::from(replaced);
    assert!(
        post.history.starts_with(&merged[..kept]),
        "TurnComplete did not merge the history\n{}",
        context()
    );
    let added = &post.history[kept..];

    // Notes the report already holds are delivered. The last delivery left or
    // the first queued input starts a turn; the other one keeps waiting.
    let mut deferred = pre.deferred.clone();
    let settle = |deferred: &mut Vec<HistoryAppend>, item: &HistoryItem| {
        let index = deferred
            .iter()
            .position(|append| append.matches_history_item(item));
        index.map(|index| deferred.remove(index)).is_some()
    };
    for item in &merged[merged.len() - incoming.len()..] {
        settle(&mut deferred, item);
    }
    let delivery = deferred
        .iter()
        .rfind(|append| append.is_delivery())
        .cloned();
    let queued = pre.queued.first().filter(|text| !text.is_empty());
    let answers = |item: &HistoryItem| {
        delivery
            .as_ref()
            .is_some_and(|delivery| delivery.matches_history_item(item))
            || queued.is_some_and(|text| answers_queued(item, text))
    };
    let starts = checks::applies(
        "a waiting input starts the next turn",
        !pre.working.busy && (delivery.is_some() || queued.is_some()),
    );
    assert!(
        !starts || added.last().is_some_and(answers),
        "TurnComplete did not start a turn for what waited\n{}",
        context()
    );

    let (mut contexts, mut modes, mut inputs) = (0, 0, 0);
    for item in added {
        if settle(&mut deferred, item) {
            continue;
        }
        match item.note_kind() {
            _ if starts && queued.is_some_and(|text| answers_queued(item, text)) => inputs += 1,
            Some(HistoryNoteKind::Context) => contexts += 1,
            Some(HistoryNoteKind::ModeChange) => modes += 1,
            _ => panic!(
                "TurnComplete added an item that nothing asked for\nitem {item:#?}\n{}",
                context()
            ),
        }
    }
    assert!(
        contexts <= usize::from(starts) && modes <= usize::from(mode_changed) && inputs <= 1,
        "TurnComplete added a note twice\ncontexts {contexts}, modes {modes}, inputs {inputs}\n{}",
        context()
    );
    let lost = deferred.iter().find(|append| {
        append.is_delivery()
            && !post
                .queued
                .iter()
                .any(|text| Some(text.as_str()) == append.item.note_text())
    });
    assert!(
        lost.is_none(),
        "TurnComplete lost a deferred delivery\nlost {lost:#?}\n{}",
        context()
    );
    let context_note = |history: &[HistoryItem]| {
        history
            .iter()
            .rev()
            .filter_map(HistoryItem::as_note)
            .find(|note| note.context_name() == Some(protocol::DEFAULT_CONTEXT_NOTE_NAME))
            .map(|note| note.text().to_owned())
    };
    if starts {
        assert_eq!(
            context_note(&post.history).as_ref(),
            Some(&post.context_note),
            "a turn started without the current context note"
        );
        assert!(
            contexts == 0 || context_note(&merged).as_ref() != Some(&post.context_note),
            "a turn repeated the context note it already had\n{}",
            context()
        );
    }
}

/// Whether `item` is what the queued request or delivery `text` becomes.
fn answers_queued(item: &HistoryItem, text: &str) -> bool {
    match item {
        HistoryItem::User {
            display: Some(display),
            ..
        } => display == text,
        HistoryItem::User { content, .. } => content.text_content() == text,
        item => item.note_text() == Some(text),
    }
}

/// Whether the mode changed while the turn ended.
fn mode_changed_at_turn_end(new_actions: &[Action]) -> bool {
    count_action(new_actions, |c| matches!(c, UiCommand::SetMode { .. })) > 0
}

/// Checks that `event` ended the turn that was running. A finished background
/// job or queued message can start the next one in the same step.
fn assert_turn_ended(pre: &Snapshot, post: &Snapshot, event: &str) {
    if let Some(turn) = pre.active_turn {
        assert_ne!(
            post.active_turn,
            Some(turn),
            "{event} did not end the active turn"
        );
    }
}

pub(crate) fn normalize_prompt_paste_text(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace(smelt_buffer::ATTACHMENT_MARKER, "")
}

pub(crate) fn count_action<F>(actions: &[Action], pred: F) -> usize
where
    F: Fn(&UiCommand) -> bool,
{
    actions
        .iter()
        .filter(|a| matches!(a, Action::EngineSend(cmd) if pred(cmd.as_ref())))
        .count()
}

/// Post-dispatch invariant tied to a specific `FuzzOp`. Holds just the
/// payload the check needs; the pre/post `Snapshot`s carry everything else.
/// Variants gated on `agent_running` self-skip in idle dispatch, where the
/// relevant event arms are no-ops.
pub(crate) enum PostCheck {
    None,
    /// `Text` commits any streaming text buffer. Cascade: `flush_streaming_text`
    /// also flushes thinking, so both buffers must be empty after.
    TextFlushed,
    /// `Thinking { content }` commits any streaming thinking buffer.
    ThinkingFlushed,
    /// `ToolStarted` flushes streaming text + thinking and adds the invocation
    /// identity to pending.
    ToolStarted {
        invocation_id: protocol::InvocationId,
    },
    /// `ToolOutput` for an already-pending invocation is a pure append to that
    /// tool's output; the pending entry stays put.
    ToolOutput {
        invocation_id: protocol::InvocationId,
    },
    /// `ToolFinished` clears the invocation from pending when it was present.
    ToolFinished {
        invocation_id: protocol::InvocationId,
    },
    /// `ExecDone` finishes the exec block and clears `stream_exec_id`.
    ExecCleared,
    /// `TurnComplete` against the active turn. Non-empty messages replace
    /// session.messages; an active turn ends.
    TurnCompleted {
        incoming: Vec<HistoryItem>,
        targeted_active: bool,
    },
    /// `TurnError`. When an active turn was running, it ends.
    TurnErrored,
    /// `Steered`. Active-turn dispatch flushes streams and drains up to
    /// `count` request-queued messages.
    Steered {
        count: usize,
    },
    /// `Retrying`. Active-turn dispatch moves working into `Retrying`
    /// phase (still animating).
    Retrying,
    /// `TokenUsage`. Accumulates cost monotonically and (when non-background
    /// and prompt > 0) updates `context_tokens`.
    TokenUsageReceived {
        prompt: u32,
        cost_usd: f64,
        background: bool,
    },
    /// Job completion immediately pushes a transcript block when idle.
    JobCompleted,
    /// `Messages` against the active turn (matching turn_id) merges
    /// `session.messages` mid-turn; idle dispatch is a no-op.
    MessagesReplaced {
        incoming: Vec<HistoryItem>,
        targeted_active: bool,
    },
    /// `RequestPermission` against an active turn lands on exactly one of
    /// three branches: auto-approve (one new `PermissionDecision`,
    /// no new confirm), defer (one new `pending_dialogs` entry, no new
    /// confirm or decision), or register (one new entry in `core.confirms`,
    /// no decision yet).
    PermissionRequested,
    /// Approving / denying a confirm consumes one pending entry and queues
    /// a `PermissionDecision`. Approve never ends the turn; deny without a
    /// message ends it.
    ConfirmResolved {
        approved: bool,
        had_message: bool,
    },
    /// `ToolDispatch` of a tool Lua did not register produces exactly one
    /// `ToolResult` UiCommand (the synthetic error path), with or without an
    /// active turn. A registered tool may instead still be running in a Lua
    /// task, so it produces at most one.
    ToolDispatched {
        registered: bool,
    },
    /// `ToolEvaluationRequest` always produces exactly one `ToolEvaluationResponse`
    /// UiCommand, regardless of whether hooks are registered.
    ToolEvaluationRequested,
    /// `Shutdown` ends any active turn.
    ShutdownReceived,
    /// `Cancel` side channel ends any active turn and flushes streaming.
    TurnCancelled,
    /// Plain prompt character insertion should mutate source at the old cursor
    /// and advance the cursor by the inserted UTF-8 width.
    PromptCharInserted {
        ch: char,
        lua_keymap_bound: bool,
    },
    /// Paste into a ready prompt should insert the normalized paste text at the
    /// old cursor and advance by the inserted byte length.
    PromptTextInserted {
        text: String,
    },
}

pub(crate) fn run_check(check: PostCheck, pre: &Snapshot, post: &Snapshot, new_actions: &[Action]) {
    match check {
        PostCheck::None => {}
        PostCheck::TextFlushed => {
            if pre.agent_running {
                assert!(
                    !post.streaming.text && !post.streaming.thinking,
                    "protocol::EngineEvent::Turn(protocol::TurnEvent::Text) left streaming active: {:?}",
                    post.streaming
                );
            }
        }
        PostCheck::ThinkingFlushed => {
            if pre.agent_running {
                assert!(
                    !post.streaming.thinking,
                    "protocol::EngineEvent::Turn(protocol::TurnEvent::Reasoning) left streaming thinking active: {:?}",
                    post.streaming
                );
            }
        }
        PostCheck::ToolOutput { invocation_id } => {
            if pre.pending.contains(&invocation_id) {
                let count = post
                    .pending
                    .iter()
                    .filter(|id| **id == invocation_id)
                    .count();
                assert!(
                    count == 1,
                    "ToolOutput({invocation_id:?}) disturbed pending entry: {count} entries, pre {:?} post {:?}",
                    pre.pending,
                    post.pending
                );
            }
        }
        PostCheck::ToolStarted { invocation_id } => {
            if pre.agent_running {
                if !pre.pending.contains(&invocation_id) {
                    // Fresh ToolStarted flushes streaming text + thinking
                    // before pushing the tool block.
                    assert!(
                        !post.streaming.text && !post.streaming.thinking,
                        "ToolStarted({invocation_id:?}) left streaming active: {:?}",
                        post.streaming
                    );
                }
                // Duplicate dispatch must be a no-op on pending; either way,
                // the invocation ends up in `pending` exactly once.
                let count = post
                    .pending
                    .iter()
                    .filter(|id| **id == invocation_id)
                    .count();
                assert!(
                    count == 1,
                    "ToolStarted({invocation_id:?}) yields {count} pending entries, expected 1: {:?}",
                    post.pending
                );
            }
        }
        PostCheck::ToolFinished { invocation_id } => {
            if pre.pending.contains(&invocation_id) {
                assert!(
                    !post.pending.contains(&invocation_id),
                    "ToolFinished({invocation_id:?}) left pending entry: {:?}",
                    post.pending
                );
            }
        }
        PostCheck::ExecCleared => {
            assert!(
                !post.streaming.exec,
                "ExecDone left active-exec state: {:?}",
                post.streaming
            );
        }
        PostCheck::TurnCompleted {
            incoming,
            targeted_active,
        } => {
            // An idle completion without history reports nothing.
            if checks::applies(
                "a completed turn leaves the right history",
                targeted_active || !incoming.is_empty(),
            ) {
                check_completed_history(pre, post, &incoming, targeted_active, new_actions);
            }
            if targeted_active {
                assert_turn_ended(pre, post, "TurnComplete");
            }
        }
        PostCheck::TurnErrored => {
            assert_turn_ended(pre, post, "TurnError");
        }
        PostCheck::TokenUsageReceived {
            prompt,
            cost_usd,
            background,
        } => {
            // Idle dispatch drops TokenUsage entirely (falls through to
            // the `_ => {}` arm); only the active-turn path mutates
            // session state.
            if pre.agent_running {
                let expected = pre.session_cost_usd + cost_usd;
                assert!(
                    (post.session_cost_usd - expected).abs() < 1e-6,
                    "TokenUsage did not add cost {cost_usd}: pre {} → post {} (expected {expected})",
                    pre.session_cost_usd,
                    post.session_cost_usd,
                );
                if !background && prompt > 0 {
                    assert_eq!(
                        post.context_tokens,
                        Some(prompt),
                        "TokenUsage(prompt={prompt}, background=false) did not set context_tokens",
                    );
                }
            } else {
                assert_eq!(
                    post.session_cost_usd, pre.session_cost_usd,
                    "TokenUsage in idle dispatch should not accumulate cost",
                );
            }
        }
        PostCheck::JobCompleted => {
            // A queued input or a paused turn holds the completion back.
            let shows =
                !pre.agent_running && !pre.working.busy && pre.queue_empty && !pre.turn_paused;
            if checks::applies("a finished job shows at once", shows) {
                assert_eq!(
                    post.transcript_blocks,
                    pre.transcript_blocks + 1,
                    "job completion did not push exactly one transcript block: pre {} -> post {}",
                    pre.transcript_blocks,
                    post.transcript_blocks,
                );
            }
        }
        PostCheck::MessagesReplaced {
            incoming,
            targeted_active,
        } => {
            // Idle dispatch is an explicit no-op.
            let expected = if checks::applies("Messages replaces the history", targeted_active) {
                // Doesn't end the turn.
                assert!(
                    post.agent_running,
                    "Messages on active turn ended it unexpectedly",
                );
                merged_history(pre, &incoming)
            } else {
                pre.history.clone()
            };
            assert!(
                post.history == expected,
                "Messages left another history\nexpected {expected:#?}\npost {:#?}",
                post.history
            );
        }
        PostCheck::Retrying => {
            if pre.agent_running {
                assert!(
                    post.working.animating,
                    "Retrying on active turn left working idle: {:?}",
                    post.working
                );
                assert!(
                    !post.streaming.text && !post.streaming.thinking,
                    "Retrying left streaming active: {:?}",
                    post.streaming
                );
            }
        }
        PostCheck::Steered { count } => {
            // Idle dispatch is a no-op for Steered; only enforce on active.
            if checks::applies("Steered takes queued input", pre.agent_running) {
                assert!(
                    !post.streaming.text && !post.streaming.thinking,
                    "Steered left streaming active: {:?}",
                    post.streaming
                );
                let drained = count.min(pre.queued_requests);
                assert_eq!(
                    post.queued_requests,
                    pre.queued_requests - drained,
                    "Steered(count={count}) drain mismatch: pre {} → post {} (expected drain {})",
                    pre.queued_requests,
                    post.queued_requests,
                    drained,
                );
            }
        }
        PostCheck::PermissionRequested => {
            // Idle dispatch falls through to the `_ => {}` arm in
            // `handle_idle_engine_event` - no state change. Only enforce
            // the trichotomy when a turn was running.
            if checks::applies("a permission request has one effect", pre.agent_running) {
                let new_confirms = post.open_confirms.saturating_sub(pre.open_confirms);
                let new_deferred = post.deferred_dialogs.saturating_sub(pre.deferred_dialogs);
                let new_decisions = count_action(new_actions, |c| {
                    matches!(c, UiCommand::PermissionDecision { .. })
                });
                let total = new_confirms + new_deferred + new_decisions;
                assert_eq!(
                    total, 1,
                    "RequestPermission produced {total} effects (confirms={new_confirms}, deferred={new_deferred}, decisions={new_decisions}), expected exactly 1",
                );
            }
        }
        PostCheck::ConfirmResolved {
            approved,
            had_message,
        } => {
            // Side-channel returns false when no confirm was pending -
            // skip in that case.
            if !checks::applies("an answer resolves one confirm", pre.open_confirms > 0) {
                return;
            }
            assert_eq!(
                post.open_confirms,
                pre.open_confirms - 1,
                "Resolve did not remove one confirm: pre {} -> post {}",
                pre.open_confirms,
                post.open_confirms,
            );
            let new_decisions = count_action(new_actions, |c| {
                matches!(c, UiCommand::PermissionDecision { .. })
            });
            assert_eq!(
                new_decisions, 1,
                "Resolve did not queue exactly one PermissionDecision (got {new_decisions})",
            );
            // Approve never ends the turn. Deny without a message ends it
            // (resolve_confirm returns true → discard_turn). Deny with a
            // message keeps the turn alive - the user sent steering text
            // instead of stopping.
            if pre.agent_running {
                let should_end = !approved && !had_message;
                if should_end {
                    assert!(
                        !post.agent_running,
                        "Deny without message did not end the turn",
                    );
                } else {
                    assert!(
                        post.agent_running,
                        "{} ended the turn unexpectedly",
                        if approved {
                            "Approve"
                        } else {
                            "Deny with message"
                        },
                    );
                }
            }
        }
        PostCheck::ToolDispatched { registered } => {
            let new_results =
                count_action(new_actions, |c| matches!(c, UiCommand::ToolResult { .. }));
            if registered {
                assert!(
                    new_results <= 1,
                    "ToolDispatch of a registered tool queued {new_results} ToolResults in-step",
                );
            } else {
                assert_eq!(
                    new_results, 1,
                    "ToolDispatch of an unregistered tool should queue exactly one ToolResult",
                );
            }
        }
        PostCheck::ToolEvaluationRequested => {
            if pre.agent_running {
                let new_responses = count_action(new_actions, |c| {
                    matches!(c, UiCommand::ToolEvaluationResponse { .. })
                });
                assert_eq!(
                    new_responses, 1,
                    "ToolEvaluationRequest should queue exactly one ToolEvaluationResponse (got {new_responses})",
                );
            }
        }
        PostCheck::ShutdownReceived => {
            assert_turn_ended(pre, post, "Shutdown");
        }
        PostCheck::TurnCancelled => {
            assert_turn_ended(pre, post, "Cancel");
            assert!(
                !post.streaming.text && !post.streaming.thinking,
                "Cancel left streaming active: {:?}",
                post.streaming
            );
        }
        PostCheck::PromptCharInserted {
            ch,
            lua_keymap_bound,
        } => {
            let types = pre.prompt_text_input_ready
                && !lua_keymap_bound
                && !ch.is_control()
                && ch != '\u{FFFC}'
                && (ch != '?' || !pre.prompt_source.is_empty());
            if !checks::applies("a typed char lands at the cursor", types) {
                return;
            }
            let mut expected = pre.prompt_source.clone();
            let at = smelt_buffer::text::insert(&mut expected, pre.prompt_cpos, ch);
            assert_eq!(
                post.prompt_source, expected,
                "prompt char {ch:?} inserted at wrong location: pre cpos {}, pre {:?}, post {:?}",
                pre.prompt_cpos, pre.prompt_source, post.prompt_source,
            );
            // Text already to the right can join the new char into one grapheme.
            let expected_cpos = smelt_buffer::text::ceil_grapheme(&expected, at + ch.len_utf8());
            assert_eq!(
                post.prompt_cpos, expected_cpos,
                "prompt char {ch:?} left cursor at {}, expected {expected_cpos}",
                post.prompt_cpos,
            );
        }
        PostCheck::PromptTextInserted { text } => {
            if !checks::applies("a paste lands at the cursor", pre.prompt_paste_target_ready) {
                return;
            }
            let inserted = normalize_prompt_paste_text(&text);
            let mut expected = pre.prompt_source.clone();
            let expected_cpos = if let Some((start, end)) = pre.prompt_selection_range {
                smelt_buffer::text::replace_range(&mut expected, start..end, &inserted);
                start + inserted.len()
            } else {
                let at = smelt_buffer::text::insert_str(&mut expected, pre.prompt_cpos, &inserted);
                at + inserted.len()
            };
            let expected_cpos = smelt_buffer::text::ceil_grapheme(&expected, expected_cpos);
            assert_eq!(
                post.prompt_source, expected,
                "prompt paste changed source incorrectly: pre cpos {}, selection {:?}, pasted {:?}, normalized {:?}, pre {:?}, post {:?}",
                pre.prompt_cpos, pre.prompt_selection_range, text, inserted, pre.prompt_source, post.prompt_source,
            );
            assert_eq!(
                post.prompt_cpos, expected_cpos,
                "prompt paste left cursor at {}, expected {} after inserting {:?} from paste {:?}",
                post.prompt_cpos, expected_cpos, inserted, text,
            );
            if matches!(pre.prompt_vim_mode, VimMode::Visual | VimMode::VisualLine)
                && pre.prompt_selection_range.is_some()
            {
                assert_eq!(
                    post.prompt_vim_mode,
                    VimMode::Normal,
                    "prompt paste over {:?} left vim mode at {:?}",
                    pre.prompt_vim_mode,
                    post.prompt_vim_mode,
                );
            }
        }
    }
}

/// Cross-cutting invariants for any op that ends an active turn.
/// `finish_turn` always flushes streaming text + thinking before clearing
/// the agent; if either survives, the flush path was skipped.
pub(crate) fn check_turn_end_invariants(pre: &Snapshot, post: &Snapshot) {
    if pre.agent_running && !post.agent_running {
        assert!(
            !post.streaming.text && !post.streaming.thinking,
            "turn ended with streaming active: {:?}",
            post.streaming
        );
    }
}
