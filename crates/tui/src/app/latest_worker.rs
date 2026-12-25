//! Single-reader workers with one replaceable pending request. Storage and
//! result validation stay with each worker, not with the mailbox.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

struct State<R> {
    pending: Option<(u64, R)>,
    stopped: bool,
}

pub(super) struct Mailbox<R> {
    state: Mutex<State<R>>,
    changed: Condvar,
    generation: AtomicU64,
    #[cfg(test)]
    gate: Mutex<Gate>,
    #[cfg(test)]
    gate_changed: Condvar,
}

/// Lets a test act while the worker holds a request it took.
#[cfg(test)]
#[derive(Default)]
struct Gate {
    closed: bool,
    holding: Option<u64>,
}

pub(super) struct RequestToken<'a> {
    pub(super) generation: u64,
    latest: &'a AtomicU64,
}

impl RequestToken<'_> {
    pub(super) fn cancelled(&self) -> bool {
        self.latest.load(Ordering::Acquire) != self.generation
    }
}

impl<R> Mailbox<R> {
    pub(super) fn recv(&self) -> Option<(RequestToken<'_>, R)> {
        loop {
            let (generation, request) = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                while state.pending.is_none() && !state.stopped {
                    state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
                }
                if state.stopped {
                    return None;
                }
                state.pending.take().expect("pending worker request")
            };
            let token = RequestToken {
                generation,
                latest: &self.generation,
            };
            #[cfg(test)]
            self.pass_gate(&token);
            if !token.cancelled() {
                return Some((token, request));
            }
        }
    }

    fn clear(&self, stopped: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.generation.fetch_add(1, Ordering::AcqRel);
        state.pending = None;
        state.stopped |= stopped;
        self.changed.notify_one();
        drop(state);
        #[cfg(test)]
        self.wake_gate();
    }

    #[cfg(test)]
    fn pass_gate(&self, token: &RequestToken<'_>) {
        let mut gate = self.gate.lock().unwrap();
        while gate.closed && !token.cancelled() {
            gate.holding = Some(token.generation);
            self.gate_changed.notify_all();
            gate = self.gate_changed.wait(gate).unwrap();
        }
        gate.holding = None;
    }

    #[cfg(test)]
    fn wake_gate(&self) {
        let _gate = self.gate.lock().unwrap();
        self.gate_changed.notify_all();
    }
}

pub(super) struct LatestWorker<R> {
    mailbox: Arc<Mailbox<R>>,
    thread: Option<JoinHandle<()>>,
}

impl<R: Send + 'static> LatestWorker<R> {
    pub(super) fn start(name: &str, run: impl FnOnce(Arc<Mailbox<R>>) + Send + 'static) -> Self {
        let mailbox = Arc::new(Mailbox {
            state: Mutex::new(State {
                pending: None,
                stopped: false,
            }),
            changed: Condvar::new(),
            generation: AtomicU64::new(0),
            #[cfg(test)]
            gate: Mutex::default(),
            #[cfg(test)]
            gate_changed: Condvar::new(),
        });
        let reader = Arc::clone(&mailbox);
        let thread = thread::Builder::new()
            .name(name.into())
            .spawn(move || run(reader))
            .expect("failed to spawn latest-request worker");
        Self {
            mailbox,
            thread: Some(thread),
        }
    }

    pub(super) fn request(&self, request: R) {
        let mut state = self.mailbox.state.lock().unwrap_or_else(|e| e.into_inner());
        let generation = self.mailbox.generation.fetch_add(1, Ordering::AcqRel) + 1;
        state.pending = Some((generation, request));
        self.mailbox.changed.notify_one();
        drop(state);
        #[cfg(test)]
        self.mailbox.wake_gate();
    }

    pub(super) fn cancel(&self) {
        self.mailbox.clear(false);
    }

    pub(super) fn is_current(&self, generation: u64) -> bool {
        self.mailbox.generation.load(Ordering::Acquire) == generation
    }

    /// Keep the worker from starting any request until [`Self::release`].
    #[cfg(test)]
    pub(super) fn hold(&self) {
        self.mailbox.gate.lock().unwrap().closed = true;
    }

    /// Wait until the worker took the latest request and is held on it.
    #[cfg(test)]
    pub(super) fn wait_held(&self) {
        smelt_test_support::wait::until("the worker to take its request", || {
            let holding = self.mailbox.gate.lock().unwrap().holding;
            holding.is_some_and(|generation| self.is_current(generation))
        });
    }

    #[cfg(test)]
    pub(super) fn release(&self) {
        self.mailbox.gate.lock().unwrap().closed = false;
        self.mailbox.wake_gate();
    }
}

impl<R> Drop for LatestWorker<R> {
    fn drop(&mut self) {
        self.mailbox.clear(true);
        if let Some(thread) = self.thread.take() {
            super::join_background_worker(thread);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn replaces_waiting_requests_and_invalidates_active_reads() {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = LatestWorker::start("latest-request-test", move |mailbox| {
            release_rx.recv().unwrap();
            let (token, request) = mailbox.recv().unwrap();
            ready_tx.send(request).unwrap();
            release_rx.recv().unwrap();
            ready_tx.send(u32::from(token.cancelled())).unwrap();
        });
        worker.request(10);
        worker.request(20);
        release_tx.send(()).unwrap();
        assert_eq!(
            ready_rx
                .recv_timeout(smelt_test_support::wait::WATCHDOG)
                .unwrap(),
            20
        );
        worker.cancel();
        release_tx.send(()).unwrap();
        assert_eq!(
            ready_rx
                .recv_timeout(smelt_test_support::wait::WATCHDOG)
                .unwrap(),
            1
        );
    }

    #[test]
    fn teardown_does_not_wait_for_stalled_storage() {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (dropped_tx, dropped_rx) = mpsc::channel();
        let worker = LatestWorker::start("stalled-read-test", move |mailbox| {
            let (token, ()) = mailbox.recv().unwrap();
            ready_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            assert!(token.cancelled());
            assert!(mailbox.recv().is_none());
            ready_tx.send(()).unwrap();
        });
        worker.request(());
        ready_rx
            .recv_timeout(smelt_test_support::wait::WATCHDOG)
            .unwrap();
        thread::spawn(move || {
            drop(worker);
            dropped_tx.send(()).unwrap();
        });
        let dropped = dropped_rx.recv_timeout(smelt_test_support::wait::WATCHDOG);
        release_tx.send(()).unwrap();
        dropped.unwrap();
        ready_rx
            .recv_timeout(smelt_test_support::wait::WATCHDOG)
            .unwrap();
    }
}
