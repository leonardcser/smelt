//! Showing a session that another process runs.
//!
//! The session sends what it shows as data. The viewer keeps a copy of it and
//! draws that with its own config, so nothing here depends on where the
//! session runs.

mod asks;
mod session;
mod status;

pub(crate) use session::ViewerAccess;

use super::queue::{QueueStage, QueuedRow};
use super::transcript::TranscriptNavigationDirection;
use super::{remote_input, NotificationOperation, TuiApp};
use crate::input::{PromptCut, PromptSubmission};
use crate::smelt_edit::RowIndex;
use protocol::ask::Ask;
use protocol::feed::{Earlier, Ended, Event, Moved, Update};
use smelt_control::wire::Operation;
use smelt_control::{
    Acted, Action, Afterwards, Client, Follow, FollowHandle, Followed, ModelInfo, Prompt, Queued,
    SessionChange, SessionError, Snapshot, Start, Work,
};
use smelt_core::host::{EngineState, SessionInfo, SessionStatus};
use smelt_core::messages::{MessageKind, Notice};
use smelt_core::projects::SavedProjects;
use smelt_core::{ActiveModel, ModelAvailability};
use smelt_transcript::feed::Replica;
use smelt_transcript::transcript_model::BlockId;
use std::collections::HashMap;
use std::ffi::OsString;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

/// How many screens of the transcript are left above the viewport when the
/// viewer asks for the entries before them.
const FETCH_AHEAD: u64 = 10;

/// How long the session may take to end or to go on alone.
const LEAVE: Duration = Duration::from_secs(5);

/// How long another session may take to hear that this UI left it.
const LEAVE_BEHIND: Duration = Duration::from_secs(1);

/// A session that crashed runs again, but not if it did so this recently.
const CRASH_LOOP: Duration = Duration::from_secs(10);

/// The session to show, which its host runs.
#[derive(Clone, Debug)]
pub struct Shows {
    pub client: Client,
    pub opening: Opening,
    /// Shows it beside others.
    pub preview: bool,
}

/// What it takes until the session runs. The UI is there from the start, and
/// the session gets what its user did meanwhile.
#[derive(Clone, Debug)]
pub enum Opening {
    /// Nothing, as it runs already.
    Runs,
    /// To launch it on its machine with these flags, unless it runs.
    Launch(Vec<OsString>),
    /// To start it on its machine like this.
    Start(Box<Start>),
    /// To wait until someone else has started it.
    Await,
}

/// Which session the task that follows one shows from now on.
struct Show {
    client: Client,
    opening: Opening,
    /// The user left the one before, which goes on without them.
    leaves: bool,
}

/// News from a task that talks to the session.
#[derive(Debug)]
pub(crate) enum News {
    Followed(Followed),
    /// Nobody runs the session any more, or it cannot be followed.
    Ended(Option<SessionError>),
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
        request: String,
        error: SessionError,
    },
}

impl News {
    /// Whether nothing follows.
    fn ends(&self) -> bool {
        match self {
            Self::Followed(followed) => matches!(followed, Followed::Ended(_) | Followed::Moved(_)),
            Self::Ended(_) => true,
            _ => false,
        }
    }
}

/// A block that the user goes to once its entry arrives.
#[derive(Clone, Copy)]
pub(super) struct Heading {
    pub(super) block_id: BlockId,
    pub(super) top_padding: RowIndex,
    pub(super) move_cursor: bool,
}

