//! Newline-delimited JSON frames over any byte stream: an agent's or MCP
//! server's stdio, or smelt's own when a client runs it as an agent. Reading
//! and writing are separate halves, so one task may read while another writes.
//!
//! A peer that can join them may get a long frame in pieces, with other frames
//! in between. A piece is a line `~<number><mark><bytes>`: the number tells
//! frames apart, and the mark says whether more follow (see [`Piece`]).

use serde_json::Value;
use std::collections::HashMap;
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

/// What a piece of a frame is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Piece {
    /// More follow.
    Part,
    Last,
    /// The rest never comes, so the peer forgets the frame.
    Dropped,
}

impl Piece {
    const ALL: [Self; 3] = [Self::Part, Self::Last, Self::Dropped];

    fn mark(self) -> u8 {
        match self {
            Self::Part => b'+',
            Self::Last => b'.',
            Self::Dropped => b'-',
        }
    }

    /// The number, kind and bytes of the piece in `line`.
    fn parse(line: &[u8]) -> Option<(u64, Self, &[u8])> {
        let line = line.strip_prefix(b"~")?;
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let digits = line.iter().position(|b| !b.is_ascii_digit())?;
        let number = std::str::from_utf8(&line[..digits]).ok()?.parse().ok()?;
        let piece = Self::ALL.into_iter().find(|p| p.mark() == line[digits])?;
        Some((number, piece, &line[digits + 1..]))
    }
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
    /// The peer may send frames in pieces.
    joining: Option<Box<Joining>>,
}

struct Joining {
    /// The frames that are not complete yet.
    frames: HashMap<u64, Vec<u8>>,
    /// Told the size of each piece that arrives.
    received: Box<dyn FnMut(usize) + Send>,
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
            joining: None,
        }
    }

    /// Joins frames that come in pieces. `received` gets the size of each piece
    /// that arrives.
    pub fn joining(self, received: impl FnMut(usize) + Send + 'static) -> Self {
        Self {
            joining: Some(Box::new(Joining {
                frames: HashMap::new(),
                received: Box::new(received),
            })),
            ..self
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
            if let Some((joining, piece)) = self.joining.as_mut().zip(Piece::parse(&frame)) {
                match joining.join(piece) {
                    Some(frame) => return Ok(Some(frame)),
                    None => continue,
                }
            }
            if frame.iter().all(u8::is_ascii_whitespace) || self.is_noise(&frame) {
                continue;
            }
            return Ok(Some(parse(&frame)));
        }
    }

    fn is_noise(&self, frame: &[u8]) -> bool {
        self.skip_noise && frame.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{')
    }
}

impl Joining {
    /// Takes a piece, and returns the frame that it completes.
    fn join(&mut self, (number, piece, bytes): (u64, Piece, &[u8])) -> Option<Frame> {
        (self.received)(bytes.len());
        let frame = self.frames.entry(number).or_default();
        // One byte too many marks a frame that is too long.
        let room = (MAX_FRAME_BYTES + 1).saturating_sub(frame.len());
        frame.extend_from_slice(&bytes[..bytes.len().min(room)]);
        if piece == Piece::Part {
            return None;
        }
        let frame = self.frames.remove(&number)?;
        (piece == Piece::Last).then(|| match frame.len() {
            0..=MAX_FRAME_BYTES => parse(&frame),
            _ => Frame::Malformed,
        })
    }
}

fn parse(frame: &[u8]) -> Frame {
    serde_json::from_slice(frame).map_or(Frame::Malformed, Frame::Json)
}

/// The line of `message` without its end, or that of `oversized` if it exceeds
/// the reader's limit. Checks the complete envelope, including the newline.
pub fn encode_or_else(
    message: &Value,
    oversized: impl FnOnce() -> Value,
) -> Result<Vec<u8>, String> {
    let bytes = serde_json::to_vec(message).map_err(|e| e.to_string())?;
    if bytes.len() < MAX_FRAME_BYTES {
        return Ok(bytes);
    }
    let bytes = serde_json::to_vec(&oversized()).map_err(|e| e.to_string())?;
    if bytes.len() < MAX_FRAME_BYTES {
        return Ok(bytes);
    }
    Err("the error response exceeds the frame limit".into())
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

    /// Writes `message`, or `oversized` if it exceeds the reader's limit.
    pub async fn write_or_else(
        &mut self,
        message: &Value,
        oversized: impl FnOnce() -> Value,
    ) -> Result<(), String> {
        let bytes = encode_or_else(message, oversized);
        let bytes = bytes.map_err(|error| format!("{}: {error}", self.name))?;
        self.write_frame(bytes).await
    }

    /// Writes some bytes of the encoded frame `number` to a peer that joins
    /// them.
    pub async fn write_piece(
        &mut self,
        number: u64,
        piece: Piece,
        bytes: &[u8],
    ) -> Result<(), String> {
        let mut line = format!("~{number}").into_bytes();
        line.push(piece.mark());
        line.extend_from_slice(bytes);
        self.write_frame(line).await
    }

    /// Writes an encoded frame.
    pub async fn write_frame(&mut self, mut bytes: Vec<u8>) -> Result<(), String> {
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
    async fn pieces_of_several_frames_join_with_others_in_between() {
        let (first, second) = (json!({"text": "é\n"}), json!({"b": 2}));
        let bytes = serde_json::to_vec(&first).unwrap();
        // Splits a character.
        let (start, end) = bytes.split_at(10);
        let mut writer = FrameWriter::new("peer", Vec::new());
        writer.write_piece(1, Piece::Part, start).await.unwrap();
        writer.write_piece(2, Piece::Part, b"{").await.unwrap();
        writer.write(&second).await.unwrap();
        writer.write_piece(2, Piece::Dropped, b"").await.unwrap();
        writer.write_piece(1, Piece::Last, end).await.unwrap();
        let written = writer.writer.unwrap();
        let (sizes, received) = std::sync::mpsc::channel();
        let mut reader = FrameReader::agent("peer", written.as_slice())
            .joining(move |bytes| sizes.send(bytes).unwrap());
        assert_eq!(
            frames(&mut reader).await,
            [Frame::Json(second.clone()), Frame::Json(first)]
        );
        assert_eq!(received.try_iter().sum::<usize>(), bytes.len() + 1);
        let mut reader = FrameReader::agent("peer", written.as_slice());
        assert_eq!(
            frames(&mut reader).await,
            [Frame::Json(second)],
            "agents print noise"
        );
    }

    #[tokio::test]
    async fn cancelled_reads_keep_the_partial_frame() {
        let (mut peer, output) = tokio::io::duplex(64);
        let mut reader = FrameReader::new("peer", tokio::io::BufReader::new(output));
        let message = json!({"text": "café 🌱"});
        for byte in message.to_string().bytes() {
            peer.write_all(&[byte]).await.unwrap();
            // Takes the byte, then waits for more until it is dropped.
            let read = tokio::time::timeout(Duration::ZERO, reader.read()).await;
            assert!(read.is_err(), "{read:?}");
        }
        peer.write_all(b"\n").await.unwrap();
        assert_eq!(reader.read().await, Ok(Some(Frame::Json(message))));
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
