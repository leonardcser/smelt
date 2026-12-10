//! JSON-RPC 2.0 over an ACP agent's stdio.

use crate::native::stdio::Stdio;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::process::Command;

/// A JSON-RPC error an agent answered with.
#[derive(Debug, Clone)]
pub(super) struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    /// ACP's "authentication required".
    pub(super) const AUTH_REQUIRED: i64 = -32000;

    fn parse(error: &Value) -> Self {
        Self {
            code: error["code"].as_i64().unwrap_or(-32603),
            message: error["message"]
                .as_str()
                .unwrap_or("unknown error")
                .to_owned(),
            data: error.get("data").filter(|data| !data.is_null()).cloned(),
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)?;
        if let Some(details) = self.data.as_ref().and_then(|data| {
            data.as_str()
                .map(str::to_owned)
                .or_else(|| data["details"].as_str().map(str::to_owned))
        }) {
            write!(f, ": {details}")?;
        }
        Ok(())
    }
}

/// A message from the agent.
pub(super) enum Incoming {
    Response {
        id: u64,
        result: Result<Value, RpcError>,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
}

pub(super) struct Rpc {
    io: Stdio,
    next_id: u64,
}

impl Rpc {
    pub(super) fn spawn(name: &str, command: Command) -> Result<Self, std::io::Error> {
        Ok(Self {
            io: Stdio::spawn(name, command)?,
            next_id: 0,
        })
    }

    /// Sends request `method` and returns its ID; its response arrives as an
    /// [`Incoming::Response`].
    pub(super) async fn request(&mut self, method: &str, params: Value) -> Result<u64, String> {
        self.next_id += 1;
        let id = self.next_id;
        self.io
            .write(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
            .await?;
        Ok(id)
    }

    pub(super) async fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.io
            .write(&json!({"jsonrpc":"2.0", "method":method, "params":params}))
            .await
    }

    pub(super) async fn respond(&mut self, id: &Value, result: Value) -> Result<(), String> {
        self.io
            .write(&json!({"jsonrpc":"2.0", "id":id, "result":result}))
            .await
    }

    pub(super) async fn reject(
        &mut self,
        id: &Value,
        code: i64,
        message: &str,
    ) -> Result<(), String> {
        self.io
            .write(&json!({"jsonrpc":"2.0", "id":id, "error":{"code":code, "message":message}}))
            .await
    }

    /// The next message, or `None` once the agent closed its output. Cancel safe.
    pub(super) async fn read(&mut self) -> Result<Option<Incoming>, String> {
        loop {
            let Some(mut frame) = self.io.read().await? else {
                return Ok(None);
            };
            let method = frame["method"].as_str().map(str::to_owned);
            let id = frame
                .get_mut("id")
                .map(Value::take)
                .filter(|id| !id.is_null());
            let params = frame
                .get_mut("params")
                .map(Value::take)
                .unwrap_or(Value::Null);
            return Ok(Some(match (method, id) {
                (Some(method), Some(id)) => Incoming::Request { id, method, params },
                (Some(method), None) => Incoming::Notification { method, params },
                (None, Some(id)) => {
                    // smelt only sends numeric IDs, so others answer nothing it asked.
                    let Some(id) = id.as_u64() else {
                        continue;
                    };
                    let result = match frame.get("error").filter(|error| !error.is_null()) {
                        Some(error) => Err(RpcError::parse(error)),
                        None => Ok(frame
                            .get_mut("result")
                            .map(Value::take)
                            .unwrap_or(Value::Null)),
                    };
                    Incoming::Response { id, result }
                }
                (None, None) => continue,
            }));
        }
    }

    /// Sends request `method` and waits up to `timeout` for its response.
    /// The agent's notifications meanwhile go to `notified`; requests it
    /// makes meanwhile are refused, since nothing is underway to ask about.
    pub(super) async fn call(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
        mut notified: impl FnMut(&str, Value),
    ) -> Result<Result<Value, RpcError>, String> {
        let id = self.request(method, params).await?;
        let answer = async {
            loop {
                match self.read().await.map_err(Some)? {
                    None => return Err(None),
                    Some(Incoming::Response {
                        id: answered,
                        result,
                    }) if answered == id => {
                        return Ok(result);
                    }
                    Some(Incoming::Response { .. }) => {}
                    Some(Incoming::Notification { method, params }) => notified(&method, params),
                    Some(Incoming::Request { id, .. }) => {
                        self.reject(&id, -32601, "smelt is not running a prompt")
                            .await
                            .map_err(Some)?;
                    }
                }
            }
        };
        match tokio::time::timeout(timeout, answer).await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(Some(error))) => Err(error),
            Ok(Err(None)) => Err(self
                .exited(&format!("the agent exited before it answered {method}"))
                .await),
            Err(_) => Err(format!(
                "the agent did not answer {method} within {}s",
                timeout.as_secs()
            )),
        }
    }

    /// Describes an exit that closed the agent's output.
    pub(super) async fn exited(&mut self, what: &str) -> String {
        self.io.exited(what, "").await
    }

    pub(super) async fn close(&mut self) {
        self.io.close().await;
    }
}
