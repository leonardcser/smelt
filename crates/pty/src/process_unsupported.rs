//! Platforms without Unix pseudo terminals.

use tokio::sync::mpsc;

use crate::outgoing::Outgoing;
use crate::{Command, Exit, Input, Shared, Size};

pub(crate) async fn run(
    _command: Command,
    _size: Size,
    _typed: Outgoing,
    _shared: &Shared,
    _inputs: mpsc::UnboundedReceiver<Input>,
) -> Result<Exit, String> {
    Err("programs in windows are not supported on this platform".into())
}
