//! What a bridge still has to write. Each request has at most one message here,
//! and they take turns: a long one goes out in pieces, so an answer never waits
//! until a larger one is through.

use rpc::ndjson::{encode_or_else, FrameWriter, Piece};
use serde_json::Value;
use smelt_jsonrpc as rpc;
use std::collections::VecDeque;
use std::ops::Range;
use tokio::io::AsyncWrite;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// The most bytes a message holds up the others for.
const PIECE_BYTES: usize = 32 * 1024;

/// Bytes of pieces on their way that the controller did not confirm yet. More
/// would fill the buffers of the connection, where nothing can overtake them.
/// Less would have common large answers, such as a list of 1,000 sessions or
/// the first part of a large diff, wait for a round trip halfway. `ssh`
/// compresses them to about an eighth.
const UNCONFIRMED_BYTES: usize = 512 * 1024;

/// A message of a request.
pub(crate) struct Message {
    value: Value,
    cancel: CancellationToken,
    written: oneshot::Sender<()>,
}

/// Where a request leaves its messages.
pub(crate) struct Outbox {
    pub(crate) messages: mpsc::Sender<Message>,
    pub(crate) cancel: CancellationToken,
}

impl Outbox {
    /// Returns once it is written, or false if it is not going to be.
    pub(crate) async fn send(&self, value: Value) -> bool {
        let (written, done) = oneshot::channel();
        let message = Message {
            value,
            cancel: self.cancel.clone(),
            written,
        };
        self.messages.send(message).await.is_ok() && done.await.is_ok()
    }
}

struct Outgoing {
    number: u64,
    bytes: Vec<u8>,
    /// How many of them are written.
    at: usize,
    cancel: CancellationToken,
    written: oneshot::Sender<()>,
}

/// The messages to write, the one whose turn is next first.
#[derive(Default)]
pub(crate) struct Queue {
    messages: VecDeque<Outgoing>,
    sequence: u64,
    /// The controller joins pieces.
    joins: bool,
    unconfirmed: usize,
}

/// What to write next.
enum Next {
    /// The message at this place, and these bytes of it.
    Write(usize, Range<usize>),
    /// The one there was cancelled.
    Drop(usize),
}

impl Queue {
    /// From now on the controller joins pieces.
    pub(crate) fn join(&mut self) {
        self.joins = true;
    }

    /// The controller got `bytes` of pieces.
    pub(crate) fn confirm(&mut self, bytes: u64) {
        let bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
        self.unconfirmed = self.unconfirmed.saturating_sub(bytes);
    }

    /// No confirmation comes any more, so nothing waits for one.
    pub(crate) fn stop_confirming(&mut self) {
        self.joins = false;
    }

    pub(crate) fn push(
        &mut self,
        message: Message,
        oversized: impl FnOnce(&Value) -> Value,
    ) -> Result<(), String> {
        let Message {
            value,
            cancel,
            written,
        } = message;
        self.sequence += 1;
        self.messages.push_back(Outgoing {
            number: self.sequence,
            bytes: encode_or_else(&value, || oversized(&value))?,
            at: 0,
            cancel,
            written,
        });
        Ok(())
    }

    fn next(&self) -> Option<Next> {
        let mut messages = self.messages.iter().enumerate();
        messages.find_map(|(place, message)| {
            if message.cancel.is_cancelled() {
                return Some(Next::Drop(place));
            }
            let left = message.at..message.bytes.len();
            // One that started in pieces also ends in them.
            if message.at == 0 && (!self.joins || left.len() <= PIECE_BYTES) {
                return Some(Next::Write(place, left));
            }
            let open = !self.joins || self.unconfirmed < UNCONFIRMED_BYTES;
            let end = left.end.min(left.start + PIECE_BYTES);
            open.then_some(Next::Write(place, left.start..end))
        })
    }

    /// Whether [`write`](Self::write) has something to do now.
    pub(crate) fn ready(&self) -> bool {
        self.next().is_some()
    }

