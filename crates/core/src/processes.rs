//! The shell commands smelt lists: jobs of its own supervisor, and commands a
//! native agent such as Claude Code runs inside its own process.

use crate::actions::{Effect, Target};
use crate::runtime::Core;
use protocol::{BackgroundOutcome, NativeProcess, UiCommand};
use smelt_tools::process::{BackgroundJobState, JobInfo, JobOutput, ShellSpec};

impl Core {
    /// The shell the settings pick, with the session's environment. Commands
    /// run unconfined in it until given a sandbox.
    pub fn shell_spec(&self) -> ShellSpec {
        let mut words = self
            .config
            .settings
            .shell
            .split_whitespace()
            .map(String::from);
        let mut spec = match words.next() {
            Some(program) => ShellSpec {
                program,
                args: words.collect(),
                ..Default::default()
            },
            None => ShellSpec::default(),
        };
        spec.env = self.session_control.shell_env();
        spec
    }

    /// Where background job `id` of session `session` stands: a job of
    /// smelt's supervisor, or an agent or shell command of the native
    /// session, whose IDs are namespaced `provider:task`.
    pub fn background_job_state(&self, session: &str, id: &str) -> BackgroundJobState {
        if let Some(state) = self.jobs.job_state(id) {
            return state;
        }
        let native_live = self.native_session.as_deref() == Some(session);
        if let Some(agent) = self.agents.runs(session).find(|agent| agent.info.id == id) {
            if let Some(outcome) = BackgroundOutcome::of_agent(agent.info.status) {
                return BackgroundJobState::Ended(outcome, None);
            }
            return if native_live {
                BackgroundJobState::Running
            } else {
                BackgroundJobState::Gone
            };
        }
        if native_live && self.native_process(id).is_some() {
            return BackgroundJobState::Running;
        }
        BackgroundJobState::Gone
    }

    /// Running jobs, then native commands. The session view also includes
    /// commands still stopping and completed background jobs.
    pub fn processes(&self, include_finished: bool) -> Vec<JobInfo> {
        let (mut processes, finished) = self.jobs.snapshot_jobs(include_finished);
        processes.extend(self.native_processes.iter().map(|process| JobInfo {
            id: process.id.clone(),
            pid: None,
            command: process.command.clone(),
            description: process.description.clone(),
            cwd: None,
            started_at_ms: process.started_at_ms,
            elapsed_ms: self.native_elapsed_ms(process),
            running: true,
            awaited: true,
            exit_code: None,
            termination: None,
        }));
        if include_finished {
            processes.extend(finished);
        } else {
            processes.retain(|job| !self.process_stopping(&job.id));
        }
        processes
    }

    pub(crate) fn process_stopping(&self, id: &str) -> bool {
        self.actions.process_effect(id) == Some(Effect::Stop)
    }

    fn listed_native_processes(&self) -> impl Iterator<Item = &NativeProcess> {
        self.native_processes
            .iter()
            .filter(|process| !self.process_stopping(&process.id))
    }

    /// Whether the native session runs work of its own, such as a monitor or
    /// a background agent.
    pub fn native_session_has_background_work(&self) -> bool {
        self.native_background_work_count() > 0
    }

    /// How many shell commands and agents the native session runs.
    pub fn native_background_work_count(&self) -> usize {
        let Some(session) = self.native_session.as_deref() else {
            return 0;
        };
        self.native_processes.len()
            + self
                .agents
                .runs(session)
                .filter(|agent| !agent.info.status.is_terminal())
                .count()
    }

    /// Whether finished work will still wake the agent: a notifying
    /// background job, or the native session's own background work.
    pub fn has_pending_continuation(&self) -> bool {
        self.jobs.has_pending_continuation() || self.native_session_has_background_work()
    }

    /// How many processes `processes` lists.
    pub fn running_process_count(&self) -> usize {
        self.jobs
            .list()
            .iter()
            .filter(|job| !self.process_stopping(&job.id))
            .count()
            + self.listed_native_processes().count()
    }

