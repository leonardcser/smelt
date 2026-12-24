//! The sessions of this machine, live or only saved. The one place that joins
//! the control client with storage.
use serde_json::json;
use smelt_control::wire::{Operation, Reply};
use smelt_control::{
    ControlError, Here, Host, Launcher, Match, SavedProject, SavedSession, SessionError, Store,
};
use smelt_session::conversation::Query;
use smelt_session::{SessionListMeta, SessionStorage, SessionStoreError};
use smelt_worktree::Placer;
use std::path::Path;
use std::sync::Arc;

/// This machine, with what `storage` saved, and `launcher` to start sessions.
pub fn host(storage: SessionStorage, launcher: Option<Launcher>) -> Host {
    Host::from(Here {
        store: Some(Arc::new(Saved(storage))),
        launcher,
    })
}

/// Starts sessions with the smelt at `exe`.
pub fn launcher(exe: &Path, state_dir: &Path, config: Vec<String>) -> Launcher {
    Launcher {
        exe: exe.to_path_buf(),
        logs: state_dir.join("logs"),
        config,
    }
}

/// The saved sessions, or those that `started_by` started, newest first. The
/// flag says whether one belongs to the project that `places` is about.
pub(crate) fn list(
    storage: &SessionStorage,
    started_by: Option<&str>,
    places: &mut Placer,
) -> Result<Vec<(SavedSession, bool)>, SessionError> {
    let saved = storage.list_all_sessions().map_err(unreadable)?.into_iter();
    let wanted =
        |meta: &SessionListMeta| started_by.is_none() || meta.started_by.as_deref() == started_by;
    Ok(saved
        .filter(wanted)
        .map(|meta| describe(meta, places))
        .collect())
}

fn describe(meta: SessionListMeta, places: &mut Placer) -> (SavedSession, bool) {
    let place = meta.cwd.as_deref().map(|cwd| places.lookup(cwd.as_ref()));
    let session = SavedSession {
        project: place.map(|(place, _)| SavedProject {
            name: place.project_name.clone(),
            root: place.project.display().to_string(),
        }),
        worktree: place.and_then(|(place, _)| place.worktree.clone()),
        gone: place.is_some_and(|(place, _)| !place.exists),
        id: meta.id,
        title: meta.title,
        slug: meta.slug,
        subtitle: meta.first_user_message.as_deref().map(str::to_owned),
        mode: meta.mode,
        cwd: meta.cwd,
        parent_id: meta.parent_id,
        started_by: meta.started_by,
        updated_at_ms: meta.updated_at_ms,
        created_at_ms: meta.created_at_ms,
        size_bytes: meta.text_bytes,
    };
    (session, place.is_some_and(|(_, current)| current))
}

struct Saved(SessionStorage);

impl Store for Saved {
    fn find(&self, selector: &str) -> Result<String, SessionError> {
        let address = self.0.resolve(selector).map_err(unreadable)?;
        Ok(address.session_id)
    }

    fn read(&self, id: &str, operation: Operation) -> Reply {
        let session = self.0.saved(id).map_err(unreadable)?;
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

    fn list(&self, started_by: Option<&str>) -> Result<Vec<SavedSession>, SessionError> {
        let mut places = Placer::new(&smelt_paths::process_cwd(), None);
        let sessions = list(&self.0, started_by, &mut places)?;
        Ok(sessions.into_iter().map(|(session, _)| session).collect())
    }

    fn search(&self, text: &str) -> Result<Vec<Match>, SessionError> {
        let found = self.0.search_matches(text).map_err(unreadable)?;
        let matches = found.into_iter().map(|hit| Match {
            session: hit.id,
            history_index: hit.history_idx as usize,
            user_match: hit.user_match,
        });
        Ok(matches.collect())
    }
}

fn unreadable(error: SessionStoreError) -> SessionError {
    match error {
        SessionStoreError::SessionNotFound { .. } => ControlError::UnknownSession.into(),
        error => SessionError::Message(error.to_string()),
    }
}
