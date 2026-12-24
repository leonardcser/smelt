//! Explicit workflow completion. A request applies when the work it belongs to
//! ends: the turn that spawned a smelt shell, or whatever an agent process that
//! outlives turns, such as Claude Code, works on, including a wake between turns.

#[cfg(unix)]
use crate::door::Door;
use protocol::event::CONTROL_TURN_ENV;
#[cfg(unix)]
use protocol::event::{CONTROL_SESSION_ENV, CONTROL_SOCKET_ENV};
use std::collections::HashMap;
use std::io;
#[cfg(unix)]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};

/// The work a completion request applies to once it ends.
#[derive(Clone, Copy, PartialEq)]
enum Scope {
    Turn(u64),
    /// An agent process working between turns.
    Native,
}

#[derive(Default)]
pub(crate) struct Completion {
    session: String,
    scope: Option<Scope>,
    requested: bool,
    completed: bool,
}

impl Completion {
    fn begin(session: &str, scope: Scope) -> Self {
        Self {
            session: session.into(),
            scope: Some(scope),
            ..Self::default()
        }
    }

    #[cfg(unix)]
    pub(crate) fn request(&mut self, session: &str, turn: Option<u64>) -> Result<(), String> {
        if self.session != session
            || self.scope.is_none()
            || turn.is_some_and(|turn| self.scope != Some(Scope::Turn(turn)))
        {
            return Err("completion request belongs to an inactive session or turn".into());
        }
        self.requested = true;
        Ok(())
    }
}

#[derive(Default)]
pub struct SessionControl {
    state: Arc<Mutex<Completion>>,
    #[cfg(unix)]
    door: OnceLock<Option<Door>>,
}

