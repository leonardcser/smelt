//! A round of tool calls: each call the model made is checked by the
//! policy, run once allowed, and paired with its outcome in the order the
//! model made it.

use super::{withdraw_steers, Runner};
use crate::control::Control;
use crate::services::{Events, OutputSink, ToolCall, ToolResult, Verdict};
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use futures_util::FutureExt;
use protocol::{InvocationId, ToolExecutionMode, ToolInvocation, ToolOutcome, TurnEvent};
use std::collections::HashSet;
use std::time::Instant;
use tokio::sync::mpsc;

/// What a round of tool calls left.
pub(super) struct ToolRound {
    pub(super) cancelled: bool,
    pub(super) finish: Option<super::Completion>,
    /// One per call, in the order the model made them.
    pub(super) invocations: Vec<ToolInvocation>,
}

struct PlannedCall {
    call: ToolCall,
    start: Instant,
    execution: Option<ToolExecutionMode>,
    rejection: Option<String>,
}

enum Step {
    Checked(Verdict),
    Finished(ToolResult),
}

type Outcomes = Vec<Option<(ToolOutcome, Option<u64>)>>;

impl Runner<'_> {
    /// Runs the round's calls: concurrent ones as soon as the policy allows
    /// them, then sequential ones one at a time. Steers wait for the commit
    /// boundary; appends and settings received while concurrent calls run
    /// apply once they finished, and at once during a sequential call.
    pub(super) async fn run_tools(&mut self, tool_calls: &[protocol::ToolCall]) -> ToolRound {
        let (output_tx, mut output) = mpsc::unbounded_channel();
        let planned: Vec<PlannedCall> = tool_calls
            .iter()
            .map(|tc| {
                let invocation_id = InvocationId::next();
                let (args, rejection) = match serde_json::from_str(&tc.function.arguments) {
                    Ok(args) => (args, None),
                    Err(error) => (
                        Default::default(),
                        Some(format!("invalid tool arguments: {error}")),
                    ),
                };
                let start = self.clock.instant_now();
                let output_tx = output_tx.clone();
                let call_id = tc.id.clone();
                PlannedCall {
                    call: ToolCall {
                        invocation_id,
                        call_id: tc.id.clone(),
                        name: tc.function.name.clone(),
                        args,
                        called_at_ms: protocol::clock::unix_time_ms(self.clock),
                        context: self.context(),
                        output: OutputSink::new(move |line| {
                            let _ = output_tx.send(TurnEvent::ToolOutput {
                                invocation_id,
                                call_id: call_id.clone(),
                                line,
                            });
                        }),
                    },
                    start,
                    execution: self.tools.execution(&tc.function.name),
                    rejection,
                }
            })
            .collect();
        let tools = self.tools;
        let policy = self.policy;
        let events = self.events;
        let clock = self.clock;
        let elapsed_ms =
            |start: Instant| Some(clock.instant_now().duration_since(start).as_millis() as u64);

        let mut outcomes: Outcomes = planned.iter().map(|_| None).collect();
        let mut running: FuturesUnordered<BoxFuture<'_, (usize, Step)>> = FuturesUnordered::new();
        // Every call that has not finished is checked before it may start,
        // in the order the model made them. Cancellation is not checked here:
        // a call left without an outcome would leave the step unpaired.
        let terminal = planned.iter().any(|p| tools.is_terminal(&p.call.name));
        let mixed = planned.len() > 1 && terminal;
        for (index, planned) in planned.iter().enumerate() {
            let rejection = if mixed {
                Some("a terminal tool must be called alone".to_owned())
            } else if planned.execution.is_none() {
                Some(format!("unknown tool: {}", planned.call.name))
            } else {
                planned.rejection.clone()
            };
            if let Some(reason) = rejection {
                self.stats.tools_rejected += 1;
                let outcome = ToolOutcome::error(reason);
                events(rejected(
                    &planned.call,
                    outcome.clone(),
                    elapsed_ms(planned.start),
                ));
                outcomes[index] = Some((outcome, None));
                continue;
            }
            running.push(
                policy
                    .check(&planned.call)
                    .map(move |verdict| (index, Step::Checked(verdict)))
                    .boxed(),
            );
        }

        // A terminal batch has exactly one call. Only its acknowledgement
        // reaches observers and history, never the application's value.
        let mut finish = None;
        let mut record = |index: usize, result: ToolResult| {
            let planned = &planned[index];
            let outcome = match result {
                ToolResult::Output(outcome) if outcome.is_error => outcome,
                result if terminal => {
                    let result = match result {
                        ToolResult::Json(value) => value,
                        ToolResult::Output(outcome) => outcome.content.into(),
                    };
                    finish = Some(super::Completion::Tool {
                        name: planned.call.name.clone(),
                        result,
                    });
                    ToolOutcome::ok("Finished")
                }
                result => result.into_outcome(),
            };
            let elapsed = elapsed_ms(planned.start);
            events(finished(&planned.call, outcome.clone(), elapsed));
            (outcome, elapsed)
        };
        let mut sequential = Vec::new();
        let mut deferred = Vec::new();
        let cancelled = loop {
            if running.is_empty() {
                break false;
            }
            if self.cancel.is_cancelled() {
                break true;
            }
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => break true,
                Some(control) = self.controls.recv() => match control {
                    Control::Cancel => self.cancel.cancel(),
                    steer @ Control::Steer { .. } => self.pending_steers.push(steer),
                    Control::Withdraw(ids) => {
                        withdraw_steers(&mut self.steers, events, self.turn_id, &ids);
                    }
                    other => deferred.push(other),
                },
                Some(line) = output.recv() => events(line),
                Some((index, step)) = running.next() => {
                    let planned = &planned[index];
                    match step {
                        Step::Checked(Verdict::Allow) => {
                            if planned.execution == Some(ToolExecutionMode::Sequential) {
                                sequential.push(index);
                            } else {
                                self.stats.tools_started += 1;
                                events(started(&planned.call));
                                running.push(
                                    tools
                                        .call(&planned.call)
                                        .map(move |outcome| (index, Step::Finished(outcome)))
                                        .boxed(),
                                );
                            }
                        }
                        Step::Checked(Verdict::Deny(outcome)) => {
                            self.stats.tools_rejected += 1;
                            let elapsed_ms = elapsed_ms(planned.start);
                            events(rejected(&planned.call, outcome.clone(), elapsed_ms));
                            outcomes[index] = Some((outcome, elapsed_ms));
                        }
                        Step::Finished(outcome) => {
                            forward_output(&mut output, events);
                            outcomes[index] = Some(record(index, outcome));
                        }
                    }
                }
            }
        };
        drop(running);

        if cancelled {
            for (index, planned) in planned.iter().enumerate() {
                if outcomes[index].is_none() && !sequential.contains(&index) {
                    let elapsed_ms = elapsed_ms(planned.start);
                    events(finished(&planned.call, cancelled_outcome(), elapsed_ms));
                    outcomes[index] = Some((cancelled_outcome(), elapsed_ms));
                }
            }
        }
        self.apply_all(deferred);

        let mut sequential_cancelled = self.cancel.is_cancelled();
        for index in sequential {
            let planned = &planned[index];
            let outcome = if sequential_cancelled {
                cancelled_outcome().into()
            } else {
                self.stats.tools_started += 1;
                events(started(&planned.call));
                let outcome = self
                    .wait_for_tool(tools.call(&planned.call), &mut output)
                    .await;
                forward_output(&mut output, events);
                outcome.unwrap_or_else(|| {
                    sequential_cancelled = true;
                    cancelled_outcome().into()
                })
            };
            outcomes[index] = Some(record(index, outcome));
        }

        ToolRound {
            finish,
            cancelled: cancelled || sequential_cancelled,
            invocations: pair_invocations(tool_calls, &planned, outcomes),
        }
    }

    /// Awaits a sequential call. Controls apply at once meanwhile, except
    /// steers, which wait for the round's commit. `None` when cancelled.
    async fn wait_for_tool(
        &mut self,
        mut call: BoxFuture<'_, ToolResult>,
        output: &mut mpsc::UnboundedReceiver<TurnEvent>,
    ) -> Option<ToolResult> {
        loop {
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => return None,
                Some(control) = self.controls.recv() => match control {
                    Control::Cancel => {
                        self.cancel.cancel();
                        return None;
                    }
                    steer @ Control::Steer { .. } => self.pending_steers.push(steer),
                    other => self.apply(other),
                },
                Some(line) = output.recv() => (self.events)(line),
                outcome = &mut call => return Some(outcome),
            }
        }
    }
}

