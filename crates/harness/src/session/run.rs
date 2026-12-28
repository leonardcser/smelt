//! What the session does for as long as its process runs.

use super::platform_runtime::PlatformEvent;
use super::prompt;
use super::{Event, Session};
use crate::control::Endpoint;
use smelt_control::{Actor, EndedHow};
use smelt_core::lua::BringUpKind;
use smelt_core::part::Part;
use smelt_core::signals::{EventStub, NotificationOperation};
use smelt_core::StartupError;
use smelt_lifecycle::exit::{ExitKind, ExitStatus};
use smelt_lifecycle::Configured;
use std::rc::Rc;
use std::time::{Duration, Instant};

pub struct RunOptions {
    pub http_client: engine::HttpClient,
    /// The saved session to go on with.
    pub resume: Option<String>,
    pub initial_message: Option<String>,
    pub stay: super::Stay,
    pub handoff: Option<super::handoff::Handoff>,
}

impl Session {
    pub async fn run(&mut self, options: RunOptions) {
        self.launch(options).await;
        let mut first_pass = true;
        while !self.quit_is_pending() {
            let more = self.settle();
            self.publish_feed();
            if std::mem::take(&mut first_pass) && self.core.frontend.is_interactive() {
                // The UI shows the session before it reads the workspace.
                self.warmup_workspace_files();
                self.start_auto_reload();
            }
            if !self.quit_is_pending() {
                self.next_event(more).await;
            }
        }
        // Whoever waits for what this stops can tell why.
        self.publish_public_status();
        self.stop_for_exit();
        self.end().await;
    }

    async fn launch(&mut self, options: RunOptions) {
        let platform_startup = smelt_perf::perf::begin("startup:platform");
        self.platform.start(options.http_client);
        self.lifetime = options.stay.into();
        self.sync_control();
        if let Err(error) = self.core.session_control.initialize() {
            self.notify_warn(format!("session completion unavailable: {error}"));
        }
        drop(platform_startup);

        let lua_launch_startup = smelt_perf::perf::begin("startup:lua_launch");
        let mut failure = self.launch_lua().map(|failure| failure.to_string());
        if failure.is_some() && self.lifetime.once.is_some() {
            self.fail_once();
            return;
        }
        // A session that ran before keeps running, whatever changed since.
        let taken_over = options.handoff.is_some();
        if failure.is_none() {
            let (config, startup) = (&self.core.config, &self.core.startup_overrides);
            match config.check_startup(startup) {
                Err(error) if error.is_fatal() && !taken_over => {
                    let status = ExitStatus::failure(format!("error: {error}"));
                    self.request_quit(EndedHow::Failed, Some(status));
                    return;
                }
                Err(StartupError::Model { error, .. }) => {
                    self.notify_workspace_error_sticky(error.clone());
                    failure = Some(error);
                }
                Err(StartupError::Reasoning(_)) | Ok(()) => {}
            }
        }
        if let Some(handoff) = options.handoff {
            self.take_over(handoff).await;
        }
        self.fire_ready(BringUpKind::Launch);
        match &options.resume {
            Some(id) => self.resume(id),
            None => self.announce_session(),
        }
        drop(lua_launch_startup);

        if self.core.frontend.is_interactive() {
            self.list_claude_code_models();
        }
        self.conversation.finalize_tools();
        let model = self.core.config.active_model();
        let has_model = model.is_some();
        let auth_error = model.and_then(|model| self.managed_models.catalog().auth_error(model));
        if !taken_over {
            if let Some(failure) = &failure {
                self.end_unseen(failure);
            } else if let Some(error) = &auth_error {
                self.end_unseen(error);
            } else if self.lifetime.background() && !has_model {
                self.end_unseen("no model is available");
            }
        }
        if let Some(error) = auth_error {
            self.notify_operation_error_sticky(NotificationOperation::ModelCredentials, error);
        }
        self.warn_if_api_base_normalized();
        if self.notify_unavailable_cwd() && self.lifetime.once.is_some() {
            self.fail_once();
        }
        self.drain_signals_pending();
        if matches!(
            self.lua.project_trust,
            smelt_core::trust::TrustState::Untrusted { .. }
        ) {
            self.notify("project .smelt/ content not trusted; run /trust to load it".into());
        }
        self.lifetime.first_message = options.initial_message;
        self.lifetime.ready = !self.quit_is_pending();
    }

