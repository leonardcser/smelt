//! How long a session runs that UIs elsewhere show.

use std::time::{Duration, Instant};

use smelt_control::Afterwards;
use smelt_harness::session_host::{operations::ExitIntent, SessionFrontend};

use super::handoff::HeldTurn;
use super::TuiApp;

/// What a session without a terminal of its own stays for.
#[derive(Clone, Copy, Debug)]
pub enum Stay {
    /// The user of the UI that started it, and what that user left it to do.
    Attended,
    /// Anyone. It ends once it went unused for this long, if at all.
    Background(Option<Duration>),
}

/// How long an attended session waits for the UI that started it.
const FIRST_VIEWER: Duration = Duration::from_secs(60);
/// How long it waits for one that lost its connection.
const RECONNECT: Duration = Duration::from_secs(10);
/// How long it stays once its user left and it has nothing left to do, so that
/// what follows the end of a turn still starts.
const LEFT_BEHIND: Duration = Duration::from_secs(1);

pub(crate) struct Lifetime {
    background: bool,
    idle_exit: Option<Duration>,
    idle_since: Option<Instant>,
    /// How long an attended session waits for a UI.
    patience: Duration,
    /// A restart waits until the running turn can go on in another process.
    pub(super) restart_after_step: bool,
    /// The turn that the previous process of the session left for this one.
    pub(super) held_turn: Option<HeldTurn>,
}

impl Default for Lifetime {
    fn default() -> Self {
        Stay::Attended.into()
    }
}

impl From<Stay> for Lifetime {
    fn from(stay: Stay) -> Self {
        let (background, idle_exit) = match stay {
            Stay::Attended => (false, None),
            Stay::Background(idle_exit) => (true, idle_exit),
        };
        Self {
            background,
            idle_exit,
            idle_since: None,
            patience: FIRST_VIEWER,
            restart_after_step: false,
            held_turn: None,
        }
    }
}

impl Lifetime {
    pub(super) fn background(&self) -> bool {
        self.background
    }

    pub(super) fn keep_in_background(&mut self) {
        self.background = true;
    }
}

impl TuiApp {
    /// Whether nobody sees the session.
    fn unseen(&self) -> bool {
        !self.screen.visible() && self.conversation.runtime.viewers.is_empty()
    }

    /// Whether the UI that started the session did not show it yet.
    pub(super) fn awaits_first_viewer(&self) -> bool {
        self.lua.core_shared().frontend() == smelt_core::FrontendKind::Session
            && !self.lifetime.background
            && !self.conversation.runtime.feed.told()
    }

    /// Whether the agent works, or will go on, without the user.
    fn works_alone(&self) -> bool {
        self.runs_session() && self.agent_status() == "working"
    }

    /// The terminal of this process closed. A session elsewhere goes on while
    /// it has something to do.
    pub(super) fn terminal_closed(&mut self) {
        self.exit_as(super::exit::ExitKind::Closed);
    }

    /// The user of a UI that showed the session left.
    pub(super) fn user_left(&mut self, then: Afterwards) {
        match then {
            Afterwards::Keep => self.lifetime.background = true,
            _ if !self.unseen() => {}
            Afterwards::End => self.request_quit(None),
            Afterwards::Finish if self.lifetime.background => {}
            Afterwards::Finish if self.works_alone() => self.lifetime.patience = LEFT_BEHIND,
            Afterwards::Finish => self.exit_as(super::exit::ExitKind::Closed),
        }
    }

    /// The connection of a UI ended without a word.
    pub(super) fn viewer_lost(&mut self) {
        self.lifetime.patience = RECONNECT;
    }

    /// Show `session` in the UIs of this one, which stays only for what it has
    /// left to do.
    pub(super) fn send_viewers_to(&mut self, session: String) -> Result<(), String> {
        if self.screen.visible() || self.conversation.runtime.viewers.is_empty() {
            return Err("no UI shows this session from elsewhere".into());
        }
        self.conversation.runtime.feed.send_to(session);
        self.lifetime.patience = LEFT_BEHIND;
        Ok(())
    }

    /// How long until the session has gone unused for too long, or `None`
    /// while something uses it. Ends a session that has.
    pub(super) fn idle_exit_delay(&mut self) -> Option<Duration> {
        if !self.unseen() {
            self.lifetime.idle_since = None;
            return None;
        }
        let background = self.lifetime.background;
        let (limit, works) = if background {
            let works = self.prompt_input_is_busy() || self.continuation_is_scheduled();
            (self.lifetime.idle_exit?, works)
        } else {
            // Nobody is expected back to answer what it asks.
            (self.lifetime.patience, self.works_alone())
        };
        if works {
            self.lifetime.idle_since = None;
            return None;
        }
        let now = self.core.clock.instant_now();
        let since = *self.lifetime.idle_since.get_or_insert(now);
        let left = (since + limit).saturating_duration_since(now);
        if !left.is_zero() {
            return Some(left);
        }
        self.lifetime.idle_since = None;
        if !background {
            self.exit_as(super::exit::ExitKind::Closed);
            return Some(Duration::ZERO);
        }
        // What the session still waits for keeps it for another while. A
        // session that cannot be saved would never end otherwise.
        if self.check_no_work().is_ok() && self.exit_for_control(ExitIntent::Stop).is_ok() {
            return Some(Duration::ZERO);
        }
        Some(limit)
    }

    /// End a session in the background that cannot do its work while nobody
    /// sees why. Its starter reads `reason`.
    pub(super) fn end_unseen(&mut self, reason: &str) {
        if self.unseen() && self.lifetime.background {
            self.request_quit(Some(super::QuitExit {
                code: 1,
                message: Some(format!("error: {reason}")),
            }));
        }
    }
}
