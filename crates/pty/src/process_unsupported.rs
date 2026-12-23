//! Platforms without Unix pseudo terminals.

use tokio::sync::mpsc;

use crate::{Command, Exit, Input, Shared, Size};

pub(crate) async fn run(
    _command: Command,
    _size: Size,
    _typed: Vec<u8>,
    _shared: &Shared,
    _inputs: mpsc::UnboundedReceiver<Input>,
) -> Result<Exit, String> {
    Err("programs in windows are not supported on this platform".into())
}
