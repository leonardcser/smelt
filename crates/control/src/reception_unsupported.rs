//! Machines can only connect to one that has Unix sockets.
use crate::GuestName;
use std::io;
use tokio::io::{Empty, Sink};

pub(crate) async fn connect(_name: &str) -> Option<(Empty, Sink)> {
    None
}

pub(crate) fn was_here(_name: &str) -> bool {
    false
}

/// None can exist here.
pub(crate) enum Reception {}

impl Reception {
    pub(crate) async fn open(_name: &GuestName) -> io::Result<Self> {
        Err(io::Error::other("accepting other machines requires Unix"))
    }

    pub(crate) async fn next(&self) -> io::Result<(Empty, Sink)> {
        match *self {}
    }
}