/// Reports the output calls streamed so far, so it precedes their end.
fn forward_output(output: &mut mpsc::UnboundedReceiver<TurnEvent>, events: Events<'_>) {
    while let Ok(line) = output.try_recv() {
        events(line);
    }
}

fn cancelled_outcome() -> ToolOutcome {
    ToolOutcome::new("cancelled".to_string(), true, None)
}

fn started(call: &ToolCall) -> TurnEvent {
    TurnEvent::ToolStarted {
        invocation_id: call.invocation_id,
        call_id: call.call_id.clone(),
        tool_name: call.name.clone(),
        args: call.args.clone(),
        called_at_ms: call.called_at_ms,
    }
}

fn finished(call: &ToolCall, result: ToolOutcome, elapsed_ms: Option<u64>) -> TurnEvent {
    TurnEvent::ToolFinished {
        tool_name: call.name.clone(),
        invocation_id: call.invocation_id,
        call_id: call.call_id.clone(),
        result,
        elapsed_ms,
    }
}

fn rejected(call: &ToolCall, result: ToolOutcome, elapsed_ms: Option<u64>) -> TurnEvent {
    TurnEvent::ToolRejected {
        invocation_id: call.invocation_id,
        call_id: call.call_id.clone(),
        tool_name: call.name.clone(),
        args: call.args.clone(),
        result,
        elapsed_ms,
        called_at_ms: call.called_at_ms,
    }
}

