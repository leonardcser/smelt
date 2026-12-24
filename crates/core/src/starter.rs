//! Starts sessions for this one, never with more access than it has.
use crate::modes::Modes;
use crate::permissions::{Access, Intent, PathRules};
use smelt_control::{Host, SessionError, Start, Started};
use smelt_paths::path::resolve_from;
use smelt_session::SessionStorage;
use std::path::PathBuf;

/// A session and what it may do, as it was when a task of it asked.
#[derive(Clone)]
pub struct Starter {
    pub session: String,
    pub cwd: PathBuf,
    pub home: PathBuf,
    pub mode: String,
    pub modes: Modes,
    /// The most that a session it starts may do.
    pub access: Access,
    pub rules: PathRules,
    /// This machine.
    pub host: Host,
    pub storage: SessionStorage,
}

impl Starter {
    /// Another session, as this one reaches it.
    #[cfg(unix)]
    pub fn client(&self, address: &str) -> smelt_control::Client {
        self.host.session(address).from_session(&self.session)
    }

    pub async fn start(&self, mut start: Start) -> Result<Started, SessionError> {
        start.started_by = Some(self.session.clone());
        if let Some(name) = start.take_host()? {
            // Only the config over there knows its paths. A mode means there
            // what it means here.
            self.allow_mode(start.mode.get_or_insert_with(|| self.mode.clone()))?;
            return self.host.host(&name).start(start).await;
        }
        // A running session is as open to this one as any other. Only a
        // process that it starts may not exceed its access.
        if let Some(selector) = &start.resume {
            start.resume = Some(self.host.find(selector).await?.session().to_owned());
        }
        let known = start.resume.clone().or_else(|| start.keyed_session());
        let running = match known {
            Some(id) => self.host.list().await?.session(&id)?.is_some(),
            None => false,
        };
        if !running {
            let starter = self.clone();
            start = tokio::task::spawn_blocking(move || starter.confine(start))
                .await
                .map_err(|error| error.to_string())??;
        }
        self.host.start(start).await
    }

    /// Fills in what defaults to this session's own, and refuses the rest.
    fn confine(&self, mut start: Start) -> Result<Start, String> {
        let saved = match (&start.resume, start.keyed_session()) {
            (Some(id), _) => Some(self.storage.load_state(id).map_err(|e| e.to_string())?),
            (None, Some(id)) => self.storage.load_state(&id).ok(),
            (None, None) => None,
        };
        if start.resume.is_none() {
            let cwd = start.cwd.take().unwrap_or_default();
            start.cwd = Some(resolve_from(cwd, &self.cwd, &self.home));
        }
        // Every root it works in: its directory and the projects attached to it.
        let roots = match saved {
            Some(saved) => {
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

    /// Whether a session in `mode` that works in `roots` of this machine stays
    /// within its access.
    pub fn allow(&self, mode: &str, roots: &[PathBuf]) -> Result<(), String> {
        // They become its workspace, which `write` may change.
        let intent = match self.allow_mode(mode)? {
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

    /// The access of `mode`, unless it is more than its own.
    pub fn allow_mode(&self, mode: &str) -> Result<Access, String> {
        let wanted = self.modes.get(mode).map(|mode| mode.access);
        let wanted = wanted.ok_or_else(|| format!("unknown mode '{mode}'"))?;
        if wanted > self.access {
            return Err(format!("mode '{mode}' has more access than this session"));
        }
        Ok(wanted)
    }
}
