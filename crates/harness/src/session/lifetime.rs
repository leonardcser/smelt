//! How long the session runs.

use std::time::{Duration, Instant};

use crate::lifecycle::exit::{ExitKind, ExitStatus};
use smelt_control::Afterwards;

use super::control::ExitIntent;
use super::handoff::HeldTurn;
use super::once::{Once, Report};
use super::Session;
use tokio::sync::mpsc::UnboundedSender;

/// What a session stays for.
pub enum Stay {
    /// The one message it starts with. The process around it hears what the
    /// session does.
    Once(UnboundedSender<Report>),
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

pub struct Lifetime {
    pub(super) once: Option<Once>,
    /// The message of the command line, until the session is open.
    pub(super) first_message: Option<String>,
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
        let mut lifetime = Self {
            once: None,
            first_message: None,
            background: false,
            idle_exit: None,
            idle_since: None,
            patience: FIRST_VIEWER,
            restart_after_step: false,
            held_turn: None,
        };
        match stay {
            Stay::Once(reports) => lifetime.once = Some(Once::new(reports)),
            Stay::Attended => {}
            Stay::Background(idle_exit) => {
                lifetime.background = true;
                lifetime.idle_exit = idle_exit;
            }
        }
        lifetime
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

impl Session {
    /// Whether nobody sees the session.
    fn unseen(&self) -> bool {
        self.clients.viewers.is_empty()
    }

    /// Whether the UI that started the session did not show it yet.
    pub(super) fn awaits_first_viewer(&self) -> bool {
        !self.lifetime.background && self.lifetime.once.is_none() && !self.clients.feed.told()
    }

    /// The user of a UI that showed the session left.
    pub(super) fn user_left(&mut self, then: Afterwards) {
        match then {
            Afterwards::Keep => self.lifetime.background = true,
            _ if !self.unseen() => {}
            Afterwards::End => self.request_quit(None),
            Afterwards::Finish if self.lifetime.background => {}
            Afterwards::Finish if self.works_alone() => self.lifetime.patience = LEFT_BEHIND,
            Afterwards::Finish => self.exit_as(ExitKind::Closed),
        }
    }

    /// The connection of a UI ended without a word.
    pub(super) fn viewer_lost(&mut self) {
        self.lifetime.patience = RECONNECT;
    }

    /// Show `session` in the UIs of this one, which stays only for what it has
    /// left to do.
    pub(super) fn send_viewers_to(&mut self, session: String) -> Result<(), String> {
        if self.clients.viewers.is_empty() {
            return Err("no UI shows this session".into());
        }
        self.clients.feed.send_to(session);
        self.lifetime.patience = LEFT_BEHIND;
        Ok(())
    }

    /// How long until the session has gone unused for too long, or `None`
    /// while something uses it. Ends a session that has.
    pub(super) fn idle_exit_delay(&mut self) -> Option<Duration> {
        if self.lifetime.first_message.is_some() {
            return None;
        }
        if let Some(once) = &self.lifetime.once {
            if once.runs_shell() || self.input_is_busy() {
                return None;
            }
            self.fail_once();
            return Some(Duration::ZERO);
        }
        if !self.unseen() {
            self.lifetime.idle_since = None;
            return None;
        }
        let background = self.lifetime.background;
        let (limit, works) = if background {
            let works = self.input_is_busy() || self.continuation_is_scheduled();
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
            self.exit_as(ExitKind::Closed);
            return Some(Duration::ZERO);
        }
        // What the session still waits for keeps it for another while. A
        // session that cannot be saved would never end otherwise.
        if self.check_no_work().is_ok() && self.exit_for_control(ExitIntent::Stop).is_ok() {
            return Some(Duration::ZERO);
        }
        Some(limit)
    }

    /// End a session that cannot do its work while nobody sees why. The
    /// starter of one in the background reads `reason`.
    pub(super) fn end_unseen(&mut self, reason: &str) {
        if self.lifetime.once.is_some() {
            self.fail_once();
        } else if self.unseen() && self.lifetime.background {
            self.request_quit(Some(ExitStatus::failure(format!("error: {reason}"))));
        }
    }
}
