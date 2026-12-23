//! The JSON-RPC peer an ACP agent process is.

use crate::external::stdio::{AgentLauncher, Stdio};
use serde_json::Value;
use smelt_jsonrpc::{self as jsonrpc, Incoming, RpcError};
use std::time::Duration;
use tokio::process::Command;

pub(super) struct Rpc {
    io: Stdio,
    next_id: u64,
}

impl Rpc {
    pub(super) fn spawn(
        name: &str,
        command: Command,
        launcher: Option<&dyn AgentLauncher>,
    ) -> Result<Self, std::io::Error> {
        Ok(Self {
            io: Stdio::launch(name, command, launcher)?,
            next_id: 0,
        })
    }

    /// Sends request `method` and returns its ID; its response arrives as an
    /// [`Incoming::Response`].
    pub(super) async fn request(&mut self, method: &str, params: Value) -> Result<u64, String> {
        self.next_id += 1;
        self.io
            .write(&jsonrpc::request(self.next_id, method, params))
            .await?;
        Ok(self.next_id)
    }

    pub(super) async fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.io.write(&jsonrpc::notification(method, params)).await
    }

    pub(super) async fn respond(&mut self, id: &Value, result: Value) -> Result<(), String> {
        self.io.write(&jsonrpc::response(id, Ok(result))).await
    }

    pub(super) async fn reject(&mut self, id: &Value, error: RpcError) -> Result<(), String> {
        self.io.write(&jsonrpc::response(id, Err(error))).await
    }

    /// The next message, or `None` once the agent closed its output. Cancel safe.
    pub(super) async fn read(&mut self) -> Result<Option<Incoming>, String> {
        loop {
            let Some(frame) = self.io.read().await? else {
                return Ok(None);
            };
            match jsonrpc::parse(frame) {
                Some(Incoming::Invalid) | None => {}
                Some(incoming) => return Ok(Some(incoming)),
            }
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
                    Some(Incoming::Notification { method, params }) => notified(&method, params),
                    Some(Incoming::Request { id, .. }) => {
                        self.reject(
                            &id,
                            RpcError::method_not_found("smelt is not running a prompt"),
                        )
                        .await
                        .map_err(Some)?;
                    }
                    Some(Incoming::Response { .. } | Incoming::Invalid) => {}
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
