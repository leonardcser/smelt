//! What a UI hears of the session, and what the user has it do.

use super::asks::Asks;
use super::line::{Answered, Heard};
use super::next::Next;
use super::status::What;
use super::{part, Viewer};
use protocol::feed::{Ended, Found, Moved, Update};
use serde::Deserialize;
use smelt_control::wire::Operation;
use smelt_control::{
    Action, Actor, Client, ControlError, EndedHow, Ending, Followed, Prompt, SessionChange,
    SessionError,
};
use smelt_core::projects::SavedProjects;
use smelt_transcript::transcript_model::BlockHistory;
use std::time::{Duration, Instant};

/// A session that crashed runs again, but not if it did so this recently.
const CRASH_LOOP: Duration = Duration::from_secs(10);

/// What a UI has to show of the session, or do about it.
#[derive(Debug)]
pub enum News {
    /// To give to [`Viewer::show`].
    Update(Box<Update>),
    /// The connection to the session is lost. Updates go on once it is back.
    Lost,
    /// The session had stopped, and starts again by itself.
    Revived,
    /// The user goes on to this session.
    Moved(String),
    /// The session cannot be opened. Its user goes back to the one before.
    NotOpened { back: Box<Next>, error: String },
    /// The session is over, and so is what only shows it.
    Ended { code: i32, message: Option<String> },
    /// The session answered something that the user did.
    Acted {
        /// Why it did not do that.
        error: Option<String>,
        /// What goes back to the user.
        back: Option<Prompt>,
    },
    /// What a search in the transcript came to.
    Found(Result<Found, SessionError>),
    /// The projects of a session on this machine are others now.
    Projects(SavedProjects),
}

/// What an update changed for whoever shows the session.
#[derive(Default)]
pub struct Changes {
    /// What the session is like is different, with what the user changed.
    pub status: bool,
    /// The session told its name for the first time.
    pub opened: Option<Opened>,
    /// The session works in this directory of this machine now.
    pub cwd: Option<String>,
    /// The session runs other commands for its UIs.
    pub commands: bool,
    /// The session waits for other decisions.
    pub asks: Option<Asks>,
    /// The session goes on in a new process.
    pub restarted: bool,
    /// What goes back to the user, as the session no longer has it.
    pub back: Vec<Prompt>,
}

/// The sessions that the UI shows from now on, and before.
pub struct Opened {
    pub session: String,
    pub before: Option<String>,
}

impl Viewer {
    /// Cancel safe.
    pub async fn news(&mut self) -> News {
        loop {
            let heard = self.line.heard().await;
            if let Some(news) = self.hear(heard) {
                return news;
            }
        }
    }

