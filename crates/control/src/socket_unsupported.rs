//! Stands in for the local socket on platforms without one.
use crate::wire::Envelope;
use crate::SessionError;
use smelt_jsonrpc::ndjson::Frame;

/// No connection can exist here.
pub(super) enum Reader {}

impl Reader {
    pub(super) async fn read(&mut self) -> Result<Option<Frame>, String> {
        match *self {}
    }
}

pub(super) async fn exchange(
    _pid: u32,
    _envelope: Envelope,
) -> Result<(serde_json::Value, Reader), SessionError> {
    Err("local session control requires Unix".into())
}
