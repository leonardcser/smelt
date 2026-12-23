use super::*;
impl Sim {
    pub(super) fn absorb(&mut self, event: EngineEvent, scope: Scope) {
        if self.record_trace {
            let mut value = serde_json::to_value(&event).expect("serialize engine event");
            self.trace_ids.normalize(&mut value);
            let scope = if scope == Scope::Turn {
                "turn"
            } else {
                "session"
            };
            let line =
                format!("{scope} {value}").replace(&self.root.display().to_string(), "<root>");
            self.trace.push(line);
        }
        if std::env::var_os("SMELT_SIM_TRACE").is_some() {
            eprintln!("event {event:?}");
        }
        if let EngineEvent::Turn(turn_event) = &event {
            if scope == Scope::Turn {
                assert!(
                    self.active.is_some(),
                    "turn event with no turn open: {turn_event:?}"
                );
            }
        }
        match event {
            EngineEvent::Turn(TurnEvent::TurnComplete {
                turn_id,
                history,
                meta,
            }) => {
                assert!(
                    scope == Scope::Turn,
                    "a session event completed turn {turn_id}"
                );
                self.expect_open(turn_id, "completion");
                assert!(
                    history.is_none(),
                    "Claude Code turns commit history as they go"
                );
                let interrupted = meta.is_some_and(|meta| meta.interrupted);
                self.end_turn(if interrupted {
                    Outcome::Interrupted
                } else {
                    Outcome::Complete
                });
            }
            EngineEvent::Turn(TurnEvent::TurnError { .. }) if scope == Scope::Turn => {
                self.end_turn(Outcome::Error);
            }
            EngineEvent::TurnPreparationError { turn_id, .. } => {
                assert!(
                    scope == Scope::Turn,
                    "a session event failed turn {turn_id}"
                );
                self.expect_open(turn_id, "preparation error");
                self.end_turn(Outcome::Error);
            }
            EngineEvent::Turn(TurnEvent::HistoryAppended { turn_id, delta }) => {
                if scope == Scope::Turn {
                    self.expect_open(turn_id, "history append");
                }
                self.append(delta);
            }
            EngineEvent::Turn(TurnEvent::HistoryUpdated { turn_id, update }) => {
                if scope == Scope::Turn {
                    self.expect_open(turn_id, "history update");
                }
                assert!(
                    update.first_index <= self.history.len(),
                    "history update starts at {} past {} items",
                    update.first_index,
                    self.history.len()
                );
                self.history.truncate(update.first_index);
                self.history.extend(update.items);
            }
            EngineEvent::Turn(TurnEvent::Steered {
                turn_id,
                ids,
                delta,
            }) => {
                assert!(scope == Scope::Turn, "steers committed outside their turn");
                self.expect_open(turn_id, "steering");
                let text = serde_json::to_string(&delta.items).expect("serialize steered items");
                for id in ids {
                    let steer = self.steer_mut(id, turn_id);
                    assert_eq!(steer.answer, None, "steer {id:?} answered twice");
                    steer.answer = Some(SteerAnswer::Steered);
                    assert!(
                        text.contains(&steer.marker),
                        "steer {} committed without its text: {text}",
                        steer.marker
                    );
                    self.committed.push(id);
                }
                self.append(delta);
            }
            EngineEvent::Turn(TurnEvent::Withdrawn { turn_id, ids }) => {
                assert!(scope == Scope::Turn, "steers withdrawn outside their turn");
                self.expect_open(turn_id, "withdrawal");
                for id in ids {
                    let steer = self.steer_mut(id, turn_id);
                    assert_eq!(steer.answer, None, "steer {id:?} answered twice");
                    steer.answer = Some(SteerAnswer::Withdrawn);
                }
            }
            EngineEvent::Turn(TurnEvent::ToolStarted { invocation_id, .. }) => {
                let turn = if scope == Scope::Turn {
                    self.active
                } else {
                    None
                };
                let previous = self.tools.insert(
                    invocation_id,
                    Tool {
                        turn,
                        finished: false,
                    },
                );
                assert!(previous.is_none(), "tool {invocation_id:?} started twice");
            }
            EngineEvent::Turn(TurnEvent::ToolFinished {
                invocation_id,
                call_id,
                ..
            }) => {
                let tool = self
                    .tools
                    .get_mut(&invocation_id)
                    .unwrap_or_else(|| panic!("tool {call_id} finished but never started"));
                assert!(!tool.finished, "tool {call_id} finished twice");
                tool.finished = true;
            }
            EngineEvent::RequestPermission {
                request_id,
                provider,
                native,
                ..
            } => {
                self.pending.push(Pending::Permission {
                    request_id,
                    native: provider.is_some() || native.is_some(),
                });
            }
            EngineEvent::ToolEvaluationRequest { request_id, .. } => {
                self.pending.push(Pending::SmeltEval(request_id));
            }
            EngineEvent::ToolDispatch {
                request_id,
                invocation_id,
                call_id,
                ..
            } => self.pending.push(Pending::Dispatch {
                request_id,
                invocation_id,
                call_id,
            }),
            EngineEvent::NativeHeldNotes { notes } => self.held_notes = notes,
            EngineEvent::NativeSessionState {
                session_id,
                active,
                working,
            } => {
                assert_eq!(session_id, SESSION, "state of another session");
                self.state = Some((active, working));
            }
            EngineEvent::AgentUpdated { agent, .. } => {
                let generation = self.agent_generations.entry(agent.id.clone()).or_default();
                assert!(
                    agent.generation >= *generation,
                    "agent {} went back from generation {generation} to {}",
                    agent.id,
                    agent.generation
                );
                *generation = agent.generation;
            }
            EngineEvent::Shutdown { reason } => panic!("the engine shut down: {reason:?}"),
            _ => {}
        }
    }

