//! The running sessions, as they come, change and go.
use crate::host::Place;
use crate::public_status::Inventory;
use crate::remote::{Arrived, Remote, Subscription};
use crate::{Host, SessionError};
use serde_json::json;
use std::time::Duration;
use tokio::time::{sleep, sleep_until, Instant};

/// How often to look at the sessions of this machine.
const TICK: Duration = Duration::from_millis(250);

/// Reports only the latest inventory to whoever reads it late.
pub struct Watch {
    host: Host,
    /// Report only this session.
    session: Option<String>,
    /// When to look again.
    next: Instant,
    subscription: Option<Subscription>,
    last: Option<Inventory>,
}

impl Watch {
    pub(crate) fn new(host: Host) -> Self {
        Self {
            host,
            session: None,
            next: Instant::now(),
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
                    sleep_until(self.next).await;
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
