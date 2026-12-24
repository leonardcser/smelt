//! Newline-delimited JSON frames over any byte stream: an agent's or MCP
//! server's stdio, or smelt's own when a client runs it as an agent. Reading
//! and writing are separate halves, so one task may read while another writes.

use serde_json::Value;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// The longest line a frame may be.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// One line read from the peer.
#[derive(Debug, PartialEq)]
pub enum Frame {
    Json(Value),
    /// A line that is not JSON, or longer than a frame may be.
    Malformed,
}

pub struct FrameReader<R> {
    /// The peer's name in messages, such as "Claude Code".
    name: String,
    reader: R,
    frame: Vec<u8>,
    /// Dropping the rest of a line too long to be a frame.
    discarding: bool,
    /// Skip lines that are not JSON objects: agents print diagnostics on stdout.
    skip_noise: bool,
}

impl<R: AsyncBufRead + Unpin> FrameReader<R> {
    /// Reads a client, which sends nothing but frames.
    pub fn new(name: &str, reader: R) -> Self {
        Self {
            name: name.into(),
            reader,
            frame: Vec::new(),
            discarding: false,
            skip_noise: false,
        }
    }

    /// Reads an agent or MCP server, skipping the diagnostic lines it may
    /// print among frames.
    pub fn agent(name: &str, reader: R) -> Self {
        Self {
            skip_noise: true,
            ..Self::new(name, reader)
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The reader, for what follows the frames.
    pub fn into_inner(self) -> R {
        self.reader
    }

    /// The next frame, or `None` once the peer closed its output.
    /// Cancel safe: a partial frame stays buffered for the next call.
    pub async fn read(&mut self) -> Result<Option<Frame>, String> {
        loop {
            let name = &self.name;
            let available = self
                .reader
                .fill_buf()
                .await
                .map_err(|e| format!("{name} output read failed: {e}"))?;
            if available.is_empty() {
                let frame = std::mem::take(&mut self.frame);
                if frame.is_empty() || self.discarding || self.is_noise(&frame) {
                    return Ok(None);
                }
                return Err(format!("{name} closed with an incomplete output frame"));
            }
            let end = available.iter().position(|b| *b == b'\n');
            let n = end.map_or(available.len(), |end| end + 1);
            if !self.discarding {
                if self.frame.len().saturating_add(n) > MAX_FRAME_BYTES {
                    self.frame.clear();
                    self.discarding = true;
                } else {
                    self.frame.extend_from_slice(&available[..n]);
                }
            }
            self.reader.consume(n);
            if end.is_none() {
                continue;
            }
            if std::mem::take(&mut self.discarding) {
                return Ok(Some(Frame::Malformed));
            }
            let frame = std::mem::take(&mut self.frame);
            if frame.iter().all(u8::is_ascii_whitespace) || self.is_noise(&frame) {
                continue;
            }
            return Ok(Some(
                serde_json::from_slice(&frame).map_or(Frame::Malformed, Frame::Json),
            ));
        }
    }

    fn is_noise(&self, frame: &[u8]) -> bool {
        self.skip_noise && frame.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{')
    }
}

pub struct FrameWriter<W> {
    name: String,
    /// `None` once closed, or after a failed write left a partial frame.
    writer: Option<W>,
    /// How long the peer may take to read a frame.
    timeout: Option<Duration>,
}

impl<W: AsyncWrite + Unpin> FrameWriter<W> {
    /// Writes to a peer that reads at its own pace, such as a client or an
    /// MCP server.
    pub fn new(name: &str, writer: W) -> Self {
        Self {
            name: name.into(),
            writer: Some(writer),
            timeout: None,
        }
    }

    /// Writes to an agent, which must keep reading its control channel.
    pub fn agent(name: &str, writer: W) -> Self {
        Self {
            timeout: Some(Duration::from_secs(30)),
            ..Self::new(name, writer)
        }
    }

    pub async fn write(&mut self, message: &Value) -> Result<(), String> {
        let bytes = serde_json::to_vec(message).map_err(|e| e.to_string())?;
        self.write_frame(bytes).await
    }

    /// Use the protocol's error response if the encoded line would exceed
    /// the reader's limit. Check the complete envelope, including the newline.
    pub async fn write_or_else(
        &mut self,
        message: &Value,
        oversized: impl FnOnce() -> Value,
    ) -> Result<(), String> {
        let mut bytes = serde_json::to_vec(message).map_err(|e| e.to_string())?;
        if bytes.len() >= MAX_FRAME_BYTES {
            bytes = serde_json::to_vec(&oversized()).map_err(|e| e.to_string())?;
            if bytes.len() >= MAX_FRAME_BYTES {
                return Err(format!(
                    "{} error response exceeds the frame limit",
                    self.name
                ));
            }
        }
        self.write_frame(bytes).await
    }

    async fn write_frame(&mut self, mut bytes: Vec<u8>) -> Result<(), String> {
        bytes.push(b'\n');
        let name = &self.name;
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| format!("{name} control channel is closed"))?;
        let write = async {
            writer.write_all(&bytes).await?;
            writer.flush().await
        };
        let written = match self.timeout {
            Some(timeout) => tokio::time::timeout(timeout, write)
                .await
                .map_err(|_| format!("{name} stopped reading its control channel"))
                .and_then(|written| {
                    written.map_err(|e| format!("{name} control write failed: {e}"))
                }),
            None => write
                .await
                .map_err(|e| format!("{name} control write failed: {e}")),
        };
        if written.is_err() {
            // A frame may be half written: nothing after it would parse.
            self.writer = None;
        }
        written
    }

    /// Ends the output, so the peer reads end of input.
    pub async fn close(&mut self) {
        if let Some(mut writer) = self.writer.take() {
            let _ = writer.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn frames(reader: &mut FrameReader<&[u8]>) -> Vec<Frame> {
        let mut frames = Vec::new();
        while let Some(frame) = reader.read().await.unwrap() {
            frames.push(frame);
        }
        frames
    }

    #[tokio::test]
    async fn agent_reader_skips_diagnostics_and_trailing_noise() {
        let input: &[u8] = b"starting up\n{\"a\":1}\n  \n{\"b\":2}\nbye";
        let mut reader = FrameReader::agent("peer", input);
        assert_eq!(
            frames(&mut reader).await,
            [Frame::Json(json!({"a": 1})), Frame::Json(json!({"b": 2}))]
        );
    }

    #[tokio::test]
    async fn client_reader_reports_bad_lines_and_keeps_reading() {
        let input: &[u8] = b"not json\n[1]\n{\"a\":1}\n";
        let mut reader = FrameReader::new("peer", input);
        assert_eq!(
            frames(&mut reader).await,
            [
                Frame::Malformed,
                Frame::Json(json!([1])),
                Frame::Json(json!({"a": 1}))
            ]
        );
    }

    #[tokio::test]
    async fn writer_refuses_writes_once_closed() {
        let mut writer = FrameWriter::new("peer", Vec::new());
        writer.write(&json!({"c": 3})).await.unwrap();
        assert_eq!(writer.writer.as_deref(), Some(&b"{\"c\":3}\n"[..]));
        writer.close().await;
        assert!(writer.write(&json!({})).await.is_err());
    }
}
