use crate::public_status::control_path;
use crate::wire::{Envelope, Reply};
use smelt_jsonrpc::ndjson::{Frame, FrameReader, FrameWriter};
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
        let mut stream = UnixStream::connect(path).await.map_err(|e| e.to_string())?;
        FrameWriter::new("session", &mut stream)
            .write(&serde_json::json!(envelope))
            .await?;
        Ok::<_, String>(stream)
    };
    let stream = timeout(Duration::from_secs(5), connect)
        .await
        .map_err(|_| "connection timed out; outcome unknown")??;
    let mut reader = FrameReader::new("session", BufReader::new(stream));
    let exchange = async {
        match reader.read().await? {
            Some(Frame::Json(value)) => {
                serde_json::from_value::<Reply>(value).map_err(|e| e.to_string())?
            }
            _ => Err("session disconnected; outcome unknown".into()),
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