    /// Runs the message of the command line, once the session can take it.
    fn take_first_message(&mut self) {
        if self.is_opening() || self.quit_is_pending() {
            return;
        }
        let Some(message) = self.lifetime.first_message.take() else {
            return;
        };
        match self.lifetime.once {
            Some(_) => self.run_once(message),
            None => self.submit_initial_message(message),
        }
    }

    /// Does all there is to do now. Returns whether more may follow at once.
    fn settle(&mut self) -> bool {
        self.tick_runtime();
        let mut more = self.drain_idle_work();
        self.drain_engine_outputs();
        for completion in self.platform.drain_job_completions() {
            self.handle_job_completed(completion);
        }
        self.sync_background_calls();
        more |= self.drain_idle_work();
        self.go_on_with_held_turn();
        self.take_first_message();
        self.start_next_queued_input_if_idle();
        self.settle_session();
        more
    }

    /// Waits for what happens next and handles it. `more` asks for another
    /// pass right after what waits already.
    async fn next_event(&mut self, more: bool) {
        let now = self.core.clock.instant_now();
        let wakeup = self
            .next_wakeup(now)
            .map(|deadline| deadline.saturating_duration_since(now));
        let idle_exit = self.idle_exit_delay();
        let saved = self.conversation.open().persistence_wake();
        tokio::select! {
            biased;

            call = Endpoint::receive(&mut self.clients.control) => {
                call.serve(self).await;
            }

            _ = self.clients.viewers.lost() => self.viewer_lost(),

            event = self.platform.receive() => match event {
                PlatformEvent::Session(event) => self.handle_event(event),
                PlatformEvent::JobCompleted(completion) => self.handle_job_completed(completion),
            },

            _ = saved.notified() => self.drain_persist_reports(),

            Some(output) = self.core.engine.recv_output() => {
                self.dispatch_engine_output(output);
            }

            Some(_) = self.lua.receive_wakeup() => {
                self.lua.take_wakeups();
                self.flush_lua_callbacks();
                self.drive_lua_tasks();
            }

            () = self.lifecycle.auto_reload.changed() => {
                self.schedule_config_reload();
            }

            Some(event) = super::commands::Exec::next(&mut self.exec) => {
                self.handle_exec_event(event);
            }

            () = after(wakeup) => {
                self.tick_timers();
                self.drive_lua_tasks();
            }

            // The next pass looks at it again.
            () = after(idle_exit) => {}

            // What is left goes on only after every event above had its turn.
            () = std::future::ready(()), if more => {}
        }
    }

    /// When a timer, a Lua task, an unanswered action or a choice that settles
    /// is due next.
    fn next_wakeup(&self, now: Instant) -> Option<Instant> {
        let timers = self.core.timers.next_deadline();
        timers
            .into_iter()
            .chain(self.core.actions.deadline())
            .chain(self.lua.next_task_wakeup(now))
            .chain(self.runtime_sync_due())
            .min()
    }

    async fn end(&mut self) {
        self.prepare_restart().await;
        self.publish_public_status();
        let unsaved = self.finalize_graceful_shutdown().err();
        self.leave_queue();
        let session_id = self.conversation.id().to_owned();
        let archived = tokio::time::timeout(
            smelt_session::writer::DEFAULT_PERSISTENCE_DEADLINE,
            self.core.agents.flush(&session_id),
        )
        .await
        .unwrap_or_else(|_| Err("agent archive flush deadline elapsed".into()));
        self.core.engine.shutdown().await;
        if let Some(error) = unsaved.or(archived.err()) {
            eprintln!("smelt: persistence shutdown incomplete: {error}");
            self.exit_unsaved();
        }
        self.tell_followers_the_end().await;
        self.platform.shutdown();
    }

    /// Tells the user about each action no report showed in time.
    fn expire_actions(&mut self) {
        for message in self.core.expire_actions() {
            self.notify_error(message);
        }
    }

    pub fn tick_runtime(&mut self) {
        self.tick_timers();
        self.expire_actions();
        self.drain_persist_reports();
        self.publish_diff_signals();
        self.publish_public_status();
        self.save_changed_queue();
        self.restart_after_turn();
        self.follow_viewer_focus();
        self.drain_signals_pending();
        self.drive_lua_tasks();
        for _ in 0..self.conversation.take_finished_blocks() {
            self.core.signals.emit_dyn("block_done", Rc::new(EventStub));
        }
        self.pump_lua();
    }

