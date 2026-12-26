//! What the session has from its process: the events of its workers and the
//! status that other processes read.

use super::Event;
use smelt_control::public_status::StatusPublisher;

pub(super) enum PlatformEvent {
    Session(Event),
    JobCompleted(smelt_tools::process::JobCompletion),
}

pub(super) struct PlatformRuntime {
    started: bool,
    sleep_inhibitor: super::sleep_inhibit::SleepInhibitor,
    job_completion_rx: tokio::sync::mpsc::UnboundedReceiver<smelt_tools::process::JobCompletion>,
    event_tx: tokio::sync::mpsc::UnboundedSender<Event>,
    event_rx: tokio::sync::mpsc::UnboundedReceiver<Event>,
    public_status: Option<StatusPublisher>,
    #[cfg(any(test, feature = "harness"))]
    pub(super) status_updates: Option<Vec<smelt_control::public_status::StatusReport>>,
    http_client: Option<engine::HttpClient>,
    shutdown: bool,
}

/// Publishes the status of the session for other processes to read.
pub(super) fn status_publisher(env: &smelt_core::env::RuntimeEnv) -> Option<StatusPublisher> {
    StatusPublisher::new_in(env.runtime_dir(), env.pid())
        .inspect_err(|error| {
            protocol::log::entry(
                protocol::log::Level::Warn,
                "public_status_init_failed",
                &serde_json::json!({ "error": error.to_string() }),
            )
        })
        .ok()
}

impl PlatformRuntime {
    /// Without `public_status`, no other process can find the session.
    pub(super) fn new(
        public_status: Option<StatusPublisher>,
        job_completion_rx: tokio::sync::mpsc::UnboundedReceiver<
            smelt_tools::process::JobCompletion,
        >,
        events: Option<(
            tokio::sync::mpsc::UnboundedSender<Event>,
            tokio::sync::mpsc::UnboundedReceiver<Event>,
        )>,
    ) -> Self {
        let (event_tx, event_rx) = events.unwrap_or_else(tokio::sync::mpsc::unbounded_channel);
        Self {
            started: false,
            sleep_inhibitor: super::sleep_inhibit::SleepInhibitor::default(),
            job_completion_rx,
            event_tx,
            event_rx,
            public_status,
            #[cfg(any(test, feature = "harness"))]
            status_updates: None,
            http_client: None,
            shutdown: false,
        }
    }

    pub(super) fn start(&mut self, http_client: engine::HttpClient) {
        self.shutdown = false;
        self.started = true;
        self.install_http_client(http_client);
    }

    pub(super) fn shutdown(&mut self) {
        if self.shutdown {
            return;
        }
        self.shutdown = true;
        self.sleep_inhibitor.release();
        self.job_completion_rx.close();
        self.event_rx.close();
        self.public_status = None;
        self.http_client = None;
        self.started = false;
    }

    /// Whether the session runs its loop, so others can reach it.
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

    pub(super) fn event_sender(&self) -> tokio::sync::mpsc::UnboundedSender<Event> {
        self.event_tx.clone()
    }

    #[cfg(any(test, feature = "harness"))]
    pub(super) fn try_recv_event(&mut self) -> Option<Event> {
        self.event_rx.try_recv().ok()
    }

    pub(super) fn install_http_client(&mut self, client: engine::HttpClient) {
        self.http_client = Some(client);
    }

    pub(super) fn http_client(&self) -> Option<engine::HttpClient> {
        self.http_client.clone()
    }

    pub(super) fn drain_job_completions(&mut self) -> Vec<smelt_tools::process::JobCompletion> {
        let mut completions = Vec::new();
        while let Ok(completion) = self.job_completion_rx.try_recv() {
            completions.push(completion);
        }
        completions
    }

    pub(super) async fn receive(&mut self) -> PlatformEvent {
        tokio::select! {
            Some(completion) = self.job_completion_rx.recv() => {
                PlatformEvent::JobCompleted(completion)
            }
            Some(event) = self.event_rx.recv() => PlatformEvent::Session(event),
            else => std::future::pending().await,
        }
    }

    #[cfg(any(test, feature = "harness"))]
    pub(super) fn public_status_path(&self) -> Option<&std::path::Path> {
        self.public_status.as_ref().map(StatusPublisher::path)
    }

    pub(super) fn publish_status(&mut self, report: smelt_control::public_status::StatusReport) {
        #[cfg(any(test, feature = "harness"))]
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut platform = PlatformRuntime::new(status_publisher(&env), job_completion_rx, None);

        platform.shutdown();
        platform.shutdown();

        assert!(platform.shutdown);
        assert!(platform.public_status.is_none());
        assert!(platform.http_client.is_none());
        assert!(!platform.is_live_session());
    }

    #[tokio::test]
    async fn receive_wakes_for_successful_and_failed_background_processes() {
        let root = tempfile::tempdir().unwrap();
        let (completion_tx, completion_rx) = tokio::sync::mpsc::unbounded_channel();
        let supervisor = smelt_tools::process::JobSupervisor::new(std::sync::Arc::new(
            smelt_tools::workspace::LocalWorkspace::new(),
        ));
        supervisor.set_completion_sender(completion_tx);
        let mut platform = PlatformRuntime::new(None, completion_rx, None);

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

            let completion = platform.receive();
            let event = smelt_test_support::wait::finish("the completion", completion).await;
            assert!(matches!(
                event,
                PlatformEvent::JobCompleted(completion)
                    if completion.id == id && completion.exit_code == expected_code
            ));
        }
    }
}