pub(crate) struct Viewer {
    client: Client,
    /// Takes what the user does.
    session: FollowHandle,
    /// Whether the session runs and is connected.
    runs: watch::Receiver<bool>,
    shows: mpsc::UnboundedSender<Show>,
    /// The first session shown, and the launch flags that only it gets.
    first: (String, Vec<OsString>),
    /// This UI, as the session knows it.
    ui: smelt_control::Viewer,
    /// When the session last crashed.
    crashed: Option<Instant>,
    /// The session restarts, and this UI after it.
    restarts: bool,
    /// The session ended, or went on without this UI.
    left: bool,
    replica: Replica,
    status: status::Status,
    info: Option<SessionInfo>,
    turn: EngineState,
    work: Work,
    /// When `work` arrived.
    work_at: Instant,
    /// The page of earlier entries that was asked for, by the entry after it.
    fetching: Option<u64>,
    heading: Option<Heading>,
    /// The session that Lua knows of.
    announced: Option<String>,
    /// The directory that this UI took from the session.
    cwd: Option<String>,
    /// The projects that this UI took from the session.
    projects: Vec<String>,
    /// The commands that the session runs for its UIs.
    commands: serde_json::Value,
    /// The requests of the session, by ID.
    asked: HashMap<String, asks::Shown>,
    /// What waits in the session, which starts it itself.
    queued: Vec<Queued>,
    queue_revision: u64,
    news: mpsc::Receiver<News>,
    /// For the tasks that send requests.
    reports: mpsc::Sender<News>,
}

impl Viewer {
    /// Follows the session until the viewer is dropped.
    pub(crate) fn new(shown: Shows, now: Instant) -> Self {
        let Shows {
            client,
            opening,
            preview,
        } = shown;
        let client = client.as_user();
        // The session merges what a slow viewer has not taken yet.
        let (reports, news) = mpsc::channel(1);
        let ui = smelt_control::Viewer {
            focused: !preview,
            preview,
            ..smelt_control::Viewer::of(&client)
        };
        let flags = match &opening {
            Opening::Launch(flags) => flags.clone(),
            _ => Vec::new(),
        };
        let first = (client.session().to_owned(), flags);
        let (shows, wanted) = mpsc::unbounded_channel();
        let (running, runs) = watch::channel(false);
        let followed = client.show(ui.clone());
        let session = followed.handle();
        tokio::spawn(follow(
            followed,
            ui.id.clone(),
            wanted,
            running,
            reports.clone(),
        ));
        let viewer = Self {
            client: client.clone(),
            session,
            runs,
            shows,
            first,
            ui,
            crashed: None,
            restarts: false,
            left: false,
            replica: Replica::default(),
            status: status::Status::default(),
            info: None,
            turn: EngineState::default(),
            work: Work::default(),
            work_at: now,
            fetching: None,
            heading: None,
            announced: None,
            cwd: None,
            projects: Vec::new(),
            commands: serde_json::Value::Null,
            asked: HashMap::new(),
            queued: Vec::new(),
            queue_revision: 0,
            news,
            reports,
        };
        viewer.show(client, opening, false);
        viewer
    }

    fn show(&self, client: Client, opening: Opening, leaves: bool) {
        let _ = self.shows.send(Show {
            client,
            opening,
            leaves,
        });
    }

    /// The address of `session`, as the shown one names it, if that is on
    /// another machine than the shown one.
    fn on_other_machine(&self, session: &str) -> Option<String> {
        let next = self.client().host().session(session);
        (next.host().name() != self.host()).then(|| next.address())
    }

    /// Another session of the same machine is shown from now on.
    fn move_to(&mut self, session: &str) {
        self.client = self.client.host().session(session).as_user();
        self.session = self.session.in_session(session);
        self.fetching = None;
        self.heading = None;
        self.restarts = false;
    }

    /// Runs the shown session if it does not yet, and follows it.
    fn open(&self, leaves: bool) {
        let flags = match &self.first {
            (first, flags) if first == self.client.session() => flags.clone(),
            _ => Vec::new(),
        };
        self.show(self.client.clone(), Opening::Launch(flags), leaves);
    }

    /// Runs the session again after its process was lost. Returns whether that
    /// makes sense.
    fn revive(&mut self, now: Instant) -> bool {
        let here = self.is_here();
        let before = self.crashed.replace(now);
        let loops = before.is_some_and(|at| now.saturating_duration_since(at) < CRASH_LOOP);
        if !here || loops || self.previews() {
            return false;
        }
        self.fetching = None;
        self.restarts = false;
        self.open(false);
        true
    }

