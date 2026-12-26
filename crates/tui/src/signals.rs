//! The signals that end the UI or resize its terminal.

use crate::app::AppEvent;
use smelt_harness::lifecycle::signals::{self, EndSignal};
use tokio::sync::mpsc::UnboundedSender;

/// Reports signals to the app until the process ends.
pub fn watch(events: UnboundedSender<AppEvent>) -> std::io::Result<()> {
    #[cfg(unix)]
    watch_size(events.clone())?;
    let end = move |signal| {
        if signal == EndSignal::Key && crate::window::is_lent() {
            return false;
        }
        // Without its main loop the app is on its way out already.
        let _ = events.send(match signal {
            EndSignal::HangUp => AppEvent::TerminalClosed,
            EndSignal::Key | EndSignal::Terminate => AppEvent::Terminate,
        });
        true
    };
    signals::watch(end, crate::window::restore_after_crash)
}

#[cfg(unix)]
fn watch_size(events: UnboundedSender<AppEvent>) -> std::io::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut resized = signal(SignalKind::window_change())?;
    tokio::spawn(async move {
        while resized.recv().await.is_some() {
            if events.send(AppEvent::TerminalResized).is_err() {
                return;
            }
        }
    });
    Ok(())
}
