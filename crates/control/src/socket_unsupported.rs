//! Stands in for the local socket on platforms without one.
use crate::SessionError;
use smelt_jsonrpc::ndjson::Frame;

/// No connection can exist here.
pub(super) enum Connection {}

impl Connection {
    pub(super) async fn read(&mut self) -> Result<Option<Frame>, String> {
        match *self {}
    }

    pub(super) fn say(&mut self, _message: serde_json::Value) {
        match *self {}
    }
}

pub(super) fn path(_pid: u32) -> Result<std::path::PathBuf, SessionError> {
    Err("local session control requires Unix".into())
}

pub(super) async fn exchange(
    _path: &std::path::Path,
    _request: &serde_json::Value,
    _waiting: bool,
) -> Result<(serde_json::Value, Connection), SessionError> {
    Err("local session control requires Unix".into())
}
