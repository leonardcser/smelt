//! The session behind the UI under test.
use super::part::TestPart;
use super::{Parts, TestApp};
use crate::app::TuiApp;
use engine::EngineHandle;
use smelt_control::{Afterwards, Followed};
use smelt_core::host::LuaPart;
use smelt_harness::control::link::Link;
use smelt_harness::session::turn::TurnEnd;
use smelt_harness::session::Session;
use smelt_viewer::{LineCommand, Opening, Show};
use std::sync::OnceLock;
use tokio::runtime::Runtime;
use tokio::sync::mpsc::UnboundedReceiver;

pub(super) struct Linked {
    link: Link,
    /// The sessions that the UI shows next.
    shows: UnboundedReceiver<LineCommand>,
}

/// Runs what the session and the UI put on other threads, while the test holds
/// its own.
fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("start the test runtime")
    })
}

impl Linked {
    /// Links `session` to the UI that says what it shows through `shows`.
    pub fn new(session: &mut Session, mut shows: UnboundedReceiver<LineCommand>) -> Self {
        let show = next(&mut shows).expect("the UI shows a session");
        Self {
            link: link(session, show),
            shows,
        }
    }
}

/// The session that the UI shows next, if it wants another.
fn next(shows: &mut UnboundedReceiver<LineCommand>) -> Option<Show> {
    match shows.try_recv() {
        Ok(LineCommand::Show(show)) => Some(*show),
        Ok(LineCommand::Leave(_)) | Err(_) => None,
    }
}

fn link(session: &mut Session, show: Show) -> Link {
    let viewer = show.follow.viewer().expect("a UI follows").clone();
    Link::new(session, viewer, show.follow.into_orders())
}

/// Runs the Lua of `part` that waits for what it heard.
fn run_waiting_lua(part: &mut dyn TestPart) {
    part.publish_diff_signals();
    part.drain_signals_pending();
    part.pump_lua();
    part.drive_lua_tasks();
}

impl TestApp {
    /// The session, if the UI shows one, and the UI.
    pub(crate) fn parts(&mut self) -> impl Iterator<Item = &mut dyn TestPart> {
        let session = self.linked.is_some();
        let session = session.then_some(&mut self.session as &mut dyn TestPart);
        session
            .into_iter()
            .chain([&mut self.tui as &mut dyn TestPart])
    }

    pub(super) fn unanswered_calls(&self) -> usize {
        self.linked
            .as_ref()
            .map_or(0, |linked| linked.link.unanswered())
    }

    /// Lets the session and the UI hear each other until neither has anything
    /// new to say. Returns whether one of them had.
    pub(crate) fn sync(&mut self) -> bool {
        self.sync_with(|_| {})
    }

    /// The same, with `seen` called after each thing that the UI hears, when it
    /// may draw a frame.
    pub(crate) fn sync_with(&mut self, mut seen: impl FnMut(&mut TuiApp)) -> bool {
        let _runtime = runtime().enter();
        if self.linked.is_some() {
            self.session.settle_session();
            self.tui.present_to_session();
        }
        for round in 0..10_000 {
            let Some(Linked { link, shows }) = &mut self.linked else {
                return round > 0;
            };
            let heard = link.listen(&mut self.session);
            if heard {
                run_waiting_lua(&mut self.session);
                self.session.settle_session();
            }
            if let Some(show) = next(shows) {
                self.run_shown(show);
                continue;
            }
            let mut told = false;
            if let Some(followed) = link.next(&mut self.session) {
                self.hear(followed);
                seen(&mut self.tui);
                told = true;
            }
            while let Some(news) = self.tui.viewer_mut().and_then(|viewer| viewer.take_news()) {
                self.tui.handle_news(news);
                seen(&mut self.tui);
                told = true;
            }
            if told {
                run_waiting_lua(&mut self.tui);
                self.quit |= self.tui.dispatch_held_keys(&mut std::io::sink());
            }
            if heard || told {
                continue;
            }
            if !self.session.quit_is_pending() {
                return round > 0;
            }
            self.end_session();
        }
        panic!("the session and the UI do not settle");
    }