    pub fn handle_event(&mut self, event: Event) {
        match event {
            Event::ManagedModelsRefreshCompleted { token, outcome } => {
                self.handle_managed_models_refresh(token, outcome)
            }
            Event::ManagedModelsRetry {
                provider,
                auth_revision,
                desired_revision,
            } => self.handle_managed_models_retry(provider, auth_revision, desired_revision),
            Event::ClaudeCodeModelsListed(models) => self.handle_claude_code_models_listed(models),
            Event::ManagedAuthChecked { snapshots } => self.handle_managed_auth_checked(snapshots),
            Event::McpStartupReady { readiness } => {
                let manager = self.core.mcp.as_ref();
                let warning = manager.and_then(|manager| manager.unavailable_warning(readiness));
                if let Some(wait) = self.mcp_wait.take() {
                    wait.release();
                }
                self.start_next_queued_input_if_idle();
                if let Some(warning) = warning {
                    self.notify_warn(warning);
                }
            }
            Event::TurnInputPrepared(result) => self.handle_turn_input_prepared(*result),
            Event::OwnershipRecoveryReady => self.poll_ownership_recovery(),
            Event::ContextWindow(update) => self.apply_context_window_update(*update),
            Event::RewindPrepared(result) => self.handle_rewind_worker_result(*result),
            Event::Terminate => {
                super::lifetime::log_end("signal");
                let by = Actor::Program;
                self.end_as(ExitKind::Terminated, EndedHow::Stopped { by });
                self.interrupt_once();
            }
        }
    }

    pub fn drain_persist_reports(&mut self) {
        if let Some(report) = self.conversation.open_mut().drain_report() {
            let session_id = self.conversation.id().to_owned();
            match &report.startup {
                Some(Ok(())) => self.conversation.restore_waiting(),
                Some(Err(cause)) => {
                    self.fail_pending_turn_submission(&cause.message);
                    self.notify_writer_startup_failure(cause);
                }
                None => {}
            }
            if report.durable {
                self.dismiss_session_save_failure_notification(&session_id);
            }
            if let Some(cause) = &report.failure {
                self.notify_session_persistence_failure(&session_id, cause);
            }
            if let Some(warning) = report.audit_warning {
                self.notify_warn(warning);
            }
        }
        self.poll_ownership_recovery();
        self.poll_pending_rewind();
    }

    /// Holds back the first turn while MCP servers still connect, so that it
    /// has their tools. Returns whether it waits.
    pub(super) fn wait_for_mcp_tools(&mut self) -> bool {
        if std::mem::replace(&mut self.mcp_awaited, true) {
            return false;
        }
        let manager = self.core.mcp.clone();
        let Some(manager) = manager.filter(|manager| !manager.controller_status().is_ready())
        else {
            return false;
        };
        let wait = self.core.busy.push_token("connecting MCP tools".into());
        self.mcp_wait = Some(wait);
        let events = self.platform.event_sender();
        tokio::spawn(async move {
            let ready = manager.wait_until_ready(smelt_mcp::STARTUP_DISCOVERY_WAIT);
            let _ = events.send(Event::McpStartupReady {
                readiness: ready.await,
            });
        });
        true
    }

    pub fn finalize_graceful_shutdown(&mut self) -> Result<(), String> {
        if self.agent_is_running() {
            self.stop_for_exit();
        }
        self.drain_signals_pending();
        self.stop_shell_jobs();
        let shutdown = self.shutdown_persist().err();
        let unflushed = self.session_document_has_unflushed_work().then(|| {
            let id = self.conversation.id();
            format!("session {id} still has unflushed changes")
        });
        match (unflushed, shutdown) {
            (Some(unflushed), Some(shutdown)) => Err(format!("{unflushed}; {shutdown}")),
            (Some(error), None) | (None, Some(error)) => Err(error),
            (None, None) => Ok(()),
        }
    }

    pub fn stop_shell_jobs(&mut self) {
        self.core.jobs.clear();
        let _ = self.platform.drain_job_completions();
    }

    pub(super) fn system_prompt_sections(&self) -> prompt::Sections {
        prompt::sections(&self.core, &self.lua, self.audience())
    }

    fn warmup_workspace_files(&mut self) {
        let files = &mut self.core.workspace_files;
        self.lua.shared().configure_file_search(files);
        let _ = files.warmup(self.lifecycle.workspace.cwd_path());
    }
}

/// Waits for `delay`, or forever without one.
async fn after(delay: Option<Duration>) {
    match delay {
        Some(delay) => tokio::time::sleep(delay).await,
        None => std::future::pending().await,
    }
}
