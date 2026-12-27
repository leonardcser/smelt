//! The signals that ask a process to end.

use std::io;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndSignal {
    /// A key of the terminal, which means the program that has it.
    Key,
    Terminate,
    /// The terminal is gone.
    HangUp,
}

/// How long a process may take to end once a signal asked for that. Terminals
/// and shells repeat the signals that do.
#[cfg(unix)]
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(2);

/// What a shell reports for a process that a signal ended, less the signal.
#[cfg(unix)]
const SIGNALLED: i32 = 128;

/// Tells `end` about each signal until the process ends. It returns whether the
/// process ends for it. If that takes too long, the next signal ends the
/// process at once, after `give_up`.
#[cfg(unix)]
pub fn watch(
    mut end: impl FnMut(EndSignal) -> bool + Send + 'static,
    give_up: impl Fn() + Send + 'static,
) -> io::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut quit = signal(SignalKind::quit())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    tokio::spawn(async move {
        let mut ending: Option<std::time::Instant> = None;
        loop {
            let (kind, asked) = tokio::select! {
                _ = interrupt.recv() => (SignalKind::interrupt(), EndSignal::Key),
                _ = quit.recv() => (SignalKind::quit(), EndSignal::Key),
                _ = terminate.recv() => (SignalKind::terminate(), EndSignal::Terminate),
                _ = hangup.recv() => (SignalKind::hangup(), EndSignal::HangUp),
            };
            if !end(asked) {
                continue;
            }
            if ending.is_some_and(|since| since.elapsed() > PATIENCE) {
                give_up();
                std::process::exit(SIGNALLED + kind.as_raw_value());
            }
            ending.get_or_insert_with(std::time::Instant::now);
        }
    });
    Ok(())
}

#[cfg(not(unix))]
pub fn watch(
    mut end: impl FnMut(EndSignal) -> bool + Send + 'static,
    _give_up: impl Fn() + Send + 'static,
) -> io::Result<()> {
    tokio::spawn(async move {
        while tokio::signal::ctrl_c().await.is_ok() {
            end(EndSignal::Key);
        }
    });
    Ok(())
}