    /// Write the next message, or the next piece of one.
    pub(crate) async fn write(
        &mut self,
        writer: &mut FrameWriter<impl AsyncWrite + Unpin>,
    ) -> Result<(), String> {
        let (place, bytes) = match self.next() {
            None => return Ok(()),
            Some(Next::Write(place, bytes)) => (place, Some(bytes)),
            Some(Next::Drop(place)) => (place, None),
        };
        let Some(mut message) = self.messages.remove(place) else {
            return Ok(());
        };
        let Some(bytes) = bytes else {
            if message.at > 0 {
                let dropped = writer.write_piece(message.number, Piece::Dropped, b"");
                dropped.await?;
            }
            return Ok(());
        };
        let last = bytes.end == message.bytes.len();
        if bytes.len() == message.bytes.len() {
            writer
                .write_frame(std::mem::take(&mut message.bytes))
                .await?;
        } else {
            let piece = if last { Piece::Last } else { Piece::Part };
            self.unconfirmed += bytes.len();
            message.at = bytes.end;
            let written = writer.write_piece(message.number, piece, &message.bytes[bytes]);
            written.await?;
        }
        if last {
            let _ = message.written.send(());
        } else {
            self.messages.push_back(message);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpc::ndjson::{Frame, FrameReader};
    use serde_json::json;

    fn push(queue: &mut Queue, value: &Value) -> (CancellationToken, oneshot::Receiver<()>) {
        let (written, done) = oneshot::channel();
        let cancel = CancellationToken::new();
        let message = Message {
            value: value.clone(),
            cancel: cancel.clone(),
            written,
        };
        queue.push(message, Value::clone).unwrap();
        (cancel, done)
    }

    /// Writes what may be written now. Returns the frames that a controller
    /// reads from `written`, which has everything so far, and the bytes of
    /// pieces among it.
    async fn write_ready(queue: &mut Queue, written: &mut Vec<u8>) -> (Vec<Value>, usize) {
        let mut writer = FrameWriter::new("test", &mut *written);
        while queue.ready() {
            queue.write(&mut writer).await.unwrap();
        }
        let (sizes, received) = std::sync::mpsc::channel();
        let mut reader = FrameReader::new("test", written.as_slice())
            .joining(move |bytes| sizes.send(bytes).unwrap());
        let mut frames = Vec::new();
        while let Some(Frame::Json(frame)) = reader.read().await.unwrap() {
            frames.push(frame);
        }
        (frames, received.try_iter().sum())
    }

    #[tokio::test]
    async fn a_short_message_overtakes_a_long_one_that_waits_for_confirmation() {
        let (mut queue, mut written) = (Queue::default(), Vec::new());
        queue.join();
        let long = json!("x".repeat(2 * UNCONFIRMED_BYTES));
        let (_, mut done) = push(&mut queue, &long);
        let sent = write_ready(&mut queue, &mut written).await;
        assert_eq!(sent, (vec![], UNCONFIRMED_BYTES));

        let short = json!("short");
        let (_, short_done) = push(&mut queue, &short);
        let sent = write_ready(&mut queue, &mut written).await;
        assert_eq!(sent, (vec![short.clone()], UNCONFIRMED_BYTES));
        short_done.await.unwrap();
        assert!(done.try_recv().is_err());

        while done.try_recv().is_err() {
            queue.confirm(PIECE_BYTES as u64);
            write_ready(&mut queue, &mut written).await;
        }
        let (frames, _) = write_ready(&mut queue, &mut written).await;
        assert_eq!(frames, [short, long]);
    }

    #[tokio::test]
    async fn a_cancelled_message_sends_nothing_more() {
        let (mut queue, mut written) = (Queue::default(), Vec::new());
        queue.join();
        let long = json!("x".repeat(2 * UNCONFIRMED_BYTES));
        let (cancel, done) = push(&mut queue, &long);
        write_ready(&mut queue, &mut written).await;
        cancel.cancel();
        queue.confirm(u64::MAX);
        let sent = write_ready(&mut queue, &mut written).await;
        assert_eq!(sent, (vec![], UNCONFIRMED_BYTES));
        assert!(done.await.is_err());
        assert!(!queue.ready());
    }

    #[tokio::test]
    async fn a_controller_that_does_not_join_pieces_gets_whole_frames() {
        let (mut queue, mut written) = (Queue::default(), Vec::new());
        let long = json!("x".repeat(2 * UNCONFIRMED_BYTES));
        push(&mut queue, &long);
        let sent = write_ready(&mut queue, &mut written).await;
        assert_eq!(sent, (vec![long], 0));
    }
}
