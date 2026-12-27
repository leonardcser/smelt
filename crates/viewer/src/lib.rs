//! What a UI knows of the session that it shows.
//!
//! The session runs in another process, maybe on another machine, and sends what
//! it shows as data. A [`Viewer`] connects to it, starts it if it has to, keeps
//! what it said, and shows what the user did until the session says so itself.
//! Nothing here draws or depends on where the session runs, so a UI of any kind
//! can be built on it: it awaits [`Viewer::news`], gives updates to
//! [`Viewer::show`], and draws what those changed.

mod asks;
mod line;
mod news;
mod next;
mod pages;
mod status;

pub use asks::{Asks, NewAsk, Shown};
pub use line::Opening;
#[cfg(feature = "harness")]
pub use line::{Show, Wanted};
pub use news::{Changes, News, Opened};
pub use next::{Next, SessionFlags};
pub use pages::PLENTY_BYTES;

use line::Line;
use next::Carried;
use pages::Left;
use protocol::feed::{self, Update};
use smelt_control::{Afterwards, Client, FollowHandle, Queued, SessionChange, Snapshot, Work};
use smelt_core::host::{EngineState, SessionInfo};
use smelt_kernel::queue::QueueStage;
use smelt_transcript::feed::Replica;
use smelt_transcript::transcript_model::BlockHistory;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// How often the session hears that the user is still active here.
const PRESENT_AGAIN: Duration = Duration::from_secs(1);

/// The session that this UI shows.
pub struct Viewer {
    client: Client,
    line: Line,
    flags: SessionFlags,
    known: Known,
    /// The last session that told its name.
    opened: Option<String>,
    /// The projects that this UI took from the session.
    projects: Vec<String>,
    /// Changes with what waits in the session.
    queue_revision: u64,
}

/// What the UI knows of the session it shows, and asked it for. Another session
/// starts without any of it.
#[derive(Default)]
struct Known {
    /// How a new session starts, until it says so itself.
    carried: Option<Carried>,
    /// When the session last heard what the user does here.
    presented: Option<Instant>,
    /// When the session last crashed.
    crashed: Option<Instant>,
    /// The session restarts, and this UI after it.
    restarts: bool,
    replica: Replica,
    /// What was left when entries were last forgotten.
    left: Left,
    /// The agent whose transcript this UI shows too.
    agent: Option<(String, Replica)>,
    status: status::Status,
    info: Option<SessionInfo>,
    turn: EngineState,
    work: Work,
    /// When `work` arrived.
    work_at: Option<Instant>,
    /// The entries that were asked for last, until they arrive.
    wanted: Option<feed::Wanted>,
    /// The ones that the session can't read now, or no longer has. The next page
    /// tells that this may have changed.
    unread: Vec<feed::Wanted>,
    /// Whether the session is known to have pages of any place.
    // COMPAT(feed-page): a session of 0.12 only has the ones before an entry.
    goes_to_places: bool,
    /// The directory that this UI took from the session.
    cwd: Option<String>,
    /// The commands that the session runs for its UIs.
    commands: serde_json::Value,
    /// The requests of the session, by ID.
    asked: HashMap<String, Shown>,
    /// What waits in the session, which starts it itself.
    queued: Vec<Queued>,
}

impl Viewer {
    /// Shows the session of `client`, beside others if it is a `preview`. The
    /// sessions that this UI starts get `flags`.
    pub fn new(client: Client, opening: Opening, flags: SessionFlags, preview: bool) -> Self {
        let (viewer, wants) = Self::showing(client, opening, flags, preview);
        tokio::spawn(line::follow(viewer.line.ui.id.clone(), wants));
        viewer
    }

    /// The same without anyone who shows it, until a test does.
    #[cfg(feature = "harness")]
    pub fn linked(client: Client) -> (Self, mpsc::UnboundedReceiver<line::Wanted>) {
        Self::showing(client, Opening::Runs, SessionFlags::default(), false)
    }