/// Pairs every call with its outcome in the order the model made them. A
/// call without one, which no path should leave, answers as interrupted, so
/// history never holds an unpaired call.
fn pair_invocations(
    tool_calls: &[protocol::ToolCall],
    planned: &[PlannedCall],
    outcomes: Outcomes,
) -> Vec<ToolInvocation> {
    tool_calls
        .iter()
        .zip(planned)
        .zip(outcomes)
        .map(|((tc, planned), outcome)| {
            let (result, elapsed_ms) = outcome.unwrap_or_else(|| {
                protocol::log::entry(
                    protocol::log::Level::Warn,
                    "agent_invocation_missing",
                    &serde_json::json!({
                        "call_id": tc.id,
                        "tool": tc.function.name,
                    }),
                );
                (
                    ToolOutcome::new(
                        "interrupted: tool result missing at commit time".into(),
                        true,
                        None,
                    ),
                    None,
                )
            });
            ToolInvocation {
                call_id: tc.id.clone(),
                name: tc.function.name.clone(),
                arguments: tc.function.arguments.clone(),
                result,
                elapsed_ms,
                called_at_ms: Some(planned.call.called_at_ms),
                provider: None,
            }
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ReplayedToolCall {
    call_id: String,
}

impl ReplayedToolCall {
    pub(super) fn reason(&self) -> &'static str {
        "replayed_tool_call"
    }

    pub(super) fn message(&self) -> String {
        let call_id = &self.call_id;
        format!(
            "Provider repeated tool call ID `{call_id}`. Stopped to prevent duplicate execution."
        )
    }
}

/// Refuses a round that repeats a call ID the turn already ran, so a
/// provider replaying its answer cannot run a tool twice.
#[derive(Default)]
pub(super) struct ToolReplayGuard {
    completed_call_ids: HashSet<String>,
}

impl ToolReplayGuard {
    pub(super) fn begin_round(
        &mut self,
        calls: &[protocol::ToolCall],
    ) -> Result<(), ReplayedToolCall> {
        let mut round_call_ids = HashSet::with_capacity(calls.len());
        for call in calls {
            if self.completed_call_ids.contains(&call.id)
                || !round_call_ids.insert(call.id.as_str())
            {
                return Err(ReplayedToolCall {
                    call_id: call.id.clone(),
                });
            }
        }
        Ok(())
    }

    pub(super) fn finish_round(&mut self, calls: &[protocol::ToolCall]) {
        self.completed_call_ids
            .extend(calls.iter().map(|call| call.id.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tc(id: &str) -> protocol::ToolCall {
        protocol::ToolCall::new(
            id.into(),
            protocol::FunctionCall {
                name: "f".into(),
                arguments: "{}".into(),
            },
        )
    }

    fn planned(called_at_ms: u64) -> PlannedCall {
        PlannedCall {
            call: ToolCall {
                invocation_id: InvocationId::new(1),
                call_id: "c".into(),
                name: "f".into(),
                args: Default::default(),
                called_at_ms,
                context: Default::default(),
                output: OutputSink::discard(),
            },
            start: Instant::now(),
            execution: Some(ToolExecutionMode::Concurrent),
            rejection: None,
        }
    }

    fn outcome(content: &str) -> ToolOutcome {
        ToolOutcome::new(content.into(), false, None)
    }

    #[test]
    fn tool_replay_guard_rejects_completed_call_ids() {
        let calls = vec![tc("call-1")];
        let mut guard = ToolReplayGuard::default();

        guard.begin_round(&calls).unwrap();
        guard.finish_round(&calls);

        assert_eq!(
            guard.begin_round(&calls),
            Err(ReplayedToolCall {
                call_id: "call-1".into(),
            })
        );
    }

    #[test]
    fn tool_replay_guard_rejects_duplicate_ids_before_execution() {
        let calls = vec![tc("call-1"), tc("call-1")];
        let mut guard = ToolReplayGuard::default();

        assert_eq!(
            guard.begin_round(&calls),
            Err(ReplayedToolCall {
                call_id: "call-1".into(),
            })
        );
    }

    #[test]
    fn tool_replay_guard_allows_many_fresh_call_ids() {
        let mut guard = ToolReplayGuard::default();
        for index in 0..2_048 {
            let calls = vec![tc(&format!("call-{index}"))];
            guard.begin_round(&calls).unwrap();
            guard.finish_round(&calls);
        }
    }

    #[test]
    fn tool_started_event_and_committed_invocation_share_called_at_timestamp() {
        let called_at_ms = 1_700_000_000_123;
        let planned = planned(called_at_ms);
        let TurnEvent::ToolStarted {
            called_at_ms: event_called_at_ms,
            ..
        } = started(&planned.call)
        else {
            panic!("expected ToolStarted");
        };
        let invocation = pair_invocations(
            &[tc("c1")],
            std::slice::from_ref(&planned),
            vec![Some((outcome("ok"), Some(42)))],
        )
        .pop()
        .unwrap();

        assert_eq!(event_called_at_ms, called_at_ms);
        assert_eq!(invocation.called_at_ms, Some(event_called_at_ms));
        assert_eq!(invocation.elapsed_ms, Some(42));
    }

    #[test]
    fn pairing_follows_call_order_when_call_ids_repeat() {
        let out = pair_invocations(
            &[tc("duplicate"), tc("duplicate")],
            &[planned(101), planned(102)],
            vec![
                Some((outcome("first"), None)),
                Some((outcome("second"), None)),
            ],
        );

        assert_eq!(out[0].result.content, "first");
        assert_eq!(out[0].called_at_ms, Some(101));
        assert_eq!(out[1].result.content, "second");
        assert_eq!(out[1].called_at_ms, Some(102));
    }

    #[test]
    fn a_call_without_an_outcome_answers_as_interrupted() {
        let out = pair_invocations(&[tc("c1")], &[planned(1)], vec![None]);

        assert!(out[0].result.is_error);
        assert!(out[0].result.content.starts_with("interrupted"));
    }
}
