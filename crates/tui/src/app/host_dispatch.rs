//! The engine's calls into the TUI. Request hooks run through the shared
//! driver in [`smelt_harness::session_host::requests`]; the TUI adds a project
//! refresh before each provider request and the compaction phase and queued
//! handoff around a hook.

use crate::app::cwd::PreparedProjectContext;
use crate::app::lua_lifecycle::{CwdCause, CwdChange, CwdOwner, LuaTransition};
use crate::app::working::TurnPhase;
use crate::app::TuiApp;
use engine::HostCall;
use smelt_harness::session_host::requests::{self, PendingRequest};

#[derive(Default)]
pub(super) struct HostWorkState {
    project_request: Option<ProjectRequest>,
    /// The compaction the pending request hook runs; it ends with the hook.
    hook_compaction: Option<super::BusyToken>,
    context_recalculation: Option<super::BusyToken>,
    /// A native agent compacts its own context, during a turn or between turns.
    native_compaction: bool,
}

struct ProjectRequest {
    cancel_generation: u64,
    request: PendingRequest,
    refresh: ProjectRefresh,
}

/// How a provider request brings its project context up to date.
enum ProjectRefresh {
    /// Re-read the session cwd's project off the main thread.
    Context {
        target_cwd: std::path::PathBuf,
        lua_generation: u64,
        runtime_revision: u64,
        preparation: super::cwd::ProjectPreparation,
    },
    /// A Lua transition loads every input again: the process cwd was renamed,
    /// or the user wants a reload before the turn goes on.
    Lua { previous_context: String },
}

/// An actual context recalculation, independent of request-hook waiting.
/// The hook may revoke the token even while Lua retains this handle.
pub(crate) struct ContextRecalculation(super::BusyToken);

impl Drop for ContextRecalculation {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl smelt_core::host::ContextWork for ContextRecalculation {
    fn alive(&self) -> bool {
        self.0.is_active()
    }

    fn remove(&self) -> bool {
        self.0.release()
    }
}

/// Delivers the replies request hooks made during a Lua entry.
pub(crate) fn drain_deferred_host_replies(app: &mut TuiApp) {
    requests::drain(app);
    app.sync_compaction_phase();
}

impl TuiApp {
    pub(crate) fn begin_context_recalculation(&mut self, label: String) -> ContextRecalculation {
        ContextRecalculation(self.start_context_recalculation(label))
    }

    fn start_context_recalculation(&mut self, label: String) -> super::BusyToken {
        if let Some(previous) = self.host_work.context_recalculation.take() {
            previous.release();
            self.clear_compaction_preview();
        }
        let token = self.busy_stack.push_context_recalculation_token(label);
        if self.request_hook_is_current() {
            self.finish_hook_compaction();
            self.host_work.hook_compaction = Some(token.clone());
        }
        self.host_work.context_recalculation = Some(token.clone());
        self.sync_compaction_phase();
        token
    }

    fn request_hook_is_current(&self) -> bool {
        use smelt_harness::session_host::SessionFrontend;
        self.conversation
            .runtime
            .request_hooks
            .pending_run()
            .is_some_and(|run| Some(run) == self.active_run())
    }

    fn finish_hook_compaction(&mut self) {
        if let Some(token) = self.host_work.hook_compaction.take() {
            token.release();
        }
    }

    /// A native agent starts compacting its own context. A running turn shows
    /// the same phase and transcript preview as a smelt compaction, until
    /// `end_native_compaction`.
    pub(crate) fn begin_native_compaction(&mut self) {
        self.host_work.native_compaction = true;
        if !self.agent_is_running() {
            return;
        }
        self.start_context_recalculation("compacting".into());
        self.conversation
            .update_compaction_preview(String::new(), std::time::Instant::now());
    }

    pub(crate) fn end_native_compaction(&mut self) {
        if !std::mem::take(&mut self.host_work.native_compaction) {
            return;
        }
        if let Some(token) = &self.host_work.context_recalculation {
            token.release();
        }
        self.sync_compaction_phase();
    }

