//! The task that shows sessions for a UI, one after the other, and the line to
//! it. The task alone knows what runs and what the user left, so it also tells
//! each session what becomes of it.

use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use protocol::feed::Found;
use smelt_control::{
    Acted, Action, Afterwards, Client, Follow, FollowHandle, Followed, Prompt, SessionError, Start,
    ViewerPresence,
};
use smelt_core::projects::SavedProjects;
use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::timeout;

/// How long the session may take to end or to go on alone.
const LEAVE: Duration = Duration::from_secs(5);

/// How long another session may take to hear that this UI left it.
const LEAVE_BEHIND: Duration = Duration::from_secs(1);

/// What reaches the UI, from the session or from what it waits for.
pub(super) enum Heard {
    Followed(Followed),
    /// Nobody runs the session any more, or it cannot be shown. If it never
    /// was, the user came from the one of `before`.
    Gone {
        error: Option<SessionError>,
        before: Option<Client>,
    },
    Answered(Answered),
    /// What a search in the transcript came to.
    Found(Result<Found, SessionError>),
    /// The projects whose roots are `roots`.
    Projects {
        roots: Vec<String>,
        projects: SavedProjects,
    },
}

/// The answer to something that the user did.
pub(super) struct Answered {
    /// How updates name what they did.
    pub key: String,
    /// How it reads in an error.
    pub name: &'static str,
    pub acted: Result<Acted, SessionError>,
    /// What goes back to the user if the session did not do it.
    pub prompt: Option<Prompt>,
    /// The request of the session that it answers.
    pub request: Option<String>,
}

/// What the UI wants of the task.
pub enum LineCommand {
    Show(Box<Show>),
    /// Nothing more. The user leaves the session shown now, unless the UI comes
    /// back to it.
    Leave(Option<Afterwards>),
}

/// A session to show from now on, in place of the one before.
pub struct Show {
    pub follow: Follow,
    pub opening: Opening,
    /// What becomes of the one before, if the user left it.
    pub leaves: Option<Afterwards>,
    news: mpsc::Sender<Heard>,
}

#[cfg(feature = "harness")]
impl Show {
    /// Tells the UI that the session cannot be opened, in place of the one of
    /// `before`.
    pub fn fail(&self, error: SessionError, before: Option<Client>) {
        let error = Some(error);
        let _ = self.news.try_send(Heard::Gone { error, before });
    }
}

/// What it takes until a session runs. The UI is there from the start, and the
/// session gets what its user did meanwhile.
pub enum Opening {
    /// Nothing, as it runs already.
    Runs,
    /// To launch the saved one on its machine with these flags, unless it runs.
    Saved { flags: Vec<OsString> },
    /// To launch a new one.
    New {
        /// The name its host starts it under.
        key: String,
        flags: Vec<OsString>,
        cwd: Option<PathBuf>,
    },
    /// To start it on its machine like this.
    Start(Box<Start>),
    /// To wait until someone else has started it.
    Await,
}

/// What connects a UI to the session it shows.
pub(super) struct Line {
    /// This UI, as the session knows it.
    pub ui: ViewerPresence,
    /// Takes what the user does.
    pub session: FollowHandle,
    wanted: mpsc::UnboundedSender<LineCommand>,
    news: mpsc::Receiver<Heard>,
    /// What else the UI waits for, if that has something to tell.
    pending: FuturesUnordered<BoxFuture<'static, Option<Heard>>>,
}

impl Line {
    /// Shows the session of `client`, once someone runs [`follow`] with what
    /// the UI wants.
    pub fn new(
        client: &Client,
        opening: Opening,
        preview: bool,
    ) -> (Self, mpsc::UnboundedReceiver<LineCommand>) {
        let ui = ViewerPresence {
            // It hears from its terminal when the user comes to it.
            focused: !preview,
            preview,
            ..ViewerPresence::of(client)
        };
        let (wanted, wants) = mpsc::unbounded_channel();
        let (show, session, news) = show(client, &ui, opening, None);
        let _ = wanted.send(show);
        let line = Self {
            ui,
            session,
            wanted,
            news,
            pending: FuturesUnordered::new(),
        };
        (line, wants)
    }

    /// Shows the session of `client` from now on. What the UI waits for besides
    /// still arrives.
    pub fn show(&mut self, client: &Client, opening: Opening, leaves: Option<Afterwards>) {
        let (show, session, news) = show(client, &self.ui, opening, leaves);
        (self.session, self.news) = (session, news);
        let _ = self.wanted.send(show);
    }

    pub fn expect(&self, news: impl Future<Output = Option<Heard>> + Send + 'static) {
        self.pending.push(Box::pin(news));
    }

    /// Cancel safe.
    pub async fn heard(&mut self) -> Heard {
        loop {
            tokio::select! {
                biased;
                Some(news) = self.pending.next() => {
                    if let Some(news) = news {
                        return news;
                    }
                }
                Some(news) = self.news.recv() => return news,
                else => return std::future::pending().await,
            }
        }
    }

    /// Ends the task, which tells the session shown now that it becomes `then`.
    /// Waits until the session ended, if it does.
    pub async fn leave(&mut self, then: Option<Afterwards>) {
        let _ = self.wanted.send(LineCommand::Leave(then));
        let wanted = self.wanted.clone();
        let ended = async {
            loop {
                tokio::select! {
                    () = wanted.closed() => break,
                    // The task may still wait to tell something.
                    _ = self.heard() => {}
                }
            }
        };
        let _ = timeout(LEAVE, ended).await;
    }
}

