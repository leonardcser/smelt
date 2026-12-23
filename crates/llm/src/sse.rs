use crate::ProviderError;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct StreamSummary {
    pub data_events: usize,
    pub saw_done: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Event {
    pub name: String,
    pub data: Vec<u8>,
    pub index: usize,
}

impl Event {
    pub fn json(&self) -> Result<serde_json::Value, ProviderError> {
        serde_json::from_slice(&self.data).map_err(|error| {
            ProviderError::InvalidResponse(format!(
                "malformed JSON in SSE data event (event={}, line={}, column={}, event_bytes={})",
                self.index,
                error.line(),
                error.column(),
                self.data.len()
            ))
        })
    }
}

/// Splits a stream of server-sent events, however the network cuts it up:
/// [`push`](Self::push) each chunk, then take its events with
/// [`next_event`](Self::next_event) until there are none.
#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
    /// Where the first event not yet returned starts in `buf`.
    start: usize,
    line_start: usize,
    scan: usize,
    summary: StreamSummary,
}

impl Decoder {
    pub fn summary(&self) -> StreamSummary {
        self.summary
    }

    pub fn buffered_bytes(&self) -> usize {
        self.buf.len() - self.start
    }

    pub fn diagnostic(&self) -> String {
        format!(
            "data_events={}, done={}, buffered_bytes={}",
            self.summary.data_events,
            self.summary.saw_done,
            self.buffered_bytes()
        )
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.drain(..self.start);
        self.line_start -= self.start;
        self.scan -= self.start;
        self.start = 0;
        self.buf.extend_from_slice(bytes);
    }

    /// The next complete event that carries data.
    pub fn next_event(&mut self) -> Option<Event> {
        while self.scan < self.buf.len() {
            let end = self.scan;
            self.scan += 1;
            if self.buf[end] != b'\n' {
                continue;
            }
            let frame_end = self.line_start;
            self.line_start = self.scan;
            if !matches!(&self.buf[frame_end..end], b"" | b"\r") {
                continue;
            }
            let event = parse_event(&self.buf[self.start..frame_end]);
            self.start = self.scan;
            let Some(mut event) = event else { continue };
            self.summary.data_events += 1;
            event.index = self.summary.data_events;
            if event.name.is_empty() || event.name == "message" {
                // Empty messages are commonly used as keepalives.
                if event.data.is_empty() {
                    continue;
                }
                if event.data == b"[DONE]" {
                    self.summary.saw_done = true;
                    continue;
                }
            }
            return Some(event);
        }
        None
    }

    pub fn finish(&self) -> Result<StreamSummary, ProviderError> {
        let comments_only = self.buf[self.start..]
            .split(|byte| *byte == b'\n')
            .all(|line| {
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                line.is_empty() || line.starts_with(b":")
            });
        if !comments_only {
            return Err(ProviderError::Stream(format!(
                "EOF with incomplete SSE event ({})",
                self.diagnostic()
            )));
        }
        Ok(self.summary())
    }
}

fn parse_event(frame: &[u8]) -> Option<Event> {
    let mut name = String::new();
    let mut data = Vec::new();
    let mut has_data = false;
    for raw in frame.split(|byte| *byte == b'\n') {
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        let (field, value) = match line.iter().position(|byte| *byte == b':') {
            Some(colon) => (&line[..colon], &line[colon + 1..]),
            None => (line, &b""[..]),
        };
        let value = value.strip_prefix(b" ").unwrap_or(value);
        if field == b"event" {
            name = String::from_utf8_lossy(value).into_owned();
        } else if field == b"data" {
            if has_data {
                data.push(b'\n');
            }
            has_data = true;
            data.extend_from_slice(value);
        }
    }
    has_data.then_some(Event {
        name,
        data,
        index: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn decode(chunks: &[&[u8]]) -> (Decoder, Vec<serde_json::Value>) {
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        for chunk in chunks {
            decoder.push(chunk);
            while let Some(event) = decoder.next_event() {
                events.push(event.json().unwrap());
            }
        }
        (decoder, events)
    }

    #[test]
    fn framing_is_partition_invariant() {
        for raw in [
            "data:{\"text\":\"界\"}\n\ndata: [DONE]\n\n",
            "event: message\r\ndata: {\"text\":\r\n: keepalive\r\ndata: \"界\"}\r\n\r\ndata: [DONE]\n\n",
        ] {
            let raw = raw.as_bytes();
            for split in 0..=raw.len() {
                let (decoder, events) = decode(&[&raw[..split], &raw[split..]]);
                assert_eq!(events, vec![json!({"text": "界"})]);
                assert_eq!(decoder.buffered_bytes(), 0);
                assert_eq!(decoder.finish().unwrap(), StreamSummary { data_events: 2, saw_done: true });
            }
            let (decoder, events) = decode(&raw.chunks(1).collect::<Vec<_>>());
            assert_eq!(events, vec![json!({"text": "界"})]);
            assert!(decoder.finish().unwrap().saw_done);
        }
    }

    #[test]
    fn ignores_comments_metadata_and_empty_keepalives() {
        let (decoder, events) = decode(&[b": ping\n\nid: 1\nevent: ping\n\ndata:\n\ndata: {\"usage\":{},\"error\":null}\n\n: tail"]);
        assert_eq!(events, vec![json!({"usage": {}, "error": null})]);
        assert_eq!(decoder.finish().unwrap().data_events, 2);
        assert!(decode(&[b""]).0.finish().is_ok());
    }

    #[test]
    fn retains_partial_events_without_dispatching_at_eof() {
        for tail in [
            "data: {\"b\"",
            "data: {\"b\":2}",
            "data: {\"b\":2}\n",
            "event: message\n",
        ] {
            let raw = format!("data: {{\"a\":1}}\n\n{tail}");
            let (decoder, events) = decode(&[raw.as_bytes()]);
            assert_eq!(events, vec![json!({"a": 1})]);
            assert_eq!(decoder.buffered_bytes(), tail.len());
            let error = decoder.finish().unwrap_err();
            assert!(matches!(error, ProviderError::Stream(_)));
            let error = error.to_string();
            assert!(error.contains("EOF with incomplete SSE event"));
            assert!(error.contains(&format!("buffered_bytes={}", tail.len())));
        }
        let (mut decoder, events) = decode(&[b"data: {\"ok\":true}\n"]);
        assert!(events.is_empty());
        decoder.push(b"\n");
        let event = decoder.next_event().unwrap();
        assert_eq!(event.json().unwrap(), json!({"ok": true}));
        assert!(decoder.next_event().is_none());
        assert!(decoder.finish().is_ok());
    }
}
