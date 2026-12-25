use crate::app::{
    AppEvent, ContextWindowRequest, ContextWindowTarget, ContextWindowUpdate,
    ControllerRevisionStatus,
};
use crate::terminal_command::{Finished, TerminalCommand};
use std::ffi::{OsStr, OsString};

pub(super) enum PlatformEvent {
    App(AppEvent),
    ContextWindow(Box<ContextWindowUpdate>),
    JobCompleted(smelt_tools::process::JobCompletion),
}

pub(crate) struct ContextWindowRefresh {
    pub(crate) revision: u64,
    pub(crate) target: ContextWindowTarget,
    pub(crate) client: engine::HttpClient,
    pub(crate) sender: tokio::sync::mpsc::UnboundedSender<ContextWindowUpdate>,
}

#[derive(Default)]
struct ContextWindowController {
    desired: Option<ContextWindowTarget>,
    desired_revision: u64,
    observed_revision: u64,
    error: Option<String>,
}

impl ContextWindowController {
    fn prepare(
        &mut self,
        desired: Option<ContextWindowTarget>,
        request: ContextWindowRequest,
    ) -> Option<u64> {
        if request == ContextWindowRequest::Reconcile && self.desired == desired {
            return None;
        }
        self.desired_revision = self.desired_revision.wrapping_add(1);
        self.desired = desired;
        self.error = None;
        Some(self.desired_revision)
    }

    fn accept(&mut self, update: &ContextWindowUpdate) -> bool {
        if update.revision != self.desired_revision || self.desired.as_ref() != Some(&update.target)
        {
            return false;
        }
        self.observed_revision = update.revision;
        self.error = update.result.as_ref().err().cloned();
        true
    }

    fn status(&self) -> ControllerRevisionStatus {
        ControllerRevisionStatus {
            desired_revision: self.desired_revision,
            observed_revision: self.observed_revision,
            error: self.error.clone(),
        }
    }
}

pub(super) struct PlatformRuntime {
    started: bool,
    sleep_inhibitor: crate::sleep_inhibit::SleepInhibitor,
    job_completion_rx: tokio::sync::mpsc::UnboundedReceiver<smelt_tools::process::JobCompletion>,
    app_event_tx: tokio::sync::mpsc::UnboundedSender<AppEvent>,
    app_event_rx: Option<tokio::sync::mpsc::UnboundedReceiver<AppEvent>>,
    public_status: Option<smelt_control::public_status::StatusPublisher>,
    #[cfg(test)]
    pub(super) status_updates: Option<Vec<smelt_control::public_status::StatusReport>>,
    http_client: Option<engine::HttpClient>,
    context_window_tx: Option<tokio::sync::mpsc::UnboundedSender<ContextWindowUpdate>>,
    context_window_rx: Option<tokio::sync::mpsc::UnboundedReceiver<ContextWindowUpdate>>,
    context_window: ContextWindowController,
    shutdown: bool,
}

impl PlatformRuntime {
    pub(super) fn new(
        env: &smelt_core::env::RuntimeEnv,
        agent_session: bool,
        job_completion_rx: tokio::sync::mpsc::UnboundedReceiver<
            smelt_tools::process::JobCompletion,
        >,
        app_events: Option<(
            tokio::sync::mpsc::UnboundedSender<AppEvent>,
            tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
        )>,
    ) -> Self {
        let (app_event_tx, app_event_rx) = app_events
            .map(|(tx, rx)| (tx, Some(rx)))
            .unwrap_or_else(|| {
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                (tx, Some(rx))
            });
        // Only agent sessions are listed by `smelt status`.
        let public_status = match agent_session.then(|| {
            smelt_control::public_status::StatusPublisher::new_in(env.runtime_dir(), env.pid())
        }) {
            None => None,
            Some(Ok(publisher)) => Some(publisher),
            Some(Err(error)) => {
                protocol::log::entry(
                    protocol::log::Level::Warn,
                    "public_status_init_failed",
                    &serde_json::json!({ "error": error.to_string() }),
                );
                None
            }
        };
        Self {
            started: false,
            sleep_inhibitor: crate::sleep_inhibit::SleepInhibitor::new(),
            job_completion_rx,
            app_event_tx,
            app_event_rx,
            public_status,
            #[cfg(test)]
            status_updates: None,
            http_client: None,
            context_window_tx: None,
            context_window_rx: None,
            context_window: ContextWindowController::default(),
            shutdown: false,
        }
    }

