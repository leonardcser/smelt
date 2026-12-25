//! The output speed of Claude Code's own model requests, read from their
//! streams. Its result reports speed only for a whole prompt, and counts
//! subagents and compaction in.

use serde_json::Value;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct RequestSpeed {
    request: Option<Request>,
}

struct Request {
    started: Instant,
    output_tokens: u32,
}

impl RequestSpeed {
    /// Follows a root `stream_event` frame that arrived at `now`. Returns the
    /// tokens per second of the request it ends, over the request's full time.
    pub(super) fn frame(&mut self, frame: &Value, now: Instant) -> Option<f64> {
        let event = &frame["event"];
        match event["type"].as_str()? {
            "message_start" => {
                // The stream opens once the model answers. Only the frame
                // tells the wait before it, without which no speed is right.
                self.request = frame["ttft_ms"]
                    .as_u64()
                    .and_then(|wait| now.checked_sub(Duration::from_millis(wait)))
                    .map(|started| Request {
                        started,
                        output_tokens: 0,
                    });
            }
            "message_delta" => {
                // Each delta carries the request's total so far.
                if let (Some(request), Some(tokens)) = (
                    self.request.as_mut(),
                    event["usage"]["output_tokens"].as_u64(),
                ) {
                    request.output_tokens = tokens.min(u32::MAX as u64) as u32;
                }
            }
            "message_stop" => {
                let request = self.request.take()?;
                let elapsed = now.saturating_duration_since(request.started);
                return smelt_llm::tokens_per_sec(request.output_tokens, elapsed);
            }
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn each_request_is_rated_over_its_wait_and_its_stream() {
        let mut speed = RequestSpeed::default();
        let base = Instant::now() + Duration::from_secs(60);
        let mut at = |ms, frame: Value| speed.frame(&frame, base + Duration::from_millis(ms));
        let start = |ttft: u64| json!({"ttft_ms":ttft, "event":{"type":"message_start"}});
        let delta = |tokens: u64| json!({"event":{"type":"message_delta", "usage":{"output_tokens":tokens}}});
        let stop = json!({"event":{"type":"message_stop"}});

        assert_eq!(at(0, start(500)), None);
        assert_eq!(at(1_000, delta(40)), None);
        assert_eq!(at(1_500, delta(100)), None);
        assert_eq!(at(1_500, stop.clone()), Some(50.0));
        // The tool that ran in between is not the model's time.
        assert_eq!(at(60_000, start(1_000)), None);
        assert_eq!(at(61_000, delta(20)), None);
        assert_eq!(at(61_000, stop.clone()), Some(10.0));
        // A request cut off before its end counts for nothing.
        at(70_000, start(1_000));
        at(71_000, delta(20));
        at(80_000, start(1_000));
        assert_eq!(at(81_000, stop.clone()), None);
        // Neither does one whose wait is unknown.
        at(90_000, json!({"event":{"type":"message_start"}}));
        at(91_000, delta(20));
        assert_eq!(at(91_000, stop), None);
    }
}
