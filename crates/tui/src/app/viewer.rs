//! Showing a session in the terminal.
//!
//! [`Viewer`] knows the session. This draws what it learns with the config of
//! this UI, and gives it what the user does.

mod asks;
mod session;
mod typing;

pub(crate) use session::ViewerAccess;

use super::session_preview::SessionPreview;
use super::transcript::TranscriptNavigationDirection;
use super::transcript_seek::{Needs, Side};
use super::{NotificationOperation, QueueStage, Role, TuiApp};
use crate::commands::CommandSource;
use crate::input::PromptCut;
use protocol::feed::{self, AgentUpdate, Desync, Earlier, Event, Update};
use smelt_control::{Action, Afterwards, Prompt, SessionChange};
use smelt_core::host::SessionStatus;
use smelt_core::messages::{MessageKind, Notice};
use smelt_core::part::Part;
use smelt_core::typed;
use smelt_edit::{tail_scroll_top, AttachedText, RowIndex};
use smelt_lifecycle::exit::{ExitKind, ExitStatus};
use smelt_transcript::feed::Replica;
use smelt_transcript::transcript_model::{BlockHistory, BlockId};
use smelt_viewer::{part, News, Next, Opened, Viewer, PLENTY_BYTES};

/// How many screens of the transcript are left above or below the viewport when
/// the viewer asks for the entries that come next.
pub(super) const FETCH_AHEAD: u64 = 10;

