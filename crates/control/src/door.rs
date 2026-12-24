//! The one socket of a session that its own commands can reach, also from the
//! sandbox. Any of them may mark the work as completed. A command that got a
//! key may start sessions too, and use those like any client.
use crate::socket;
use crate::wire::{Envelope, Reply, Started};
use crate::{ControlError, SessionError, Start};
use protocol::event::{CONTROL_SESSION_ENV, CONTROL_SOCKET_ENV, CONTROL_TURN_ENV, DOOR_KEY_ENV};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Only add to it: the command may run another version of smelt.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum Request {
    Complete {
        session: String,
        /// Absent for a shell of an agent process that spans turns.
        #[serde(default)]
        turn: Option<u64>,
    },
    Start {
        key: String,
        start: Start,
    },
    Call {
        key: String,
        call: Envelope,
    },
}

/// What a command that got a key goes through instead of reaching sessions
/// itself.
#[derive(Clone, Debug)]
pub(crate) struct Door {
    socket: PathBuf,
    key: String,
    /// What the smelt behind the door calls the machine that is meant, if it
    /// is another one.
    beyond: Option<String>,
}

impl Door {
    /// The door of the smelt that runs this process, if it gave a key.
    pub(crate) fn from_env() -> Option<Self> {
        Some(Self {
            socket: std::env::var_os(CONTROL_SOCKET_ENV)?.into(),
            key: std::env::var(DOOR_KEY_ENV).ok()?,
            beyond: None,
        })
    }

    pub(crate) fn beyond(&self) -> Option<&str> {
        self.beyond.as_deref()
    }

    /// The machine that this one calls `name`.
    pub(crate) fn host(&self, name: &str) -> Self {
        let beyond = match &self.beyond {
            Some(beyond) => format!("{beyond}/{name}"),
            None => name.to_owned(),
        };
        Self {
            beyond: Some(beyond),
            ..self.clone()
        }
    }

    /// The machine of the smelt behind the door, whose names every answer uses.
    pub(crate) fn end(&self) -> Self {
        Self {
            beyond: None,
            ..self.clone()
        }
    }

    pub(crate) async fn start(&self, mut start: Start) -> Result<Started, SessionError> {
        start.host = self.beyond.clone();
        let key = self.key.clone();
        let started = ask(&self.socket, Request::Start { key, start }, true).await?;
        serde_json::from_value(started).map_err(|error| error.to_string().into())
    }

    pub(crate) async fn call(&self, mut call: Envelope) -> Reply {
        if let Some(beyond) = &self.beyond {
            call.session = format!("{beyond}/{}", call.session);
        }
        // A command that gives work waits until a session may take it.
        let waits = call.operation.waits_for_completion() || call.operation.gives_work();
        let key = self.key.clone();
        ask(&self.socket, Request::Call { key, call }, waits).await
    }
}

/// Marks the work of `session` as completed, or its turn `turn` alone.
pub async fn complete(
    socket: &Path,
    session: String,
    turn: Option<u64>,
) -> Result<(), SessionError> {
    ask(socket, Request::Complete { session, turn }, false).await?;
    Ok(())
}

/// Marks the work that this command belongs to as completed.
pub async fn complete_from_env() -> Result<(), SessionError> {
    let required = |key| {
        std::env::var(key).map_err(|_| {
            "no current smelt session; run this command from a shell that smelt or its agent started"
        })
    };
    let turn = std::env::var(CONTROL_TURN_ENV)
        .ok()
        .map(|turn| turn.parse().map_err(|_| "invalid smelt turn identity"))
        .transpose()?;
    let socket = required(CONTROL_SOCKET_ENV)?;
    complete(socket.as_ref(), required(CONTROL_SESSION_ENV)?, turn).await
}

async fn ask(socket: &Path, request: Request, waits: bool) -> Reply {
    match socket::exchange(socket, &serde_json::json!(request), waits).await {
        Ok((answer, _)) => Ok(answer),
        Err(SessionError::Control(ControlError::UnknownSession)) => {
            Err("cannot reach the smelt that runs this command".into())
        }
        Err(error) => Err(error),
    }
}

/// Reads the request on `stream` and answers it with `answer`, which is
/// dropped once the command leaves.
#[cfg(unix)]
pub async fn serve<F: std::future::Future<Output = Reply>>(
    mut stream: tokio::net::UnixStream,
    answer: impl FnOnce(Request) -> F,
) -> Result<(), String> {
    use smelt_jsonrpc::ndjson::{Frame, FrameReader, FrameWriter};
    use tokio::io::{AsyncReadExt, BufReader};
    let (input, output) = stream.split();
    let mut reader = FrameReader::new("command", BufReader::new(input.take(512 * 1024)));
    let mut writer = FrameWriter::new("command", output);
    let frame = tokio::time::timeout(std::time::Duration::from_secs(5), reader.read())
        .await
        .map_err(|_| "command timeout")??;
    let Some(Frame::Json(frame)) = frame else {
        return Ok(());
    };
    let reply = match serde_json::from_value(frame) {
        Ok(request) => tokio::select! {
            reply = answer(request) => reply,
            _ = reader.read() => return Ok(()),
        },
        Err(_) => Err(ControlError::Unsupported.into()),
    };
    writer
        .write_or_else(&serde_json::json!(reply), || {
            let error: Reply = Err(ControlError::ResponseTooLarge.into());
            serde_json::json!(error)
        })
        .await
}
