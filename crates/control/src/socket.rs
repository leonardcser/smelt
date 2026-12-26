use crate::transport::{self, Stream};
use crate::wire::Reply;
use crate::SessionError;
use protocol::session::ControlError;
use serde_json::Value;
use smelt_jsonrpc::ndjson::{Frame, FrameReader, FrameWriter};
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;
use tokio::io::{BufReader, ReadHalf, WriteHalf};
use tokio::sync::mpsc;
use tokio::time::timeout;

/// An answered request whose session may keep sending. Dropping it hangs up.
pub(super) struct Connection {
    reader: FrameReader<BufReader<ReadHalf<Stream>>>,
    outgoing: Outgoing,
}

/// Writing never waits, so a caller can stop waiting for what it reads.
enum Outgoing {
    Idle(FrameWriter<WriteHalf<Stream>>),
    Writing(mpsc::UnboundedSender<Value>),
}

impl Connection {
    /// Cancel safe.
    pub(super) async fn read(&mut self) -> Result<Option<Frame>, String> {
        self.reader.read().await
    }

    pub(super) fn say(&mut self, message: Value) {
        if let Outgoing::Idle(_) = &self.outgoing {
            let (messages, mut written) = mpsc::unbounded_channel();
            let idle = std::mem::replace(&mut self.outgoing, Outgoing::Writing(messages));
            if let Outgoing::Idle(mut writer) = idle {
                tokio::spawn(async move {
                    while let Some(message) = written.recv().await {
                        if writer.write(&message).await.is_err() {
                            break;
                        }
                    }
                });
            }
        }
        if let Outgoing::Writing(messages) = &self.outgoing {
            let _ = messages.send(message);
        }
    }
}

/// Sends `request` to whoever listens at `address` and reads the answer. With
/// `waiting`, that may take as long as it needs.
pub(super) async fn exchange(
    address: &Path,
    request: &Value,
    waiting: bool,
) -> Result<(Value, Connection), SessionError> {
    let connect = async {
        let stream = transport::connect(address)
            .await
            .map_err(|error| match error.kind() {
                // The owner ended after its status was read.
                ErrorKind::NotFound | ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset => {
                    ControlError::UnknownSession.into()
                }
                _ => SessionError::Message(error.to_string()),
            })?;
        let (input, output) = tokio::io::split(stream);
        let mut writer = FrameWriter::new("session", output);
        writer
            .write(request)
            .await
            .map_err(|_| ControlError::Disconnected)?;
        Ok::<_, SessionError>(Connection {
            reader: FrameReader::new("session", BufReader::new(input)),
            outgoing: Outgoing::Idle(writer),
        })
    };
    let mut connection = timeout(Duration::from_secs(5), connect)
        .await
        .map_err(|_| "connection timed out; outcome unknown")??;
    let exchange = async {
        match connection.read().await {
            Ok(Some(Frame::Json(value))) => {
                serde_json::from_value::<Reply>(value).map_err(|e| e.to_string())?
            }
            Ok(Some(Frame::Malformed)) => Err("invalid session response".into()),
            Ok(None) | Err(_) => Err(ControlError::Disconnected.into()),
        }
    };
    let value = if waiting {
        exchange.await
    } else {
        timeout(Duration::from_secs(6), exchange)
            .await
            .map_err(|_| "session timed out; outcome unknown")?
    }?;
    Ok((value, connection))
}
