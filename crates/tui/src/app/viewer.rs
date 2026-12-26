//! Showing a session that another process runs.
//!
//! The session sends what it shows as data. The viewer keeps a copy of it and
//! draws that with its own config, so nothing here depends on where the
//! session runs.

mod asks;
mod line;
mod session;
mod status;
mod typing;

pub use line::Opening;
#[cfg(any(test, feature = "harness"))]
pub(crate) use line::Show;
pub(crate) use line::Wanted;
pub(crate) use session::ViewerAccess;

use super::session_preview::SessionPreview;
use super::transcript::TranscriptNavigationDirection;
use super::transcript_seek::{Needs, Side};
use super::{NotificationOperation, QueueStage, Role, TuiApp};
use crate::commands::CommandSource;
use crate::input::PromptCut;
use line::Line;
use protocol::ask::Ask;
use protocol::feed::{self, AgentUpdate, Desync, Earlier, Ended, Event, Moved, Place, Update};
use protocol::{AgentMode, ReasoningEffort};
use smelt_control::wire::Operation;
use smelt_control::{
    Acted, Action, Afterwards, Client, ControlError, Followed, ModelInfo, Prompt, Queued,
    SessionChange, SessionError, Snapshot, Start, Work,
};
use smelt_core::host::{EngineState, SessionInfo, SessionStatus};
use smelt_core::messages::{MessageKind, Notice};
use smelt_core::part::Part;
use smelt_core::projects::SavedProjects;
use smelt_core::{ActiveModel, ModelAvailability};
use smelt_edit::{tail_scroll_top, AttachedText, RowIndex};
use smelt_harness::lifecycle::exit::{ExitKind, ExitStatus};
use smelt_harness::session::typed;
use smelt_transcript::feed::Replica;
use smelt_transcript::transcript_model::{BlockHistory, BlockId};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// How many screens of the transcript are left above or below the viewport when
/// the viewer asks for the entries that come next.
pub(super) const FETCH_AHEAD: u64 = 10;

/// Above this many bytes of entries, the viewer has plenty.
const PLENTY_BYTES: usize = 768 * 1024;
/// How many bytes of entries are left when the viewer forgets some. The session
/// has the rest.
const KNOWN_BYTES: usize = 1024 * 1024;
/// How many more come before it does so again.
const GROWTH_BYTES: usize = 256 * 1024;

/// How close the view gets to the end of `rows` known rows before a viewer with
/// plenty of entries asks for more. Few rows may show many bytes, and then it
/// keeps fewer of them ready.
fn close_rows(screen: RowIndex, rows: RowIndex) -> RowIndex {
    (screen * FETCH_AHEAD).min(rows / 8).max(screen * 2)
}

/// How often the session hears that the user is still active here.
const PRESENT_AGAIN: Duration = Duration::from_secs(1);

/// A session that crashed runs again, but not if it did so this recently.
const CRASH_LOOP: Duration = Duration::from_secs(10);

/// The launch flags for the sessions that a UI starts.
#[derive(Clone, Default)]
pub struct SessionFlags {
    pub all: Vec<OsString>,
    /// Only for new ones. A saved one knows itself what these choose.
    pub new: Vec<OsString>,
}

impl SessionFlags {
    pub fn for_new(&self) -> Vec<OsString> {
        [&self.all[..], &self.new[..]].concat()
    }
}

/// News about the session, or from it.
#[derive(Debug)]
pub(crate) enum News {
    Followed(Followed),
    /// Nobody runs the session any more, or it cannot be shown. If it never
    /// was, the user came from the one of `before`.
    Gone {
        error: Option<SessionError>,
        before: Option<Client>,
    },
    /// The session did what the user asked for.
    Acted {
        key: String,
        acted: Acted,
    },
    /// It did not. `prompt` goes back to the user.
    Failed {
        key: String,
        action: &'static str,
        error: SessionError,
        prompt: Option<Prompt>,
    },
    /// The projects of the session, whose roots are `roots`.
    Projects {
        roots: Vec<String>,
        projects: SavedProjects,
    },
    /// The answer to a request of the session did not arrive.
    Unanswered {
        key: String,
        request: String,
        error: SessionError,
    },
}

/// What the user takes along from the session before into a new one.
struct Carried {
    cwd: String,
    status: SessionStatus,
}

/// Whether `page` tells that there is no such place.
fn is_gone(page: &feed::Page) -> bool {
    matches!(page.wanted, feed::Wanted::At { .. })
        && page.first.is_none()
        && page.entries.is_empty()
}

/// The session that this UI shows.
pub struct Viewer {
    client: Client,
    line: Line,
    flags: SessionFlags,
    known: Known,
    /// The session that Lua knows of.
    announced: Option<String>,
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
    /// How many bytes of entries were left when some were last forgotten.
    left_bytes: usize,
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
    asked: HashMap<String, asks::Shown>,
    /// What waits in the session, which starts it itself.
    queued: Vec<Queued>,
}

impl Viewer {
    /// The first entry in `history`, while entries from before it can be read.
    pub(super) fn earliest(&self, history: &BlockHistory) -> Option<u64> {
        let first = self.known.replica.earliest(history)?;
        self.can_read(feed::Wanted::before(first)).then_some(first)
    }

    /// The last entry in `history`, while entries from after it can be read.
    pub(super) fn latest(&self, history: &BlockHistory) -> Option<u64> {
        let after = self.known.replica.latest(history)?;
        self.can_read(feed::Wanted::After { after })
            .then_some(after)
    }

    /// Whether the session can be asked for the entries at any place.
    pub(super) fn goes_to_places(&self) -> bool {
        self.known.goes_to_places
    }

    /// Whether the entries at `place` can be read.
    pub(super) fn reads(&self, place: Place) -> bool {
        self.can_read(feed::Wanted::At { at: place })
    }