    pub(super) fn native_agent_compacts(&self) -> bool {
        self.host_work.native_compaction
    }

    pub(super) fn cancel_request_hook(&mut self) {
        if let Some(project) = self.host_work.project_request.take() {
            self.discard_request_cwd_change(&project);
            let _ = project
                .request
                .reply
                .send(smelt_kernel::RequestDecision::Stop.into());
        }
        requests::cancel(self);
    }

    pub(super) fn defer_queued_compaction_handoff(&mut self) -> bool {
        let compacting = self
            .host_work
            .hook_compaction
            .as_ref()
            .is_some_and(super::BusyToken::is_active);
        requests::defer_for_compaction(self, compacting)
    }

    pub(super) fn settle_request_hook(&mut self) {
        self.finish_hook_compaction();
        self.sync_compaction_phase();
    }

    fn sync_compaction_phase(&mut self) {
        let compacting = self
            .host_work
            .context_recalculation
            .as_ref()
            .is_some_and(super::BusyToken::is_active);
        if !compacting && self.host_work.context_recalculation.take().is_some() {
            self.clear_compaction_preview();
        }
        if self.agent_is_running() {
            if compacting && !self.working.is_compacting() {
                self.working.begin(TurnPhase::Compacting);
            } else if !compacting && self.working.is_compacting() {
                self.working.begin(TurnPhase::Working);
            }
        }
    }

    pub(crate) fn dispatch_host_call(&mut self, call: HostCall) {
        match call {
            HostCall::PrepareRequest {
                turn_id,
                messages,
                estimated_tokens,
                reply,
            } if self.active_agent_turn_id() == Some(turn_id) => {
                let request = PendingRequest {
                    turn_id,
                    messages,
                    estimated_tokens,
                    reply,
                };
                if self.holds_for_restart() {
                    self.hold_turn(request);
                } else {
                    self.prepare_project_request(request);
                }
            }
            call => requests::dispatch(self, call),
        }
    }

    fn prepare_project_request(&mut self, request: PendingRequest) {
        if let Some(previous) = self.host_work.project_request.take() {
            self.discard_request_cwd_change(&previous);
            let _ = previous
                .request
                .reply
                .send(smelt_kernel::RequestDecision::Stop.into());
        }
        let target_cwd = self.current_project_cwd();
        let cancel_generation = self.conversation.runtime.turns.cancel_generation();
        // A renamed process cwd moves the session there before the request
        // continues.
        let renamed = target_cwd != self.core.env.cwd();
        if renamed || self.reloads_before_request() {
            self.host_work.project_request = Some(ProjectRequest {
                cancel_generation,
                request,
                refresh: ProjectRefresh::Lua {
                    previous_context: self.current_context_note_text(),
                },
            });
            if renamed {
                self.request_lua_transition(LuaTransition::cwd(CwdChange {
                    target: target_cwd,
                    cause: CwdCause::Rename,
                    owner: CwdOwner::Request,
                }));
            }
            return;
        }
        let root = std::path::Path::new(&self.core.config.settings.worktree_root);
        if let Some(prepared) = self.workspace.reusable_preparation(&target_cwd, root) {
            self.finish_project_request(request, cancel_generation, Ok(prepared));
            return;
        }
        if let Some(error) = self.unavailable_cwd_error() {
            let _ = request
                .reply
                .send(smelt_kernel::RequestDecision::Abort(error).into());
            return;
        }
        match self.prepare_project_context(target_cwd.clone()) {
            Ok(preparation) => {
                self.host_work.project_request = Some(ProjectRequest {
                    cancel_generation,
                    request,
                    refresh: ProjectRefresh::Context {
                        target_cwd,
                        lua_generation: self.lua.id,
                        runtime_revision: self.core.config.revision,
                        preparation,
                    },
                })
            }
            Err(error) => {
                let _ = request
                    .reply
                    .send(smelt_kernel::RequestDecision::Abort(error).into());
            }
        }
    }

