use crate::public_status::control_path;
use crate::wire::{Envelope, Reply};
use protocol::session::ControlError;
use smelt_jsonrpc::ndjson::{Frame, FrameReader, FrameWriter};
use std::io::ErrorKind;
use std::time::Duration;
use tokio::io::BufReader;
use tokio::net::UnixStream;
use tokio::time::timeout;

pub(super) type Reader = FrameReader<BufReader<UnixStream>>;

pub(super) async fn exchange(
    pid: u32,
    envelope: Envelope,
) -> Result<(serde_json::Value, Reader), crate::SessionError> {
    let waiting = envelope.operation.waits_for_completion();
    let connect = async {
        let path = control_path(pid).map_err(|e| e.to_string())?;
        let mut stream = UnixStream::connect(path)
            .await
            .map_err(|error| match error.kind() {
                // The owner ended after its status was read.
                ErrorKind::NotFound | ErrorKind::ConnectionRefused => {
                    ControlError::UnknownSession.into()
                }
                _ => crate::SessionError::Message(error.to_string()),
            })?;
        FrameWriter::new("session", &mut stream)
            .write(&serde_json::json!(envelope))
            .await
            .map_err(|_| ControlError::Disconnected)?;
        Ok::<_, crate::SessionError>(stream)
    };
    let stream = timeout(Duration::from_secs(5), connect)
        .await
        .map_err(|_| "connection timed out; outcome unknown")??;
    let mut reader = FrameReader::new("session", BufReader::new(stream));
    let exchange = async {
        match reader.read().await {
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
    Ok((value, reader))
}
