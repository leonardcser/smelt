use crate::wire::Reply;
use crate::SessionError;
use protocol::session::ControlError;
use serde_json::Value;
use smelt_jsonrpc::ndjson::{Frame, FrameReader, FrameWriter};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::BufReader;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio::time::timeout;

/// An answered request whose session may keep sending. Dropping it hangs up.
pub(super) struct Connection {
    reader: FrameReader<BufReader<OwnedReadHalf>>,
    outgoing: Outgoing,
}

/// Writing never waits, so a caller can stop waiting for what it reads.
enum Outgoing {
    Idle(FrameWriter<OwnedWriteHalf>),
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

/// Where the process `pid` answers.
pub(super) fn path(pid: u32) -> Result<PathBuf, SessionError> {
    Ok(crate::public_status::control_path(pid).map_err(|e| e.to_string())?)
}

/// Sends `request` to the socket at `path` and reads the answer. With
/// `waiting`, that may take as long as it needs.
pub(super) async fn exchange(
    path: &Path,
    request: &Value,
    waiting: bool,
) -> Result<(Value, Connection), SessionError> {
    let connect = async {
        let stream = UnixStream::connect(path)
            .await
            .map_err(|error| match error.kind() {
                // The owner ended after its status was read.
                ErrorKind::NotFound | ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset => {
                    ControlError::UnknownSession.into()
                }
                _ => SessionError::Message(error.to_string()),
            })?;
        let (input, output) = stream.into_split();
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