    /// A request that stops waiting for its cwd transition withdraws it.
    fn discard_request_cwd_change(&mut self, project: &ProjectRequest) {
        if matches!(project.refresh, ProjectRefresh::Lua { .. })
            && matches!(
                self.lua.pending_cwd_change().map(|change| &change.owner),
                Some(CwdOwner::Request)
            )
        {
            self.withdraw_cwd_change("its request stopped waiting");
        }
    }

    #[cfg(any(test, feature = "harness"))]
    pub(super) fn project_context_pending(&self) -> bool {
        self.host_work.project_request.is_some()
    }

    /// Refresh before every provider request, including those following tools.
    /// The engine waits for the snapshot, while the terminal keeps processing input.
    pub(super) fn poll_project_request(&mut self) -> bool {
        let Some(project) = self.host_work.project_request.as_ref() else {
            return false;
        };
        if self.active_agent_turn_id() != Some(project.request.turn_id)
            || self.conversation.runtime.turns.cancel_generation() != project.cancel_generation
        {
            let project = self.host_work.project_request.take().unwrap();
            self.discard_request_cwd_change(&project);
            let _ = project
                .request
                .reply
                .send(smelt_kernel::RequestDecision::Stop.into());
            return true;
        }
        let ProjectRefresh::Context {
            target_cwd,
            lua_generation,
            runtime_revision,
            preparation,
        } = &project.refresh
        else {
            return false;
        };
        let prepared = match preparation.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return false,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("project preparation worker stopped".into())
            }
        };
        let stale = *lua_generation != self.lua.id
            || *runtime_revision != self.core.config.revision
            || *target_cwd != self.current_project_cwd();
        let project = self.host_work.project_request.take().unwrap();
        if stale {
            self.prepare_project_request(project.request);
            return true;
        }
        self.finish_project_request(project.request, project.cancel_generation, prepared);
        true
    }

    /// Whether a provider request waits for a Lua transition.
    pub(super) fn request_waits_for_lua(&self) -> bool {
        let request = self.host_work.project_request.as_ref();
        request.is_some_and(|project| matches!(project.refresh, ProjectRefresh::Lua { .. }))
    }

    /// Continue the request that waited for its Lua transition.
    pub(super) fn resume_project_request_after_lua(&mut self, result: Result<(), String>) {
        let Some(project) = self.host_work.project_request.take() else {
            return;
        };
        let ProjectRefresh::Lua { previous_context } = &project.refresh else {
            self.host_work.project_request = Some(project);
            return;
        };
        let result = result.map(|()| self.publish_context_note_change(previous_context));
        self.reply_project_request(project.request, project.cancel_generation, result);
    }

    fn finish_project_request(
        &mut self,
        request: PendingRequest,
        cancel_generation: u64,
        prepared: Result<PreparedProjectContext, String>,
    ) {
        let result = prepared.map(|prepared| self.install_prepared_project_context(prepared));
        self.reply_project_request(request, cancel_generation, result);
    }

    fn reply_project_request(
        &mut self,
        request: PendingRequest,
        cancel_generation: u64,
        context_changed: Result<bool, String>,
    ) {
        match context_changed {
            Ok(context_changed) => {
                if self.active_agent_turn_id() != Some(request.turn_id)
                    || self.conversation.runtime.turns.cancel_generation() != cancel_generation
                {
                    let _ = request
                        .reply
                        .send(smelt_kernel::RequestDecision::Stop.into());
                    return;
                }
                requests::prepare(self, request, context_changed);
            }
            Err(error) => {
                let _ = request
                    .reply
                    .send(smelt_kernel::RequestDecision::Abort(error).into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{Content, Message};
    use smelt_kernel::PreparedRequestMessages;
    use tokio::sync::oneshot;

    /// Sends a provider request to a hook that keeps its reply function, and
    /// returns that function.
    fn pending_prepare_reply(
        app: &mut crate::app::test_harness::TestApp,
        turn_id: u64,
    ) -> (mlua::Function, oneshot::Receiver<engine::RequestReply>) {
        app.tui.lua.core_shared().hooks.prepare_request.clear();
        assert!(app.run_lua(
            "smelt.engine.on_prepare_request(function(_, reply) _G.pending_reply = reply end)"
        ));
        let (reply, response) = oneshot::channel();
        app.dispatch_host_call(HostCall::PrepareRequest {
            turn_id,
            messages: PreparedRequestMessages::model_only(Vec::new()),
            estimated_tokens: 0,
            reply,
        });
        let callback = app.tui.lua.lua().globals().get("pending_reply").unwrap();
        (callback, response)
    }

    #[test]
    fn project_request_retries_results_when_cwd_is_renamed_during_preparation() {
        use crate::app::test_harness::{test_environment_guard, TestApp};

        for stale_error in [false, true] {
            let environment = test_environment_guard();
            let root = tempfile::tempdir().unwrap();
            let root_path = std::fs::canonicalize(root.path()).unwrap();
            let original = root_path.join("original");
            let renamed = root_path.join("renamed");
            std::fs::create_dir(&original).unwrap();
            std::env::set_current_dir(&original).unwrap();
            let mut app = TestApp::builder()
                .with_cwd(&original)
                .build_with_test_environment_guard(&environment);
            app.start_turn(42);
            app.tui.lua.core_shared().hooks.prepare_request.clear();
            let prepared = app
                .tui
                .prepare_project_context(original.clone())
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            let (reply, mut response) = oneshot::channel();
            app.tui.dispatch_host_call(HostCall::PrepareRequest {
                turn_id: 42,
                messages: PreparedRequestMessages::model_only(Vec::new()),
                estimated_tokens: 0,
                reply,
            });
            let (tx, rx) = std::sync::mpsc::channel();
            let Some(ProjectRequest {
                refresh: ProjectRefresh::Context { preparation, .. },
                ..
            }) = app.tui.host_work.project_request.as_mut()
            else {
                panic!("request waits for its project context");
            };
            *preparation = rx;
            std::fs::rename(&original, &renamed).unwrap();
            tx.send(if stale_error {
                Err("stale missing cwd".into())
            } else {
                prepared
            })
            .unwrap();
            app.wait_for_project_context();
            assert!(matches!(
                response.try_recv().unwrap().decision,
                smelt_kernel::RequestDecision::Continue
            ));
            assert_eq!(app.core_probe().env.cwd(), renamed);
        }
    }

    #[test]
    fn project_request_reuses_workspace_inputs_until_they_change() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(42);
        app.tui.lua.core_shared().hooks.prepare_request.clear();
        let request = |app: &mut crate::app::test_harness::TestApp| {
            let (reply, response) = oneshot::channel();
            app.tui.dispatch_host_call(HostCall::PrepareRequest {
                turn_id: 42,
                messages: PreparedRequestMessages::model_only(Vec::new()),
                estimated_tokens: 0,
                reply,
            });
            let preparing = app.tui.project_context_pending();
            app.wait_for_project_context();
            let mut response = response;
            assert!(matches!(
                response.try_recv().unwrap().decision,
                smelt_kernel::RequestDecision::Continue
            ));
            preparing
        };

        assert!(
            request(&mut app),
            "the first request prepares the workspace"
        );
        assert!(!request(&mut app), "an unchanged workspace is reused");

        let cwd = app.core_probe().env.cwd();
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&cwd)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(request(&mut app), "a new repository is discovered again");
        assert!(
            app.tui.core.projects.active().repository_key.is_some(),
            "the request installed the new repository"
        );
    }

    #[test]
    fn project_request_does_not_recover_missing_workspace_from_unrelated_process_cwd() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let cwd = app.core_probe().env.cwd();
        std::fs::remove_dir(&cwd).unwrap();
        app.start_turn(42);
        let (reply, mut response) = oneshot::channel();
        app.dispatch_host_call(HostCall::PrepareRequest {
            turn_id: 42,
            messages: PreparedRequestMessages::model_only(Vec::new()),
            estimated_tokens: 0,
            reply,
        });
        assert!(
            matches!(response.try_recv().unwrap().decision, smelt_kernel::RequestDecision::Abort(error)
            if error.contains("working directory unavailable"))
        );
        assert_eq!(app.core_probe().env.cwd(), cwd);
    }

    #[test]
    fn retained_reply_callback_defers_without_scoped_host_access() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(42);
        let lua = app.tui.lua.lua().clone();
        let (callback, mut response) = pending_prepare_reply(&mut app, 42);
        let value = lua.create_table().unwrap();
        value.set("action", "continue").unwrap();

        callback.call::<()>(value).unwrap();

        assert!(matches!(
            response.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        crate::lua::scope_app(&mut app.tui, || ());
        assert!(matches!(
            response.try_recv().expect("deferred reply").decision,
            smelt_kernel::RequestDecision::Continue
        ));
    }

    #[test]
    fn malformed_request_reply_restores_owning_phase() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(42);
        let lua = app.tui.lua.lua().clone();
        let (callback, mut response) = pending_prepare_reply(&mut app, 42);
        let _compaction = app.tui.begin_context_recalculation("compacting".into());
        let value = lua.create_table().unwrap();
        value.set("action", "abort").unwrap();

        assert!(callback.call::<()>(value).is_err());
        crate::lua::scope_app(&mut app.tui, || ());

        assert_eq!(app.working_probe().phase_label(), Some("working"));
        assert!(matches!(
            response.try_recv().unwrap().decision,
            smelt_kernel::RequestDecision::Continue
        ));
    }

    #[test]
    fn queued_compaction_handoff_preserves_overrides_and_honors_cancellation() {
        use crossterm::event::KeyCode;
        use protocol::{EngineEvent, UiCommand};

        for cancel in [false, true] {
            let mut app = crate::app::test_harness::TestApp::builder().build();
            app.start_turn(42);
            let (callback, mut response) = pending_prepare_reply(&mut app, 42);
            let _compaction = app.tui.begin_context_recalculation("compacting".into());
            assert!(app.run_lua(
                r#"
                smelt.engine.submit_command({
                    name = "queued",
                    body = "override body",
                    overrides = { reasoning_effort = "high" },
                    display = "queued",
                })
            "#
            ));
            app.press(KeyCode::Enter);
            app.press(KeyCode::Enter);
            assert_eq!(app.current_turn_id(), Some(42));
            assert_eq!(app.working_probe().phase_label(), Some("compacting"));
            assert!(!app
                .drain_engine_sends()
                .iter()
                .any(|cmd| matches!(cmd, UiCommand::Cancel | UiCommand::StartTurn(_))));
            if cancel {
                app.discard_turn(crate::app::TurnEnd::Cancelled);
            }
            crate::lua::scope_app(&mut app.tui, || callback.call::<()>(mlua::Value::Nil)).unwrap();
            let decision = response.try_recv().unwrap().decision;
            if cancel {
                assert!(matches!(decision, smelt_kernel::RequestDecision::Stop));
            } else {
                assert!(matches!(decision, smelt_kernel::RequestDecision::Finish));
                app.press(KeyCode::Enter);
                assert_eq!(app.current_turn_id(), Some(42));
            }
            app.dispatch_engine_event(EngineEvent::Turn(protocol::TurnEvent::TurnComplete {
                turn_id: 42,
                history: None,
                meta: None,
            }));
            app.wait_for_turn_dispatch();
            let commands = app.drain_engine_sends();
            if cancel {
                assert!(!app.agent_running());
                assert!(!commands
                    .iter()
                    .any(|cmd| matches!(cmd, UiCommand::StartTurn(_))));
                assert!(app.prompt_source().contains("/queued"));
            } else {
                assert!(commands
                    .iter()
                    .any(|cmd| matches!(cmd, UiCommand::StartTurn(payload)
                    if payload.input.provider_content().text_content() == "override body"
                        && payload.reasoning_effort == protocol::ReasoningEffort::High)));
                assert_eq!(app.queued_request_count(), 0);
            }
        }
    }

    #[test]
    fn compaction_request_hook_completes_all_exit_paths() {
        use crossterm::event::KeyCode;
        use protocol::{EngineEvent, UiCommand};

        for handoff in [false, true] {
            for finish in ["reply", "drop", "reload", "malformed", "abort", "cancel"] {
                let mut app = crate::app::test_harness::TestApp::builder().build();
                app.start_turn(42);
                app.tui.lua.core_shared().hooks.prepare_request.clear();
                assert!(app.run_bundled_lua(
                    r#"
                    smelt.engine.on_prepare_request(function(_, reply)
                        _G.pending_reply = reply
                        _G.compaction = __smelt_internal.session._context_recalculation("compacting")
                    __smelt_internal.session._set_compaction_preview("PENDING_SUMMARY")
                    end)
                "#
                ));
                let (reply, mut response) = oneshot::channel();
                app.dispatch_host_call(HostCall::PrepareRequest {
                    turn_id: 42,
                    messages: PreparedRequestMessages::model_only(Vec::new()),
                    estimated_tokens: 0,
                    reply,
                });
                assert_eq!(app.working_probe().phase_label(), Some("compacting"));
                if handoff {
                    app.type_text("NEXT_TASK");
                    app.press(KeyCode::Enter);
                    app.press(KeyCode::Enter);
                    app.press(KeyCode::Enter);
                    assert_eq!(app.current_turn_id(), Some(42));
                }
                app.drain_engine_sends();
                match finish {
                    "reply" => assert!(app.run_lua("pending_reply(nil); pending_reply(nil)")),
                    "drop" => {
                        assert!(app.run_lua("pending_reply = nil; collectgarbage('collect')"))
                    }
                    "reload" => app.reload_lua(),
                    "malformed" => {
                        assert!(app.run_lua("assert(not pcall(pending_reply, {action = 'abort'}))"))
                    }
                    "abort" => assert!(app.run_lua(
                        "pending_reply({action = 'abort', message = 'terminal failure'})"
                    )),
                    "cancel" => {
                        app.tui.finish_turn(crate::app::TurnEnd::Cancelled);
                    }
                    _ => unreachable!(),
                }
                app.drive_lua_tasks();
                let decision = response
                    .try_recv()
                    .unwrap_or_else(|error| panic!("{finish}, handoff={handoff}: {error}"))
                    .decision;
                match finish {
                    "abort" => assert!(
                        matches!(decision, smelt_kernel::RequestDecision::Abort(message) if message == "terminal failure")
                    ),
                    "cancel" => assert!(matches!(decision, smelt_kernel::RequestDecision::Stop)),
                    _ if handoff => {
                        assert!(matches!(decision, smelt_kernel::RequestDecision::Finish))
                    }
                    _ => assert!(matches!(decision, smelt_kernel::RequestDecision::Continue)),
                }
                assert!(
                    app.tui
                        .conversation
                        .runtime
                        .request_hooks
                        .pending_run()
                        .is_none(),
                    "{finish}, handoff={handoff}"
                );
                assert!(!app.tui.busy_stack.context_recalculating());
                assert!(!app.working_probe().is_compacting());
                assert!(
                    app.conversation_probe()
                        .transcript()
                        .compaction_preview_id()
                        .is_none(),
                    "{finish}, handoff={handoff}"
                );
                if finish != "reload" {
                    assert!(app.run_lua(
                        "assert(not compaction:alive()); assert(not compaction:remove())"
                    ));
                }
                if matches!(finish, "abort" | "cancel") {
                    assert!(!app.tui.conversation.runtime.request_hooks.handoff_pending());
                    if finish == "abort" {
                        app.dispatch_engine_event(EngineEvent::Turn(
                            protocol::TurnEvent::TurnError {
                                message: "terminal failure".into(),
                                kind: None,
                                retry_at_ms: None,
                            },
                        ));
                        assert_eq!(app.queued_request_count(), usize::from(handoff));
                        assert!(!app
                            .drain_engine_sends()
                            .iter()
                            .any(|command| matches!(command, UiCommand::StartTurn(_))));
                    }
                } else if handoff {
                    app.press(KeyCode::Enter);
                    assert_eq!(app.current_turn_id(), Some(42));
                    app.dispatch_engine_event(EngineEvent::Turn(
                        protocol::TurnEvent::TurnComplete {
                            turn_id: 42,
                            history: None,
                            meta: None,
                        },
                    ));
                    app.wait_for_turn_dispatch();
                    assert!(app
                        .drain_engine_sends()
                        .iter()
                        .any(|command| matches!(command, UiCommand::StartTurn(payload)
                        if payload.input.provider_content().text_content() == "NEXT_TASK")));
                    assert_eq!(app.queued_request_count(), 0);
                }
            }
        }
    }

    #[test]
    fn compaction_handle_drop_and_hook_error_release_owned_work() {
        for error in [false, true] {
            let mut app = crate::app::test_harness::TestApp::builder().build();
            app.start_turn(42);
            app.tui.lua.core_shared().hooks.prepare_request.clear();
            assert!(app.run_bundled_lua(&format!(
                r#"
                smelt.engine.on_prepare_request(function(_, reply)
                    _G.pending_reply = reply
                    _G.compaction = __smelt_internal.session._context_recalculation("compacting")
                    __smelt_internal.session._set_compaction_preview("PENDING_SUMMARY")
                    if {error} then error("hook failed") end
                end)
            "#
            )));
            let (reply, mut response) = oneshot::channel();
            app.dispatch_host_call(HostCall::PrepareRequest {
                turn_id: 42,
                messages: PreparedRequestMessages::model_only(Vec::new()),
                estimated_tokens: 0,
                reply,
            });
            if !error {
                assert!(app.run_lua("compaction = nil; collectgarbage('collect')"));
                assert!(app
                    .tui
                    .conversation
                    .runtime
                    .request_hooks
                    .pending_run()
                    .is_some());
            } else {
                assert!(app.run_lua("assert(not compaction:alive())"));
            }
            assert_eq!(app.working_probe().phase_label(), Some("working"));
            assert!(!app.tui.busy_stack.context_recalculating());
            assert!(app
                .conversation_probe()
                .transcript()
                .compaction_preview_id()
                .is_none());
            assert!(app.run_lua("pending_reply(nil)"));
            assert!(matches!(
                response.try_recv().unwrap().decision,
                smelt_kernel::RequestDecision::Continue
            ));
            assert!(app
                .tui
                .conversation
                .runtime
                .request_hooks
                .pending_run()
                .is_none());
        }
    }

    #[test]
    fn prepare_request_messages_are_released_when_the_hook_replies() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(42);
        app.tui.lua.core_shared().hooks.prepare_request.clear();
        assert!(app.run_lua(
            r#"
            smelt.engine.on_prepare_request(function(request, reply)
                _G.kept_request = request
                _G.pending_reply = reply
            end)
        "#
        ));
        let (reply, mut response) = oneshot::channel();
        app.dispatch_host_call(HostCall::PrepareRequest {
            turn_id: 42,
            messages: PreparedRequestMessages::model_only(vec![Message::user(Content::text(
                "hello",
            ))]),
            estimated_tokens: 0,
            reply,
        });
        assert!(app.run_lua("pending_reply(nil)"));
        assert!(matches!(
            response.try_recv().unwrap().decision,
            smelt_kernel::RequestDecision::Continue
        ));

        let error = app
            .run_lua_result("local _ = kept_request.messages")
            .unwrap_err();
        assert!(
            error.contains("only readable until the hook replies"),
            "{error}"
        );
    }
}