/// How close the view gets to the end of `rows` known rows before a viewer with
/// plenty of entries asks for more. Few rows may show many bytes, and then it
/// keeps fewer of them ready.
fn close_rows(screen: RowIndex, rows: RowIndex) -> RowIndex {
    (screen * FETCH_AHEAD).min(rows / 8).max(screen * 2)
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
        viewer.present(focused, holds, last_input, now);
    }

    pub(super) fn handle_news(&mut self, news: News) {
        match news {
            News::Update(mut update) => {
                let agent = update.agent.take();
                self.show_update(*update);
                if let Some(agent) = agent {
                    self.show_agent_update(agent);
                }
            }
            News::Lost => self.notify_operation_error_sticky(
                NotificationOperation::SessionConnection,
                "connection to the session lost; reconnecting".into(),
            ),
            News::Revived => self.notify_warn("the session had stopped and starts again".into()),
            News::Moved(session) => self.show_saved_session(&session, None),
            News::NotOpened { back, error } => {
                self.show_next(*back, None);
                self.notify_operation_error_sticky(
                    NotificationOperation::SessionLoad,
                    format!("cannot open the session: {error}"),
                );
            }
            News::Ended { code, message } => self.request_quit(Some(ExitStatus { code, message })),
            News::Acted { error, back } => {
                if let Some(error) = error {
                    self.notify_error(error);
                }
                self.publish_status_signals();
                self.change_transcript(Viewer::show_sent);
                if let Some(prompt) = back {
                    self.take_back(prompt);
                }
            }
            News::Found(found) => self.show_found(found),
            News::Projects(projects) => self.core.reset_projects(projects),
        }
        self.request_continuation_render();
    }

    /// Shows the saved or running `session` from now on. `leaves` tells what
    /// becomes of the one shown now, if the user leaves it.
    pub(crate) fn show_saved_session(&mut self, session: &str, leaves: Option<Afterwards>) {
        let Some(viewer) = self.viewer_mut() else {
            return;
        };
        if viewer.client().session() == session {
            return;
        }
        if let Some(address) = viewer.on_other_machine(session) {
            self.tell_session(&address);
            self.restart_on(address, leaves);
            return;
        }
        let next = viewer.saved(session);
        self.show_next(next, leaves);
    }

    /// Ends the session shown now and shows a new one, with what its user chose
    /// for this one.
    pub(crate) fn show_new_session(&mut self) -> Result<(), String> {
        let now = protocol::clock::unix_time_ms(self.core.clock.as_ref());
        let key = smelt_session::new_session_id(now, self.core.env.pid());
        let status = self.session_status();
        let viewer = self.viewer().ok_or("no UI shows this session")?;
        let next = viewer.new_session(key, status);
        self.show_next(next, Some(Afterwards::End));
        // It has nothing to show.
        self.clear_transcript();
        self.transcript_win_mut().follow_tail();
        self.app_focus = super::AppFocus::Prompt;
        self.publish_status_signals();
        Ok(())
    }

    fn show_next(&mut self, next: Next, leaves: Option<Afterwards>) {
        self.cancel_live_search(false);
        self.tell_session(&next.address());
        if let Some(viewer) = self.viewer_mut() {
            let settled = viewer.show_next(next, leaves);
            self.hide_asks(settled);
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

    /// Tells the session that this UI is gone, and waits until it ended if the
    /// user wants that.
    pub(super) async fn leave_session(&mut self) {
        let then = self.leaves_session_to();
        if let Some(viewer) = self.viewer_mut() {
            viewer.leave(then).await;
        }
    }

    /// Has the viewer `change` what this UI has of the transcript.
    fn change_transcript<T>(
        &mut self,
        change: impl FnOnce(&mut Viewer, &mut BlockHistory) -> T,
    ) -> Option<T> {
        let Role::Viewer(viewer) = &mut self.role else {
            return None;
        };
        let history = self.transcript.history_mut();
        let changed = change(viewer, history);
        let lacks_end = viewer.lacks_end(history);
        self.transcript.set_lacks_end(lacks_end);
        Some(changed)
    }

    /// Lets the time pass that the session does not tell.
    pub(super) fn pass_time(&mut self) {
        let now = self.core.clock.instant_now();
        self.change_transcript(|viewer, history| viewer.pass_time(history, now));
        self.change_agent_preview(|replica, history| {
            let before = history.change_revision();
            replica.pass_time(history, now);
            Ok(history.change_revision() != before)
        });
    }

    /// Has the session send the transcript of `agent` too, and of no other.
    pub(super) fn watch_agent(&mut self, agent: Option<&str>) {
        if let Some(viewer) = self.viewer_mut() {
            viewer.watch_agent(agent);
        }
    }

    fn show_agent_update(&mut self, update: AgentUpdate) {
        let now = self.core.clock.instant_now();
        let watched = self.viewer_mut().and_then(Viewer::agent_mut);
        if watched.is_some_and(|(session, _)| session == update.session) {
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
        let Some((session, replica)) = viewer.agent_mut() else {
            return;
        };
        let Some(preview) = self.transcript.previews.get_mut(session) else {
            return;
        };
        match change(replica, preview.document.history_mut()) {
            Ok(true) => {
                let session = session.to_owned();
                self.refresh_agent_preview(&session);
            }
            Ok(false) => {}
            Err(_) => viewer.restart_agent(),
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
        let shows = self.viewer().is_some_and(Viewer::has_started);
        let read = match update.reset && shows {
            true => self.reading_position(),
            false => None,
        };
        match update.reset {
            true => self.clear_transcript(),
            false => self.forget_distant_entries(),
        }
        let answered = update.page.is_some() || update.unread;
        let late = update.page.as_ref().is_some_and(|page| self.is_late(page));
        let brings_page = update.page.is_some() && !late;
        // What waits for earlier entries goes on from the same content, which
        // moves down.
        let width = self.transcript_width() as u16;
        let sought = self.transcript.seek.side_in(super::TRANSCRIPT_WIN);
        let moves_down = brings_page && sought == Some(Side::Before);
        let anchors = moves_down.then(|| self.capture_transcript_view_anchors(width, false));
        let shown =
            self.change_transcript(|viewer, history| viewer.show(history, &mut update, late, now));
        let Some(changes) = shown.flatten() else {
            return;
        };
        let update = &update;
        if let Some(anchors) = anchors {
            self.restore_transcript_view_anchors(width, anchors);
        }
        let page = update.page.as_ref();
        if page
            .is_some_and(|page| matches!(page.wanted, feed::Wanted::At { .. }) && !page.is_gone())
        {
            self.restart_transcript_view();
        }
        if let Some(growth) = update.transcript.as_ref().filter(|_| !update.reset) {
            self.show_growth(growth);
        }
        if changes.status {
            self.publish_status_signals();
        }
        if let Some(opened) = changes.opened {
            self.announce_session(opened);
        }
        // Its project may have a config of its own.
        if let Some(cwd) = changes.cwd {
            self.follow_cwd(&cwd);
        }
        if changes.commands {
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
        if let Some(asks) = changes.asks {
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
            if let Some((at, screen_row)) = read {
                self.go_to_transcript_position(at, Some(screen_row));
            }
        }
        if changes.restarted {
            self.restart_after_session();
        }
    }

    /// The session goes on in the installed smelt. This UI does too, with its
    /// draft, unless the user would lose something in it.
    fn restart_after_session(&mut self) {
        if !self.session_is_here()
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
        let model = |key: &str| self.core.resolve_model(key).ok();
        match self.viewer() {
            Some(viewer) => viewer.shown_status(configured, model),
            None => configured(),
        }
    }

    /// Tells Lua which session this UI shows from now on.
    fn announce_session(&mut self, opened: Opened) {
        let Opened { session, before } = opened;
        if let Some(before) = before {
            self.bump_epoch("session_epoch");
            let signals = &mut self.core.signals;
            signals.emit_dyn("session_ended", std::rc::Rc::new(before));
        }
        let signals = &mut self.core.signals;
        signals.emit_dyn("session_started", std::rc::Rc::new(session));
    }

    /// Registers the commands that only the session has, so they can be typed
    /// and completed here.
    pub(super) fn offer_session_commands(&mut self) {
        let Some(commands) = self.viewer().map(|viewer| viewer.commands().clone()) else {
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
        let earlier = viewer.earlier();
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
        let earlier = self.viewer()?.earlier();
        let record = usize::try_from(record.saturating_sub(earlier)).unwrap_or(last);
        history.block_at_record(record.min(last))
    }

    /// Whether the transcript has entries before the ones that this UI has.
    pub(super) fn lacks_transcript_start(&self) -> bool {
        let viewer = self.viewer();
        viewer.is_some_and(|viewer| viewer.earlier() > 0)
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

    /// Keeps only the known entries near the view once there are too many of them.
    /// Scrolling and jumps bring the others back.
    fn forget_distant_entries(&mut self) {
        let Some(viewer) = self.viewer() else {
            return;
        };
        let goes_to_places = viewer.goes_to_places();
        let selected = self.transcript_is_selected();
        if !viewer.knows_too_much(self.transcript.history(), selected) {
            return;
        }
        let Some((first, last)) = self.entries_in_use() else {
            return;
        };
        let end = self.transcript.history().blocks().last().copied();
        // Without pages of any place, nothing brings the last entries back.
        let last = end.filter(|_| !goes_to_places).unwrap_or(last);
        let width = self.transcript_width() as u16;
        let follows = self.transcript_win().is_following_tail();
        let anchors = self.capture_transcript_view_anchors(width, follows);
        self.change_transcript(|viewer, history| {
            viewer.forget_distant(history, (first, last), selected);
        });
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
        let needs = self.transcript.seek.needs_in(super::TRANSCRIPT_WIN);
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
        let wanted = match needs {
            Some(Needs::Before { through }) => before(through),
            Some(Needs::After) => after(),
            Some(Needs::At(at)) => Some(feed::Wanted::At { at }),
            Some(Needs::Found) => None,
            None if viewer.waits_for_page() => None,
            None => {
                let screen = u64::from(self.layout.viewport_rows());
                let top = self.transcript_scroll_top();
                let rows = self.transcript_win().viewport.map_or(0, |it| it.total_rows);
                let ahead = match history.resident_retained_bytes() >= PLENTY_BYTES {
                    true => close_rows(screen, rows),
                    false => screen * FETCH_AHEAD,
                };
                let near_start = top <= ahead || !viewer.prompt_known();
                let near_end = top + screen + ahead >= rows;
                let start = near_start.then(|| before(None)).flatten();
                start.or_else(|| near_end.then(after).flatten())
            }
        };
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
        let waits = self.viewer().and_then(|viewer| viewer.waits_as(stage));
        self.send_prompt(
            typed::prompt(&text, self.prompt.input.skip_shell_escape()),
            stage,
        );
        self.commit_prompt_submission(cut);
        self.prompt.history.push(typed);
        self.emit_prompt_submit(waits);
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
            self.change_transcript(Viewer::show_sent);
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
        self.viewer().is_some_and(Viewer::has_queued)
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
            viewer.change(change);
            self.publish_status_signals();
        }
    }

    /// Whether the session does something besides a turn.
    pub(crate) fn session_is_busy(&self) -> bool {
        let viewer = self.viewer();
        viewer.is_some_and(|viewer| viewer.works() && !viewer.engine_state().turn_active)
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
        self.viewer().is_some_and(Viewer::works)
    }
}
