use crate::{
    anthropic, chat_completions, openai, sse, CancellationToken, ParsedResponse, ProviderError,
    ProviderStreamEvent, WireApi,
};
use futures_util::StreamExt;

/// Incremental parser for one streamed chat response.
///
/// [`feed`](Self::feed) takes response body bytes in whatever chunks the
/// network delivers, decodes server-sent events, and applies each one to the
/// wire's accumulator, reporting drafts through `on_event` as they arrive.
/// [`finish`](Self::finish) checks how the stream ended and returns the
/// response. [`read`](Self::read) drives both from an HTTP response.
pub struct StreamParser {
    decoder: sse::Decoder,
    state: WireState,
    now_secs: u64,
    error: Option<ProviderError>,
}

enum WireState {
    ChatCompletions(chat_completions::StreamState),
    OpenAiResponses(openai::StreamState),
    AnthropicMessages(anthropic::StreamState),
}

impl StreamParser {
    /// A parser for a response on `wire`. `now_secs` is the Unix time that
    /// rate-limit reset times in error events are measured from.
    pub fn new(wire: WireApi, now_secs: u64) -> Self {
        let state = match wire {
            WireApi::ChatCompletions => WireState::ChatCompletions(Default::default()),
            WireApi::OpenAiResponses => WireState::OpenAiResponses(Default::default()),
            WireApi::AnthropicMessages => WireState::AnthropicMessages(Default::default()),
        };
        Self {
            decoder: sse::Decoder::default(),
            state,
            now_secs,
            error: None,
        }
    }

    /// Consume the next chunk of the response body. An error is terminal:
    /// later calls return it again without consuming anything.
    pub fn feed(
        &mut self,
        bytes: &[u8],
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(ProviderStreamEvent<'_>),
    ) -> Result<(), ProviderError> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        let result = self.apply(bytes, cancel, on_event);
        self.error = result.as_ref().err().cloned();
        result
    }

    /// Cancellation wins over an event that fails, and stops the rest of
    /// `bytes`.
    fn apply(
        &mut self,
        bytes: &[u8],
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(ProviderStreamEvent<'_>),
    ) -> Result<(), ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        self.decoder.push(bytes);
        while let Some(event) = self.decoder.next_event() {
            let applied = match &mut self.state {
                WireState::ChatCompletions(state) => state.apply(&event, on_event, self.now_secs),
                WireState::OpenAiResponses(state) => state.apply(&event, on_event, self.now_secs),
                WireState::AnthropicMessages(state) => state.apply(&event, on_event),
            };
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            applied?;
        }
        Ok(())
    }

    /// End of the response body: the parsed response, or why the stream is
    /// not a complete response.
    pub fn finish(self) -> Result<ParsedResponse, ProviderError> {
        if let Some(error) = self.error {
            return Err(error);
        }
        let summary = self.decoder.finish()?;
        match self.state {
            WireState::ChatCompletions(state) => state.finish(summary),
            WireState::OpenAiResponses(state) => state.finish(),
            WireState::AnthropicMessages(state) => state.finish(),
        }
    }