    /// Whether the entries at `place` are on their way.
    pub(super) fn awaits(&self, place: Place) -> bool {
        self.known.wanted == Some(feed::Wanted::At { at: place })
    }

    fn can_read(&self, wanted: feed::Wanted) -> bool {
        let mut unread = self.known.unread.iter();
        !unread.any(|unread| unread.answers(&wanted))
    }

    /// Saved entries of the whole transcript.
    pub(super) fn records(&self) -> u64 {
        self.known.replica.records()
    }

    /// Takes from `update` which of the wanted entries it answers.
    fn hear_of_pages(&mut self, update: &Update) {
        let known = &mut self.known;
        if update.reset {
            known.wanted = None;
            known.unread.clear();
        }
        if let Some(page) = &update.page {
            known.goes_to_places |= page.first.is_some();
            known.wanted.take_if(|wanted| page.wanted.answers(wanted));
            known.unread.clear();
            if is_gone(page) {
                known.unread.push(page.wanted);
            }
        }
        if update.unread {
            known.unread.extend(known.wanted.take());
        }
    }

    /// The last message of the user before the known entries, if it is known.
    pub(super) fn prompt(&self) -> Option<&protocol::feed::Prompt> {
        self.known.replica.prompt()
    }

    /// Has this UI keep every entry that it gets.
    #[cfg(any(test, feature = "harness"))]
    pub(super) fn keep_every_entry(&mut self) {
        self.known.left_bytes = usize::MAX - GROWTH_BYTES;
    }

    /// Asks the session for the entries `wanted`.
    pub(super) fn ask_for(&mut self, wanted: feed::Wanted) {
        self.known.wanted = Some(wanted);
        self.line.session.fetch(wanted);
    }

    /// Shows the session of `client`, beside others if it is a `preview`. The
    /// sessions that this UI starts get `flags`.
    pub fn new(client: Client, opening: Opening, flags: SessionFlags, preview: bool) -> Self {
        let (viewer, wants) = Self::showing(client, opening, flags, preview);
        tokio::spawn(line::follow(viewer.line.ui.id.clone(), wants));
        viewer
    }

    /// The same without anyone who shows it, until a test does.
    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn linked(client: Client) -> (Self, mpsc::UnboundedReceiver<Wanted>) {
        Self::showing(client, Opening::Runs, SessionFlags::default(), false)
    }

    fn showing(
        client: Client,
        opening: Opening,
        flags: SessionFlags,
        preview: bool,
    ) -> (Self, mpsc::UnboundedReceiver<Wanted>) {
        let client = client.as_user();
        let (line, wants) = Line::new(&client, opening, preview);
        let viewer = Self {
            client,
            line,
            flags,
            known: Known::default(),
            announced: None,
            projects: Vec::new(),
            queue_revision: 0,
        };
        (viewer, wants)
    }

    /// News that the viewer has now.
    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn take_news(&mut self) -> Option<News> {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};
        let mut context = Context::from_waker(Waker::noop());
        let news = std::pin::pin!(tokio::task::unconstrained(self.news()));
        match news.poll(&mut context) {
            Poll::Ready(news) => Some(news),
            Poll::Pending => None,
        }
    }

    /// Shows the session of `client` from now on, which this UI knows nothing
    /// of yet. What was sent before still gets its answer.
    fn move_to(&mut self, client: Client, opening: Opening, leaves: Option<Afterwards>) {
        self.client = client.as_user();
        self.line.show(&self.client, opening, leaves);
        self.known = Known::default();
        self.queue_revision += 1;
    }

    /// How to run the saved `session`. A preview runs it in the background, so it
    /// stays while its user looks at others.
    fn opens_saved(&self, session: &str) -> Opening {
        match self.previews() {
            true => Opening::Start(Box::new(Start {
                resume: Some(session.to_owned()),
                ..Start::default()
            })),
            false => Opening::Saved {
                flags: self.flags.all.clone(),
            },
        }
    }

    /// How to start a new session with a `key`, and the client for it. It stays
    /// like a saved one.
    fn opens_new(&self, key: String, cwd: Option<PathBuf>) -> (Client, Opening) {
        let host = self.client.host();
        if self.previews() {
            let start = Start {
                key: Some(key),
                cwd,
                ..Start::default()
            };
            let session = start.keyed_session().expect("it has a key");
            return (host.session(&session), Opening::Start(Box::new(start)));
        }
        let client = host.new_session(&key);
        let flags = self.flags.for_new();
        (client, Opening::New { key, flags, cwd })
    }

    /// The address of `session`, as the shown one names it, if that is on
    /// another machine than the shown one.
    fn on_other_machine(&self, session: &str) -> Option<String> {
        let next = self.client().host().session(session);
        (next.host().name() != self.host()).then(|| next.address())
    }

    /// What the session is like without what waits for it, once anything tells.
    fn known_status(&self) -> Option<SessionStatus> {
        match self.status() {
            Some(status) => Some(status_of(status)),
            None => Some(self.known.carried.as_ref()?.status.clone()),
        }
    }

    /// Runs the session again after its process was lost, or ended while this UI
    /// could not reach it. Returns whether that makes sense, which it does not
    /// if nothing of it is saved.
    fn revive(&mut self, now: Instant) -> bool {
        let before = self.known.crashed.replace(now);
        let loops = before.is_some_and(|at| now.saturating_duration_since(at) < CRASH_LOOP);
        if !self.is_saved() || loops || self.previews() {
            return false;
        }
        self.known.agent = None;
        self.known.restarts = false;
        let opening = Opening::Saved {
            flags: self.flags.all.clone(),
        };
        self.line.show(&self.client, opening, None);
        true
    }

    pub(super) fn client(&self) -> &Client {
        &self.client
    }

    /// Whether this UI shows the session beside others.
    pub(super) fn previews(&self) -> bool {
        self.line.ui.preview
    }

    /// Cancel safe.
    pub(super) async fn news(&mut self) -> News {
        self.line.news().await
    }

    /// Has the session do `action`, and tells what `news` makes of the answer.
    fn ask(
        &mut self,
        action: Action,
        news: impl FnOnce(String, Result<Acted, SessionError>) -> News + Send + 'static,
    ) {
        let what = status::What::of(&action);
        let (key, acted) = self.line.session.act_named(action);
        self.change_status(|status| status.sent(key.clone(), what));
        self.line.expect(async { Some(news(key, acted.await)) });
    }

    /// Has `change` change the status, which knows some of what is queued.
    fn change_status<T>(&mut self, change: impl FnOnce(&mut status::Status) -> T) -> T {
        let status = &mut self.known.status;
        let early = status.early().count();
        let changed = change(status);
        if status.early().count() != early {
            self.queue_revision += 1;
        }
        changed
    }

    /// The ID of the session.
    pub(crate) fn session_id(&self) -> &str {
        match self.status() {
            Some(status) => &status.report.session.id,
            None => self.client.session(),
        }
    }

    /// The address that shows the session from this machine.
    pub(super) fn address(&self) -> String {
        self.client.address()
    }

    /// The directory that the session works in, on its machine.
    pub(super) fn cwd(&self) -> Option<&str> {
        match self.status() {
            Some(status) => Some(&status.report.workspace.cwd),
            None => Some(&self.known.carried.as_ref()?.cwd),
        }
    }

    /// Whether the session can be shown again once it ended.
    pub(super) fn is_saved(&self) -> bool {
        self.known.info.as_ref().is_none_or(|info| !info.ephemeral)
    }

    pub(super) fn status(&self) -> Option<&Snapshot> {
        self.known.status.said()
    }

    /// What the user changed and no update shows yet.
    pub(super) fn changes(&self) -> Vec<SessionChange> {
        self.known.status.changes().cloned().collect()
    }

    pub(super) fn queue_revision(&self) -> u64 {
        self.queue_revision
    }

    pub(crate) fn queued(&self) -> Vec<Queued> {
        let early = self.known.status.early();
        self.known.queued.iter().chain(early).cloned().collect()
    }

    pub(super) fn work(&self, now: Instant) -> Work {
        let mut work = self.known.work.clone();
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
    pub(super) fn is_here(&self) -> bool {
        self.client().host().is_here()
    }

    /// The machine of the session, if not this one.
    pub(super) fn host(&self) -> Option<String> {
        self.client().host().name()
    }

    pub(super) fn engine_state(&self) -> EngineState {
        EngineState {
            turn_active: self.known.turn.turn_active || self.known.status.has_message(),
            ..self.known.turn.clone()
        }
    }

    /// Asks the session to do `action`, which reads as `name` in an error.
    /// `prompt` returns to the user if it does not.
    pub(super) fn act(&mut self, name: &'static str, action: Action, prompt: Option<Prompt>) {
        self.ask(action, move |key, acted| match acted {
            Ok(acted) => News::Acted { key, acted },
            Err(error) => News::Failed {
                key,
                action: name,
                error,
                prompt,
            },
        });
    }
}

