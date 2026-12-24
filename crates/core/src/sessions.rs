//! Any session by its ID: live in some process, or only saved. The one place
//! that joins the control client with storage.
use serde_json::json;
use smelt_control::wire::{Operation, Reply};
use smelt_control::{Client, ControlError, Launcher, Saved, SessionError};
use smelt_session::conversation::Query;
use smelt_session::{SessionStorage, SessionStoreError};
use std::path::Path;

/// A session by its exact ID.
pub fn client(id: impl Into<String>, storage: &SessionStorage) -> Client {
    Client::new(id).with_saved(saved(storage.clone()))
}

/// A session by its ID or a prefix of at least eight characters.
pub fn connect(selector: &str, storage: &SessionStorage) -> Result<Client, SessionError> {
    match Client::connect(selector) {
        Ok(client) => Ok(client.with_saved(saved(storage.clone()))),
        Err(SessionError::Control(ControlError::UnknownSession)) => {
            if selector.len() < 8 {
                return Err("use at least 8 characters of the session's ID".into());
            }
            let address = storage.resolve(selector).map_err(unreadable)?;
            Ok(client(address.session_id, storage))
        }
        Err(error) => Err(error),
    }
}

/// The exact ID of a running session that another terminal can show, by its ID
/// or a prefix that names it among the saved ones.
pub fn attachable(
    selector: &str,
    storage: &SessionStorage,
) -> Result<Option<String>, SessionError> {
    match smelt_control::attachable(selector)? {
        Some(session) => Ok(Some(session)),
        None => match storage.resolve(selector) {
            Ok(address) => smelt_control::attachable(&address.session_id),
            Err(_) => Ok(None),
        },
    }
}

/// Answers what a saved session still can.
pub fn saved(storage: SessionStorage) -> Saved {
    Saved::new(move |id, operation| read(&storage, id, operation))
}

/// Starts sessions with the smelt at `exe`.
pub fn launcher(
    exe: Option<&Path>,
    state_dir: &Path,
    config: Vec<String>,
) -> Result<Launcher, String> {
    Ok(Launcher {
        exe: exe
            .ok_or("cannot locate the smelt executable")?
            .to_path_buf(),
        logs: state_dir.join("logs"),
        config,
    })
}

fn unreadable(error: SessionStoreError) -> SessionError {
    match error {
        SessionStoreError::SessionNotFound { .. } => ControlError::UnknownSession.into(),
        error => SessionError::Message(error.to_string()),
    }
}

fn read(storage: &SessionStorage, id: &str, operation: Operation) -> Reply {
    let session = storage.saved(id).map_err(unreadable)?;
    Ok(match operation {
        Operation::Messages {
            view,
            limit,
            before,
        } => json!(session.messages(Query::page(view, limit, before)?)?),
        Operation::Last => json!(session.messages(Query::last())?.last_answer()),
        Operation::Turn { turn } => json!(session.turn(turn)?),
        Operation::Turns { after, limit } => json!(session.turns().page(after, limit)?),
        Operation::Submission { submission } => json!(session.submission(&submission)?),
        Operation::Submissions => json!(session.turns().submissions().collect::<Vec<_>>()),
        Operation::Wait { submission } => {
            let state = session.submission(&submission)?;
            json!(state.result().ok_or(ControlError::TurnRunning)??)
        }
        _ => return Err(ControlError::UnknownSession.into()),
    })
}