    fn showing(
        client: Client,
        opening: Opening,
        flags: SessionFlags,
        preview: bool,
    ) -> (Self, mpsc::UnboundedReceiver<line::Wanted>) {
        let client = client.as_user();
        let (line, wants) = Line::new(&client, opening, preview);
        let viewer = Self {
            client,
            line,
            flags,
            known: Known::default(),
            opened: None,
            projects: Vec::new(),
            queue_revision: 0,
        };
        (viewer, wants)
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Whether this UI shows the session beside others.
    pub fn previews(&self) -> bool {
        self.line.ui.preview
    }

    /// Has `change` change the status, which knows some of what is queued.
    fn change_status<T>(&mut self, change: impl FnOnce(&mut status::Status) -> T) -> T {
        let status = &mut self.known.status;
        let queued = status.queued().count();
        let changed = change(status);
        if status.queued().count() != queued {
            self.queue_revision += 1;
        }
        changed
    }

    /// The ID of the session.
    pub fn session_id(&self) -> &str {
        match self.status() {
            Some(status) => &status.report.session.id,
            None => self.client.session(),
        }
    }

    /// The address that shows the session from this machine.
    pub fn address(&self) -> String {
        self.client.address()
    }

    /// The directory that the session works in, on its machine.
    pub fn cwd(&self) -> Option<&str> {
        match self.status() {
            Some(status) => Some(&status.report.workspace.cwd),
            None => Some(&self.known.carried.as_ref()?.cwd),
        }
    }

    /// Whether the session can be shown again once it ended.
    pub fn is_saved(&self) -> bool {
        self.known.info.as_ref().is_none_or(|info| !info.ephemeral)
    }

    pub fn status(&self) -> Option<&Snapshot> {
        self.known.status.said()
    }

    /// What the user changed and no update shows yet.
    pub fn changes(&self) -> Vec<SessionChange> {
        self.known.status.changes().cloned().collect()
    }

    pub fn queue_revision(&self) -> u64 {
        self.queue_revision
    }

    /// What waits in the session, in the order in which it runs, with what the
    /// user sent since it said so.
    pub fn queued(&self) -> Vec<Queued> {
        let mut queued = self.known.queued.clone();
        for sent in self.known.status.queued() {
            let steers = sent.stage == QueueStage::Request.as_str();
            // One for the next request goes before those for the next turn.
            let at = match steers {
                true => queued.iter().rposition(|it| it.stage == sent.stage),
                false => queued.len().checked_sub(1),
            };
            queued.insert(at.map_or(0, |last| last + 1), sent.clone());
        }
        queued
    }

    /// What the session does. A message that starts a turn counts as soon as the
    /// user sent it.
    pub fn work(&self, now: Instant) -> Work {
        let mut work = self.known.work.clone();
        if !work.running && self.works() {
            return Work {
                state: "working".into(),
                running: true,
                ..Work::default()
            };
        }
        let passed = self
            .known
            .work_at
            .map_or(0, |at| now.saturating_duration_since(at).as_millis() as u64);
        if work.running {
            work.elapsed_ms += passed;
        }
        if let Some(retry) = &mut work.retry {
            retry.remaining_ms = retry.remaining_ms.saturating_sub(passed);
        }
        if let Some(foreground) = &mut work.foreground {
            foreground.waited_ms += passed;
        }
        work
    }

    /// Whether the session runs on this machine.
    pub fn is_here(&self) -> bool {
        self.client().host().is_here()
    }

    /// The machine of the session, if not this one.
    pub fn host(&self) -> Option<String> {
        self.client().host().name()
    }

    pub fn engine_state(&self) -> EngineState {
        EngineState {
            turn_active: self.known.turn.turn_active || self.known.status.has_message(),
            ..self.known.turn.clone()
        }
    }

    /// Tells the session what the user does in this UI: whether they look at it,
    /// when they last did something, and what they would lose with it.
    pub fn present(
        &mut self,
        focused: bool,
        holds: Option<String>,
        last_input: Instant,
        now: Instant,
    ) {
        let presented = self.known.presented;
        let used = presented.is_none_or(|presented| last_input > presented + PRESENT_AGAIN);
        let ui = &mut self.line.ui;
        if used || ui.focused != focused || ui.holds != holds {
            (ui.focused, ui.holds) = (focused, holds);
            self.known.presented = Some(now);
            self.line.session.present(ui.clone());
        }
    }

    /// Tells the session that this UI is gone, and waits until it ended if it
    /// does `then`.
    pub async fn leave(&mut self, then: Option<Afterwards>) {
        self.line.leave(then).await;
    }

    /// What reaches the session.
    pub fn session(&self) -> &FollowHandle {
        &self.line.session
    }

    /// Whether the session showed something of itself.
    pub fn has_started(&self) -> bool {
        self.known.replica.has_started()
    }

    /// Lets the time pass that the session does not tell.
    pub fn pass_time(&mut self, history: &mut BlockHistory, now: Instant) {
        self.known.replica.pass_time(history, now);
    }

    /// Has the session send the transcript of `agent` too, and of no other.
    pub fn watch_agent(&mut self, agent: Option<&str>) {
        let watched = self.known.agent.as_ref();
        if watched.map(|(session, _)| session.as_str()) != agent {
            self.known.agent = agent.map(|session| (session.to_owned(), Replica::default()));
            self.line.session.watch_agent(agent.map(str::to_owned));
        }
    }

    /// The agent whose transcript this UI shows too, and what it knows of it.
    pub fn agent_mut(&mut self) -> Option<(&str, &mut Replica)> {
        let (session, replica) = self.known.agent.as_mut()?;
        Some((session, replica))
    }

    /// Asks for all of the watched agent's transcript again.
    pub fn restart_agent(&self) {
        let agent = self.known.agent.as_ref();
        let agent = agent.map(|(session, _)| session.clone());
        self.line.session.watch_agent(agent);
    }

    /// Whether the session works, or will once it has a message that starts a
    /// turn.
    pub fn works(&self) -> bool {
        self.known.work.running || self.known.status.starts_turn()
    }

    /// Whether anything waits in the queue of the session.
    pub fn has_queued(&self) -> bool {
        !self.known.queued.is_empty() || self.known.status.has_queued()
    }

    pub fn info(&self) -> Option<&SessionInfo> {
        self.known.info.as_ref()
    }

    /// The commands that the session runs for its UIs.
    pub fn commands(&self) -> &serde_json::Value {
        &self.known.commands
    }

    /// Asks the session for everything again.
    #[cfg(feature = "harness")]
    pub fn start_over(&self) {
        self.line.session.start_over();
    }
}

/// The part `name` of `update`, if it has one that this version understands.
pub fn part<T: serde::de::DeserializeOwned>(update: &Update, name: &str) -> Option<T> {
    T::deserialize(update.parts.get(name)?).ok()
}