    /// Gives the UI what it follows.
    fn hear(&mut self, followed: Followed) {
        let viewer = self.tui.viewer_mut();
        if let Some(news) = viewer.and_then(|viewer| viewer.hear_followed(followed)) {
            self.tui.handle_news(news);
        }
    }

    /// Ends the session like its main loop does once it quits. After a restart
    /// the UI goes on with it.
    fn end_session(&mut self) {
        let mut linked = self.linked.take().expect("the UI shows a session");
        let restarts = self.session.end_feed().restarts;
        let last = linked.link.next(&mut self.session);
        self.hear(last.expect("the last update"));
        if restarts {
            let id = self.session.conversation.id().to_owned();
            let new = self.session.core.sessions.reader(&id).is_err();
            self.run_session(&id, new);
            linked.link.reconnect(&mut self.session);
            self.linked = Some(linked);
        }
    }

    /// Runs the session that the UI shows next in place of the one before, as a
    /// process of its own would.
    fn run_shown(&mut self, show: Show) {
        let id = show.follow.client().session().to_owned();
        let new = matches!(show.opening, Opening::New { .. });
        if !new && self.session.conversation.id() != id {
            if let Err(error) = self.session.core.sessions.reader(&id) {
                let host = show.follow.client().host();
                let before = host.session(self.session.conversation.id());
                show.fail(error.to_string().into(), Some(before));
                return;
            }
        }
        if self.session.conversation.id() != id {
            if show.leaves == Some(Afterwards::End) {
                self.session.discard_turn(TurnEnd::Cancelled { by: None });
            }
            self.run_session(&id, new);
        }
        let linked = self.linked.as_mut().expect("the UI shows a session");
        linked.link = link(&mut self.session, show);
    }

    /// Replaces the session part with one that runs `id`.
    fn run_session(&mut self, id: &str, new: bool) {
        self.close_session();
        let (engine, commands, injector) = EngineHandle::for_test();
        let parts = Parts {
            session_id: new.then(|| id.to_owned()),
            cwd: self.tui.core.env.cwd(),
            ..self.parts.clone()
        };
        let session = parts.session(engine);
        let mut before = std::mem::replace(&mut self.session, session);
        // A process of its own finds the same models.
        let models = std::mem::take(&mut before.core.config.available_models);
        self.session.core.config.available_models = models;
        if self.cmd_rx.is_some() {
            self.cmd_rx = Some(commands);
            self.output_injector = Some(injector);
        } else {
            // The test has an engine of its own, and no other.
            self.session.core.engine = before.core.engine;
        }
        if !new {
            self.session.resume(id);
            assert_eq!(self.session.conversation.id(), id, "open session");
        }
        if let Some(commands) = &mut self.cmd_rx {
            while commands.try_recv().is_ok() {}
        }
    }

    /// Runs the session `id`, and shows it in the UI.
    pub(crate) fn show_session(&mut self, id: &str) {
        self.sync();
        LuaPart::show_session(&mut self.tui, id.to_owned()).expect("show session");
        self.sync();
    }

    /// Starts over with a session whose process does not start.
    pub(crate) fn fail_to_start_over(&mut self, error: &str) {
        self.sync();
        self.tui.show_new_session().expect("start over");
        let linked = self.linked.as_mut().expect("the UI shows a session");
        let show = next(&mut linked.shows).expect("the UI shows another one");
        let before = show
            .follow
            .client()
            .host()
            .session(self.session.conversation.id());
        show.fail(error.to_owned().into(), Some(before));
        self.sync();
        // What the UI sent there is lost only now.
        drop(show);
        self.sync();
    }

    /// Saves and releases the session like a process that ends.
    pub(super) fn close_session(&mut self) {
        let open = self.session.conversation.open_mut();
        let _ = open.close_until(super::wait_deadline());
    }
}