/// The changes that make a session work as `status` says.
fn choices(status: &SessionStatus) -> Vec<SessionChange> {
    let model = status.active_model.as_ref();
    let supports_fast_mode = model.is_some_and(ActiveModel::fast_mode_supported);
    let model = model.map(|model| SessionChange::SetModel {
        model: model.key.clone(),
    });
    let mode = AgentMode::parse(&status.mode);
    let effort = ReasoningEffort::parse(&status.reasoning);
    let enabled = status.fast_mode;
    [
        // What a model supports decides about the others.
        model,
        mode.map(|mode| SessionChange::SetMode { mode }),
        effort.map(|effort| SessionChange::SetReasoning { effort }),
        (supports_fast_mode || !enabled).then_some(SessionChange::SetFastMode { enabled }),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The model of a session elsewhere, as far as showing it needs.
fn shown_model(model: &ModelInfo) -> ActiveModel {
    ActiveModel {
        key: model.key.clone(),
        provider_name: model.provider.clone(),
        model_name: model.name.clone(),
        display_name: model.display_name.clone(),
        api_base: String::new(),
        api_key_env: String::new(),
        provider_type: model.provider_type.clone(),
        config: protocol::ModelConfig {
            supports_fast_mode: Some(model.capabilities.fast_mode),
            supported_reasoning_efforts: Some(model.capabilities.reasoning_efforts.clone()),
            default_reasoning_effort: model.capabilities.default_reasoning_effort.clone(),
            ..Default::default()
        },
        catalog: protocol::ModelCatalogMetadata {
            resolved: model.resolved.clone(),
            show_in_picker: model.visible,
            ..Default::default()
        },
        availability: ModelAvailability::Available,
        agent: None,
    }
}

fn status_of(snapshot: &Snapshot) -> SessionStatus {
    SessionStatus {
        active_model: snapshot.model.as_ref().map(shown_model),
        cost: snapshot.cost_usd,
        mode: snapshot.report.session.mode.clone().unwrap_or_default(),
        mode_pending: snapshot.mode_pending,
        reasoning: snapshot.reasoning.clone(),
        reasoning_pending: snapshot.reasoning_pending,
        reasoning_cycle: snapshot.reasoning_cycle.clone(),
        fast_mode: snapshot.fast_mode,
        context_recalculating: snapshot.context.recalculating,
        context_tokens: snapshot.context.tokens,
        context_window: snapshot.context.window,
        context_stale: snapshot.context.stale,
    }
}

fn part<T: serde::de::DeserializeOwned>(update: &Update, name: &str) -> Option<T> {
    // A newer session may say things this version does not know.
    T::deserialize(update.parts.get(name)?).ok()
}

impl TuiApp {
    /// Whether this UI shows the session beside others.
    pub(super) fn previews(&self) -> bool {
        self.viewer().is_some_and(Viewer::previews)
    }

    /// What the user has open here and would lose with the UI.
    fn holds(&self) -> Option<&'static str> {
        if self.ui.active_modal().is_some() {
            Some("a dialog is open")
        } else if !self.prompt_is_empty() {
            Some("the prompt has unsent text")
        } else {
            None
        }
    }

    /// Tells the session what the user does in this UI, and now and then that
    /// they still do.
    pub(super) fn present_to_session(&mut self) {
        let holds = self.holds().map(str::to_owned);
        let focused = self.core.signals.get("terminal_focused") != Some(false);
        let (now, last_input) = (self.core.clock.instant_now(), self.timers.last_input);
        let Some(viewer) = self.viewer_mut() else {
            return;
        };
        let used = viewer
            .known
            .presented
            .is_none_or(|presented| last_input > presented + PRESENT_AGAIN);
        if used || viewer.line.ui.focused != focused || viewer.line.ui.holds != holds {
            viewer.line.ui.focused = focused;
            viewer.line.ui.holds = holds;
            viewer.known.presented = Some(now);
            viewer.line.session.present(viewer.line.ui.clone());
        }
    }

    pub(super) fn handle_news(&mut self, news: News) {
        match news {
            News::Followed(Followed::Update(mut update)) => {
                let agent = update.agent.take();
                self.show_update(*update);
                if let Some(agent) = agent {
                    self.show_agent_update(agent);
                }
            }
            // Whoever asked hears it now that the UI shows what it did.
            News::Followed(Followed::Answered(_)) => return,
            News::Followed(Followed::Moved(Moved { session })) => {
                self.show_saved_session(&session, None);
            }
            News::Followed(Followed::Ended(ended)) => self.session_ended(ended),
            News::Followed(Followed::Lost) => self.notify_operation_error_sticky(
                NotificationOperation::SessionConnection,
                "connection to the session lost; reconnecting".into(),
            ),
            News::Gone { error, before } => self.session_lost(error, before),
            News::Acted { key, acted } => {
                if let Some(viewer) = self.viewer_mut() {
                    match acted.prompt {
                        Some(_) => {
                            viewer.change_status(|status| status.undone(&key));
                        }
                        None => viewer.known.status.done(&key),
                    }
                }
                if let Some(prompt) = acted.prompt {
                    self.take_back(prompt);
                }
            }
            News::Failed {
                key,
                action,
                error,
                prompt,
            } => {
                let known = self
                    .viewer_mut()
                    .is_some_and(|viewer| viewer.change_status(|status| status.undone(&key)));
                // The user knows already that a session they left is gone.
                let gone = matches!(error, SessionError::Control(ControlError::Disconnected));
                if known || !gone {
                    self.notify_error(format!("cannot {action}: {error}"));
                }
                self.show_status();
                if let Some(prompt) = prompt {
                    self.take_back(prompt);
                }
            }
            News::Projects { roots, projects } => {
                if self.viewer().is_some_and(|viewer| viewer.projects == roots) {
                    self.core.reset_projects(projects);
                }
            }
            News::Unanswered {
                key,
                request,
                error,
            } => {
                self.notify_error(format!("cannot send the answer: {error}"));
                if let Some(viewer) = self.viewer_mut() {
                    viewer.change_status(|status| status.undone(&key));
                    viewer.known.asked.remove(&request);
                    viewer.line.session.start_over();
                }
            }
        }
        self.request_continuation_render();
    }

    /// Shows the saved or running `session` from now on. `leaves` tells what
    /// becomes of the one shown now, if the user leaves it.
    pub(crate) fn show_saved_session(&mut self, session: &str, leaves: Option<Afterwards>) {
        let Some(viewer) = self.viewer_mut() else {
            return;
        };
        if viewer.client.session() == session {
            return;
        }
        if let Some(address) = viewer.on_other_machine(session) {
            self.tell_session(&address);
            self.restart_on(address, leaves);
            return;
        }
        let client = viewer.client.host().session(session);
        let opening = viewer.opens_saved(session);
        self.show_session_of(client, opening, leaves);
    }

    /// Ends the session shown now and shows a new one, with what its user chose
    /// for this one.
    pub(crate) fn show_new_session(&mut self) -> Result<(), String> {
        let now = protocol::clock::unix_time_ms(self.core.clock.as_ref());
        let key = smelt_session::new_session_id(now, self.core.env.pid());
        let status = self.session_status();
        let viewer = self.viewer_mut().ok_or("no UI shows this session")?;
        let choices = match viewer.known_status() {
            Some(_) => choices(&status),
            None => viewer.changes(),
        };
        let cwd = viewer.cwd().map(str::to_owned);
        let (client, opening) = viewer.opens_new(key, cwd.as_ref().map(PathBuf::from));
        self.show_session_of(client, opening, Some(Afterwards::End));
        if let Some((viewer, cwd)) = self.viewer_mut().zip(cwd) {
            let status = status.starts_over();
            viewer.known.carried = Some(Carried { cwd, status });
        }
        // It has nothing to show.
        self.clear_transcript();
        self.transcript_win_mut().follow_tail();
        self.app_focus = super::AppFocus::Prompt;
        for change in choices {
            self.change_session(change);
        }
        Ok(())
    }

    fn show_session_of(&mut self, client: Client, opening: Opening, leaves: Option<Afterwards>) {
        self.show_asks(Vec::new());
        self.cancel_live_search(false);
        self.tell_session(&client.address());
        if let Some(viewer) = self.viewer_mut() {
            viewer.move_to(client, opening, leaves);
        }
        self.invalidate_notices(super::NoticeInvalidation::Session);
    }

    /// Tells the program around a preview that it shows the session at `address`
    /// next, with `OSC 7635 ; session ; <address> BEL`.
    fn tell_session(&mut self, address: &str) {
        if self.previews() {
            let told = format!("\x1b]7635;session;{address}\x07");
            // Without a terminal nobody is there to hear it.
            let _ = self.write_terminal_control(told.as_bytes());
        }
    }

    fn session_ended(&mut self, ended: Ended) {
        let Some(viewer) = self.viewer_mut() else {
            return;
        };
        if ended.restarts {
            viewer.known.restarts = true;
            return;
        }
        self.request_quit(Some(ExitStatus {
            code: ended.code,
            message: ended.message,
        }));
    }

    /// Nobody runs the session any more, though it did not say that it ends. If
    /// it was never shown, its user came from the one of `before`.
    fn session_lost(&mut self, error: Option<SessionError>, before: Option<Client>) {
        let now = self.core.clock.instant_now();
        let Some(viewer) = self.viewer_mut() else {
            return;
        };
        if let Some(before) = before {
            let flags = viewer.flags.all.clone();
            self.show_session_of(before, Opening::Saved { flags }, None);
            let error = error.map(|error| error.to_string());
            let error = error.unwrap_or_else(|| "it stopped unexpectedly".into());
            let error = format!("cannot open the session: {error}");
            self.notify_operation_error_sticky(NotificationOperation::SessionLoad, error);
            return;
        }
        if error.is_none() && viewer.revive(now) {
            self.notify_warn("the session had stopped and starts again".into());
            return;
        }
        let error = match error {
            Some(error) => error.to_string(),
            None if viewer.status().is_none() => "the session does not run".into(),
            None => "the session stopped unexpectedly".into(),
        };
        self.request_quit(Some(ExitStatus::failure(format!("error: {error}"))));
    }

    /// Tells the session that this UI is gone, and waits until it ended if the
    /// user wants that.
    pub(super) async fn leave_session(&mut self) {
        let then = self.leaves_session_to();
        if let Some(viewer) = self.viewer_mut() {
            viewer.line.leave(then).await;
        }
    }

    /// Lets the time pass that the session does not tell.
    pub(super) fn pass_time(&mut self) {
        let now = self.core.clock.instant_now();
        if let Role::Viewer(viewer) = &mut self.role {
            let history = self.transcript.history_mut();
            viewer.known.replica.pass_time(history, now);
        }
        self.change_agent_preview(|replica, history| {
            let before = history.change_revision();
            replica.pass_time(history, now);
            Ok(history.change_revision() != before)
        });
    }

    /// Has the session send the transcript of `agent` too, and of no other.
    pub(super) fn watch_agent(&mut self, agent: Option<&str>) {
        let Some(viewer) = self.viewer_mut() else {
            return;
        };
        let watched = viewer
            .known
            .agent
            .as_ref()
            .map(|(session, _)| session.as_str());
        if watched != agent {
            viewer.known.agent = agent.map(|session| (session.to_owned(), Replica::default()));
            let agent = agent.map(str::to_owned);
            viewer.line.session.watch_agent(agent);
        }
    }

    fn show_agent_update(&mut self, update: AgentUpdate) {
        let now = self.core.clock.instant_now();
        let watched = self.viewer().and_then(|viewer| viewer.known.agent.as_ref());
        if watched.is_some_and(|(session, _)| *session == update.session) {
            let previews = &mut self.transcript.previews;
            if update.reset && previews.get(&update.session).is_none() {
                let empty = SessionPreview::whole(BlockHistory::default());
                previews.store(update.session.clone(), empty);
            }
            let update = update.into();
            self.change_agent_preview(|replica, history| {
                replica.apply(history, &update, now)?;
                Ok(true)
            });
        }
    }

    /// Has `change` change what this UI has of the transcript of the agent that
    /// it watches, and shows that again if `change` says so.
    fn change_agent_preview(
        &mut self,
        change: impl FnOnce(&mut Replica, &mut BlockHistory) -> Result<bool, Desync>,
    ) {
        let Role::Viewer(viewer) = &mut self.role else {
            return;
        };
        let Some((session, replica)) = &mut viewer.known.agent else {
            return;
        };
        let Some(preview) = self.transcript.previews.get_mut(session) else {
            return;
        };
        match change(replica, preview.document.history_mut()) {
            Ok(true) => {
                let session = session.clone();
                self.refresh_agent_preview(&session);
            }
            Ok(false) => {}
            Err(_) => {
                let session = session.clone();
                viewer.line.session.watch_agent(Some(session));
            }
        }
    }

    fn clear_transcript(&mut self) {
        self.transcript.clear();
        self.reveal.finish_all();
    }

    /// Whether `page` is of a place that nothing seeks any more. Its entries would
    /// take the place of the ones that the user looks at.
    fn is_late(&self, page: &feed::Page) -> bool {
        let feed::Wanted::At { at } = page.wanted else {
            return false;
        };
        let needs = self.transcript.seek.needs_in(super::TRANSCRIPT_WIN);
        needs != Some(Needs::At(at)) || self.transcript_is_selected()
    }

    /// Takes the view to the top of the entries that took the place of the ones
    /// before.
    fn restart_transcript_view(&mut self) {
        self.reveal.finish_all();
        self.transcript.forget_view();
        let width = self.transcript_width() as u16;
        let rows = self.transcript.total_rows(&self.lua, width);
        self.transcript_win_mut().restart_document_view(rows);
    }

    fn show_update(&mut self, mut update: Update) {
        self.dismiss_operation_notification(NotificationOperation::SessionConnection);
        let now = self.core.clock.instant_now();
        match update.reset {
            true => self.clear_transcript(),
            false => self.forget_distant_entries(),
        }
        let Role::Viewer(viewer) = &mut self.role else {
            return;
        };
        viewer.hear_of_pages(&update);
        let answered = update.page.is_some() || update.unread;
        if update.page.as_ref().is_some_and(|page| self.is_late(page)) {
            update.page = None;
        }
        let update = &update;
        // What waits for earlier entries goes on from the same content, which
        // moves down.
        let width = self.transcript_width() as u16;
        let sought = self.transcript.seek.side_in(super::TRANSCRIPT_WIN);
        let moves_down = update.page.is_some() && sought == Some(Side::Before);
        let anchors = moves_down.then(|| self.capture_transcript_view_anchors(width, false));
        let Role::Viewer(viewer) = &mut self.role else {
            return;
        };
        let history = self.transcript.history_mut();
        if viewer.known.replica.apply(history, update, now).is_err() {
            viewer.line.session.start_over();
            return;
        }
        let lacks_end = viewer.known.replica.latest(history).is_some();
        self.transcript.set_lacks_end(lacks_end);
        if let Some(anchors) = anchors {
            self.restore_transcript_view_anchors(width, anchors);
        }
        let page = update.page.as_ref();
        if page.is_some_and(|page| matches!(page.wanted, feed::Wanted::At { .. }) && !is_gone(page))
        {
            self.restart_transcript_view();
        }
        if let Some(growth) = update.transcript.as_ref().filter(|_| !update.reset) {
            self.show_growth(growth);
        }
        let Role::Viewer(viewer) = &mut self.role else {
            return;
        };
        if let Some(work) = part(update, "work") {
            viewer.known.work = work;
            viewer.known.work_at = Some(now);
        }
        if let Some(turn) = part(update, "turn") {
            viewer.known.turn = turn;
        }
        if let Some(info) = part::<SessionInfo>(update, "info") {
            viewer.known.info = Some(info);
        }
        if let Some(queued) = part(update, "queue") {
            viewer.known.queued = queued;
            viewer.queue_revision += 1;
        }
        let said = part(update, "status");
        let changed = update.changed.as_deref();
        if viewer.change_status(|status| status.update(changed, said)) {
            self.show_status();
        }
        if let Some(commands) = update.parts.get("commands") {
            if let Some(viewer) = self.viewer_mut() {
                viewer.known.commands = commands.clone();
            }
            self.offer_session_commands();
        }
        if let Some(states) = part(update, "signals") {
            self.core.signals.show_session_states(states);
        }
        // What `bootstrap/remote.lua` knows is named after the function that
        // returns it.
        let known = update.parts.iter().filter(|(name, _)| name.contains('.'));
        let known = known.map(|(name, value)| (name.clone(), value.clone()));
        self.core.signals.show_session_states(known.collect());
        if let Some(asks) = part::<Vec<Ask>>(update, "requests") {
            self.show_asks(asks);
        }
        for event in &update.events {
            self.relay_event(event);
        }
        if answered {
            self.resume_transcript_seek();
        }
        if update.reset {
            self.transcript_win_mut().follow_tail();
            self.restart_after_session();
        }
    }

    /// The session goes on in the installed smelt. This UI does too, with its
    /// draft, unless the user would lose something in it.
    fn restart_after_session(&mut self) {
        let restarted = self
            .viewer_mut()
            .is_some_and(|viewer| std::mem::take(&mut viewer.known.restarts));
        if !(restarted && self.session_is_here())
            || self.ui.active_modal().is_some()
            || !self.running_programs().is_empty()
        {
            return;
        }
        if self.with_ui_lua(|lua| lua.unsaved_reason()).is_none() {
            self.exit_as(ExitKind::Restart);
        }
    }

    /// What the session is like, as far as this UI knows. Until the session said
    /// something, the config tells how it starts.
    pub(crate) fn session_status(&self) -> SessionStatus {
        let configured = || SessionStatus::configured(&self.core.config);
        let Some(viewer) = self.viewer() else {
            return configured();
        };
        let mut status = viewer.known_status().unwrap_or_else(configured);
        // What a running session did not confirm is pending.
        let runs = viewer.status().is_some();
        for change in viewer.known.status.changes() {
            match change {
                SessionChange::SetMode { mode } => {
                    mode.as_str().clone_into(&mut status.mode);
                    status.mode_pending = runs;
                }
                SessionChange::SetReasoning { effort } => {
                    effort.label().clone_into(&mut status.reasoning);
                    status.reasoning_pending = runs;
                }
                SessionChange::SetFastMode { enabled } => status.fast_mode = *enabled,
                // Another machine has models of its own.
                SessionChange::SetModel { model } if viewer.is_here() => {
                    if let Ok(model) = self.core.resolve_model(model) {
                        status.active_model = Some(model);
                    }
                }
                _ => {}
            }
        }
        status
    }

    /// Follows what the session is like now.
    fn show_status(&mut self) {
        self.publish_status_signals();
        self.announce_session();
        self.follow_session_cwd();
        self.follow_session_projects();
    }

    /// Tells Lua which session this UI shows, once per session.
    fn announce_session(&mut self) {
        let Some(viewer) = self.viewer_mut().filter(|viewer| viewer.status().is_some()) else {
            return;
        };
        let shown = viewer.session_id().to_owned();
        if viewer.announced.as_ref() == Some(&shown) {
            return;
        }
        let before = viewer.announced.replace(shown.clone());
        if let Some(before) = before {
            self.bump_epoch("session_epoch");
            let signals = &mut self.core.signals;
            signals.emit_dyn("session_ended", std::rc::Rc::new(before));
        }
        let signals = &mut self.core.signals;
        signals.emit_dyn("session_started", std::rc::Rc::new(shown));
    }

    /// Works in the directory of a session on this machine, whose project may
    /// have a config of its own.
    fn follow_session_cwd(&mut self) {
        let Some(viewer) = self.viewer_mut() else {
            return;
        };
        let Some(status) = viewer.status() else {
            return;
        };
        let cwd = &status.report.workspace.cwd;
        if !viewer.is_here() || viewer.known.cwd.as_ref() == Some(cwd) {
            return;
        }
        let cwd = cwd.clone();
        viewer.known.cwd = Some(cwd.clone());
        self.follow_cwd(&cwd);
    }

    /// Searches the projects that a session on this machine has.
    fn follow_session_projects(&mut self) {
        let Some(viewer) = self.viewer_mut().filter(|viewer| viewer.is_here()) else {
            return;
        };
        let Some(status) = viewer.status() else {
            return;
        };
        if status.projects == viewer.projects {
            return;
        }
        let roots = status.projects.clone();
        viewer.projects.clone_from(&roots);
        viewer.line.expect(async {
            let find = move || (SavedProjects::find(&roots), roots);
            let (projects, roots) = tokio::task::spawn_blocking(find).await.ok()?;
            Some(News::Projects { roots, projects })
        });
    }

    /// Registers the commands that only the session has, so they can be typed
    /// and completed here.
    pub(super) fn offer_session_commands(&mut self) {
        let Some(commands) = self.viewer().map(|viewer| viewer.known.commands.clone()) else {
            return;
        };
        self.with_lua(move |lua| lua.offer_commands(&commands));
    }

    fn relay_event(&mut self, event: &Event) {
        if event.name == "notice" {
            let text = |field: &str| event.payload[field].as_str().unwrap_or_default().to_owned();
            self.lua.shared().log_notice(&Notice {
                kind: MessageKind::parse(&text("kind")).unwrap_or(MessageKind::Info),
                source: text("source"),
                body: text("body"),
            });
        }
        // The session reads the same config on its machine.
        if event.name == "reload" && self.session_is_here() {
            self.reload_here();
        }
        self.core
            .signals
            .relay_event(&event.name, event.payload.clone());
    }

    /// Rows of the entries that come before and after the known ones, which take
    /// `known_rows`, if all are as tall.
    pub(super) fn rows_outside_transcript(&self, known_rows: RowIndex) -> (RowIndex, RowIndex) {
        let history = self.transcript.history();
        let Some(viewer) = self.viewer() else {
            return (0, 0);
        };
        let known = history.record_count() as u64;
        let earlier = viewer.known.replica.earlier();
        let later = viewer.records().saturating_sub(earlier + known);
        let rows = |records: u64| {
            (u128::from(records) * u128::from(known_rows))
                .checked_div(known.into())
                .map_or(0, |rows| rows as RowIndex)
        };
        let above = viewer.earliest(history).map_or(0, |_| rows(earlier));
        let below = viewer.latest(history).map_or(0, |_| rows(later));
        (above, below)
    }

    /// The known entry that is closest to being behind `record` saved ones.
    pub(super) fn closest_known_entry(&self, record: u64) -> Option<BlockId> {
        let history = self.transcript.history();
        let last = history.record_count().checked_sub(1)?;
        let earlier = self.viewer()?.known.replica.earlier();
        let record = usize::try_from(record.saturating_sub(earlier)).unwrap_or(last);
        history.block_at_record(record.min(last))
    }

    /// Whether the transcript has entries before the ones that this UI has.
    pub(super) fn lacks_transcript_start(&self) -> bool {
        let viewer = self.viewer();
        viewer.is_some_and(|viewer| viewer.known.replica.earlier() > 0)
    }

    /// The last message of the user before the entries that this UI has, if that
    /// is what a search for `roles` in `direction` finds there.
    pub(crate) fn prompt_above(
        &self,
        roles: &[&str],
        direction: TranscriptNavigationDirection,
    ) -> Option<&protocol::feed::Prompt> {
        let found = roles == ["user"] && direction == TranscriptNavigationDirection::Previous;
        self.viewer().filter(|_| found)?.prompt()
    }

    /// Keeps the known entries near the view, and about [`KNOWN_BYTES`] of them.
    /// Scrolling and jumps bring the others back.
    fn forget_distant_entries(&mut self) {
        let Some(viewer) = self.viewer() else {
            return;
        };
        // The view may need more than that, which only changes slowly.
        let left = viewer.known.left_bytes.max(KNOWN_BYTES);
        if self.transcript.history().resident_retained_bytes() <= left + GROWTH_BYTES {
            return;
        }
        let Some(used) = self.entries_in_use() else {
            return;
        };
        let width = self.transcript_width() as u16;
        let follows = self.transcript_win().is_following_tail();
        let anchors = self.capture_transcript_view_anchors(width, follows);
        let Role::Viewer(viewer) = &mut self.role else {
            return;
        };
        let history = self.transcript.history_mut();
        let bytes = (PLENTY_BYTES, KNOWN_BYTES);
        viewer.known.replica.trim(history, used, bytes);
        viewer.known.left_bytes = history.resident_retained_bytes();
        let lacks_end = viewer.known.replica.latest(history).is_some();
        self.transcript.set_lacks_end(lacks_end);
        self.restore_transcript_view_anchors(width, anchors);
    }

    /// The first and last entry that the view needs, with some around them. `None`
    /// while the view is on its way to others.
    fn entries_in_use(&mut self) -> Option<(BlockId, BlockId)> {
        let needs = self.transcript.seek.needs_in(super::TRANSCRIPT_WIN);
        if needs.is_some() || self.transcript.has_pending_projection() {
            return None;
        }
        let width = self.transcript_width() as u16;
        let rows = self.transcript.total_rows(&self.lua, width);
        let screen = RowIndex::from(self.layout.viewport_rows());
        let window = self.transcript_win();
        let follows = window.is_following_tail();
        // Entries may have come since the last frame, and the next one shows the
        // tail that is there by then.
        let top = match follows {
            true => tail_scroll_top(rows, self.layout.viewport_rows()),
            false => window.scroll_top(),
        };
        let marks = window.document_view_state().marks();
        // Following the tail leaves the cursor behind, until a key brings it back.
        let left_behind = follows && !window.selection_active();
        let cursor = (!left_behind).then_some(marks.cursor);
        let marked = [cursor, marks.selection_anchor, marks.press];
        let marked = marked.into_iter().flatten().map(|at| at.row);
        let (first, last) = marked.fold((top, top + screen), |(first, last), row| {
            (first.min(row), last.max(row))
        });
        // More than what the viewer asks for, or it would do so right away.
        let margin = 2 * close_rows(screen, rows);
        let (first, last) = (first.saturating_sub(margin), last + margin);
        let blocks = self.transcript.history().blocks();
        let (start, end) = (*blocks.first()?, *blocks.last()?);
        let mut at = |row| {
            let node = self.transcript.node_row_at_row(&self.lua, width, row)?;
            Some(node.block_id())
        };
        let first = at(first).unwrap_or(start);
        let last = (last < rows).then(|| at(last)).flatten();
        Some((first, last.unwrap_or(end)))
    }

    /// Asks for the entries that something seeks, or for the ones next to the known
    /// ones once the user comes near them, or to learn which message is above.
    pub(super) fn fetch_entries(&mut self) {
        let Some(viewer) = self.viewer() else {
            return;
        };
        let history = self.transcript.history();
        let before = |through| {
            let before = viewer.earliest(history)?;
            Some(feed::Wanted::Before(Earlier { before, through }))
        };
        let after = || {
            Some(feed::Wanted::After {
                after: viewer.latest(history)?,
            })
        };
        let wanted = match self.transcript.seek.needs_in(super::TRANSCRIPT_WIN) {
            Some(Needs::Before { through }) => before(through),
            Some(Needs::After) => after(),
            Some(Needs::At(at)) => Some(feed::Wanted::At { at }),
            None if viewer.known.wanted.is_some() => None,
            None => {
                let screen = u64::from(self.layout.viewport_rows());
                let top = self.transcript_scroll_top();
                let rows = self.transcript_win().viewport.map_or(0, |it| it.total_rows);
                let ahead = match history.resident_retained_bytes() >= PLENTY_BYTES {
                    true => close_rows(screen, rows),
                    false => screen * FETCH_AHEAD,
                };
                let near_start = top <= ahead || !viewer.known.replica.prompt_known();
                let near_end = top + screen + ahead >= rows;
                let start = near_start.then(|| before(None)).flatten();
                start.or_else(|| near_end.then(after).flatten())
            }
        };
        let asked = viewer.known.wanted;
        let wanted = wanted.filter(|wanted| !asked.is_some_and(|asked| wanted.answers(&asked)));
        if let Some((viewer, wanted)) = self.viewer_mut().zip(wanted) {
            viewer.ask_for(wanted);
        }
    }

    /// Sends the prompt to the session, which decides when it runs.
    pub(super) fn submit_to_session(
        &mut self,
        text: AttachedText,
        cut: PromptCut,
        stage: QueueStage,
    ) {
        self.clear_prompt_prediction();
        // Images are not part of what the history recalls.
        let typed = text.plain_text().into_owned();
        if text.attachments().is_empty() {
            if let Some(line) = self.prompt_command(&typed) {
                let line = line.to_owned();
                self.commit_prompt_submission(cut);
                self.run_command_line(&line, CommandSource::Prompt(stage));
                if !self.quit_is_pending() {
                    self.prompt.history.push(typed);
                }
                return;
            }
        }
        if text.is_empty() {
            return;
        }
        self.send_prompt(
            typed::prompt(&text, self.prompt.input.skip_shell_escape()),
            stage,
        );
        self.commit_prompt_submission(cut);
        self.prompt.history.push(typed);
        self.emit_prompt_submit(self.session_works().then_some(stage));
    }

    /// Has the session run the command or shell script `line`.
    pub(crate) fn run_in_session(&mut self, line: String, stage: QueueStage) {
        self.send_prompt(line.into(), stage);
    }

    fn send_prompt(&mut self, prompt: Prompt, stage: QueueStage) {
        let back = prompt.clone();
        let steer = stage == QueueStage::Request;
        if let Some(viewer) = self.viewer_mut() {
            let action = Action::Submit { prompt, steer };
            viewer.act("send the message", action, Some(back));
        }
    }

    /// Has the session do `action`, which reads as `name` in an error. Returns
    /// whether there is a session.
    pub(crate) fn act_in_session(&mut self, name: &'static str, action: Action) -> bool {
        let Some(viewer) = self.viewer_mut() else {
            return false;
        };
        viewer.act(name, action, None);
        true
    }

    /// Stops what the session works on, or takes back what waits there first.
    pub(crate) fn cancel_work(&mut self) {
        self.act_in_session("cancel the turn", Action::Cancel);
    }

    /// Takes back what waits in the session. Returns whether anything does.
    pub(crate) fn unqueue(&mut self) -> bool {
        self.viewer()
            .is_some_and(|viewer| !viewer.known.queued.is_empty())
            && self.act_in_session("take the queue back", Action::Unqueue)
    }

    fn take_back(&mut self, prompt: Prompt) {
        let pasted = prompt.pasted;
        self.put_back(typed::attached(prompt));
        self.prompt.input.set_pasted(pasted);
    }

    /// Changes the session, and shows it before the session says so.
    pub(crate) fn change_session(&mut self, change: SessionChange) {
        if let Some(viewer) = self.viewer_mut() {
            let operation = Box::new(Operation::Change(change));
            viewer.act("change the session", Action::Operation { operation }, None);
            self.show_status();
        }
    }

    /// Whether the session does something besides a turn.
    pub(crate) fn session_is_busy(&self) -> bool {
        self.session_works()
            && self
                .viewer()
                .is_some_and(|viewer| !viewer.known.turn.turn_active)
    }

    /// The ID of the session shown, empty without one.
    pub(crate) fn session_id(&self) -> &str {
        self.viewer().map_or("", Viewer::session_id)
    }

    /// Whether the session runs on this machine.
    pub(super) fn session_is_here(&self) -> bool {
        self.viewer().is_some_and(Viewer::is_here)
    }

    /// Whether the session works, as far as this app knows.
    pub(super) fn session_works(&self) -> bool {
        self.viewer()
            .is_some_and(|viewer| viewer.known.work.running)
    }
}