    pub(super) fn start(&mut self, http_client: engine::HttpClient) {
        self.shutdown = false;
        self.started = true;
        self.install_http_client(http_client);
        let (context_window_tx, context_window_rx) = tokio::sync::mpsc::unbounded_channel();
        self.context_window_tx = Some(context_window_tx);
        self.context_window_rx = Some(context_window_rx);
    }

    pub(super) fn shutdown(&mut self) {
        if self.shutdown {
            return;
        }
        self.shutdown = true;
        self.sleep_inhibitor.release();
        self.context_window_tx = None;
        if let Some(receiver) = self.context_window_rx.as_mut() {
            receiver.close();
        }
        self.context_window_rx = None;
        self.job_completion_rx.close();
        if let Some(receiver) = self.app_event_rx.as_mut() {
            receiver.close();
        }
        self.public_status = None;
        self.http_client = None;
        self.started = false;
    }

    /// Whether an agent session runs its loop, so others can reach it.
    pub(super) fn is_live_session(&self) -> bool {
        self.started && self.public_status.is_some()
    }

    pub(super) fn set_sleep_inhibited(&mut self, inhibited: bool) {
        if inhibited {
            self.sleep_inhibitor.acquire();
        } else {
            self.sleep_inhibitor.release();
        }
    }

    pub(super) fn app_event_sender(&self) -> tokio::sync::mpsc::UnboundedSender<AppEvent> {
        self.app_event_tx.clone()
    }

    #[cfg(any(test, feature = "harness"))]
    pub(super) fn try_recv_app_event(&mut self) -> Option<AppEvent> {
        self.app_event_rx
            .as_mut()
            .and_then(|receiver| receiver.try_recv().ok())
    }

    pub(super) fn install_http_client(&mut self, client: engine::HttpClient) {
        self.http_client = Some(client);
    }

    #[cfg(test)]
    pub(super) fn enable_context_window_refresh_for_harness(&mut self) {
        self.install_http_client(smelt_llm::http_client());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.context_window_tx = Some(sender);
        self.context_window_rx = Some(receiver);
    }

    pub(super) fn http_client(&self) -> Option<engine::HttpClient> {
        self.http_client.clone()
    }

    pub(super) fn clear_context_window_target(&mut self) -> bool {
        self.context_window
            .prepare(None, ContextWindowRequest::Reconcile)
            .is_some()
    }

    pub(super) fn prepare_context_window_refresh(
        &mut self,
        target: ContextWindowTarget,
        request: ContextWindowRequest,
    ) -> Option<ContextWindowRefresh> {
        let revision = self.context_window.prepare(Some(target.clone()), request)?;
        Some(ContextWindowRefresh {
            revision,
            target,
            client: self.http_client.clone()?,
            sender: self.context_window_tx.clone()?,
        })
    }

    pub(super) fn accept_context_window_update(&mut self, update: &ContextWindowUpdate) -> bool {
        self.context_window.accept(update)
    }

    pub(super) fn context_window_status(&self) -> ControllerRevisionStatus {
        self.context_window.status()
    }

    #[cfg(test)]
    pub(super) fn prepare_context_window_for_test(
        &mut self,
        target: ContextWindowTarget,
    ) -> Option<u64> {
        self.context_window
            .prepare(Some(target), ContextWindowRequest::Reconcile)
    }

    pub(super) fn drain_job_completions(&mut self) -> Vec<smelt_tools::process::JobCompletion> {
        let mut completions = Vec::new();
        while let Ok(completion) = self.job_completion_rx.try_recv() {
            completions.push(completion);
        }
        completions
    }

    pub(super) fn drain_context_window_updates(&mut self) -> Vec<ContextWindowUpdate> {
        let mut updates = Vec::new();
        let Some(receiver) = self.context_window_rx.as_mut() else {
            return updates;
        };
        while let Ok(update) = receiver.try_recv() {
            updates.push(update);
        }
        updates
    }

    pub(super) async fn receive(&mut self) -> PlatformEvent {
        tokio::select! {
            Some(completion) = self.job_completion_rx.recv() => {
                PlatformEvent::JobCompleted(completion)
            }
            Some(event) = async {
                match self.app_event_rx.as_mut() {
                    Some(receiver) => receiver.recv().await,
                    None => std::future::pending().await,
                }
            } => PlatformEvent::App(event),
            Some(update) = async {
                match self.context_window_rx.as_mut() {
                    Some(receiver) => receiver.recv().await,
                    None => std::future::pending().await,
                }
            } => PlatformEvent::ContextWindow(Box::new(update)),
            else => std::future::pending().await,
        }
    }

