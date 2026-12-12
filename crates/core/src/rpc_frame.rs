//! Incremental Content-Length framing shared by LSP and Lua RPC clients.

use serde_json::Value;

const MAX_HEADER: usize = 8 * 1024;
const MAX_BODY: usize = 16 * 1024 * 1024;

/// Accumulate only the incomplete frame. A framing error ends the stream:
/// without a trusted length there is no reliable way to find the next header.
#[derive(Default)]
pub(crate) struct Decoder {
    bytes: Vec<u8>,
    body_len: Option<usize>,
}

impl Decoder {
    /// Consume up to one message, leaving any later frames in `input`.
    pub fn read(&mut self, input: &mut &[u8]) -> Result<Option<Value>, &'static str> {
        while self.body_len.is_none() {
            let Some((&byte, rest)) = input.split_first() else {
                return Ok(None);
            };
            *input = rest;
            self.bytes.push(byte);
            if self.bytes.len() > MAX_HEADER {
                return Err("RPC header too long");
            }
            if self.bytes.ends_with(b"\r\n\r\n") || self.bytes.ends_with(b"\n\n") {
                let header = std::str::from_utf8(&self.bytes).map_err(|_| "invalid RPC header")?;
                self.body_len = Some(content_length(header)?);
                self.bytes.clear();
            }
        }
        let remaining = self.body_len.unwrap() - self.bytes.len();
        let (body, rest) = input.split_at(remaining.min(input.len()));
        *input = rest;
        self.bytes.extend_from_slice(body);
        if body.len() < remaining {
            return Ok(None);
        }
        self.body_len = None;
        let message = serde_json::from_slice(&self.bytes).map_err(|_| "invalid RPC JSON")?;
        self.bytes.clear();
        Ok(Some(message))
    }
}

fn content_length(header: &str) -> Result<usize, &'static str> {
    let mut lengths = header.lines().filter_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("Content-Length")
            .then(|| value.trim())
    });
    let len = lengths
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or("invalid RPC Content-Length")?;
    if lengths.next().is_some() || !(1..=MAX_BODY).contains(&len) {
        return Err("invalid RPC Content-Length");
    }
    Ok(len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_utf8_and_back_to_back_frames() {
        let mut decoder = Decoder::default();
        let mut messages = Vec::new();
        for chunk in "content-length: 4\r\n\r\n\"é\"Content-Length: 2\n\n{}"
            .as_bytes()
            .chunks(2)
        {
            let mut input = chunk;
            while let Some(message) = decoder.read(&mut input).unwrap() {
                messages.push(message);
            }
        }
        assert_eq!(messages, [serde_json::json!("é"), serde_json::json!({})]);
    }

    #[test]
    fn oversized_or_ambiguous_headers_fail_before_the_body_arrives() {
        for header in [
            "x".repeat(MAX_HEADER + 1),
            format!("Content-Length: {}\r\n\r\n", MAX_BODY + 1),
            "Content-Length: 1\nContent-Length: 2\n\n".into(),
        ] {
            assert!(Decoder::default().read(&mut header.as_bytes()).is_err());
        }
    }
}
