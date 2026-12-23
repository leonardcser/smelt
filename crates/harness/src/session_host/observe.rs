//! Lossy, live-only observation. Do not expose tool drafts, reasoning,
//! private asks, raw tool arguments or tool output through the event channel.
use protocol::TurnEvent;
pub use smelt_control::Event;
use smelt_control::TurnSummary;
use tokio::sync::broadcast::{self, error::RecvError};

/// An independent view of one opening of a conversation. A slow observer
/// sees a gap, never backpressure on the owner or a second approval prompt.
pub struct Observer(broadcast::Receiver<Event>);

impl Observer {
    pub async fn next(&mut self) -> Option<Event> {
        match self.0.recv().await {
            Ok(event) => Some(event),
            Err(RecvError::Lagged(skipped)) => Some(Event::Lagged { skipped }),
            Err(RecvError::Closed) => None,
        }
    }
}

pub(super) struct Observations {
    events: broadcast::Sender<Event>,
}
impl Default for Observations {
    fn default() -> Self {
        Self {
            events: broadcast::channel(256).0,
        }
    }
}

impl Observations {
    pub(super) fn subscribe(&self) -> Observer {
        Observer(self.events.subscribe())
    }
    pub(crate) fn started(&self, turn: u64) {
        let _ = self.events.send(Event::Started { turn });
    }

    pub(crate) fn ended(&self, summary: TurnSummary) {
        let _ = self.events.send(Event::Ended(summary));
    }

    pub(crate) fn observe(&self, turn: u64, event: &TurnEvent) {
        if self.events.receiver_count() == 0 {
            return;
        }
        let event = match event {
            TurnEvent::Text { content } | TurnEvent::TextDelta { delta: content } => {
                if content.len() > 16384 {
                    Event::Lagged { skipped: 1 }
                } else {
                    Event::Text {
                        turn,
                        text: content.clone(),
                    }
                }
            }
            TurnEvent::ResponseDraftAccepted => Event::DraftAccepted { turn },
            TurnEvent::ResponseDraftRejected => Event::DraftRejected { turn },
            TurnEvent::ToolStarted {
                invocation_id,
                tool_name,
                ..
            } if tool_name.len() <= 1024 => Event::ToolStarted {
                turn,
                invocation: *invocation_id,
                tool: tool_name.clone(),
            },
            TurnEvent::ToolFinished { invocation_id, .. }
            | TurnEvent::ToolRejected { invocation_id, .. } => Event::ToolFinished {
                turn,
                invocation: *invocation_id,
                rejected: matches!(event, TurnEvent::ToolRejected { .. }),
            },
            TurnEvent::TokenUsage(call) if !call.background => Event::Usage {
                turn,
                tokens: call.usage.clone(),
                cost_usd: call.cost_usd,
            },
            _ => return,
        };
        let _ = self.events.send(event);
    }
}

#[tokio::test]
async fn slow_observers_get_a_gap_and_tool_arguments_stay_private() {
    let source = Observations::default();
    let mut slow = source.subscribe();
    let mut current = source.subscribe();
    source.observe(
        1,
        &TurnEvent::ToolCallDraftDelta {
            stream_id: "draft".into(),
            call_id: None,
            tool_name: None,
            delta: "private".into(),
        },
    );
    source.observe(
        1,
        &TurnEvent::ToolStarted {
            invocation_id: protocol::InvocationId::new(2),
            call_id: "private".into(),
            tool_name: "read".into(),
            args: [("path".into(), serde_json::json!("private"))].into(),
            called_at_ms: 0,
        },
    );
    let tool = current.next().await.unwrap();
    assert!(matches!(&tool, Event::ToolStarted { tool, .. } if tool == "read"));
    assert!(!serde_json::to_string(&tool).unwrap().contains("private"));
    for turn in 2..=257 {
        source.started(turn);
        assert!(matches!(current.next().await, Some(Event::Started { turn: id }) if id == turn));
    }
    assert!(matches!(
        slow.next().await,
        Some(Event::Lagged { skipped: 1 })
    ));
    assert!(matches!(
        slow.next().await,
        Some(Event::Started { turn: 2 })
    ));
}
