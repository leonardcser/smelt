//! Where the session works, and the projects around it.

use super::config::CwdOwner;
use super::Session;
use crate::lifecycle::{Configured, CwdCause, CwdChange, LuaTransition, PreparedProject};
use smelt_core::part::Part;
use smelt_core::signals::NotificationOperation;
use std::path::PathBuf;

impl Session {
    pub fn update_workspace(
        &mut self,
        update: smelt_core::projects::WorkspaceUpdate,
    ) -> Result<(), String> {
        if self.lifecycle.cwd_change().is_some() {
            return Err("cannot change workspace during a directory switch".into());
        }
        self.lua.shared().authorize_workspace_change(&update)?;
        let previous = self.current_context_note_text();
        self.core.update_workspace(update)?;
        self.publish_context_note_change(&previous);
        if !self.session_is_read_only() {
            self.conversation
                .set_projects(self.core.projects.attached_roots());
            self.save_session();
        }
        Ok(())
    }

    /// Request a coherent project-context transition. Only the latest target
    /// is retained. Ordinary callers commit at the next idle safe point; model
    /// tool calls use their completion boundary as an explicit safe point.
    pub fn change_cwd(&mut self, path: PathBuf) -> Result<String, String> {
        let invocation = smelt_core::lua::current_tool_invocation();
        if let Some(CwdOwner::Tool {
            invocation: owner, ..
        }) = self.lifecycle.cwd_change().map(|change| &change.owner)
        {
            if Some(*owner) != invocation {
                return Err("a model tool owns the pending cwd transition".into());
            }
        }
        let path = self.resolve_cwd(path)?;
        let target = path.to_string_lossy().into_owned();
        let owner = match invocation {
            Some(invocation) => CwdOwner::Tool {
                invocation,
                completion: None,
            },
            None => CwdOwner::Idle,
        };
        let waits_for_turn = matches!(owner, CwdOwner::Idle);
        self.request_transition(LuaTransition::cwd(CwdChange {
            target: path,
            cause: CwdCause::Move,
            owner,
        }));
        if waits_for_turn {
            // So does a reload that it joined, which a request may wait for.
            self.resume_project_request_after_lua(Ok(()));
        }
        Ok(target)
    }

    /// The working directory and the configured root of managed worktrees.
    pub(crate) fn worktree_paths(&self) -> (PathBuf, PathBuf) {
        (
            self.lifecycle.workspace.cwd_path().to_owned(),
            PathBuf::from(&self.core.config.settings.worktree_root),
        )
    }

    /// Why no work can run in the session's directory, with the command that
    /// moves the session, or `None` when work can run.
    pub(super) fn unavailable_cwd_error(&self) -> Option<String> {
        let path = match &self.unavailable_cwd {
            Some(path) => path.clone(),
            None => Some(self.current_cwd()).filter(|cwd| !cwd.is_dir())?,
        };
        let directory = self.core.projects.unavailable_directory(path);
        let replacement = directory.replacement.as_ref();
        let hint = if self.core.frontend.is_interactive() {
            let command = replacement.and_then(|path| {
                smelt_tools::process::shell_join(&["/cwd", path.to_string_lossy().as_ref()])
            });
            let command = command.unwrap_or_else(|| "/cwd <path>".into());
            format!("; switch with {command}")
        } else {
            let run = replacement.map(|path| format!("; run smelt in {}", path.display()));
            run.unwrap_or_default()
        };
        Some(format!("{directory}{hint}"))
    }

    /// Report an unavailable session directory until a switch succeeds.
    /// Returns whether it is unavailable.
    pub(super) fn notify_unavailable_cwd(&mut self) -> bool {
        let Some(error) = self.unavailable_cwd_error() else {
            return false;
        };
        self.notify_operation_error_sticky(NotificationOperation::CwdChange, error);
        true
    }

    /// Installs `project` as the workspace, and as the roots that sandboxed
    /// calls may write.
    pub(super) fn install_project_context(&mut self, project: smelt_worktree::ProjectContext) {
        self.prepared_project = None;
        self.core.activate_project(project);
    }

