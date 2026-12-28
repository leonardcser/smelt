//! Recent deliveries in this runtime. Only full session IDs are public, never
//! the message's free-form sender label or body.
use protocol::clock::{unix_time_ms, Clock};
use smelt_control::public_status::PeerActivity;
use std::sync::{Arc, Mutex};

const LIMIT: usize = 16;

pub struct Peers {
    clock: Arc<dyn Clock>,
    entries: Mutex<Vec<(String, PeerActivity)>>,
}

impl Peers {
    pub(crate) fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            entries: Mutex::default(),
        }
    }

    pub fn recent(&self, owner: &str) -> Vec<PeerActivity> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| id == owner)
            .map(|(_, peer)| peer.clone())
            .collect()
    }

    pub(crate) fn sent(&self, owner: &str, peer: &str) {
        self.record(owner, peer, |entry| entry.sent += 1);
    }

    pub fn received(&self, owner: &str, peer: &str) {
        self.record(owner, peer, |entry| entry.received += 1);
    }

    fn record(&self, owner: &str, peer: &str, count: impl FnOnce(&mut PeerActivity)) {
        if owner == peer || !smelt_session::is_session_id(peer) {
            return;
        }
        let mut entries = self.entries.lock().unwrap();
        let (id, mut entry) = match entries
            .iter()
            .position(|(id, entry)| id == owner && entry.id == peer)
        {
            Some(index) => entries.remove(index),
            None => (
                owner.to_owned(),
                PeerActivity {
                    id: peer.to_owned(),
                    ..Default::default()
                },
            ),
        };
        count(&mut entry);
        entry.last_activity_ms = unix_time_ms(self.clock.as_ref());
        entries.insert(0, (id, entry));
        entries.truncate(LIMIT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_peers_stay_in_the_list_for_their_session() {
        let peers = Peers::new(Arc::new(protocol::clock::RealClock));
        let first = "a".repeat(64);
        peers.sent("owner", &first);
        for n in 1..LIMIT {
            peers.received("owner", &format!("{n:064x}"));
        }
        peers.received("owner", &first);
        peers.sent("owner", &"b".repeat(64));
        peers.received("owner", "laptop/abcd1234");
        let recent = peers.recent("owner");
        assert_eq!(recent.len(), LIMIT);
        assert_eq!(recent[1].id, first);
        assert_eq!((recent[1].sent, recent[1].received), (1, 1));
        assert!(peers.recent("another").is_empty());
    }
}