fn show(
    client: &Client,
    ui: &ViewerPresence,
    opening: Opening,
    leaves: Option<Afterwards>,
) -> (LineCommand, FollowHandle, mpsc::Receiver<Heard>) {
    let mut follow = client.show(ui.clone());
    if matches!(opening, Opening::Await) {
        follow.await_start();
    }
    let session = follow.handle();
    // The session merges what a slow viewer has not taken yet.
    let (report, news) = mpsc::channel(1);
    let show = Show {
        follow,
        opening,
        leaves,
        news: report,
    };
    (LineCommand::Show(Box::new(show)), session, news)
}

/// The session shown last. It stays until the next one runs, so its user can
/// come back to it.
struct Before {
    follow: Follow,
    /// What it still has to hear, if the user left it.
    then: Option<Afterwards>,
}

/// Shows the sessions that `wants` names for the UI `ui`, until it leaves.
pub(super) async fn follow(ui: String, mut wants: mpsc::UnboundedReceiver<LineCommand>) {
    let mut before: Option<Before> = None;
    let mut next = wants.recv().await;
    while let Some(LineCommand::Show(show)) = next {
        let show = *show;
        if let Some(before) = &mut before {
            before.then = before.then.or(show.leaves);
        }
        next = tokio::select! {
            biased;
            opened = open(show.follow.client(), &show.opening) => {
                let left = before.take();
                let back = left.as_ref().map(|left| left.follow.client().clone());
                match opened {
                    Ok(()) => {
                        // The next one shows meanwhile. Whatever follows it waits
                        // for both, as the user may come back.
                        let ((next, follow), ()) = tokio::join!(
                            follow_one(&ui, show, back, &mut wants),
                            leave_behind(left, &ui),
                        );
                        before = follow.map(|follow| Before { follow, then: None });
                        next
                    }
                    Err(error) => {
                        let error = Some(error);
                        let _ = show.news.send(Heard::Gone { error, before: back }).await;
                        wants.recv().await
                    }
                }
            }
            // Nobody waits for the session any more.
            next = wants.recv() => next,
        };
    }
    leave_behind(before, &ui).await;
}

/// Tells the session of `before` that the UI `ui` left it, if its user did.
async fn leave_behind(before: Option<Before>, ui: &str) {
    if let Some(Before {
        mut follow,
        then: Some(then),
    }) = before
    {
        let _ = timeout(LEAVE_BEHIND, leave(&mut follow, ui, then)).await;
    }
}

/// Runs the session of `client` if it does not yet. Dropping the future ends the
/// process it started.
async fn open(client: &Client, opening: &Opening) -> Result<(), SessionError> {
    let host = client.host();
    match opening {
        Opening::Runs | Opening::Await => Ok(()),
        Opening::Saved { flags } => host.show(client.session(), flags, None).await,
        Opening::New { key, flags, cwd } => host.show_new(key, flags, cwd.as_deref()).await,
        Opening::Start(start) => host.start(*start.clone()).await.map(drop),
    }
}

/// Follows a session until the UI wants something else. Returns that, and the
/// session if it is still there. `before` is where its user came from, until it
/// can be shown.
async fn follow_one(
    ui: &str,
    show: Show,
    mut before: Option<Client>,
    wants: &mut mpsc::UnboundedReceiver<LineCommand>,
) -> (Option<LineCommand>, Option<Follow>) {
    let Show {
        mut follow, news, ..
    } = show;
    let mut connected = false;
    loop {
        let next = tokio::select! {
            biased;
            wanted = wants.recv() => {
                if let (Some(LineCommand::Leave(Some(then))), true) = (&wanted, connected) {
                    if leave(&mut follow, ui, *then).await && *then == Afterwards::End {
                        // It says so once everything is saved.
                        while let Ok(Some(_)) = follow.next().await {}
                    }
                }
                return (wanted, Some(follow));
            }
            next = follow.next() => next,
        };
        let (next, stays) = match next {
            Ok(Some(next)) => {
                connected = matches!(next, Followed::Update(_) | Followed::Answered(_));
                if connected {
                    before = None;
                }
                let stays = !ends_with(&next);
                (Heard::Followed(next), stays)
            }
            Ok(None) => (
                Heard::Gone {
                    error: None,
                    before: before.take(),
                },
                false,
            ),
            Err(error) => {
                let (error, before) = (Some(error), before.take());
                (Heard::Gone { error, before }, false)
            }
        };
        let moved = matches!(next, Heard::Followed(Followed::Moved(_)));
        if news.send(next).await.is_err() || !stays {
            return (wants.recv().await, moved.then_some(follow));
        }
    }
}

/// Whether nothing follows `next`.
fn ends_with(next: &Followed) -> bool {
    match next {
        Followed::Moved(_) => true,
        Followed::Ended(ended) => !ended.restarts,
        Followed::Update(_) | Followed::Answered(_) | Followed::Lost => false,
    }
}

/// Tells the session that the UI `ui` leaves it, after all that its user did
/// there. Returns whether the session ends.
async fn leave(follow: &mut Follow, ui: &str, then: Afterwards) -> bool {
    let left = follow.handle().act(Action::Leave {
        viewer: ui.to_owned(),
        then,
    });
    let read = async { while let Ok(Some(_)) = follow.next().await {} };
    tokio::select! {
        left = left => left.is_ok_and(|acted| acted.value == true),
        () = read => false,
    }
}
