//! Work on a thread of its own that counts until the next one starts.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;

/// Tells work whether it still counts.
pub struct WorkToken {
    latest: Arc<AtomicU64>,
    pub id: u64,
}

impl WorkToken {
    pub fn cancelled(&self) -> bool {
        self.latest.load(Ordering::Acquire) != self.id
    }
}

/// Starts work, of which only the latest counts. Storage can stall it, so
/// neither the next work nor dropping this waits for it.
#[derive(Default)]
pub struct LatestWork {
    latest: Arc<AtomicU64>,
    #[cfg(any(test, feature = "harness"))]
    hold: Option<Hold>,
}

#[cfg(any(test, feature = "harness"))]
struct Hold {
    started: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

impl LatestWork {
    /// Holds the next work once it has its thread, until the returned sender is
    /// dropped.
    #[cfg(any(test, feature = "harness"))]
    pub fn hold_next(&mut self) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (started, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release) = std::sync::mpsc::channel();
        self.hold = Some(Hold { started, release });
        (started_rx, release_tx)
    }

    /// Starts `work` in place of the one before and returns its ID.
    pub fn start(&mut self, work: impl FnOnce(WorkToken) + Send + 'static) -> Result<u64, String> {
        self.cancel();
        let id = self.latest.load(Ordering::Acquire);
        let token = WorkToken {
            latest: Arc::clone(&self.latest),
            id,
        };
        #[cfg(any(test, feature = "harness"))]
        let hold = self.hold.take();
        let run = move || {
            #[cfg(any(test, feature = "harness"))]
            if let Some(hold) = hold {
                let _ = hold.started.send(());
                let _ = hold.release.recv();
            }
            if !token.cancelled() {
                work(token);
            }
        };
        thread::Builder::new()
            .name("smelt-read".into())
            .spawn(run)
            .map_err(|error| format!("failed to start a thread: {error}"))?;
        Ok(id)
    }

    pub fn cancel(&self) {
        self.latest.fetch_add(1, Ordering::AcqRel);
    }

    pub fn is_current(&self, id: u64) -> bool {
        self.latest.load(Ordering::Acquire) == id
    }
}

impl Drop for LatestWork {
    fn drop(&mut self) {
        self.cancel();
    }
}
