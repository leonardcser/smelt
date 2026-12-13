//! JSON-RPC 2.0 messages, for either side of a connection: smelt driving an
//! ACP agent or an MCP server, or a client driving smelt.

pub mod ndjson;

use serde_json::{json, Value};

/// A JSON-RPC error: one the other side answered with, or one to answer with.
#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL: i64 = -32603;

    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(Self::INVALID_PARAMS, message)
    }

    pub fn method_not_found(message: impl Into<String>) -> Self {
        Self::new(Self::METHOD_NOT_FOUND, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(Self::INTERNAL, message)
    }

    fn parse(error: &Value) -> Self {
        Self {
            code: error["code"].as_i64().unwrap_or(Self::INTERNAL),
            message: error["message"]
                .as_str()
                .unwrap_or("unknown error")
                .to_owned(),
            data: error.get("data").filter(|data| !data.is_null()).cloned(),
        }
    }

    fn to_json(&self) -> Value {
        let mut error = json!({"code": self.code, "message": self.message});
        if let Some(data) = &self.data {
            error["data"] = data.clone();
        }
        error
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

/// Request `method`. `Null` params are left out, since JSON-RPC allows only
/// an object or an array there.
pub fn request(id: u64, method: &str, params: Value) -> Value {
    with_params(
        json!({"jsonrpc": "2.0", "id": id, "method": method}),
        params,
    )
}

/// Notification `method`, with `Null` params left out as in [`request`].
pub fn notification(method: &str, params: Value) -> Value {
    with_params(json!({"jsonrpc": "2.0", "method": method}), params)
}

fn with_params(mut message: Value, params: Value) -> Value {
    if !params.is_null() {
        message["params"] = params;
    }
    message
}

/// The answer to request `id`. Answer a message that was not a valid request
/// with a `null` id.
pub fn response(id: &Value, result: Result<Value, RpcError>) -> Value {
    match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error.to_json()}),
    }
}

/// A message from the other side.
pub enum Incoming {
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
    /// Not a request, notification or response, such as a batch.
    Invalid,
}

/// The message `frame` is, or `None` for a response to nothing this side
/// asked: this side only sends numeric ids.
pub fn parse(mut frame: Value) -> Option<Incoming> {
    if !frame.is_object() {
        return Some(Incoming::Invalid);
    }
    let method = frame["method"].as_str().map(str::to_owned);
    let id = frame
        .get_mut("id")
        .map(Value::take)
        .filter(|id| !id.is_null());
    if id
        .as_ref()
        .is_some_and(|id| !id.is_number() && !id.is_string())
    {
        return Some(Incoming::Invalid);
    }
    let params = frame
        .get_mut("params")
        .map(Value::take)
        .unwrap_or(Value::Null);
    Some(match (method, id) {
        (Some(method), Some(id)) => Incoming::Request { id, method, params },
        (Some(method), None) => Incoming::Notification { method, params },
        (None, Some(id)) => {
            let id = id.as_u64()?;
            let result = match frame.get("error").filter(|error| !error.is_null()) {
                Some(error) => Err(RpcError::parse(error)),
                None => Ok(frame
                    .get_mut("result")
                    .map(Value::take)
                    .unwrap_or(Value::Null)),
            };
            Incoming::Response { id, result }
        }
        (None, None) => Incoming::Invalid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_tells_requests_notifications_responses_and_invalid_messages_apart() {
        let kind = |frame: Value| match parse(frame) {
            Some(Incoming::Request { .. }) => "request",
            Some(Incoming::Notification { .. }) => "notification",
            Some(Incoming::Response { result: Ok(_), .. }) => "result",
            Some(Incoming::Response { result: Err(_), .. }) => "error",
            Some(Incoming::Invalid) => "invalid",
            None => "foreign",
        };
        assert_eq!(kind(json!({"id": "a", "method": "m"})), "request");
        assert_eq!(kind(json!({"id": null, "method": "m"})), "notification");
        assert_eq!(kind(json!({"id": 1, "result": 2})), "result");
        assert_eq!(kind(json!({"id": 1, "error": {"code": 1}})), "error");
        assert_eq!(kind(json!({"id": "a", "result": 2})), "foreign");
        assert_eq!(kind(json!([{"id": 1, "method": "m"}])), "invalid");
        assert_eq!(kind(json!({"id": {}, "method": "m"})), "invalid");
        assert_eq!(kind(json!({"jsonrpc": "2.0"})), "invalid");
    }

    #[test]
    fn null_params_are_left_out() {
        assert_eq!(
            notification("ready", Value::Null),
            json!({"jsonrpc": "2.0", "method": "ready"})
        );
        assert_eq!(
            request(1, "go", json!({})),
            json!({"jsonrpc": "2.0", "id": 1, "method": "go", "params": {}})
        );
    }

    #[test]
    fn response_carries_error_data() {
        let mut error = RpcError::internal("failed");
        error.data = Some(json!("why"));
        assert_eq!(
            response(&json!(7), Err(error)),
            json!({"jsonrpc": "2.0", "id": 7, "error": {"code": -32603, "message": "failed", "data": "why"}})
        );
    }
}
