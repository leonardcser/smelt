//! One request per connection. Neither a slow reader nor a stalled owner
//! may accumulate unbounded tasks or hold up the session loop.
use super::{Call, Envelope, Reply, Response};
use smelt_control::public_status::control_path;
use smelt_jsonrpc::ndjson::{Frame, FrameReader, FrameWriter};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::task::JoinSet;
use tokio::time::timeout;

const MAX_CONNECTIONS: usize = 16;
/// Leaves connections available for cancellation and approval.
const MAX_WAITS: usize = 12;

pub(super) struct Listener {
    path: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl Listener {
    pub fn bind(tx: mpsc::Sender<Call>) -> std::io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let path = control_path(std::process::id())?;
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let task = tokio::spawn(async move {
            let mut jobs = JoinSet::new();
            let waits = Arc::new(Semaphore::new(MAX_WAITS));
            loop {
                tokio::select! {
                    Some(_) = jobs.join_next(), if !jobs.is_empty() => {},
                    accepted = listener.accept(), if jobs.len() < MAX_CONNECTIONS => {
                        let Ok((stream, _)) = accepted else { break };
                        jobs.spawn(serve(stream, tx.clone(), waits.clone()));
                    }
                }
            }
        });
        Ok(Self { path, task })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn serve(
    mut stream: UnixStream,
    tx: mpsc::Sender<Call>,
    waits: Arc<Semaphore>,
) -> Result<(), String> {
    // A 64 KiB text argument can expand sixfold under JSON escaping.
    let (input, output) = stream.split();
    let mut reader = FrameReader::new("controller", BufReader::new(input.take(512 * 1024)));
    let Some(Frame::Json(frame)) = timeout(Duration::from_secs(5), reader.read())
        .await
        .map_err(|_| "controller timeout")??
    else {
        return Ok(());
    };
    let mut writer = FrameWriter::agent("controller", output);
    // Another version of smelt may know requests this one does not.
    let Ok(envelope) = serde_json::from_value::<Envelope>(frame) else {
        let error: Reply = Err(smelt_control::ControlError::Unsupported.into());
        return writer.write(&serde_json::json!(error)).await;
    };
    let operation = &envelope.operation;
    let slot = if operation.waits_for_completion() || matches!(operation, super::Operation::Events)
    {
        let Ok(permit) = waits.try_acquire_owned() else {
            let error: Reply = Err("too many waiting requests".into());
            return writer.write(&serde_json::json!(error)).await;
        };
        Some(Arc::new(permit))
    } else {
        None
    };
    let (reply, rx) = oneshot::channel();
    let (ack, flushed) = matches!(
        envelope.operation,
        super::Operation::Stop | super::Operation::Restart
    )
    .then(oneshot::channel)
    .unzip();
    tx.send(Call {
        envelope,
        slot: slot.clone(),
        reply,
        flushed,
    })
    .await
    .map_err(|_| "session closed")?;
    let respond = async {
        let result: Reply = match rx
            .await
            .map_err(|_| "request withdrawn or session closed")?
        {
            Ok(Response::Events(mut events)) => {
                let ack: Reply = Ok(serde_json::Value::Null);
                writer.write(&serde_json::json!(ack)).await?;
                while let Some(event) = events.next().await {
                    writer.write(&serde_json::json!(event)).await?;
                }
                return Ok(());
            }
            Ok(response) => response.resolve().await,
            Err(error) => Err(error),
        };
        writer
            .write_or_else(&serde_json::json!(result), || {
                let error: Reply = Err(smelt_control::ControlError::ResponseTooLarge.into());
                serde_json::json!(error)
            })
            .await?;
        if let Some(ack) = ack {
            let _ = ack.send(());
        }
        Ok(())
    };
    tokio::select! { result = respond => result, _ = reader.read() => Ok(()) }
}

#[tokio::test]
async fn oversized_wait_returns_a_control_error_instead_of_disconnecting() {
    use smelt_control::{ControlError, SessionError, TurnAnswer};
    use smelt_core::host::TurnReply;
    let (mut client, server) = UnixStream::pair().unwrap();
    let (tx, mut calls) = mpsc::channel(1);
    let task = tokio::spawn(serve(server, tx, Arc::new(Semaphore::new(1))));
    FrameWriter::new("test", &mut client)
        .write(&serde_json::json!({
            "session":"owner", "operation":{"method":"wait", "submission":"one"}
        }))
        .await
        .unwrap();
    let call = calls.recv().await.unwrap();
    let (reply, receipt) = TurnReply::channel();
    assert!(call.reply.send(Ok(Response::Turn(receipt))).is_ok());
    reply.finish(Ok(TurnAnswer {
        turn: 1,
        text: Some("\0".repeat(3 * 1024 * 1024)),
        text_omitted: false,
    }));
    let mut reader = FrameReader::new("test", BufReader::new(client));
    let Some(Frame::Json(value)) = reader.read().await.unwrap() else {
        panic!("missing error")
    };
    assert!(matches!(
        serde_json::from_value::<Reply>(value).unwrap(),
        Err(SessionError::Control(ControlError::ResponseTooLarge))
    ));
    task.await.unwrap().unwrap();
}
