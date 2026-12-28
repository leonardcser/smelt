//! Input on its way to a program.

use std::collections::VecDeque;

use tokio::sync::oneshot;

#[derive(Default)]
pub(crate) struct Outgoing {
    bytes: Vec<u8>,
    /// Whom to tell once so many of `bytes` are written, in order.
    confirms: VecDeque<(usize, oneshot::Sender<()>)>,
}

impl Outgoing {
    #[cfg(unix)]
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub(crate) fn push(&mut self, bytes: Vec<u8>) {
        self.bytes.extend(bytes);
    }

    /// Tells `written` once `bytes` and all before them are written, or drops
    /// it if they never are.
    pub(crate) fn push_confirmed(&mut self, bytes: Vec<u8>, written: oneshot::Sender<()>) {
        self.push(bytes);
        self.confirms.push_back((self.bytes.len(), written));
        self.written(0);
    }

    /// The first `count` bytes are written.
    pub(crate) fn written(&mut self, count: usize) {
        self.bytes.drain(..count);
        for (left, _) in &mut self.confirms {
            *left -= count.min(*left);
        }
        while self.confirms.front().is_some_and(|(left, _)| *left == 0) {
            if let Some((_, written)) = self.confirms.pop_front() {
                // Whoever asked may be gone.
                let _ = written.send(());
            }
        }
    }

    /// The program takes no more input.
    #[cfg(unix)]
    pub(crate) fn clear(&mut self) {
        self.bytes.clear();
        self.confirms.clear();
    }
}
