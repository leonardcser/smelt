//! What smelt writes to the editor, and what the editor answers.

use engine::acp::schema;
use serde_json::{json, Value};
use smelt_jsonrpc::{self as jsonrpc, RpcError};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::{mpsc, oneshot};

#[derive(Clone)]
pub struct Editor {
    /// To the task that writes. It is closed once the editor stopped reading.
    out: mpsc::UnboundedSender<Value>,
    asked: Arc<Mutex<Asked>>,
}

/// Permission requests that the editor has not answered.
#[derive(Default)]
struct Asked {
    last: u64,
    waiting: HashMap<u64, oneshot::Sender<Option<String>>>,
}

impl Editor {
    pub fn new(out: mpsc::UnboundedSender<Value>) -> Self {
        Self {
            out,
            asked: Arc::default(),
        }
    }

    fn asked(&self) -> MutexGuard<'_, Asked> {
        self.asked.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn send(&self, message: Value) {
        let _ = self.out.send(message);
    }

    pub async fn closed(&self) {
        self.out.closed().await;
    }

    pub fn respond(&self, id: &Value, result: Result<Value, RpcError>) {
        self.send(jsonrpc::response(id, result));
    }

    pub fn update(&self, session: &str, update: Value) {
        let params = json!({"sessionId": session, "update": update});
        self.send(jsonrpc::notification("session/update", params));
    }

    pub fn chunk(&self, session: &str, kind: &str, text: &str) {
        if !text.is_empty() {
            let content = json!({"type": "text", "text": text});
            self.update(session, json!({"sessionUpdate": kind, "content": content}));
        }
    }

    /// Lets the user pick one of `options` for `call`, by its ID. `None` when
    /// they pick none.
    pub async fn pick(&self, session: &str, call: Value, options: Value) -> Option<String> {
        let (answer, picked) = oneshot::channel();
        let id = {
            let mut asked = self.asked();
            asked.waiting.retain(|_, answer| !answer.is_closed());
            asked.last += 1;
            let id = asked.last;
            asked.waiting.insert(id, answer);
            id
        };
        let params = json!({"sessionId": session, "toolCall": call, "options": options});
        self.send(jsonrpc::request(id, "session/request_permission", params));
        picked.await.ok().flatten()
    }

    /// The editor answered request `id`.
    pub fn answered(&self, id: u64, result: Result<Value, RpcError>) {
        let Some(answer) = self.asked().waiting.remove(&id) else {
            return;
        };
        let response = result.ok().and_then(|result| {
            serde_json::from_value::<schema::RequestPermissionResponse>(result).ok()
        });
        let picked = response.and_then(|response| match response.outcome {
            schema::RequestPermissionOutcome::Selected { option_id } => Some(option_id),
            schema::RequestPermissionOutcome::Cancelled => None,
        });
        let _ = answer.send(picked);
    }
}
