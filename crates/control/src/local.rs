//! The sessions of this machine: which run, and which process owns each.
use crate::public_status::{read_all_statuses, Inventory, StatusReport};
use crate::socket::Connection;
use crate::store::Store;
use crate::wire::{self, Envelope, Operation, Reply};
use crate::{ControlError, EndedHow, Launcher, SessionError, Start};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{sleep, Instant};

/// How long a process that ends may take to save what is left.
const ENDS: Duration = Duration::from_secs(30);

/// How long an owner may take to start or stop accepting requests while it
/// holds the session.
pub(crate) const HANDOVER: Duration = Duration::from_secs(2);

/// What this process brings to use the sessions of this machine.
#[derive(Clone, Default)]
pub struct Here {
    /// Reads what sessions saved, also while nobody has them open.
    pub store: Option<Arc<dyn Store>>,
    /// Starts sessions.
    pub launcher: Option<Launcher>,
}

impl Here {
    pub(crate) fn launcher(&self) -> Result<&Launcher, SessionError> {
        let missing = "this process has no smelt to start sessions with";
        self.launcher.as_ref().ok_or_else(|| missing.into())
    }
}

pub(crate) fn list() -> Result<Inventory, SessionError> {
    Ok(read_all_statuses().map_err(|error| error.to_string())?)
}

/// Asks the store of `here`, off the async threads.
pub(crate) async fn read<T: Send + 'static>(
    here: &Here,
    read: impl FnOnce(&dyn Store) -> Result<T, SessionError> + Send + 'static,
) -> Result<T, SessionError> {
    let store = here.store.clone();
    let store = store.ok_or("this process cannot read saved sessions")?;
    tokio::task::spawn_blocking(move || read(&*store))
        .await
        .map_err(|error| SessionError::Message(error.to_string()))?
}

/// The ID that `selector` names or begins.
pub(crate) async fn find(here: &Here, selector: &str) -> Result<String, SessionError> {
    let Inventory {
        sessions,
        incompatible,
    } = list()?;
    let running = sessions.into_iter().map(|status| status.report.session.id);
    let known: BTreeSet<_> = running
        .chain(incompatible.into_iter().map(|other| other.session))
        .collect();
    if known.contains(selector) {
        return Ok(selector.to_owned());
    }
    if selector.len() < 8 {
        return Err("use at least 8 characters of the session's ID".into());
    }
    let mut matches = known.into_iter().filter(|id| id.starts_with(selector));
    match (matches.next(), matches.next()) {
        (Some(id), None) => Ok(id),
        (Some(_), Some(_)) => Err("ambiguous session; use more of its ID".into()),
        (None, _) if here.store.is_none() => Err(ControlError::UnknownSession.into()),
        (None, _) => {
            let selector = selector.to_owned();
            read(here, move |store| store.find(&selector)).await
        }
    }
}

pub(crate) async fn start(here: &Here, mut start: Start) -> Result<wire::Started, SessionError> {
    if let Some(selector) = &start.resume {
        match find(here, selector).await {
            Ok(id) => start.resume = Some(id),
            // The smelt that starts finds it by itself.
            Err(SessionError::Control(ControlError::UnknownSession)) if here.store.is_none() => {}
            Err(error) => return Err(error),
        }
    }
    here.launcher()?.start(start).await
}

/// Asks the process that owns the session, or tells why there is none.
pub(crate) async fn live(
    here: &Here,
    envelope: Envelope,
) -> Result<(Value, Connection), SessionError> {
    // A UI looks for a session that has no process now by itself.
    let shows = matches!(
        envelope.operation,
        Operation::Act { .. } | Operation::Follow(_)
    );
    let session = envelope.session.clone();
    match exchange(envelope).await {
        Err(SessionError::Control(ControlError::UnknownSession))
            if !shows && here.store.is_some() =>
        {
            Err(read(here, move |store| Ok(store.silence(&session))).await?)
        }
        reply => reply,
    }
}

