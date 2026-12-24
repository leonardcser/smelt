//! Starts sessions for this one, never with more access than it has.
use crate::modes::Modes;
use crate::permissions::{Access, Intent, PathRules};
#[cfg(unix)]
use smelt_control::Client;
use smelt_control::{running, Launcher, SessionError, Start, Started};
use smelt_session::SessionStorage;
use std::path::PathBuf;

/// A session and what it may do, as it was when a task of it asked.
#[derive(Clone)]
pub struct Starter {
    pub session: String,
    pub cwd: PathBuf,
    pub mode: String,
    pub modes: Modes,
    /// The most that a session it starts may do.
    pub access: Access,
    pub rules: PathRules,
    pub launcher: Result<Launcher, String>,
    pub storage: SessionStorage,
}

impl Starter {
    /// Another session, as this one reaches it.
    #[cfg(unix)]
    pub fn client(&self, session: impl Into<String>) -> Client {
        crate::sessions::client(session, &self.storage).from_session(&self.session)
    }

    pub async fn start(&self, mut start: Start) -> Result<Started, SessionError> {
        start.started_by = Some(self.session.clone());
        let launcher = self.launcher.clone()?;
        // A running session is as open to this one as any other. Only a
        // process that it starts may not exceed its access.
        let known = start.resume.clone().or_else(|| start.keyed_session());
        if known
            .map(|id| running(&id))
            .transpose()?
            .flatten()
            .is_none()
        {
            let starter = self.clone();
            start = tokio::task::spawn_blocking(move || starter.confine(start))
                .await
                .map_err(|error| error.to_string())??;
        }
        launcher.start(start).await
    }

    /// Fills in what defaults to this session's own, and refuses the rest.
    fn confine(&self, mut start: Start) -> Result<Start, String> {
        let saved = match (&start.resume, start.keyed_session()) {
            (Some(id), _) => Some(self.storage.load_state(id).map_err(|e| e.to_string())?),
            (None, Some(id)) => self.storage.load_state(&id).ok(),
            (None, None) => None,
        };
        if start.resume.is_none() {
            let cwd = start.cwd.as_ref();
            start.cwd = Some(cwd.map_or_else(|| self.cwd.clone(), |cwd| self.cwd.join(cwd)));
        }
        // Every root it works in: its directory and the projects attached to it.
        let roots = match saved {
            Some(saved) => {
                if start.resume.is_some() {
                    start.resume = Some(saved.id);
                }
                let cwd = saved.cwd.unwrap_or_default();
                let projects = saved.projects.into_iter();
                projects.chain([cwd]).map(PathBuf::from).collect()
            }
            None => start.cwd.clone().into_iter().collect::<Vec<_>>(),
        };
        // A saved session would otherwise return in the mode it was left in.
        let mode = start.mode.get_or_insert_with(|| self.mode.clone());
        self.allow(mode, &roots)?;
        Ok(start)
    }

    /// Whether a session in `mode` that works in `roots` stays within its
    /// access.
    pub fn allow(&self, mode: &str, roots: &[PathBuf]) -> Result<(), String> {
        let wanted = self.modes.get(mode).map(|mode| mode.access);
        let wanted = wanted.ok_or_else(|| format!("unknown mode '{mode}'"))?;
        if wanted > self.access {
            return Err(format!("mode '{mode}' has more access than this session"));
        }
        // They become its workspace, which `write` may change.
        let intent = match wanted {
            Access::Read => Intent::Read,
            _ => Intent::Navigate,
        };
        let allowed = |root: &&PathBuf| {
            let need = self.rules.need(root, intent);
            need.is_some_and(|need| need <= self.access)
        };
        match roots.iter().find(|root| !allowed(root)) {
            Some(root) => Err(format!("this session may not work in {}", root.display())),
            None => Ok(()),
        }
    }
}
