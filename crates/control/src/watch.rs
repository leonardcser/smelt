//! The running sessions, as they come, change and go.
use crate::host::Place;
use crate::public_status::{status_dir, Inventory};
use crate::remote::{Arrived, Remote, Subscription};
use crate::{Host, SessionError};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::{sleep, sleep_until, Instant};

/// How often to look at the sessions of this machine, if nothing says that they
/// changed. One that crashed does not.
const TICK: Duration = Duration::from_millis(250);

/// Reports only the latest inventory to whoever reads it late.
pub struct Watch {
    host: Host,
    /// Report only this session.
    session: Option<String>,
    /// When to look again.
    next: Instant,
    records: Records,
    subscription: Option<Subscription>,
    last: Option<Inventory>,
}

impl Watch {
    pub(crate) fn new(host: Host) -> Self {
        Self {
            host,
            session: None,
            next: Instant::now(),
            records: Records::default(),
            subscription: None,
            last: None,
        }
    }

    pub(crate) fn only(mut self, session: &str) -> Self {
        self.session = Some(session.to_owned());
        self
    }

    /// The next inventory that differs from the last one. A host that cannot be
    /// reached is an error, and the next call tries it again.
    pub async fn changed(&mut self) -> Result<&Inventory, SessionError> {
        loop {
            let mut current = match &self.host.0 {
                Place::Remote(remote) => changed(remote, &mut self.subscription).await?,
                _ => {
                    self.records.follow();
                    tokio::select! {
                        () = sleep_until(self.next) => {}
                        () = self.records.changed.notified() => {}
                    }
                    self.next = Instant::now() + TICK;
                    self.host.list().await?
                }
            };
            if let Some(session) = &self.session {
                current.sessions.retain(|s| s.report.session.id == *session);
                current.incompatible.retain(|s| s.session == *session);
            }
            if self.last.as_ref() != Some(&current) {
                return Ok(self.last.insert(current));
            }
        }
    }
}

/// Tells when a session of this machine writes or removes its record. One that
/// ends says so only for a moment.
#[derive(Default)]
struct Records {
    changed: Arc<Notify>,
    watcher: Option<RecommendedWatcher>,
}

impl Records {
    /// Starts once there is a directory to watch.
    fn follow(&mut self) {
        let directory = status_dir();
        if self.watcher.is_some() || !directory.is_dir() {
            return;
        }
        let changed = Arc::clone(&self.changed);
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            // Whoever reads the records opens them too.
            if event.is_ok_and(|event| !event.kind.is_access()) {
                changed.notify_one();
            }
        });
        self.watcher = watcher.ok().and_then(|mut watcher| {
            let watched = watcher.watch(&directory, RecursiveMode::NonRecursive);
            watched.is_ok().then_some(watcher)
        });
    }
}

async fn changed(
    remote: &Remote,
    subscription: &mut Option<Subscription>,
) -> Result<Inventory, SessionError> {
    loop {
        if subscription.is_none() {
            *subscription = Some(remote.subscribe(json!({})).await?);
        }
        let open = subscription.as_mut().expect("subscribed");
        match open.next().await {
            Some(Arrived::Notification { method, params }) if method == "sessions/changed" => {
                let inventory = serde_json::from_value(params);
                return Ok(inventory.map_err(|error| error.to_string())?);
            }
            _ => {
                *subscription = None;
                sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::public_status::{tests::idle, StatusPublisher, StatusReport};

    #[tokio::test]
    async fn a_change_is_seen_at_once() {
        let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        let dir = tempfile::tempdir().unwrap();
        environment.set_var("XDG_RUNTIME_DIR", dir.path());
        let mut session = StatusPublisher::new().unwrap();
        session.publish(idle()).unwrap();
        let mut watch = Host::here().watch();
        assert_eq!(watch.changed().await.unwrap().sessions.len(), 1);

        watch.next = Instant::now() + Duration::from_secs(3600);
        let ending = StatusReport {
            ending: true,
            ..idle()
        };
        session.publish(ending).unwrap();
        assert!(watch.changed().await.unwrap().sessions[0].report.ending);
    }
}