/// Runs one operation, however the session can answer it now.
pub(crate) async fn call(here: &Here, envelope: Envelope) -> Reply {
    let operation = envelope.operation.clone();
    if here.store.is_none() || !operation.reads_saved() {
        return live(here, envelope).await.map(|(value, _)| value);
    }
    let waits = matches!(operation, Operation::Wait { .. });
    let mut deadline = Instant::now() + HANDOVER;
    loop {
        match exchange(envelope.clone()).await {
            // Its owner just ended, however long that took.
            Err(SessionError::Control(ControlError::Disconnected)) => {
                deadline = Instant::now() + HANDOVER;
            }
            // Nobody answers for the session, or it runs another version of
            // smelt.
            Err(SessionError::Control(
                ControlError::UnknownSession | ControlError::Unsupported,
            )) => {}
            reply => return reply.map(|(value, _)| value),
        }
        let (session, operation) = (envelope.session.clone(), operation.clone());
        match read(here, move |store| store.read(&session, operation)).await {
            Err(SessionError::Control(error))
                if waits && goes_on(&error) && Instant::now() < deadline => {}
            reply => return reply,
        }
        sleep(Duration::from_millis(50)).await;
    }
}

/// Whether another process may be about to take the session over.
fn goes_on(error: &ControlError) -> bool {
    match error {
        ControlError::TurnRunning => true,
        ControlError::NotRunning { ended } => ended
            .as_ref()
            .is_some_and(|ended| matches!(ended.how, EndedHow::Restarting)),
        _ => false,
    }
}

/// Asks the process that owns the session. Whatever else it sends for the
/// request follows on the connection.
pub(crate) async fn exchange(envelope: Envelope) -> Result<(Value, Connection), SessionError> {
    let accepts = |report: &StatusReport| match envelope.operation {
        Operation::Follow(_) | Operation::Act { .. } => report.can_be_shown(),
        // One that only takes messages answers for nothing it saved.
        ref operation if operation.reads_saved() => Ok(report.control.is_some()),
        _ => Ok(report.messages),
    };
    let Inventory {
        sessions,
        incompatible,
    } = list()?;
    let id = &envelope.session;
    let mut owner = Err(match incompatible.iter().any(|it| it.session == *id) {
        true => ControlError::Unsupported,
        false => ControlError::UnknownSession,
    });
    for status in sessions.iter().filter(|it| it.report.session.id == *id) {
        match accepts(&status.report) {
            Ok(true) => {
                owner = Ok(status.pid);
                break;
            }
            Ok(false) => {}
            Err(error) => owner = Err(error),
        }
    }
    let pid = owner?;
    let address = crate::transport::address(pid).map_err(|error| error.to_string())?;
    let waits = envelope.operation.waits_for_completion();
    crate::socket::exchange(&address, &json!(envelope), waits).await
}

/// Returns once no process that ran the session `id` is still on its way out.
pub(crate) async fn ended(id: &str) -> Result<(), SessionError> {
    let ends = async {
        loop {
            let inventory = list()?;
            let mut reports = inventory.sessions.iter().map(|s| &s.report);
            if !reports.any(|report| report.ending && report.session.id == id) {
                return Ok(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    };
    let late = |_| Err("the process that ran the session does not end".into());
    tokio::time::timeout(ENDS, ends).await.unwrap_or_else(late)
}

/// Whether the session `id` runs and `accepts` what the caller wants. Fails if
/// it runs on a version that this one cannot talk to.
pub(crate) fn runs(
    id: &str,
    accepts: impl Fn(&StatusReport) -> Result<bool, ControlError>,
) -> Result<bool, SessionError> {
    let inventory = list()?;
    let status = inventory.session(id)?;
    Ok(status.map_or(Ok(false), |status| accepts(&status.report))?)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::public_status::{status_path_for_pid, StatusPublisher};
    use crate::Host;

    #[tokio::test]
    async fn a_session_of_a_smelt_that_cannot_show_it_elsewhere_says_so() {
        let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        let dir = tempfile::tempdir().unwrap();
        environment.set_var("XDG_RUNTIME_DIR", dir.path());
        let _process = StatusPublisher::new().unwrap();
        let status = json!({
            "schema": crate::public_status::SCHEMA_VERSION,
            "app": "smelt",
            "version": "0.11.0",
            "pid": std::process::id(),
            "updated_at_ms": 0,
            "state_since_ms": 0,
            "messages": true,
            "state": "idle",
            "focused": false,
            "running_procs": 0,
            "running_agents": 0,
            "workspace": {"cwd": "/", "root": "/", "project": "p"},
            "session": {"id": "old", "created_at_ms": 0},
        });
        std::fs::write(status_path_for_pid(std::process::id()), status.to_string()).unwrap();

        let outdated = |error| matches!(error, SessionError::Control(ControlError::Outdated));
        let followed = Host::here().session("old").follow(None).await;
        assert!(followed.is_err_and(outdated));
        assert!(runs("old", StatusReport::can_be_shown).is_err_and(outdated));
    }
}
