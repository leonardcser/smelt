//! The sessions of this machine, live or only saved. The one place that joins
//! the control client with storage.
use serde_json::json;
use smelt_control::wire::{Operation, Reply};
use smelt_control::{
    ControlError, Here, Host, Launcher, Match, SavedProject, SavedSession, SessionError, Store,
    UsageGroup, UsageQuery, UsageTotal,
};
use smelt_session::conversation::Query;
use smelt_session::{SessionListMeta, SessionStorage, SessionStoreError};
use smelt_worktree::{Place, Placer};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

/// This machine, which keeps its sessions in `state_dir`. The smelt at `exe`
/// starts new ones with the arguments `config`.
pub fn here(state_dir: &Path, exe: Option<&Path>, config: Vec<String>) -> Host {
    let hosts = crate::json_store::JsonStore::new(state_dir.join("plugins/agent_hosts.json"));
    Host::from(Here {
        store: Some(Arc::new(Saved(SessionStorage::new(
            state_dir.to_path_buf(),
        )))),
        launcher: exe.map(|exe| Launcher {
            exe: exe.to_path_buf(),
            logs: state_dir.join("logs"),
            config,
        }),
    })
    .on_remote_start(move |parent, host| {
        if smelt_session::is_session_id(parent) {
            if let Err(error) = remember_host(&hosts, parent, host) {
                protocol::log::entry(
                    protocol::log::Level::Warn,
                    "agent_hosts_write_failed",
                    &json!({"error": error.to_string()}),
                );
            }
        }
    })
}

/// Shared with `smelt.state.persistent("agent_hosts")`. Concurrent starts may
/// add different hosts to the same parent's set.
fn remember_host(
    store: &crate::json_store::JsonStore,
    parent: &str,
    host: &str,
) -> std::io::Result<()> {
    loop {
        let current = store.read()?.remove(parent);
        let expected = current.as_ref().map(serde_json::Value::to_string);
        let mut hosts = current
            .filter(|v| v.is_object())
            .unwrap_or_else(|| json!({}));
        if hosts[host] == true {
            return Ok(());
        }
        hosts[host] = true.into();
        if store.replace(parent, expected.as_deref(), Some(hosts))? {
            return Ok(());
        }
    }
}

/// The arguments that select `config` with the `--lua` snippets `lua` again.
pub fn config_args(config: &smelt_paths::UserConfig, lua: &[String]) -> Vec<String> {
    let lua = lua.iter().flat_map(|code| ["--lua".into(), code.clone()]);
    config.args().into_iter().chain(lua).collect()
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
        project: place.map(|(place, _)| project(place)),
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

fn project(place: &Place) -> SavedProject {
    SavedProject {
        name: place.project_name.clone(),
        root: place.project.display().to_string(),
    }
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
            Operation::Submissions => json!(session.submissions()),
            Operation::Wait { submission } => {
                let state = session.submission(&submission)?;
                match state.result() {
                    Some(result) => json!(result?),
                    // Its owner works on it, unless nobody does.
                    None => {
                        return Err(match self.0.silence(id).map_err(unreadable)? {
                            ControlError::UnknownSession => ControlError::TurnRunning,
                            stopped => stopped,
                        }
                        .into())
                    }
                }
            }
            _ => return Err(ControlError::UnknownSession.into()),
        })
    }

    fn silence(&self, id: &str) -> SessionError {
        // Nothing that can be read is saved under this name either.
        let why = self.0.silence(id);
        why.unwrap_or(ControlError::UnknownSession).into()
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

    fn usage(&self, query: &UsageQuery) -> Result<Vec<UsageGroup>, SessionError> {
        let mut places = Placer::new(&smelt_paths::process_cwd(), None);
        let mut totals: Vec<UsageGroup> = Vec::new();
        // Several directories may belong to one project.
        let mut indexes = HashMap::new();
        for group in self.0.usage(query).map_err(unreadable)? {
            let cwd = group.cwd.as_deref();
            let project = cwd.map(|cwd| project(places.lookup(cwd.as_ref()).0));
            let key = (
                group.start_ms,
                group.provider.clone(),
                group.model.clone(),
                project.as_ref().map(|project| project.root.clone()),
                group.session.clone(),
            );
            let index = *indexes.entry(key).or_insert(totals.len());
            if index == totals.len() {
                totals.push(UsageGroup {
                    start_ms: group.start_ms,
                    provider: group.provider,
                    model: group.model,
                    project,
                    session: group.session,
                    total: UsageTotal::default(),
                });
            }
            totals[index].total += group.total;
        }
        Ok(totals)
    }
}

fn unreadable(error: SessionStoreError) -> SessionError {
    match error {
        SessionStoreError::SessionNotFound { .. } => ControlError::UnknownSession.into(),
        error => SessionError::Message(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{RequestUsage, TokenUsage, UsageBy};

    #[tokio::test]
    async fn usage_is_added_up_by_what_was_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let storage = SessionStorage::new(dir.path().join("state"));
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir(repo.join("src")).unwrap();
        let sessions = [repo.clone(), repo.join("src")].map(|cwd| {
            let session = smelt_session::Session::new(1, cwd);
            storage.save(&session).unwrap();
            session.id
        });
        const DAY: u64 = 86_400_000;
        let record = |session: &str, day: u64, cost_usd| {
            let call = RequestUsage {
                model: "m".into(),
                provider: "p".into(),
                background: false,
                tokens_per_sec: None,
                cost_usd,
                usage: TokenUsage {
                    prompt_tokens: Some(10),
                    ..Default::default()
                },
            };
            let store = storage.store();
            store.record_usage(session, &call, day * DAY).unwrap();
        };
        record(&sessions[0], 4, None);
        record(&sessions[0], 5, None);
        record(&sessions[1], 5, Some(0.5));
        record("deleted", 5, None);

        let query = UsageQuery {
            since_ms: Some(5 * DAY),
            by: vec![UsageBy::Day, UsageBy::Project],
            ..UsageQuery::default()
        };
        let host = here(&dir.path().join("state"), None, Vec::new());
        let days = host.usage(&query).await.unwrap();
        let mut rows: Vec<_> = days
            .iter()
            .map(|it| {
                let project = it.project.as_ref().map(|project| project.name.as_str());
                (it.start_ms, project, it.total)
            })
            .collect();
        rows.sort_by_key(|row| row.1);
        let total = |calls, cost_usd| UsageTotal {
            calls,
            prompt_tokens: 10 * calls,
            cost_usd,
            ..UsageTotal::default()
        };
        let day = Some(5 * DAY);
        assert_eq!(
            rows,
            [
                (day, None, total(1, None)),
                (day, Some("repo"), total(2, Some(0.5)))
            ]
        );

        let everything = host.usage(&UsageQuery::default()).await.unwrap();
        assert_eq!(everything.len(), 1);
        assert_eq!(everything[0].total, total(4, Some(0.5)));
        assert_eq!(everything[0].start_ms, None);
    }
}