    #[cfg(any(test, feature = "harness"))]
    pub(super) fn public_status_path(&self) -> Option<&std::path::Path> {
        self.public_status
            .as_ref()
            .map(smelt_control::public_status::StatusPublisher::path)
    }

    pub(super) fn publish_status(&mut self, report: smelt_control::public_status::StatusReport) {
        #[cfg(test)]
        if let Some(updates) = self.status_updates.as_mut() {
            updates.push(report.clone());
        }
        let Some(publisher) = self.public_status.as_mut() else {
            return;
        };
        if let Err(error) = publisher.publish(report) {
            protocol::log::entry(
                protocol::log::Level::Warn,
                "public_status_publish_failed",
                &serde_json::json!({ "error": error.to_string() }),
            );
            self.public_status = None;
        }
    }
}

impl Drop for PlatformRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl crate::app::TuiApp {
    pub(crate) fn open_file_in_editor(
        &mut self,
        path: &str,
        line: Option<u32>,
    ) -> Result<(), String> {
        let path = self.core.env.cwd().join(path);
        if !path.is_file() {
            return Err(format!("editor: not a file: {}", path.display()));
        }
        let (program, mut args) = crate::input::editor::editor_command_from_env()
            .map_err(|error| format!("editor: {error}"))?;
        args.extend(crate::input::editor::file_args(&program, path, line));
        match self.run_editor(&program, &args) {
            Ok(finished) if finished.success => Ok(()),
            Ok(finished) => Err(format!("editor exited with {}", finished.status)),
            Err(error) => Err(format!("editor: {error}")),
        }
    }