    /// Install a refreshed project context for the session cwd. Returns
    /// whether the context note changed.
    pub(super) fn install_prepared_project_context(&mut self, prepared: PreparedProject) -> bool {
        let previous_context = self.current_context_note_text();
        self.core.activate_project(prepared.project.context.clone());
        self.prepared_project = Some(prepared);
        self.publish_workspace_signals();
        self.publish_context_note_change(&previous_context)
    }

    /// Bring the context note up to date when it differs from `previous`.
    /// Returns whether it did.
    pub(super) fn publish_context_note_change(&mut self, previous: &str) -> bool {
        let changed = previous != self.current_context_note_text();
        if changed {
            self.ensure_current_context_note();
            self.apply_pending_history_appends_for_request();
        }
        changed
    }

    pub(super) fn park_cwd_tool_completion(
        &mut self,
        call_id: String,
        tool_completion: protocol::ToolOutcome,
    ) {
        let Some(CwdOwner::Tool { completion, .. }) = self
            .lifecycle
            .cwd_change_mut()
            .map(|change| &mut change.owner)
        else {
            unreachable!("a deferred tool result owns the pending cwd change");
        };
        *completion = Some((call_id, tool_completion));
    }

    /// Check whether this result must wait for its cwd transaction. A direct Lua
    /// request cannot be pulled forward by an unrelated tool completion.
    pub(super) fn defer_tool_cwd_result(
        &mut self,
        invocation: smelt_core::lua::ToolInvocationContext,
        tool_succeeded: bool,
    ) -> Result<bool, String> {
        let owned = matches!(
            self.lifecycle.cwd_change().map(|change| &change.owner),
            Some(CwdOwner::Tool { invocation: owner, .. }) if *owner == invocation
        );
        if !owned {
            return Ok(false);
        }
        if !tool_succeeded {
            self.withdraw_cwd_change("the tool failed");
            return Ok(false);
        }
        if invocation.execution_mode != protocol::ToolExecutionMode::Sequential {
            let error = "cwd-changing model tools must use sequential execution";
            self.withdraw_cwd_change(error);
            return Err(error.into());
        }
        Ok(true)
    }

    pub(crate) fn discard_model_tool_cwd_change(&mut self) {
        if matches!(
            self.lifecycle.cwd_change().map(|change| &change.owner),
            Some(CwdOwner::Tool { .. })
        ) {
            // The turn that waited for the tool was cancelled, and with it
            // the tool's result.
            self.lifecycle.take_cwd_change();
        }
    }

    /// Restore the working directory stored on a loaded session. Unlike
    /// `change_cwd`, this is not a user-visible directory switch inside the
    /// conversation, so it updates runtime state without appending a new context
    /// note or marking the restored session dirty.
    pub fn restore_session_cwd(&mut self, cwd: Option<&str>) {
        self.withdraw_cwd_change("a session loaded");
        self.unavailable_cwd = None;
        let Some(cwd) = cwd.map(str::trim).filter(|cwd| !cwd.is_empty()) else {
            return;
        };
        if cwd == self.lifecycle.workspace.cwd() {
            return;
        }

        match self.resolve_cwd(PathBuf::from(cwd)) {
            Ok(path) => {
                self.request_transition(LuaTransition::cwd(CwdChange {
                    target: path,
                    cause: CwdCause::Restore,
                    owner: CwdOwner::Idle,
                }));
            }
            Err(_) => self.unavailable_cwd = Some(cwd.into()),
        }
    }

    fn worktree_display_path(&self) -> String {
        self.core
            .projects
            .active()
            .display_path(self.core.env.home())
    }

    pub(super) fn publish_workspace_signals(&mut self) {
        let path = self.worktree_display_path();
        let core = &mut *self.core;
        let project = core.projects.active();
        let signals = &mut core.signals;
        signals.publish_if_changed("cwd", self.lifecycle.workspace.cwd().to_owned());
        signals.publish_if_changed("cwd_project", project.project_name.clone());
        signals.publish_if_changed("cwd_root", project.active_root.display().to_string());
        signals.publish_if_changed("cwd_branch", project.branch.clone());
        signals.publish_if_changed(
            "cwd_worktree",
            project.worktree_name.clone().unwrap_or_default(),
        );
        signals.publish_if_changed("cwd_worktree_path", path);
        signals.publish_if_changed("cwd_managed_worktree", project.managed_worktree);
        signals.publish_if_changed("branch", project.branch.clone());
    }
}