    /// The output of process `id` without draining it. A native shell command
    /// shows what it printed by its last read and is read again.
    pub fn process_output(&self, id: &str) -> Result<JobOutput, String> {
        let Some(process) = self.native_process(id) else {
            return self.jobs.snapshot_output(id);
        };
        self.send_native(|session_id| UiCommand::ReadNativeProcess {
            session_id,
            id: id.into(),
        });
        Ok(JobOutput {
            text: process.output.clone(),
            running: true,
            exit_code: None,
            termination: None,
            elapsed_ms: self.native_elapsed_ms(process),
            pid: None,
        })
    }

    /// Stops process `id` asynchronously, and stops listing it at once.
    pub fn stop_process(&mut self, id: String) {
        let action = self.begin_action(Target::Process(id.clone()), Effect::Stop);
        if self.native_process(&id).is_some() {
            self.send_native(|session_id| UiCommand::StopNativeProcess {
                session_id,
                id,
                action,
            });
            return;
        }
        let supervisor = self.jobs.clone();
        tokio::spawn(async move {
            let _ = supervisor.stop(&id).await;
        });
    }

    /// Cancels the turn. That ends the commands its tool calls wait for, so
    /// they stop being listed at once. A native agent reports when its own end.
    pub fn cancel_turn(&mut self) {
        for (id, _) in self.jobs.foreground_work() {
            self.begin_action(Target::Process(id), Effect::Stop);
        }
        self.engine.send(UiCommand::Cancel);
    }

    /// The tool calls of the main agent that wait for a command or an agent
    /// they can leave running in the background.
    pub fn foreground_calls(&self) -> Vec<String> {
        let jobs = self.jobs.foreground_work().into_iter();
        let mut calls: Vec<_> = jobs.map(|(_, call)| call).collect();
        if let Some(session) = &self.native_session {
            let work = self.native_foreground_work(session);
            calls.extend(work.into_iter().map(|(_, call)| call));
        }
        calls
    }

    /// Leaves the work of each of the `foreground_calls` running in the
    /// background, and shows it there at once. Returns whether it asked for
    /// any.
    pub fn detach_foreground(&mut self) -> bool {
        let detached = self.jobs.detach_foreground();
        let Some(session_id) = self.native_session.clone() else {
            return detached;
        };
        let work = self.native_foreground_work(&session_id);
        for (target, call_id) in &work {
            let action = self.begin_action(target.clone(), Effect::Background);
            self.engine.send(UiCommand::BackgroundNativeCall {
                session_id: session_id.clone(),
                call_id: call_id.clone(),
                action,
            });
        }
        detached || !work.is_empty()
    }

    /// What the main agent of native session `session` waits for: its shell
    /// commands and the agents it launched, each by its tool call.
    fn native_foreground_work(&self, session: &str) -> Vec<(Target, String)> {
        let processes = self
            .listed_native_processes()
            .filter(|process| {
                process.agent_id.is_none() && !self.native_process_in_background(process)
            })
            .filter_map(|process| {
                let call = process.call_id.clone()?;
                Some((Target::Process(process.id.clone()), call))
            });
        let agents = self
            .agents
            .runs(session)
            .filter(|agent| self.agent_runs(agent))
            .map(|agent| self.agent_view(agent))
            .filter(|agent| !agent.background && agent.parent_agent_id.is_none())
            .filter_map(|agent| {
                let target = Target::Agent {
                    parent: session.into(),
                    id: agent.id,
                };
                Some((target, agent.call_id?))
            });
        processes.chain(agents).collect()
    }

    /// How many agents of session `session` run.
    pub fn running_agent_count(&self, session: &str) -> usize {
        self.agents
            .runs(session)
            .filter(|agent| self.agent_runs(agent))
            .count()
    }

    fn native_process(&self, id: &str) -> Option<&NativeProcess> {
        self.native_processes
            .iter()
            .find(|process| process.id == id)
    }

    fn native_elapsed_ms(&self, process: &NativeProcess) -> u64 {
        protocol::clock::unix_time_ms(self.clock.as_ref()).saturating_sub(process.started_at_ms)
    }

    fn send_native(&self, command: impl FnOnce(String) -> UiCommand) -> bool {
        let Some(session_id) = self.native_session.clone() else {
            return false;
        };
        self.engine.send(command(session_id));
        true
    }
}