    /// Parse the streamed body of `resp`.
    pub async fn read(
        mut self,
        resp: reqwest::Response,
        cancel: &CancellationToken,
        on_event: &(dyn Fn(ProviderStreamEvent<'_>) + Send + Sync),
    ) -> Result<ParsedResponse, ProviderError> {
        let mut body = resp.bytes_stream();
        loop {
            let chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                chunk = body.next() => chunk,
            };
            match chunk {
                Some(Ok(bytes)) => self.feed(&bytes, cancel, &mut |event| on_event(event))?,
                Some(Err(_)) => {
                    return Err(ProviderError::Network(format!(
                        "SSE network read failed ({})",
                        self.decoder.diagnostic()
                    )))
                }
                None => return self.finish(),
            }
        }
    }
}

/// Parse `events` as the data of one complete stream on `wire`.
#[cfg(test)]
pub(crate) fn parse_events<'a>(
    wire: WireApi,
    events: impl IntoIterator<Item = &'a serde_json::Value>,
    on_event: &mut dyn FnMut(ProviderStreamEvent<'_>),
) -> Result<ParsedResponse, ProviderError> {
    let cancel = CancellationToken::new();
    let mut parser = StreamParser::new(wire, crate::unix_now());
    for event in events {
        parser.feed(format!("data: {event}\n\n").as_bytes(), &cancel, on_event)?;
    }
    parser.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn response(body: &str) -> reqwest::Response {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = tokio::io::BufReader::new(stream);
            let mut line = Vec::new();
            loop {
                line.clear();
                assert_ne!(reader.read_until(b'\n', &mut line).await.unwrap(), 0);
                if line == b"\r\n" {
                    break;
                }
            }
            reader
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        });
        crate::http_client()
            .get(format!("http://{addr}"))
            .send()
            .await
            .unwrap()
    }

    fn parse(wire: WireApi, raw: &str) -> Result<ParsedResponse, ProviderError> {
        let mut parser = StreamParser::new(wire, 0);
        parser.feed(raw.as_bytes(), &CancellationToken::new(), &mut |_| {})?;
        parser.finish()
    }

    #[tokio::test]
    async fn read_applies_each_wire_completion_rule() {
        for (wire, marker) in [
            (
                WireApi::ChatCompletions,
                json!({"choices": [{"finish_reason": "stop"}]}),
            ),
            (
                WireApi::OpenAiResponses,
                json!({"type": "response.completed", "response": {"usage": {}}}),
            ),
            (WireApi::AnthropicMessages, json!({"type": "message_stop"})),
        ] {
            let cancel = CancellationToken::new();
            let resp = response(&format!("data: {marker}\n\ndata: [DONE]\n\n")).await;
            let parser = StreamParser::new(wire, 0);
            assert!(parser.read(resp, &cancel, &|_| {}).await.is_ok());
            let resp = response("data: [DONE]\n\n").await;
            let parser = StreamParser::new(wire, 0);
            assert!(parser.read(resp, &cancel, &|_| {}).await.is_err());
        }
    }

    #[tokio::test]
    async fn cancellation_precedes_malformed_data() {
        let resp = response("data: {malformed}\n\n").await;
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = StreamParser::new(WireApi::OpenAiResponses, 0)
            .read(resp, &cancel, &|_| panic!("cancelled event dispatched"))
            .await;
        assert!(matches!(result, Err(ProviderError::Cancelled)));
    }

    #[tokio::test]
    async fn cancellation_after_delta_precedes_parse_and_eof_errors() {
        let delta = json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "x"}});
        for tail in [
            "data: {",
            "data: {malformed}\n\n",
            &format!("data: {delta}\n\n"),
        ] {
            let resp = response(&format!("data: {delta}\n\n{tail}")).await;
            let cancel = CancellationToken::new();
            let events = AtomicUsize::new(0);
            let on_event = |_: ProviderStreamEvent<'_>| {
                events.fetch_add(1, Ordering::Relaxed);
                cancel.cancel();
            };
            let result = StreamParser::new(WireApi::AnthropicMessages, 0)
                .read(resp, &cancel, &on_event)
                .await;
            assert_eq!(events.load(Ordering::Relaxed), 1);
            assert!(matches!(result, Err(ProviderError::Cancelled)));
        }
    }

    #[test]
    fn a_failed_event_is_terminal_at_every_partition() {
        let delta = |text| json!({"choices": [{"delta": {"content": text}}]});
        for failure in [
            "{sensitive-fixture}",
            "{\"error\":{\"message\":\"sensitive-fixture\"}}",
        ] {
            let raw = format!(
                "data: {}\n\ndata: {failure}\n\ndata: {}\n\n",
                delta("first"),
                delta("later")
            );
            for split in 0..=raw.len() {
                let mut parser = StreamParser::new(WireApi::ChatCompletions, 0);
                let cancel = CancellationToken::new();
                let mut drafts = 0;
                let mut on_event = |_: ProviderStreamEvent<'_>| drafts += 1;
                let (head, tail) = raw.as_bytes().split_at(split);
                let error = parser
                    .feed(head, &cancel, &mut on_event)
                    .and_then(|()| parser.feed(tail, &cancel, &mut on_event))
                    .unwrap_err()
                    .to_string();
                assert!(!error.contains("sensitive-fixture"));
                let again = parser.feed(b"data: {}\n\n", &cancel, &mut on_event);
                assert_eq!(again.unwrap_err().to_string(), error);
                assert_eq!(drafts, 1);
                assert_eq!(parser.finish().unwrap_err().to_string(), error);
            }
        }
    }

    #[test]
    fn error_events_fail_without_their_payload() {
        for wire in [
            WireApi::ChatCompletions,
            WireApi::OpenAiResponses,
            WireApi::AnthropicMessages,
        ] {
            for raw in [
                "data: {\"error\":{\"message\":\"sensitive-fixture\"}}\n\n",
                "data: {\"type\":\"error\",\"message\":\"sensitive-fixture\"}\n\n",
                "event: error\ndata: sensitive-fixture\n\n",
                "event: error\ndata:\n\n",
                "event: error\ndata: [DONE]\n\n",
            ] {
                let error = parse(wire, raw)
                    .expect_err("upstream error must fail")
                    .to_string();
                assert!(error.contains("upstream error event"));
                assert!(!error.contains("sensitive-fixture"));
            }
        }
    }

    #[test]
    fn error_events_keep_their_type_without_their_payload() {
        for wire in [WireApi::ChatCompletions, WireApi::OpenAiResponses] {
            for code in [
                "insufficient_quota",
                "rate_limit_exceeded",
                "context_length_exceeded",
                "cyber_policy",
            ] {
                let body = format!("event: error\ndata: {{\"error\":{{\"code\":\"{code}\",\"message\":\"sensitive-fixture\"}}}}\n\n");
                let error = parse(wire, &body).expect_err("upstream error must fail");
                assert!(!format!("{error:?}").contains("sensitive-fixture"));
                assert!(match code {
                    "insufficient_quota" => matches!(error, ProviderError::QuotaExceeded { .. }),
                    "rate_limit_exceeded" => matches!(error, ProviderError::RateLimited { .. }),
                    "context_length_exceeded" =>
                        error.to_string().contains("context_length_exceeded"),
                    _ => matches!(error, ProviderError::CyberPolicy { .. }),
                });
            }
        }
        for kind in [
            "rate_limit_error",
            "authentication_error",
            "permission_error",
            "not_found_error",
            "overloaded_error",
            "api_error",
        ] {
            let body = format!("event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"{kind}\",\"message\":\"sensitive-fixture\"}}}}\n\n");
            let error =
                parse(WireApi::AnthropicMessages, &body).expect_err("upstream error must fail");
            assert!(!format!("{error:?}").contains("sensitive-fixture"));
            assert!(match kind {
                "rate_limit_error" => matches!(error, ProviderError::RateLimited { .. }),
                "authentication_error" | "permission_error" =>
                    matches!(error, ProviderError::Auth(_)),
                "not_found_error" => matches!(error, ProviderError::NotFound(_)),
                _ => matches!(error, ProviderError::Server { .. }),
            });
        }
    }
}