    /// Run an editor and return how it ended.
    pub(super) fn run_editor(
        &mut self,
        program: &OsStr,
        args: &[OsString],
    ) -> std::io::Result<Finished> {
        let argv = std::iter::once(program)
            .chain(args.iter().map(OsString::as_os_str))
            .map(|arg| {
                arg.to_str().map(str::to_owned).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("not UTF-8: {}", arg.to_string_lossy()),
                    )
                })
            })
            .collect::<Result<_, _>>()?;
        let command = TerminalCommand {
            argv,
            cwd: self.core.env.cwd(),
            keep_errors: false,
        };
        self.run_terminal_command(command, false)
    }

    /// Run `argv` on the terminal, relative to the session cwd. Its error
    /// output shows on the terminal as it comes and is kept, so a failure
    /// reads as the command's own message.
    pub(crate) fn run_in_terminal(
        &mut self,
        argv: Vec<String>,
        cwd: Option<&str>,
    ) -> Result<(), String> {
        let Some(program) = argv.first().cloned() else {
            return Err("terminal.run: empty command".into());
        };
        let command = TerminalCommand {
            argv,
            cwd: self.core.env.cwd().join(cwd.unwrap_or(".")),
            keep_errors: true,
        };
        let finished = self
            .run_terminal_command(command, true)
            .map_err(|error| format!("{program}: {error}"))?;
        if finished.success {
            Ok(())
        } else if finished.errors.is_empty() {
            Err(format!("{program} exited with {}", finished.status))
        } else {
            Err(finished.errors)
        }
    }

    pub(crate) fn clear_context_window_target(&mut self) -> bool {
        self.platform.clear_context_window_target()
    }

    pub(crate) fn prepare_context_window_refresh(
        &mut self,
        target: ContextWindowTarget,
        request: ContextWindowRequest,
    ) -> Option<ContextWindowRefresh> {
        self.platform
            .prepare_context_window_refresh(target, request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(model: &str) -> ContextWindowTarget {
        ContextWindowTarget {
            model_key: model.into(),
            model: model.into(),
            api_base: "https://example.test".into(),
            provider_type: "test".into(),
            config: protocol::ModelConfig::default(),
        }
    }

    #[test]
    fn shutdown_is_idempotent_and_releases_runtime_resources() {
        let root = tempfile::tempdir().unwrap();
        let env = smelt_core::env::RuntimeEnv::scripted(
            4242,
            root.path().join("home"),
            root.path().join("config"),
            root.path().join("state"),
            root.path().join("cache"),
            root.path().join("data"),
            root.path().join("runtime"),
            root.path().join("cwd"),
            std::num::NonZeroUsize::new(1).unwrap(),
        );
        let (_, job_completion_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut platform = PlatformRuntime::new(&env, true, job_completion_rx, None);

        platform.shutdown();
        platform.shutdown();

        assert!(platform.shutdown);
        assert!(platform.public_status.is_none());
        assert!(platform.context_window_tx.is_none());
        assert!(platform.context_window_rx.is_none());
        assert!(platform.http_client.is_none());
        assert!(!platform.is_live_session());
    }

    #[test]
    fn context_window_controller_rejects_stale_updates() {
        let mut controller = ContextWindowController::default();
        let old_target = target("old");
        let old_revision = controller
            .prepare(Some(old_target.clone()), ContextWindowRequest::Reconcile)
            .unwrap();
        let new_target = target("new");
        let new_revision = controller
            .prepare(Some(new_target.clone()), ContextWindowRequest::Reconcile)
            .unwrap();

        assert!(!controller.accept(&ContextWindowUpdate {
            revision: old_revision,
            target: old_target,
            result: Ok(Some(1)),
        }));
        assert!(controller.accept(&ContextWindowUpdate {
            revision: new_revision,
            target: new_target,
            result: Ok(Some(2)),
        }));
        assert_eq!(controller.status().observed_revision, new_revision);
    }

    #[test]
    fn context_window_reconciliation_deduplicates_but_refresh_starts_one_revision() {
        let mut controller = ContextWindowController::default();
        let target = target("same-model");
        let initial = controller
            .prepare(Some(target.clone()), ContextWindowRequest::Reconcile)
            .unwrap();
        assert!(controller
            .prepare(Some(target.clone()), ContextWindowRequest::Reconcile)
            .is_none());
        let refreshed = controller
            .prepare(Some(target.clone()), ContextWindowRequest::Refresh)
            .unwrap();
        assert_eq!(refreshed, initial + 1);
        assert!(!controller.accept(&ContextWindowUpdate {
            revision: initial,
            target: target.clone(),
            result: Err("stale failure".into()),
        }));
        assert_eq!(controller.status().error, None);
        assert!(controller.accept(&ContextWindowUpdate {
            revision: refreshed,
            target: target.clone(),
            result: Err("discovery failed".into()),
        }));
        assert_eq!(
            controller.status().error.as_deref(),
            Some("discovery failed")
        );
        let retry = controller
            .prepare(Some(target.clone()), ContextWindowRequest::Refresh)
            .unwrap();
        assert_eq!(retry, refreshed + 1);
        assert_eq!(controller.status().error, None);
        assert!(controller.accept(&ContextWindowUpdate {
            revision: retry,
            target,
            result: Ok(Some(65_536)),
        }));
        assert_eq!(controller.status().observed_revision, retry);
        assert_eq!(controller.status().error, None);
    }

    #[tokio::test]
    async fn receive_wakes_for_successful_and_failed_background_processes() {
        let root = tempfile::tempdir().unwrap();
        let env = smelt_core::env::RuntimeEnv::scripted(
            4242,
            root.path().join("home"),
            root.path().join("config"),
            root.path().join("state"),
            root.path().join("cache"),
            root.path().join("data"),
            root.path().join("runtime"),
            root.path().to_path_buf(),
            std::num::NonZeroUsize::new(1).unwrap(),
        );
        let (completion_tx, completion_rx) = tokio::sync::mpsc::unbounded_channel();
        let supervisor = smelt_tools::process::JobSupervisor::new(std::sync::Arc::new(
            smelt_tools::workspace::LocalWorkspace::new(),
        ));
        supervisor.set_completion_sender(completion_tx);
        let mut platform = PlatformRuntime::new(&env, true, completion_rx, None);

        for (command, expected_code) in [("exit 0", Some(0)), ("exit 7", Some(7))] {
            let id = supervisor
                .spawn_background(
                    command,
                    &smelt_tools::process::ShellSpec::default(),
                    root.path(),
                    std::time::Instant::now(),
                )
                .await
                .unwrap();

            let event =
                tokio::time::timeout(smelt_test_support::wait::WATCHDOG, platform.receive())
                    .await
                    .expect("background process completion should wake the platform receiver");
            assert!(matches!(
                event,
                PlatformEvent::JobCompleted(completion)
                    if completion.id == id && completion.exit_code == expected_code
            ));
        }
    }
}
