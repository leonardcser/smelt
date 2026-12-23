//! Cheap size estimates of what a request carries.

use protocol::Message;
use smelt_llm::ToolDefinition;
use std::io::Write;

#[derive(Default)]
struct ByteCounter(usize);

impl Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len())
            .ok_or_else(|| std::io::Error::other("serialized request length overflow"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Count serialized JSON bytes without allocating a payload buffer.
/// Returns zero if serialization fails.
pub fn serialized_json_len(value: &impl serde::Serialize) -> usize {
    let mut counter = ByteCounter::default();
    serde_json::to_writer(&mut counter, value)
        .map(|()| counter.0)
        .unwrap_or_default()
}

/// Approximate tokens of a request: its bytes over four.
pub(crate) fn estimate_prompt_tokens(
    system_prompt: &str,
    messages: &[Message],
    tool_defs: &[ToolDefinition],
) -> u32 {
    let _perf = smelt_perf::perf::begin("kernel:request:estimate_prompt_tokens");
    let bytes = system_prompt
        .len()
        .saturating_add(serialized_json_len(&messages))
        .saturating_add(serialized_json_len(&tool_defs));
    let tokens = bytes.div_ceil(4);
    tokens.min(u32::MAX as usize) as u32
}

/// Approximate tokens `messages` add to a request.
pub(crate) fn estimate_message_tokens(messages: &[Message]) -> u32 {
    let bytes: usize = messages.iter().map(serialized_json_len).sum();
    bytes.div_ceil(4).min(u32::MAX as usize) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counting_serialization_matches_buffered_serialization() {
        let value = serde_json::json!({
            "messages": [
                {"role": "user", "content": "héllo"},
                {"role": "assistant", "content": [1, 2, 3]},
            ],
            "stream": true,
        });

        assert_eq!(
            serialized_json_len(&value),
            serde_json::to_vec(&value).unwrap().len()
        );
    }
}