    /// News that the viewer has now.
    #[cfg(feature = "harness")]
    pub fn take_news(&mut self) -> Option<News> {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};
        let mut context = Context::from_waker(Waker::noop());
        let news = std::pin::pin!(tokio::task::unconstrained(self.news()));
        match news.poll(&mut context) {
            Poll::Ready(news) => Some(news),
            Poll::Pending => None,
        }
    }

    /// What `followed`, which a test brings from the session, means to the UI.
    #[cfg(feature = "harness")]
    pub fn hear_followed(&mut self, followed: Followed) -> Option<News> {
        self.hear(Heard::Followed(followed))
    }

    /// Takes in what the UI heard. Returns what is left to do about it.
    fn hear(&mut self, heard: Heard) -> Option<News> {
        match heard {
            Heard::Followed(Followed::Update(update)) => Some(News::Update(update)),
            // Whoever asked hears it now that the UI shows what it did.
            Heard::Followed(Followed::Answered(_)) => None,
            Heard::Followed(Followed::Moved(Moved { session })) => Some(News::Moved(session)),
            Heard::Followed(Followed::Lost) => Some(News::Lost),
            Heard::Followed(Followed::Ended(Ended { restarts: true, .. })) => {
                self.known.restarts = true;
                None
            }
            Heard::Followed(Followed::Ended(Ended {
                code,
                message,
                ending,
                ..
            })) => {
                let told = ending.as_ref().and_then(surprise);
                Some(News::Ended {
                    code,
                    message: message.or(told),
                })
            }
            Heard::Gone { error, before } => Some(self.lost(error, before)),
            Heard::Answered(answered) => Some(self.answered(answered)),
            Heard::Found(found) => Some(News::Found(found)),
            // The session may have others by now.
            Heard::Projects { roots, projects } => {
                (self.projects == roots).then_some(News::Projects(projects))
            }
        }
    }

    /// Nobody runs the session any more, though it did not say that it ends. If
    /// it was never shown, its user came from the one of `before`.
    fn lost(&mut self, error: Option<SessionError>, before: Option<Client>) -> News {
        let said = error.as_ref().map(ToString::to_string);
        if let Some(before) = before {
            return News::NotOpened {
                back: Box::new(self.back_to(before)),
                error: said.unwrap_or_else(|| "it stopped unexpectedly".into()),
            };
        }
        if error.is_none() && self.revive() {
            return News::Revived;
        }
        let error = said.unwrap_or_else(|| match self.status() {
            None => "the session does not run".into(),
            Some(_) => "the session stopped unexpectedly".into(),
        });
        News::Ended {
            code: 1,
            message: Some(format!("error: {error}")),
        }
    }

    /// Runs the session again after its process was lost, or ended while this UI
    /// could not reach it. Returns whether that makes sense, which it does not
    /// if nothing of it is saved.
    fn revive(&mut self) -> bool {
        let before = self.known.crashed.replace(Instant::now());
        let loops = before.is_some_and(|at| at.elapsed() < CRASH_LOOP);
        if !self.is_saved() || loops || self.previews() {
            return false;
        }
        self.known.agent = None;
        self.known.restarts = false;
        self.line.show(&self.client, self.opens_again(), None);
        true
    }

    /// Takes the answer to something that the user did.
    fn answered(&mut self, answered: Answered) -> News {
        let Answered {
            key,
            name,
            acted,
            prompt,
            request,
        } = answered;
        let error = match acted {
            Ok(acted) => {
                let back = match acted.prompt {
                    Some(prompt) => {
                        let undone = self.change_status(|status| status.undone(&key));
                        (!undone.returned).then_some(prompt)
                    }
                    None => {
                        self.known.status.done(&key);
                        None
                    }
                };
                return News::Acted { error: None, back };
            }
            Err(error) => error,
        };
        let undone = self.change_status(|status| status.undone(&key));
        // The session tells anew what it waits for.
        if request.is_some_and(|request| self.known.asked.remove(&request).is_some()) {
            self.line.session.start_over();
        }
        // The user knows already that a session they left is gone.
        let gone = matches!(error, SessionError::Control(ControlError::Disconnected));
        News::Acted {
            error: (undone.waited || !gone).then(|| format!("cannot {name}: {error}")),
            back: prompt.filter(|_| !undone.returned),
        }
    }

    /// Asks the session to do `action`, which reads as `name` in an error.
    /// `prompt` returns to the user if it does not.
    pub fn act(&mut self, name: &'static str, action: Action, prompt: Option<Prompt>) {
        self.ask(name, action, prompt, None);
    }

    /// Changes the session, which shows before the session says so.
    pub fn change(&mut self, change: SessionChange) {
        let operation = Box::new(Operation::Change(change));
        self.act("change the session", Action::Operation { operation }, None);
    }

    /// Asks the session to do `action`, which answers its `request` if it has
    /// one.
    pub(super) fn ask(
        &mut self,
        name: &'static str,
        action: Action,
        prompt: Option<Prompt>,
        request: Option<String>,
    ) {
        let what = What::from(&action);
        let (key, acted) = self.line.session.act_with_key(action);
        self.change_status(|status| status.sent(key.clone(), what));
        self.line.expect(async move {
            Some(Heard::Answered(Answered {
                acted: acted.await,
                key,
                name,
                prompt,
                request,
            }))
        });
    }

    /// Takes in `update`, whose entries go to `history`. A page that comes too
    /// `late` for whoever asked is dropped from it. `None` if the rest does not
    /// fit. The session then sends all of it again.
    pub fn show(
        &mut self,
        history: &mut BlockHistory,
        update: &mut Update,
        late: bool,
        now: Instant,
    ) -> Option<Changes> {
        if self.known.pages.show(history, update, late, now).is_err() {
            self.line.session.start_over();
            return None;
        }
        Some(self.learn(update, now))
    }

    /// Takes what `update` tells besides entries.
    fn learn(&mut self, update: &Update, now: Instant) -> Changes {
        if let Some(work) = part(update, "work") {
            self.known.work = work;
            self.known.work_at = Some(now);
        }
        if let Some(turn) = part(update, "turn") {
            self.known.turn = turn;
        }
        if let Some(info) = part(update, "info") {
            self.known.info = Some(info);
        }
        if let Some(queued) = part(update, "queue") {
            self.known.queued = queued;
            self.queue_revision += 1;
        }
        let commands = update.parts.get("commands");
        if let Some(commands) = commands {
            self.known.commands.clone_from(commands);
        }
        let mut changes = Changes {
            commands: commands.is_some(),
            asks: part(update, "requests").map(|asks| self.take_asks(asks)),
            restarted: update.reset && std::mem::take(&mut self.known.restarts),
            back: self.take_returned(update),
            ..Changes::default()
        };
        let said = part(update, "status");
        let acted = update.acted.as_deref();
        if self.change_status(|status| status.update(acted, said)) {
            changes.status = true;
            changes.opened = self.take_opened();
            changes.cwd = self.take_cwd();
            self.find_projects();
        }
        changes
    }

    /// The input that `update` gives back to the user of this UI.
    fn take_returned(&mut self, update: &Update) -> Vec<Prompt> {
        let returned = update.returned.iter();
        let returned = returned.filter_map(|returned| {
            let prompt = Prompt::deserialize(&returned.prompt).ok()?;
            self.change_status(|status| status.returned(&returned.key))
                .then_some(prompt)
        });
        returned.collect()
    }

    /// The session, the first time that it told its name.
    fn take_opened(&mut self) -> Option<Opened> {
        let session = self.status()?.report.session.id.clone();
        if self.opened.as_ref() == Some(&session) {
            return None;
        }
        let before = self.opened.replace(session.clone());
        Some(Opened { session, before })
    }

    /// The directory of a session on this machine, once each time that it
    /// changes.
    fn take_cwd(&mut self) -> Option<String> {
        let cwd = &self.status()?.report.workspace.cwd;
        if !self.is_here() || self.known.cwd.as_ref() == Some(cwd) {
            return None;
        }
        let cwd = cwd.clone();
        self.known.cwd = Some(cwd.clone());
        Some(cwd)
    }

    /// Finds the projects of a session on this machine when they change, which
    /// arrive as [`News::Projects`].
    fn find_projects(&mut self) {
        let Some(status) = self.status().filter(|_| self.is_here()) else {
            return;
        };
        if status.projects == self.projects {
            return;
        }
        let roots = status.projects.clone();
        self.projects.clone_from(&roots);
        self.line.expect(async {
            let find = move || (SavedProjects::find(&roots), roots);
            let (projects, roots) = tokio::task::spawn_blocking(find).await.ok()?;
            Some(Heard::Projects { roots, projects })
        });
    }
}

/// What the user in front of a UI should know of how its session ended, if it
/// was not their doing.
fn surprise(ending: &Ending) -> Option<String> {
    let told = matches!(
        ending.how,
        EndedHow::Stopped {
            by: Actor::Session { .. } | Actor::Program
        }
    );
    told.then(|| format!("the session ended: {}", ending.how))
}