impl SessionControl {
    /// Failure disables this optional channel and is reported only on the first attempt.
    pub fn initialize(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            let mut error = None;
            self.door
                .get_or_init(|| match Door::open(Arc::clone(&self.state)) {
                    Ok(door) => Some(door),
                    Err(cause) => {
                        error = Some(cause);
                        None
                    }
                });
            if let Some(error) = error {
                return Err(error);
            }
        }
        Ok(())
    }

    /// The socket that commands of this session reach, unless it failed to open.
    #[cfg(unix)]
    pub(crate) fn door(&self) -> Option<&Door> {
        self.door.get()?.as_ref()
    }

    pub fn reset(&self) {
        *self.state.lock().unwrap() = Completion::default();
    }

    pub fn begin_turn(&self, session: &str, turn: u64) {
        *self.state.lock().unwrap() = Completion::begin(session, Scope::Turn(turn));
    }

    pub fn finish_turn(&self, session: &str, turn: u64, eligible: bool) -> Option<&'static str> {
        self.finish(session, Scope::Turn(turn), eligible)
    }

    /// The agent process works between turns; work already under way continues.
    pub fn begin_native_work(&self, session: &str) {
        let mut state = self.state.lock().unwrap();
        if state.session != session || state.scope.is_none() {
            *state = Completion::begin(session, Scope::Native);
        }
    }

    pub fn finish_native_work(&self, session: &str, eligible: bool) -> Option<&'static str> {
        self.finish(session, Scope::Native, eligible)
    }

    fn finish(&self, session: &str, scope: Scope, eligible: bool) -> Option<&'static str> {
        let mut state = self.state.lock().unwrap();
        if state.session != session || state.scope != Some(scope) {
            return None;
        }
        let rejected = state.requested && !eligible;
        state.completed = eligible && state.requested;
        state.requested = false;
        state.scope = None;
        rejected
            .then_some("session completion not applied: the work failed or more work is pending")
    }

    pub fn is_completed(&self, session: &str) -> bool {
        let state = self.state.lock().unwrap();
        state.session == session && state.completed
    }

    /// Captured before spawning, so a delayed shell cannot acquire a later turn's identity.
    pub fn shell_env(&self) -> HashMap<String, String> {
        self.identity()
            .map(|(mut env, turn)| {
                env.insert(CONTROL_TURN_ENV.into(), turn.to_string());
                env
            })
            .unwrap_or_default()
    }

    /// For an agent process that outlives turns. Its shells are scoped to the
    /// session, not a turn: they complete whichever turn is active when they run.
    pub fn agent_env(&self) -> HashMap<String, String> {
        self.identity().map(|(env, _)| env).unwrap_or_default()
    }

    /// The socket and session of the active turn, and that turn.
    fn identity(&self) -> Option<(HashMap<String, String>, u64)> {
        #[cfg(unix)]
        {
            let state = self.state.lock().unwrap();
            if let (Some(Scope::Turn(turn)), Some(door)) = (state.scope, self.door()) {
                let env = HashMap::from([
                    (
                        CONTROL_SOCKET_ENV.into(),
                        door.path().to_string_lossy().into_owned(),
                    ),
                    (CONTROL_SESSION_ENV.into(), state.session.clone()),
                ]);
                return Some((env, turn));
            }
        }
        None
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    async fn request_completion(
        socket: &str,
        session: &str,
        turn: Option<u64>,
    ) -> Result<(), smelt_control::SessionError> {
        smelt_control::door::complete(socket.as_ref(), session.into(), turn).await
    }

    #[tokio::test]
    async fn agent_env_completes_the_active_turn_of_its_session() {
        let control = SessionControl::default();
        control.initialize().unwrap();
        control.begin_turn("session-a", 1);
        let env = control.agent_env();
        assert!(!env.contains_key(CONTROL_TURN_ENV));
        assert_eq!(env[CONTROL_SESSION_ENV], "session-a");
        let socket = &env[CONTROL_SOCKET_ENV];
        assert!(request_completion(socket, "session-b", None).await.is_err());

        control.begin_turn("session-a", 2);
        request_completion(socket, "session-a", None).await.unwrap();
        assert!(control.finish_turn("session-a", 2, true).is_none());
        assert!(control.is_completed("session-a"));

        assert!(
            request_completion(socket, "session-a", None).await.is_err(),
            "no turn is active between turns"
        );
    }

    #[tokio::test]
    async fn completion_is_scoped_to_successful_turn() {
        let control = SessionControl::default();
        control.initialize().unwrap();
        control.begin_turn("session-a", 1);
        let env = control.shell_env();
        let socket = &env[CONTROL_SOCKET_ENV];
        assert!(request_completion(socket, "session-b", Some(1))
            .await
            .is_err());
        assert!(request_completion(socket, "session-a", Some(2))
            .await
            .is_err());
        request_completion(socket, "session-a", Some(1))
            .await
            .unwrap();
        request_completion(socket, "session-a", Some(1))
            .await
            .unwrap();
        assert!(!control.is_completed("session-a"));
        assert!(control.finish_turn("session-a", 1, true).is_none());
        assert!(control.is_completed("session-a"));
        assert!(!control.is_completed("session-b"));
        assert!(request_completion(socket, "session-a", Some(1))
            .await
            .is_err());
        control.begin_turn("session-a", 2);
        assert!(!control.is_completed("session-a"));
        request_completion(socket, "session-a", Some(2))
            .await
            .unwrap();
        assert!(control.finish_turn("session-a", 2, false).is_some());
        assert!(control.finish_turn("session-a", 2, false).is_none());
        assert!(!control.is_completed("session-a"));
        control.begin_turn("session-b", 1);
        assert!(request_completion(socket, "session-a", Some(2))
            .await
            .is_err());
    }

    #[test]
    fn unavailable_control_channel_does_not_supply_shell_identity() {
        let control = SessionControl::default();
        assert!(
            control.initialize().is_err(),
            "no async runtime is available"
        );
        control.begin_turn("session", 1);
        assert!(control.shell_env().is_empty());
        assert!(
            control.initialize().is_ok(),
            "report startup failure only once"
        );
    }

    #[tokio::test]
    async fn reset_invalidates_pending_and_completed_work() {
        let control = SessionControl::default();
        control.initialize().unwrap();
        for eligible in [false, true] {
            control.begin_turn("session", 1);
            let env = control.shell_env();
            request_completion(&env[CONTROL_SOCKET_ENV], "session", Some(1))
                .await
                .unwrap();
            if eligible {
                assert!(control.finish_turn("session", 1, true).is_none());
                assert!(control.is_completed("session"));
            }
            control.reset();
            assert!(control.shell_env().is_empty());
            assert!(!control.is_completed("session"));
            assert!(
                request_completion(&env[CONTROL_SOCKET_ENV], "session", Some(1))
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn endpoint_is_private_and_removed_on_drop() {
        use std::os::unix::fs::PermissionsExt;
        let control = SessionControl::default();
        control.initialize().unwrap();
        control.begin_turn("session", 1);
        let env = control.shell_env();
        let path = std::path::Path::new(&env[CONTROL_SOCKET_ENV]);
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        drop(control);
        assert!(!path.exists());
    }
}