    /// Whether this UI shows the session beside others.
    pub(super) fn previews(&self) -> bool {
        self.ui.preview
    }

    pub(super) fn client(&self) -> &Client {
        &self.client
    }

    pub(super) async fn news(&mut self) -> News {
        match self.news.recv().await {
            Some(news) => news,
            // It holds a sender itself.
            None => std::future::pending().await,
        }
    }

    pub(super) fn status(&self) -> Option<&Snapshot> {
        self.status.get()
    }

    pub(super) fn has_queued(&self) -> bool {
        !self.queued.is_empty()
    }

    pub(super) fn queue_revision(&self) -> u64 {
        self.queue_revision
    }

    pub(super) fn queued_rows(&self) -> Vec<QueuedRow> {
        let rows = self.queued.iter().map(|input| QueuedRow {
            stage: match input.stage.as_str() {
                "request" => QueueStage::Request,
                _ => QueueStage::Turn,
            },
            text: input.text.clone(),
        });
        rows.chain(self.status.early().cloned()).collect()
    }

    pub(super) fn work(&self, now: Instant) -> Work {
        let mut work = self.work.clone();
        let passed = now.saturating_duration_since(self.work_at).as_millis() as u64;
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
    fn is_here(&self) -> bool {
        self.client().host().is_here()
    }

    /// The machine of the session, if not this one.
    pub(super) fn host(&self) -> Option<String> {
        self.client().host().name()
    }

    pub(super) fn engine_state(&self) -> EngineState {
        EngineState {
            turn_active: self.turn.turn_active || self.status.has_message(),
            ..self.turn.clone()
        }
    }

    /// The session did not do it, or gave it back.
    fn undone(&mut self, key: &str) {
        self.status.undone(key);
        self.queue_revision += 1;
    }

    /// Asks the session to do `action`, which reads as `name` in an error.
    /// `prompt` returns to the user if it does not.
    fn act(&mut self, name: &'static str, action: Action, prompt: Option<Prompt>) {
        let what = status::What::of(&action);
        let early = match &action {
            Action::Submit { prompt, steer } => Some(QueuedRow {
                stage: match steer {
                    true => QueueStage::Request,
                    false => QueueStage::Turn,
                },
                text: prompt.text.clone(),
            }),
            _ => None,
        };
        let (key, acted) = self.session.act_named(action);
        self.status.sent(key.clone(), what);
        if let Some(row) = early {
            self.status.show_early(row);
            self.queue_revision += 1;
        }
        let reports = self.reports.clone();
        tokio::spawn(async move {
            let news = match acted.await {
                Ok(acted) => News::Acted { key, acted },
                Err(error) => News::Failed {
                    key,
                    action: name,
                    error,
                    prompt,
                },
            };
            let _ = reports.send(news).await;
        });
    }
}

/// Runs the session of `show` if it does not yet. `Err` ends the task, and
/// another session may be wanted first.
async fn open(show: &Show, shows: &mut mpsc::UnboundedReceiver<Show>) -> Opened {
    let host = show.client.host();
    let opens = async {
        match &show.opening {
            Opening::Runs | Opening::Await => Ok(()),
            Opening::Launch(flags) => host.show(show.client.session(), flags, None).await,
            Opening::Start(start) => host.start(*start.clone()).await.map(drop),
        }
    };
    tokio::select! {
        opened = opens => match opened {
            Ok(()) => Opened::Runs,
            Err(error) => Opened::Failed(error),
        },
        // Nobody waits for the session any more.
        next = shows.recv() => Opened::Unwanted(next),
    }
}

enum Opened {
    Runs,
    Failed(SessionError),
    Unwanted(Option<Show>),
}

/// Tells the session that the UI `viewer` goes on to another one, after all that
/// its user did there.
async fn leave(follow: &mut Follow, viewer: String) {
    let then = Afterwards::Keep;
    let left = follow.handle().act(Action::Leave { viewer, then });
    let read = async { while let Ok(Some(_)) = follow.next().await {} };
    let left = async {
        tokio::select! {
            _ = left => {}
            _ = read => {}
        }
    };
    let _ = timeout(LEAVE_BEHIND, left).await;
}

/// Follows the sessions that `shows` names, one after the other.
async fn follow(
    mut follow: Follow,
    viewer: String,
    mut shows: mpsc::UnboundedReceiver<Show>,
    running: watch::Sender<bool>,
    news: mpsc::Sender<News>,
) {
    let mut next = shows.recv().await;
    while let Some(show) = next {
        running.send_replace(false);
        if show.leaves {
            leave(&mut follow, viewer.clone()).await;
        }
        follow.go_to(show.client.clone());
        if matches!(show.opening, Opening::Await) {
            follow.await_start();
        }
        next = match open(&show, &mut shows).await {
            Opened::Runs => follow_one(&mut follow, &mut shows, &running, &news).await,
            Opened::Unwanted(next) => next,
            Opened::Failed(error) => {
                let _ = news.send(News::Ended(Some(error))).await;
                shows.recv().await
            }
        };
    }
}

/// Follows one session until another is wanted, or none.
async fn follow_one(
    follow: &mut Follow,
    shows: &mut mpsc::UnboundedReceiver<Show>,
    running: &watch::Sender<bool>,
    news: &mpsc::Sender<News>,
) -> Option<Show> {
    loop {
        let next = tokio::select! {
            biased;
            show = shows.recv() => return show,
            next = follow.next() => next,
        };
        let (runs, last) = match &next {
            Ok(Some(Followed::Update(_))) => (true, false),
            Ok(Some(Followed::Lost)) => (false, false),
            Ok(Some(Followed::Ended(ended))) => (false, !ended.restarts),
            Ok(Some(Followed::Moved(moved))) => (!moved.elsewhere, moved.elsewhere),
            Ok(None) | Err(_) => (false, true),
        };
        running.send_replace(runs);
        let next = match next {
            Ok(Some(followed)) => News::Followed(followed),
            Ok(None) => News::Ended(None),
            Err(error) => News::Ended(Some(error)),
        };
        if news.send(next).await.is_err() {
            return None;
        }
        if last {
            return shows.recv().await;
        }
    }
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

pub(super) fn session_status(snapshot: &Snapshot) -> SessionStatus {
    SessionStatus {
        active_model: snapshot.model.as_ref().map(shown_model),
        cost: snapshot.cost_usd,
        mode: snapshot.report.session.mode.clone().unwrap_or_default(),
        mode_pending: snapshot.mode_pending,
        reasoning: snapshot.reasoning.clone(),
        reasoning_pending: snapshot.reasoning_pending,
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

    /// Tells the session what the user does in this UI.
    pub(super) fn present_to_session(&mut self) {
        let holds = self.holds().map(str::to_owned);
        let focused = self.core.signals.get("terminal_focused") != Some(false);
        if let Some(viewer) = self.viewer_mut() {
            if viewer.ui.focused != focused || viewer.ui.holds != holds {
                viewer.ui.focused = focused;
                viewer.ui.holds = holds;
                viewer.session.present(viewer.ui.clone());
            }
        }
    }

    pub(super) fn handle_news(&mut self, news: News) {
        match news {
            News::Followed(Followed::Update(update)) => self.show_update(&update),
            News::Followed(Followed::Moved(Moved { session, elsewhere })) => {
                self.follow_session(&session, elsewhere.then_some(false));
            }
            News::Followed(Followed::Ended(ended)) => self.session_ended(ended),
            News::Followed(Followed::Lost) => self.notify_operation_error_sticky(
                NotificationOperation::SessionConnection,
                "connection to the session lost; reconnecting".into(),
            ),
            News::Ended(error) => self.session_lost(error),
            News::Acted { key, acted } => {
                if let Some(viewer) = self.viewer_mut() {
                    match acted.prompt {
                        Some(_) => viewer.undone(&key),
                        None => viewer.status.done(&key),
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
                self.notify_error(format!("cannot {action}: {error}"));
                if let Some(viewer) = self.viewer_mut() {
                    viewer.undone(&key);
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
            News::Unanswered { request, error } => {
                self.notify_error(format!("cannot send the answer: {error}"));
                if let Some(viewer) = self.viewer_mut() {
                    viewer.asked.remove(&request);
                    viewer.session.start_over();
                }
            }
        }
        self.request_continuation_render();
    }

    /// Shows `session` from now on. The connection goes along if the same
    /// process runs it. Otherwise `opens` tells whether the user leaves the one
    /// shown now.
    fn follow_session(&mut self, session: &str, opens: Option<bool>) {
        let Some(viewer) = self.viewer_mut() else {
            return;
        };
        if let Some(address) = viewer.on_other_machine(session) {
            self.restart_on(address);
            return;
        }
        viewer.move_to(session);
        if let Some(leaves) = opens {
            viewer.open(leaves);
        }
        let client = viewer.client().clone();
        self.conversation.show_elsewhere(&client);
        self.show_asks(Vec::new());
    }

    /// Shows `session` and leaves the one shown now running.
    pub(super) fn show_other_session(&mut self, session: String) {
        self.follow_session(&session, Some(true));
    }

    fn session_ended(&mut self, ended: Ended) {
        let Some(viewer) = self.viewer_mut() else {
            return;
        };
        if ended.restarts {
            viewer.restarts = true;
            return;
        }
        viewer.left = true;
        self.request_quit(Some(super::QuitExit {
            code: ended.code,
            message: ended.message,
        }));
    }

    /// Nobody runs the session any more, though it did not say that it ends.
    fn session_lost(&mut self, error: Option<SessionError>) {
        let now = self.core.clock.instant_now();
        let Some(viewer) = self.viewer_mut() else {
            return;
        };
        if error.is_none() && viewer.revive(now) {
            self.notify_warn("the session stopped unexpectedly and starts again".into());
            return;
        }
        viewer.left = true;
        let error = match error {
            Some(error) => error.to_string(),
            None if viewer.status().is_none() => "the session does not run".into(),
            None => "the session stopped unexpectedly".into(),
        };
        self.request_quit(Some(super::QuitExit {
            code: 1,
            message: Some(format!("error: {error}")),
        }));
    }

    /// Tells the session that this UI is gone, and waits until it ended if the
    /// user wants that.
    pub(super) async fn leave_session(&mut self) {
        use super::exit::ExitKind;
        let then = match self.exit_kind() {
            ExitKind::Restart if self.moves_on() => Afterwards::Keep,
            // The next process of this UI shows it again.
            ExitKind::Restart => return,
            // Whoever shows it beside others closed it, not the user.
            ExitKind::Terminated | ExitKind::Closed if self.previews() => return,
            ExitKind::Quit | ExitKind::Terminated => Afterwards::End,
            ExitKind::Closed => Afterwards::Finish,
            ExitKind::Detach => Afterwards::Keep,
        };
        let Some(viewer) = self.viewer_mut().filter(|viewer| !viewer.left) else {
            return;
        };
        // A session that did not start yet ends with the task that starts it.
        if !*viewer.runs.borrow() {
            return;
        }
        let left = viewer.session.act(Action::Leave {
            viewer: viewer.ui.id.clone(),
            then,
        });
        let ends = async {
            tokio::pin!(left);
            let mut ended = false;
            // The answer comes among the updates.
            let ends = loop {
                tokio::select! {
                    left = &mut left => break left.is_ok_and(|acted| acted.value == true),
                    news = viewer.news() => ended |= news.ends(),
                }
            };
            // It says so once everything is saved.
            while ends && then == Afterwards::End && !ended {
                ended = viewer.news().await.ends();
            }
        };
        let _ = timeout(LEAVE, ends).await;
    }

    fn show_update(&mut self, update: &Update) {
        self.dismiss_operation_notification(NotificationOperation::SessionConnection);
        let now = self.core.clock.instant_now();
        let super::Role::Viewer(viewer) = &mut self.role else {
            return;
        };
        let transcript = self.conversation.transcript_mut();
        if update.reset {
            transcript.clear();
        }
        if update.reset {
            viewer.fetching = None;
            viewer.heading = None;
        }
        if viewer
            .replica
            .apply(transcript.history_mut(), update)
            .is_err()
        {
            viewer.session.start_over();
            return;
        }
        let brings_page = update.earlier.is_some();
        if let Some(work) = part(update, "work") {
            viewer.work = work;
            viewer.work_at = now;
        }
        if let Some(turn) = part(update, "turn") {
            viewer.turn = turn;
        }
        if let Some(info) = part(update, "info") {
            viewer.info = Some(info);
        }
        if let Some(queued) = part(update, "queue") {
            viewer.queued = queued;
            viewer.queue_revision += 1;
        }
        let said = part(update, "status");
        let early = viewer.status.early().count();
        let differs = viewer.status.update(update.changed.as_deref(), said);
        if viewer.status.early().count() != early {
            viewer.queue_revision += 1;
        }
        if differs {
            self.show_status();
        }
        if let Some(commands) = update.parts.get("commands") {
            if let Some(viewer) = self.viewer_mut() {
                viewer.commands = commands.clone();
            }
            self.offer_session_commands();
        }
        if let Some(states) = part(update, "signals") {
            self.core.signals.show_session_states(states);
        }
        if let Some(asks) = part::<Vec<Ask>>(update, "requests") {
            self.show_asks(asks);
        }
        for event in &update.events {
            self.relay_event(event);
        }
        if brings_page {
            let heading = self.viewer_mut().and_then(|viewer| viewer.heading.take());
            if let Some(Heading {
                block_id,
                top_padding,
                move_cursor,
            }) = heading
            {
                self.reveal_transcript_target_at_top(block_id, top_padding, move_cursor);
            }
        }
        if update.reset {
            self.finish_transcript_turn();
            self.transcript_win_mut().follow_tail();
            self.restart_after_session();
        }
    }

    /// The session goes on in the installed smelt. This UI does too, with its
    /// draft, unless the user would lose something in it.
    fn restart_after_session(&mut self) {
        let restarted = self
            .viewer_mut()
            .is_some_and(|viewer| std::mem::take(&mut viewer.restarts));
        let here = self.viewer().is_some_and(Viewer::is_here);
        if !(restarted && here) || self.ui.active_modal().is_some() {
            return;
        }
        let unsaved = {
            let lua = self.lua.execution();
            crate::lua::scope_app(self, || crate::lua::unsaved_reason(&lua.lua))
        };
        if matches!(unsaved, Ok(None)) && self.conversation.reopen_argv().is_some() {
            self.exit_as(super::exit::ExitKind::Restart);
        }
    }

    /// Copies the status of the session to where the UI and its Lua read it.
    fn show_status(&mut self) {
        let super::Role::Viewer(viewer) = &self.role else {
            return;
        };
        let Some(snapshot) = viewer.status() else {
            // The session said nothing yet, so the config tells how it starts.
            let config = &mut self.core.config;
            for change in viewer.status.changes() {
                match change {
                    SessionChange::SetMode { mode } => config.mode = mode.clone(),
                    SessionChange::SetReasoning { effort } => {
                        config.reasoning_effort = effort.clone();
                    }
                    _ => {}
                }
            }
            self.publish_selection_signals();
            return;
        };
        let status = session_status(snapshot);
        let reasoning_cycle = snapshot.reasoning_cycle.clone();
        let session = snapshot.report.session.clone();
        let cwd = snapshot.report.workspace.cwd.clone();
        let (tokens, fast_mode) = (snapshot.tokens.clone(), snapshot.fast_mode);
        self.conversation.show_session(|shown| {
            shown.id = session.id;
            shown.title = session.title;
            shown.slug = session.slug;
            shown.parent_id = session.parent_id;
            shown.started_by = session.started_by;
            shown.created_at_ms = session.created_at_ms;
            shown.cwd = Some(cwd);
            shown.session_cost_usd = status.cost;
            shown.session_usage = tokens;
            shown.display_context_tokens = status.context_tokens;
            shown.fast_mode = Some(fast_mode);
        });
        let config = &mut self.core.config;
        if let Some(mode) = protocol::AgentMode::parse(&status.mode) {
            config.mode = mode;
        }
        if let Some(effort) = protocol::ReasoningEffort::parse(&status.reasoning) {
            config.reasoning_effort = effort;
        }
        config.reasoning_cycle = reasoning_cycle;
        config.context_window = status.context_window;
        config.model_selection.active = status.active_model;
        self.publish_selection_signals();
        self.announce_session();
        self.follow_session_cwd();
        self.follow_session_projects();
    }

    /// Tells Lua which session this UI shows, once per session.
    fn announce_session(&mut self) {
        let shown = self.conversation.session().id.clone();
        let Some(viewer) = self.viewer_mut() else {
            return;
        };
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
        let Some(status) = viewer.status.get() else {
            return;
        };
        let cwd = &status.report.workspace.cwd;
        if !viewer.is_here() || viewer.cwd.as_ref() == Some(cwd) {
            return;
        }
        let cwd = cwd.clone();
        viewer.cwd = Some(cwd.clone());
        self.restore_session_cwd(Some(&cwd));
    }

    /// Searches the projects that a session on this machine has.
    fn follow_session_projects(&mut self) {
        let Some(viewer) = self.viewer_mut().filter(|viewer| viewer.is_here()) else {
            return;
        };
        let Some(status) = viewer.status.get() else {
            return;
        };
        if status.projects == viewer.projects {
            return;
        }
        viewer.projects.clone_from(&status.projects);
        let (roots, reports) = (viewer.projects.clone(), viewer.reports.clone());
        tokio::spawn(async move {
            let find = move || (SavedProjects::find(&roots), roots);
            if let Ok((projects, roots)) = tokio::task::spawn_blocking(find).await {
                let _ = reports.send(News::Projects { roots, projects }).await;
            }
        });
    }

    /// Registers the commands that only the session has, so they can be typed
    /// and completed here.
    pub(super) fn offer_session_commands(&mut self) {
        let Some(commands) = self.viewer().map(|viewer| viewer.commands.clone()) else {
            return;
        };
        self.with_lua(move |lua| lua.offer_commands(&commands));
    }

    fn relay_event(&mut self, event: &Event) {
        if event.name == "notice" {
            let text = |field: &str| event.payload[field].as_str().unwrap_or_default().to_owned();
            self.lua.core_shared().log_notice(&Notice {
                kind: MessageKind::parse(&text("kind")).unwrap_or(MessageKind::Info),
                source: text("source"),
                body: text("body"),
            });
        }
        // The session reads the same config on its machine.
        if event.name == "reload" && self.viewer().is_some_and(Viewer::is_here) {
            self.schedule_lua_reload(false);
        }
        self.core
            .signals
            .relay_event(&event.name, event.payload.clone());
    }

    /// Rows of the entries before the first known one, if they are as tall as
    /// the known ones.
    pub(super) fn estimated_rows_above_transcript(&self) -> RowIndex {
        let Some(viewer) = self.viewer() else {
            return 0;
        };
        let history = self.conversation.transcript().history();
        let known = history.record_count() as u128;
        let rows = self
            .transcript_win()
            .viewport
            .map_or(0, |viewport| viewport.total_rows);
        let earlier = u128::from(viewer.replica.earlier(history));
        (earlier * u128::from(rows))
            .checked_div(known)
            .map_or(0, |rows| rows as RowIndex)
    }

    /// The last message of the user before the entries that this UI has, if that
    /// is what a search for `roles` in `direction` finds there.
    pub(crate) fn prompt_above(
        &self,
        roles: &[&str],
        direction: TranscriptNavigationDirection,
    ) -> Option<&protocol::feed::Prompt> {
        let found = roles == ["user"] && direction == TranscriptNavigationDirection::Previous;
        self.viewer().filter(|_| found)?.replica.prompt()
    }

    /// Goes to the message above the entries that this UI has once it arrives.
    /// Returns whether `heading` is that message.
    pub(super) fn head_for(&mut self, heading: Heading) -> bool {
        let Some(viewer) = self.viewer_mut() else {
            return false;
        };
        let above = viewer.replica.prompt();
        let found = above.is_some_and(|prompt| prompt.id == heading.block_id.get());
        viewer.heading = found.then_some(heading);
        found
    }

    /// The user moved the cursor or the view of the transcript meanwhile.
    pub(super) fn forget_heading(&mut self) {
        if let Some(viewer) = self.viewer_mut() {
            viewer.heading = None;
        }
    }

    /// Asks for the entries before the first known one once the user comes
    /// near them or is headed there, or to learn which message is above.
    pub(super) fn fetch_earlier_entries(&mut self) {
        let screen = u64::from(self.layout.viewport_rows());
        let near = self.transcript_scroll_top() <= screen * FETCH_AHEAD;
        let super::Role::Viewer(viewer) = &mut self.role else {
            return;
        };
        if !near && viewer.heading.is_none() && viewer.replica.prompt_known() {
            return;
        }
        let history = self.conversation.transcript().history();
        let Some(first) = viewer.replica.earliest(history) else {
            return;
        };
        if viewer.fetching.replace(first) != Some(first) {
            viewer.session.fetch_earlier(Earlier {
                before: first,
                through: viewer.heading.map(|heading| heading.block_id.get()),
            });
        }
    }

    /// Sends the prompt to the session, which decides when it runs.
    pub(super) fn submit_to_session(
        &mut self,
        submission: PromptSubmission,
        cut: PromptCut,
        stage: QueueStage,
    ) {
        self.clear_prompt_prediction();
        let text = submission.content.text_content().into_owned();
        if submission.content.image_count() == 0 {
            if let Some(line) = self.prompt_command(&text) {
                self.commit_prompt_submission(cut);
                let sent_at_ms = protocol::clock::unix_time_ms(self.core.clock.as_ref());
                self.run_prompt_command_at(line, stage, sent_at_ms);
                self.remember_prompt(text);
                return;
            }
        }
        if submission.content.is_empty() {
            return;
        }
        let prompt = match submission.replay {
            Some(replay) => remote_input::prompt(
                &replay.into_attached(),
                self.prompt.input.skip_shell_escape(),
            ),
            None => Prompt {
                text: submission.display,
                images: Vec::new(),
                pasted: self.prompt.input.skip_shell_escape(),
            },
        };
        self.send_prompt(prompt, stage);
        self.commit_prompt_submission(cut);
        self.remember_prompt(text);
        self.emit_prompt_submit(self.session_works().then_some(stage));
    }

    /// Has the session run the command or shell script `line`.
    pub(crate) fn run_in_session(&mut self, line: String, stage: QueueStage) {
        self.send_prompt(line.into(), stage);
    }

    fn send_prompt(&mut self, prompt: Prompt, stage: QueueStage) {
        let back = prompt.clone();
        let steer = stage == QueueStage::Request;
        self.act_in_session(
            "send the message",
            Action::Submit { prompt, steer },
            Some(back),
        );
    }

    /// Whether another process runs the session, which now does `action`.
    pub(super) fn act_elsewhere(&mut self, name: &'static str, action: Action) -> bool {
        self.act_in_session(name, action, None)
    }

    fn act_in_session(
        &mut self,
        name: &'static str,
        action: Action,
        prompt: Option<Prompt>,
    ) -> bool {
        let Some(viewer) = self.viewer_mut() else {
            return false;
        };
        viewer.act(name, action, prompt);
        true
    }

    fn take_back(&mut self, prompt: Prompt) {
        let pasted = prompt.pasted;
        self.put_back(remote_input::attached(prompt));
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
        self.session_works() && self.viewer().is_some_and(|viewer| !viewer.turn.turn_active)
    }

    /// Whether the session works, as far as this app knows.
    pub(super) fn session_works(&self) -> bool {
        self.viewer().is_some_and(|viewer| viewer.work.running)
    }
}
