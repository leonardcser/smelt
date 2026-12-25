//! Waits for work of other threads and processes. A test waits for the state it
//! needs; the watchdog only ends one whose work never completes.

use std::fmt::Display;
use std::future::IntoFuture;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

/// How long work may take before a wait gives up on it: many times longer than
/// on a loaded machine or in a sanitizer build, so it says nothing about speed.
pub const WATCHDOG: Duration = Duration::from_secs(60);

/// Pause between two looks at a state that announces no change.
const POLL_INTERVAL: Duration = Duration::from_millis(2);

/// The deadline of a wait that starts now.
pub fn deadline() -> Instant {
    Instant::now() + WATCHDOG
}

/// Blocks until `done`.
#[track_caller]
pub fn until(what: impl Display, mut done: impl FnMut() -> bool) {
    let deadline = deadline();
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Like [`until`], while other tasks of the runtime go on.
pub async fn until_async(what: impl Display, mut done: impl FnMut() -> bool) {
    let deadline = deadline();
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// The output of `work`.
pub async fn finish<F: IntoFuture>(what: impl Display, work: F) -> F::Output {
    match tokio::time::timeout(WATCHDOG, work).await {
        Ok(output) => output,
        Err(_) => panic!("timed out waiting for {what}"),
    }
}

/// The next message another thread sends.
#[track_caller]
pub fn receive<T>(what: impl Display, messages: &Receiver<T>) -> T {
    messages
        .recv_timeout(WATCHDOG)
        .unwrap_or_else(|error| panic!("waiting for {what}: {error}"))
}