    fn expect_open(&self, turn_id: u64, what: &str) {
        assert_eq!(
            self.active,
            Some(turn_id),
            "{what} of turn {turn_id} while turn {:?} is open",
            self.active
        );
    }

    fn end_turn(&mut self, outcome: Outcome) {
        let id = self.active.take().expect("a turn ends while open");
        let turn = self.turn_mut(id);
        assert_eq!(turn.outcome, None, "turn {id} ended twice");
        turn.outcome = Some(outcome);
    }

    fn steer_mut(&mut self, id: SteerId, turn_id: u64) -> &mut SteerRecord {
        let steer = self
            .steers
            .iter_mut()
            .find(|steer| steer.id == id)
            .unwrap_or_else(|| panic!("the engine answered steer {id:?} it was never sent"));
        assert_eq!(steer.turn, turn_id, "steer {id:?} answered in another turn");
        steer
    }

    /// Appends a delta, which must continue history where it ends.
    fn append(&mut self, delta: protocol::HistoryDelta) {
        assert_eq!(
            delta.first_index,
            self.history.len(),
            "history delta leaves a gap or overlaps: {:?}",
            delta.items
        );
        self.history.extend(delta.items);
    }

    /// After a cancel, Claude Code holds no message of a turn that ended.
    pub(super) fn check_queue_cleared(&self) {
        let Some(peer) = self.peer.as_ref().filter(|peer| peer.alive()) else {
            return;
        };
        for message in &peer.inbox {
            let Some(marker) = &message.marker else {
                continue;
            };
            let ended = self
                .turns
                .iter()
                .any(|turn| turn.outcome.is_some() && turn.marker.as_ref() == Some(marker))
                || self
                    .steers
                    .iter()
                    .any(|steer| steer.marker == *marker && Some(steer.turn) != self.active);
            assert!(
                !ended,
                "{marker} still waits in Claude Code's queue after its turn was cancelled"
            );
        }
    }
}
