//! The signals that end the app or resize its terminal.

use crate::app::AppEvent;
use tokio::sync::mpsc::UnboundedSender;

/// How long an app may take to end once a signal asked for that. Terminals and
/// shells repeat the signals that do.
#[cfg(unix)]
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(2);

/// What a shell reports for a process that a signal ended, less the signal.
#[cfg(unix)]
const SIGNALLED: i32 = 128;

/// Reports signals to the app until the process ends.
#[cfg(unix)]
pub fn watch(events: UnboundedSender<AppEvent>) -> std::io::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut resized = signal(SignalKind::window_change())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut quit = signal(SignalKind::quit())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    tokio::spawn(async move {
        let mut ending: Option<std::time::Instant> = None;
        loop {
            let (kind, event) = tokio::select! {
                _ = resized.recv() => {
                    let _ = events.send(AppEvent::TerminalResized);
                    continue;
                }
                _ = interrupt.recv() => (SignalKind::interrupt(), AppEvent::Terminate),
                _ = quit.recv() => (SignalKind::quit(), AppEvent::Terminate),
                _ = terminate.recv() => (SignalKind::terminate(), AppEvent::Terminate),
                _ = hangup.recv() => (SignalKind::hangup(), AppEvent::TerminalClosed),
            };
            // A key that sends one is for the program that has the terminal.
            let key = kind == SignalKind::interrupt() || kind == SignalKind::quit();
            if key && crate::window::is_lent() {
                continue;
            }
            let stuck = ending.is_some_and(|since| since.elapsed() > PATIENCE);
            // Without its main loop the app is on its way out already.
            let _ = events.send(event);
            if stuck {
                crate::window::restore_after_crash();
                std::process::exit(SIGNALLED + kind.as_raw_value());
            }
            ending.get_or_insert_with(std::time::Instant::now);
        }
    });
    Ok(())
}

#[cfg(not(unix))]
pub fn watch(events: UnboundedSender<AppEvent>) -> std::io::Result<()> {
    tokio::spawn(async move {
        while tokio::signal::ctrl_c().await.is_ok() {
            if crate::window::is_lent() {
                continue;
            }
            if events.send(AppEvent::Terminate).is_err() {
                std::process::exit(0);
            }
        }
    });
    Ok(())
}
