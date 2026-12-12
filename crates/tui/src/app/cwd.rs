use crate::app::lua_lifecycle::{CwdChange, CwdOwner, LuaTransition};
use crate::app::TuiApp;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionCwdRestore {
    Current,
    Missing,
    Restored,
    Fallback {
        requested: String,
        fallback: String,
        error: String,
    },
}

pub(super) struct PreparedLuaInputs {
    pub(super) cwd: std::path::PathBuf,
    pub(super) project: smelt_worktree::ProjectContext,
    pub(super) prompt_inputs: smelt_core::prompt_inputs::PromptInputs,
    pub(super) skills: std::sync::Arc<smelt_core::skills::SkillLoader>,
    pub(super) system_prompt_read_error: Option<String>,
}

pub(super) type LuaPreparation = std::sync::mpsc::Receiver<Result<PreparedLuaInputs, String>>;
pub(super) type ProjectPreparation =
    std::sync::mpsc::Receiver<Result<PreparedProjectContext, String>>;

#[derive(Clone)]
pub(super) struct PreparedProjectContext {
    target: std::path::PathBuf,
    root: std::path::PathBuf,
    pub(super) cwd: std::path::PathBuf,
    pub(super) project: smelt_worktree::ProjectSnapshot,
}

impl PreparedProjectContext {
    fn load(target: std::path::PathBuf, root: std::path::PathBuf) -> Result<Self, String> {
        let cwd = std::fs::canonicalize(&target)
            .map_err(|error| format!("resolve cwd {}: {error}", target.display()))?;
        if !cwd.is_dir() {
            return Err(format!("cwd is not a directory: {}", cwd.display()));
        }
        let project = smelt_worktree::ProjectSnapshot::discover(&cwd, Some(&root));
        Ok(Self {
            target,
            root,
            cwd,
            project,
        })
    }

    /// Whether loading `target` again would produce these inputs.
    fn is_reusable_for(&self, target: &std::path::Path, root: &std::path::Path) -> bool {
        self.target == target
            && self.root == root
            && std::fs::canonicalize(target).is_ok_and(|cwd| cwd == self.cwd)
            && self.project.is_reusable()
    }

    fn with_lua_inputs(
        self,
        mut prompt_inputs: smelt_core::prompt_inputs::PromptInputs,
        refresh_agent_inputs: bool,
    ) -> PreparedLuaInputs {
        let (skills, system_prompt_read_error) = if refresh_agent_inputs {
            let outcome = prompt_inputs.refresh(&self.cwd);
            (outcome.loader, outcome.system_prompt_read_error)
        } else {
            (prompt_inputs.skill_loader_for_cwd(&self.cwd), None)
        };
        PreparedLuaInputs {
            cwd: self.cwd,
            project: self.project.context,
            prompt_inputs,
            skills,
            system_prompt_read_error,
        }
    }
}

fn spawn_workspace_preparation<T: Send + 'static>(
    wakeup: tokio::sync::mpsc::UnboundedSender<()>,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<std::sync::mpsc::Receiver<Result<T, String>>, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("smelt-workspace-prepare".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                .unwrap_or_else(|_| Err("workspace preparation worker panicked".into()));
            let _ = tx.send(result);
            let _ = wakeup.send(());
        })
        .map_err(|error| format!("prepare workspace: {error}"))?;
    Ok(rx)
}

pub(crate) struct StagedCwdTransition {
    previous_cwd: std::path::PathBuf,
    previous_pwd: Option<std::ffi::OsString>,
    cwd: std::path::PathBuf,
    mark_session_dirty: bool,
    committed: bool,
}

impl StagedCwdTransition {
    pub(crate) fn stage(
        path: std::path::PathBuf,
        mark_session_dirty: bool,
    ) -> Result<Self, String> {
        let previous_cwd = std::env::current_dir().map_err(|error| error.to_string())?;
        let previous_pwd = std::env::var_os("PWD");
        std::env::set_current_dir(&path)
            .map_err(|error| format!("set cwd {}: {error}", path.display()))?;
        let cwd = std::env::current_dir().unwrap_or(path);
        std::env::set_var("PWD", &cwd);
        Ok(Self {
            previous_cwd,
            previous_pwd,
            cwd,
            mark_session_dirty,
            committed: false,
        })
    }

    pub(crate) fn commit(mut self, app: &mut TuiApp) -> bool {
        app.install_runtime_cwd(self.cwd.clone(), self.mark_session_dirty);
        self.committed = true;
        self.mark_session_dirty
    }
}

impl Drop for StagedCwdTransition {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let _ = std::env::set_current_dir(&self.previous_cwd);
        match &self.previous_pwd {
            Some(pwd) => std::env::set_var("PWD", pwd),
            None => std::env::remove_var("PWD"),
        }
    }
}

pub(crate) struct WorkspaceState {
    cwd: String,
    #[cfg(unix)]
    cwd_directory: Option<std::fs::File>,
    home: std::path::PathBuf,
    context: smelt_worktree::ProjectContext,
    /// The inputs the installed context was prepared from, reused for later
    /// requests while the files they were read from are unchanged.
    prepared: Option<PreparedProjectContext>,
    worktree_path: String,
}

impl WorkspaceState {
    pub(crate) fn new(
        cwd: String,
        home: std::path::PathBuf,
        worktree_root: &std::path::Path,
    ) -> Self {
        let context =
            smelt_worktree::project_context(std::path::Path::new(&cwd), Some(worktree_root));
        let worktree_path = worktree_display_path(&context, &home);
        Self {
            #[cfg(unix)]
            cwd_directory: std::fs::File::open(&cwd).ok(),
            cwd,
            home,
            context,
            prepared: None,
            worktree_path,
        }
    }

    pub(crate) fn cwd(&self) -> &str {
        &self.cwd
    }

    pub(crate) fn cwd_path(&self) -> &std::path::Path {
        std::path::Path::new(&self.cwd)
    }

    pub(crate) fn project(&self) -> &str {
        &self.context.project_name
    }

    /// Canonical root of the workspace: the Git worktree that contains the
    /// cwd, or the cwd itself outside a repository.
    pub(crate) fn root(&self) -> &std::path::Path {
        &self.context.active_root
    }

    pub(super) fn project_context(&self) -> smelt_worktree::ProjectContext {
        self.context.clone()
    }

    pub(crate) fn branch(&self) -> &str {
        &self.context.branch
    }

    pub(crate) fn worktree(&self) -> &str {
        self.context.worktree_name.as_deref().unwrap_or_default()
    }

    pub(crate) fn worktree_path(&self) -> &str {
        &self.worktree_path
    }

    pub(crate) fn is_managed_worktree(&self) -> bool {
        self.context.managed_worktree
    }

    /// The workspace as `smelt status` reports it.
    pub(crate) fn public_status(&self) -> smelt_core::public_status::PublicWorkspace {
        smelt_core::public_status::PublicWorkspace {
            cwd: self.cwd.clone(),
            root: self.root().display().to_string(),
            project: self.project().to_owned(),
            branch: self.branch().to_owned(),
            worktree: self.worktree().to_owned(),
        }
    }

    pub(crate) fn install_cwd(&mut self, cwd: std::path::PathBuf) {
        self.prepared = None;
        #[cfg(unix)]
        {
            self.cwd_directory = std::fs::File::open(&cwd).ok();
        }
        self.cwd = cwd.to_string_lossy().into_owned();
    }

    fn renamed_process_cwd(&self) -> Option<std::path::PathBuf> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            let cwd = std::env::current_dir().ok()?;
            if cwd == self.cwd_path() {
                return None;
            }
            // A rename changes the path, not the directory the process occupies.
            // Keep a handle so a replacement at the old path cannot be mistaken
            // for the workspace, and never adopt an unrelated process cwd.
            let previous = self.cwd_directory.as_ref()?.metadata().ok()?;
            let current = std::fs::metadata(&cwd).ok()?;
            if previous.dev() == current.dev() && previous.ino() == current.ino() {
                return Some(cwd);
            }
        }
        None
    }

    pub(crate) fn context_note(&self) -> String {
        smelt_harness::context_notes::cwd_note_for_project(self.cwd_path(), &self.context)
    }

    pub(super) fn install_context(&mut self, context: smelt_worktree::ProjectContext) {
        self.prepared = None;
        self.worktree_path = worktree_display_path(&context, &self.home);
        self.context = context;
    }

    fn install_prepared(&mut self, prepared: PreparedProjectContext) {
        self.install_context(prepared.project.context.clone());
        self.prepared = Some(prepared);
    }

    /// The prepared inputs of the installed context, when preparing `target`
    /// again would produce the same ones.
    pub(super) fn reusable_preparation(
        &self,
        target: &std::path::Path,
        root: &std::path::Path,
    ) -> Option<PreparedProjectContext> {
        self.prepared
            .as_ref()
            .filter(|prepared| prepared.is_reusable_for(target, root))
            .cloned()
    }
}

fn worktree_display_path(
    context: &smelt_worktree::ProjectContext,
    home: &std::path::Path,
) -> String {
    if !context.managed_worktree {
        return String::new();
    }
    if let Some(base_path) = context.base_path.as_deref() {
        if let Ok(suffix) = context.active_root.strip_prefix(base_path) {
            return suffix.display().to_string();
        }
    }
    smelt_paths::collapse_tilde_from(&context.active_root, home)
        .display()
        .to_string()
}

impl TuiApp {
    /// Request a coherent project-context transition. Only the latest target
    /// is retained. Ordinary callers commit at the next idle safe point; model
    /// tool calls use their completion boundary as an explicit safe point.
    pub(crate) fn change_cwd(&mut self, path: std::path::PathBuf) -> Result<String, String> {
        let invocation = smelt_core::lua::current_tool_invocation();
        if let Some(CwdOwner::Tool {
            invocation: owner, ..
        }) = self.lua.pending_cwd_change().map(|change| &change.owner)
        {
            if Some(*owner) != invocation {
                return Err("a model tool owns the pending cwd transition".into());
            }
        }
        let path = self.resolve_cwd_target(path)?;
        let target = path.to_string_lossy().into_owned();
        let owner = match invocation {
            Some(invocation) => CwdOwner::Tool {
                invocation,
                completion: None,
            },
            None => CwdOwner::Idle,
        };
        self.request_lua_transition(LuaTransition::cwd(CwdChange {
            target: path,
            mark_dirty: true,
            owner,
        }));
        Ok(target)
    }

    fn resolve_cwd_target(&self, path: std::path::PathBuf) -> Result<std::path::PathBuf, String> {
        let path =
            smelt_paths::path::resolve_from(path, self.current_project_cwd(), self.core.env.home());
        let path = std::fs::canonicalize(&path)
            .map_err(|error| format!("resolve cwd {}: {error}", path.display()))?;
        if !path.is_dir() {
            return Err(format!("cwd is not a directory: {}", path.display()));
        }
        Ok(path)
    }

    pub(super) fn prepare_lua_inputs(
        &self,
        target: std::path::PathBuf,
        refresh_agent_inputs: bool,
    ) -> Result<LuaPreparation, String> {
        let prompt_inputs = self.core.prompt_inputs.clone();
        let root = std::path::PathBuf::from(&self.core.config.settings.worktree_root);
        spawn_workspace_preparation(self.lua.wakeup_sender(), move || {
            let prepared = PreparedProjectContext::load(target, root)?;
            Ok(prepared.with_lua_inputs(prompt_inputs, refresh_agent_inputs))
        })
    }

    pub(super) fn current_project_cwd(&self) -> std::path::PathBuf {
        self.workspace
            .renamed_process_cwd()
            .unwrap_or_else(|| self.core.env.cwd())
    }

    pub(super) fn prepare_project_context(
        &self,
        cwd: std::path::PathBuf,
    ) -> Result<ProjectPreparation, String> {
        let root = std::path::PathBuf::from(&self.core.config.settings.worktree_root);
        spawn_workspace_preparation(self.lua.wakeup_sender(), move || {
            PreparedProjectContext::load(cwd, root)
        })
    }

    /// Install a refreshed project context for the session cwd. Returns
    /// whether the context note changed.
    pub(super) fn install_prepared_project_context(
        &mut self,
        prepared: PreparedProjectContext,
    ) -> bool {
        let previous_context = self.current_context_note_text();
        self.core.permissions.set_project(&prepared.project.context);
        self.workspace.install_prepared(prepared);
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
            .lua
            .pending_cwd_change_mut()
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
            self.lua.pending_cwd_change().map(|change| &change.owner),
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
            self.lua.pending_cwd_change().map(|change| &change.owner),
            Some(CwdOwner::Tool { .. })
        ) {
            // The turn that waited for the tool was cancelled, and with it
            // the tool's result.
            self.lua.take_cwd_change();
        }
    }

    /// Restore the working directory stored on a loaded session. Unlike
    /// `change_cwd`, this is not a user-visible directory switch inside the
    /// conversation, so it updates runtime state without appending a new context
    /// note or marking the restored session dirty.
    pub(crate) fn restore_session_cwd(&mut self, cwd: Option<&str>) -> SessionCwdRestore {
        self.withdraw_cwd_change("a session loaded");
        let Some(cwd) = cwd.map(str::trim).filter(|cwd| !cwd.is_empty()) else {
            return SessionCwdRestore::Missing;
        };
        if cwd == self.workspace.cwd() {
            return SessionCwdRestore::Current;
        }

        match self.resolve_cwd_target(std::path::PathBuf::from(cwd)) {
            Ok(path) => {
                self.request_lua_transition(LuaTransition::cwd(CwdChange {
                    target: path,
                    mark_dirty: false,
                    owner: CwdOwner::Idle,
                }));
                SessionCwdRestore::Restored
            }
            Err(error) => {
                let fallback = self.workspace.cwd().to_owned();
                SessionCwdRestore::Fallback {
                    requested: cwd.to_string(),
                    fallback,
                    error,
                }
            }
        }
    }

    fn install_runtime_cwd(&mut self, cwd: std::path::PathBuf, mark_session_dirty: bool) {
        self.core.env.set_cwd(cwd.clone());
        self.core.workspace_files.focus(&cwd);
        self.prompt.set_cwd(cwd.clone());
        self.workspace.install_cwd(cwd.clone());
        if mark_session_dirty && !self.session_is_read_only() {
            self.conversation.set_cwd(self.workspace.cwd().to_owned());
        }
        self.publish_workspace_signals();
    }

    pub(super) fn publish_workspace_signals(&mut self) {
        self.core
            .signals
            .publish_if_changed("cwd", self.workspace.cwd().to_owned());
        self.core
            .signals
            .publish_if_changed("cwd_project", self.workspace.project().to_owned());
        self.core.signals.publish_if_changed(
            "cwd_root",
            self.workspace.root().to_string_lossy().into_owned(),
        );
        self.core
            .signals
            .publish_if_changed("cwd_branch", self.workspace.branch().to_owned());
        self.core
            .signals
            .publish_if_changed("cwd_worktree", self.workspace.worktree().to_owned());
        self.core.signals.publish_if_changed(
            "cwd_worktree_path",
            self.workspace.worktree_path().to_owned(),
        );
        self.core
            .signals
            .publish_if_changed("cwd_managed_worktree", self.workspace.is_managed_worktree());
        self.core
            .signals
            .publish_if_changed("branch", self.workspace.branch().to_owned());
    }

    pub(crate) fn publish_cwd_change(&mut self, user_visible: bool) {
        self.publish_agent_project_context();
        if user_visible && !self.session_is_read_only() {
            self.ensure_current_context_note();
            self.save_session();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{worktree_display_path, StagedCwdTransition};
    use crate::app::lua_lifecycle::{CwdChange, CwdOwner, LuaTransition};

    fn tool_cwd_change(
        target: std::path::PathBuf,
        invocation: smelt_core::lua::ToolInvocationContext,
    ) -> LuaTransition {
        LuaTransition::cwd(CwdChange {
            target,
            mark_dirty: true,
            owner: CwdOwner::Tool {
                invocation,
                completion: None,
            },
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bash_rename_of_cwd_keeps_the_next_request_and_relative_tools_working() {
        use crate::app::test_harness::{test_environment_guard, Action, SourceEvent, TestApp};
        use engine::HostCall;
        use smelt_kernel::{PreparedRequestMessages, RequestDecision};

        async fn wait_for_bash(app: &mut TestApp, call_id: &str) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !app.actions().iter().any(|action| matches!(action,
                Action::EngineSend(command) if matches!(command.as_ref(),
                    protocol::UiCommand::ToolResult { call_id: completed, .. } if completed == call_id)))
            {
                assert!(std::time::Instant::now() < deadline, "bash tool stalled");
                app.feed_one(SourceEvent::LuaWakeup);
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        }

        let environment = test_environment_guard();
        let parent = tempfile::tempdir().unwrap();
        let parent_path = std::fs::canonicalize(parent.path()).unwrap();
        let original = parent_path.join("EV charger holder");
        let renamed = parent_path.join("ev-charger-holder");
        std::fs::create_dir(&original).unwrap();
        std::env::set_current_dir(&original).unwrap();
        let mut app = TestApp::builder()
            .with_cwd(&original)
            .build_with_test_environment_guard(&environment);
        app.start_turn(42);
        app.tui.lua.core_shared().hooks.prepare_request.clear();

        let command = format!(
            "if [ -e '{}' ]; then printf 'Destination already exists; not renaming.\\n'; exit 1; fi; mv '{}' '{}'",
            renamed.display(), original.display(), renamed.display()
        );
        app.feed_one(SourceEvent::engine(protocol::EngineEvent::ToolDispatch {
            invocation_id: protocol::InvocationId::new(91),
            request_id: 91,
            call_id: "rename-cwd".into(),
            tool_name: "bash".into(),
            args: std::collections::HashMap::from([
                ("command".into(), command.into()),
                ("access".into(), "write".into()),
            ]),
        }));
        wait_for_bash(&mut app, "rename-cwd").await;
        assert!(app.actions().iter().any(|action| matches!(action,
            Action::EngineSend(command) if matches!(command.as_ref(),
                protocol::UiCommand::ToolResult { call_id, is_error: false, .. }
                if call_id == "rename-cwd"))));
        assert_eq!(std::env::current_dir().unwrap(), renamed);

        let (reply, mut response) = tokio::sync::oneshot::channel();
        app.dispatch_host_call(HostCall::PrepareRequest {
            turn_id: 42,
            messages: PreparedRequestMessages::model_only(Vec::new()),
            estimated_tokens: 0,
            reply,
        });
        let decision = response.try_recv().unwrap().decision;
        assert!(
            matches!(decision, RequestDecision::Continue),
            "{decision:?}"
        );
        assert_eq!(app.core_probe().env.cwd(), renamed);
        assert_eq!(app.workspace_probe().cwd_path(), renamed);
        assert_eq!(app.session_snapshot().cwd.as_deref(), renamed.to_str());
        assert_eq!(
            std::env::var_os("PWD").as_deref(),
            Some(renamed.as_os_str())
        );
        assert!(app
            .drain_engine_sends()
            .iter()
            .any(|command| matches!(command,
            protocol::UiCommand::UpdateAgentProjectContext(context) if context.cwd == renamed)));
        assert!(app
            .tui
            .model_history_messages()
            .unwrap()
            .iter()
            .any(
                |message| message.content.as_ref().is_some_and(|content| content
                    .text_content()
                    .contains(&format!(
                        "Current working directory: {}.",
                        renamed.display()
                    )))
            ));

        app.feed_one(SourceEvent::engine(protocol::EngineEvent::ToolDispatch {
            invocation_id: protocol::InvocationId::new(92),
            request_id: 92,
            call_id: "relative-write".into(),
            tool_name: "bash".into(),
            args: std::collections::HashMap::from([
                ("command".into(), "printf ok > probe.txt".into()),
                ("access".into(), "write".into()),
            ]),
        }));
        wait_for_bash(&mut app, "relative-write").await;
        assert_eq!(
            std::fs::read_to_string(renamed.join("probe.txt")).unwrap(),
            "ok"
        );
    }

    #[test]
    fn cwd_rename_refreshes_project_paths_at_workspace_boundaries() {
        use crate::app::test_harness::{test_environment_guard, TestApp};
        use crossterm::event::KeyCode;
        use engine::HostCall;
        use smelt_kernel::{PreparedRequestMessages, RequestDecision};

        for boundary in ["reload", "request", "auto_reload", "switch"] {
            let environment = test_environment_guard();
            let root = tempfile::tempdir().unwrap();
            let root_path = std::fs::canonicalize(root.path()).unwrap();
            let original = root_path.join("original");
            let renamed = root_path.join("renamed");
            std::fs::create_dir_all(original.join(".smelt/runtime")).unwrap();
            std::fs::create_dir_all(original.join(".smelt/skills/local-probe")).unwrap();
            std::fs::write(
                original.join(".smelt/runtime/rename_probe.lua"),
                "return 42",
            )
            .unwrap();
            std::fs::write(
                original.join(".smelt/skills/local-probe/SKILL.md"),
                "---\nname: local-probe\ndescription: Local rename probe\n---\nUse local files.\n",
            )
            .unwrap();
            std::fs::write(original.join("AGENTS.md"), "Rename probe instructions").unwrap();
            std::env::set_current_dir(&original).unwrap();
            let mut app = TestApp::builder()
                .with_cwd(&original)
                .build_with_test_environment_guard(&environment);
            app.mark_project_trusted(&original).unwrap();
            app.reload_lua();
            let generation = app.lua_probe().id;
            std::fs::rename(&original, &renamed).unwrap();
            app.mark_project_trusted(&renamed).unwrap();

            if boundary == "request" {
                app.start_turn(42);
                let (reply, mut response) = tokio::sync::oneshot::channel();
                app.dispatch_host_call(HostCall::PrepareRequest {
                    turn_id: 42,
                    messages: PreparedRequestMessages::model_only(Vec::new()),
                    estimated_tokens: 0,
                    reply,
                });
                assert!(matches!(
                    response.try_recv().unwrap().decision,
                    RequestDecision::Continue
                ));
            } else {
                match boundary {
                    "reload" => {
                        app.type_text("/reload");
                        app.press(KeyCode::Enter);
                    }
                    "auto_reload" => app.reload_lua_config(),
                    "switch" => assert!(app.run_lua("smelt.session.switch_cwd('.')")),
                    _ => unreachable!(),
                }
                app.wait_for_workspace();
            }
            assert_eq!(app.core_probe().env.cwd(), renamed, "{boundary}");
            assert!(app.run_lua("assert(require('rename_probe') == 42)"));
            assert_eq!(app.lua_probe().id, generation.wrapping_add(1), "{boundary}");
            assert_eq!(
                app.lua_probe().manifest.target_cwd.as_deref(),
                Some(renamed.as_path())
            );
            assert!(app
                .lua_probe()
                .manifest
                .roots
                .iter()
                .all(|path| !path.starts_with(&original)));
            let skills = app.core_probe().skills.as_ref().unwrap().info();
            let local = skills
                .iter()
                .find(|skill| skill.name == "local-probe")
                .unwrap();
            assert!(std::path::Path::new(&local.location).starts_with(&renamed));
        }
    }

    #[test]
    fn failed_rename_transition_keeps_committed_state_and_can_be_retried() {
        use crate::app::test_harness::{test_environment_guard, TestApp};
        use engine::HostCall;
        use smelt_kernel::{PreparedRequestMessages, RequestDecision};

        for boundary in ["request", "reload"] {
            let environment = test_environment_guard();
            let root = tempfile::tempdir().unwrap();
            let root_path = std::fs::canonicalize(root.path()).unwrap();
            let original = root_path.join("original");
            let renamed = root_path.join("renamed");
            let init = root_path.join("init.lua");
            std::fs::write(&init, "_G.rename_marker = 'original'").unwrap();
            std::fs::create_dir(&original).unwrap();
            std::env::set_current_dir(&original).unwrap();
            let mut app = TestApp::builder()
                .with_cwd(&original)
                .with_config_dir(&root_path)
                .build_with_test_environment_guard(&environment);
            let generation = app.lua_probe().id;
            let session_cwd = app.session_snapshot().cwd;
            std::fs::rename(&original, &renamed).unwrap();
            std::fs::write(&init, "error('rename config rejected')").unwrap();
            if boundary == "request" {
                app.start_turn(42);
                let (reply, mut response) = tokio::sync::oneshot::channel();
                app.dispatch_host_call(HostCall::PrepareRequest {
                    turn_id: 42,
                    messages: PreparedRequestMessages::model_only(Vec::new()),
                    estimated_tokens: 0,
                    reply,
                });
                assert!(
                    matches!(response.try_recv().unwrap().decision, RequestDecision::Abort(error)
                    if error.contains("rename config rejected"))
                );
                app.discard_turn(crate::app::TurnEnd::Cancelled);
            } else {
                app.schedule_lua_reload();
                app.wait_for_workspace();
                assert!(app
                    .tui
                    .lua_reload_failure()
                    .unwrap()
                    .message
                    .contains("rename config rejected"));
            }
            assert_eq!(std::env::current_dir().unwrap(), renamed);
            assert_eq!(app.core_probe().env.cwd(), original);
            assert_eq!(app.lua_probe().id, generation);
            assert_eq!(app.lua_probe().core_shared().evaluation_cwd(), original);
            assert_eq!(app.session_snapshot().cwd, session_cwd);
            assert!(app.run_lua("assert(rename_marker == 'original')"));
            std::fs::write(&init, "_G.rename_marker = 'renamed'").unwrap();
            app.schedule_lua_reload();
            app.wait_for_workspace();
            assert_eq!(app.core_probe().env.cwd(), renamed);
            assert!(app.run_lua("assert(rename_marker == 'renamed')"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn renamed_process_cwd_tracks_directory_identity_not_path_existence() {
        let _environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        let root = tempfile::tempdir().unwrap();
        let root_path = std::fs::canonicalize(root.path()).unwrap();
        let original_parent = root_path.join("original");
        let renamed_parent = root_path.join("renamed");
        let original = original_parent.join("child");
        let renamed = renamed_parent.join("child");
        std::fs::create_dir_all(&original).unwrap();
        std::env::set_current_dir(&original).unwrap();
        let mut workspace = super::WorkspaceState::new(
            original.to_string_lossy().into_owned(),
            root_path.clone(),
            std::path::Path::new(".worktrees"),
        );
        assert!(workspace.renamed_process_cwd().is_none());

        std::fs::rename(&original_parent, &renamed_parent).unwrap();
        std::fs::create_dir_all(&original).unwrap();
        assert_eq!(workspace.renamed_process_cwd(), Some(renamed.clone()));

        std::env::set_current_dir(&original).unwrap();
        assert!(workspace.renamed_process_cwd().is_none());
        std::env::set_current_dir(&root_path).unwrap();
        assert!(workspace.renamed_process_cwd().is_none());

        workspace.install_cwd(original.clone());
        std::env::set_current_dir(&renamed).unwrap();
        assert!(workspace.renamed_process_cwd().is_none());
        std::env::set_current_dir(&original).unwrap();
        let moved_again = root_path.join("moved-again");
        std::fs::rename(&original, &moved_again).unwrap();
        assert_eq!(workspace.renamed_process_cwd(), Some(moved_again.clone()));

        std::fs::remove_dir(&moved_again).unwrap();
        assert!(workspace.renamed_process_cwd().is_none());
        std::env::set_current_dir(&root_path).unwrap();
    }

    #[test]
    fn staged_cwd_transition_rolls_back_when_not_committed() {
        let target = tempfile::TempDir::new().unwrap();
        let _environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        let original_cwd = std::env::current_dir().unwrap();
        let original_pwd = std::env::var_os("PWD");
        let target = std::fs::canonicalize(target.path()).unwrap();

        {
            let _staged = StagedCwdTransition::stage(target.clone(), true).unwrap();
            assert_eq!(std::env::current_dir().unwrap(), target);
            assert_eq!(std::env::var_os("PWD").as_deref(), Some(target.as_os_str()));
        }

        assert_eq!(std::env::current_dir().unwrap(), original_cwd);
        assert_eq!(std::env::var_os("PWD"), original_pwd);
    }

    #[test]
    fn a_session_load_releases_a_finished_tool_waiting_for_its_cwd() {
        use crate::app::test_harness::{test_environment_guard, Action, TestApp};

        let environment = test_environment_guard();
        let target = tempfile::TempDir::new().unwrap();
        let target = std::fs::canonicalize(target.path()).unwrap();
        let mut app = TestApp::builder().build_with_test_environment_guard(&environment);
        let original_cwd = app.core_probe().env.cwd();
        let invocation = smelt_core::lua::ToolInvocationContext {
            invocation_id: protocol::InvocationId::new(92),
            request_id: 92,
            execution_mode: protocol::ToolExecutionMode::Sequential,
        };
        app.start_turn(1);
        app.tui
            .request_lua_transition(tool_cwd_change(target, invocation));
        app.complete_lua_tool(invocation, "released-cwd".into(), "ok".into(), false, None);
        let (_tx, rx) = std::sync::mpsc::channel();
        app.tui.set_lua_preparation(rx);
        app.clear_actions();

        assert_eq!(
            app.tui.restore_session_cwd(None),
            super::SessionCwdRestore::Missing
        );

        app.wait_for_tool_result("released-cwd");
        let (content, is_error) = app
            .actions()
            .iter()
            .find_map(|action| match action {
                Action::EngineSend(command) => match command.as_ref() {
                    protocol::UiCommand::ToolResult {
                        call_id,
                        content,
                        is_error,
                        ..
                    } if call_id == "released-cwd" => Some((content.clone(), *is_error)),
                    _ => None,
                },
                _ => None,
            })
            .expect("released tool result");
        assert!(is_error && content.contains("did not apply"), "{content}");
        assert!(!app.cwd_change_pending());
        assert_eq!(app.core_probe().env.cwd(), original_cwd);
        assert!(app.overlays_probe().notification().is_none());
    }

    #[test]
    fn prepared_tool_cwd_retains_input_and_discards_cancelled_results() {
        use crate::app::test_harness::{test_environment_guard, Action, SourceEvent, TestApp};

        for cancel in [false, true] {
            let environment = test_environment_guard();
            let target = tempfile::TempDir::new().unwrap();
            let target = std::fs::canonicalize(target.path()).unwrap();
            let mut app = TestApp::builder().build_with_test_environment_guard(&environment);
            let original_cwd = app.core_probe().env.cwd();
            let original_generation = app.lua_probe().id;
            let prepared = app
                .tui
                .prepare_lua_inputs(target.clone(), true)
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap()
                .unwrap();
            let invocation = smelt_core::lua::ToolInvocationContext {
                invocation_id: protocol::InvocationId::new(91),
                request_id: 91,
                execution_mode: protocol::ToolExecutionMode::Sequential,
            };
            app.start_turn(1);
            app.tui
                .request_lua_transition(tool_cwd_change(target.clone(), invocation));
            app.complete_lua_tool(invocation, "prepared-cwd".into(), "ok".into(), false, None);
            let (tx, rx) = std::sync::mpsc::channel();
            app.tui.set_lua_preparation(rx);
            app.clear_actions();

            assert!(app.run_lua(
                "local out, err = smelt.session.switch_cwd((smelt.os.cwd())); assert(out == nil and err:find('owns the pending cwd transition'))"
            ));
            app.type_text("input while preparing");
            assert_eq!(app.state().prompt_text, "input while preparing");
            assert_eq!(app.core_probe().env.cwd(), original_cwd);
            assert!(!app.actions().iter().any(|action| matches!(action,
                Action::EngineSend(command) if matches!(command.as_ref(), protocol::UiCommand::ToolResult { .. }))));

            if cancel {
                app.discard_turn(crate::app::TurnEnd::Cancelled);
                assert!(tx.send(Ok(prepared)).is_err());
                app.feed_one(SourceEvent::LuaWakeup);
                assert_eq!(app.core_probe().env.cwd(), original_cwd);
                assert_eq!(app.lua_probe().id, original_generation);
                assert!(!app.cwd_change_pending());
                assert!(!app.actions().iter().any(|action| matches!(action,
                    Action::EngineSend(command) if matches!(command.as_ref(), protocol::UiCommand::ToolResult { .. }))));
            } else {
                assert!(tx.send(Ok(prepared)).is_ok());
                app.feed_one(SourceEvent::LuaWakeup);
                app.wait_for_tool_result("prepared-cwd");
                assert_eq!(app.core_probe().env.cwd(), target);
                assert_eq!(app.lua_probe().id, original_generation.wrapping_add(1));
            }
            assert_eq!(app.state().prompt_text, "input while preparing");
        }
    }

    #[test]
    fn tool_cwd_change_waits_for_open_dialog() {
        use crate::app::test_harness::{test_environment_guard, TestApp};

        let environment = test_environment_guard();
        let target = tempfile::TempDir::new().unwrap();
        let target = std::fs::canonicalize(target.path()).unwrap();
        let mut app = TestApp::builder().build_with_test_environment_guard(&environment);
        let original_cwd = app.core_probe().env.cwd();
        let original_generation = app.lua_probe().id;
        let invocation = smelt_core::lua::ToolInvocationContext {
            invocation_id: protocol::InvocationId::new(92),
            request_id: 92,
            execution_mode: protocol::ToolExecutionMode::Sequential,
        };
        app.start_turn(1);
        assert!(app.run_lua(r#"smelt.dialog.new({ title = "viewer", panels = { { smelt.dialog.text({ text = "read only", interactive = true }) } }, scope = "dialog.viewer" })"#));
        assert!(app.state().active_modal.is_some());

        app.tui
            .request_lua_transition(tool_cwd_change(target.clone(), invocation));
        app.complete_lua_tool(invocation, "dialog-cwd".into(), "ok".into(), false, None);
        app.drain_idle_work();
        assert!(app.cwd_change_pending());
        assert_eq!(app.core_probe().env.cwd(), original_cwd);
        assert_eq!(app.lua_probe().id, original_generation);

        app.press(crossterm::event::KeyCode::Esc);
        assert!(
            app.state().active_modal.is_none(),
            "Esc should close the dialog while the cwd change waits"
        );
        app.wait_for_tool_result("dialog-cwd");
        assert_eq!(app.core_probe().env.cwd(), target);
        assert_eq!(app.lua_probe().id, original_generation.wrapping_add(1));
    }

    #[test]
    fn restoring_current_session_cwd_discards_another_pending_transition() {
        use crate::app::test_harness::{test_environment_guard, TestApp};

        let environment = test_environment_guard();
        let target = tempfile::tempdir().unwrap();
        let mut app = TestApp::builder().build_with_test_environment_guard(&environment);
        let original_cwd = app.core_probe().env.cwd();
        app.tui
            .request_lua_transition(LuaTransition::cwd(CwdChange {
                target: target.path().to_owned(),
                mark_dirty: true,
                owner: CwdOwner::Idle,
            }));
        assert_eq!(
            app.tui.restore_session_cwd(original_cwd.to_str()),
            super::SessionCwdRestore::Current
        );
        app.drain_idle_work();
        assert!(!app.cwd_change_pending());
        assert_eq!(app.core_probe().env.cwd(), original_cwd);
    }

    #[test]
    fn worktree_display_path_is_relative_to_project_root() {
        let context = smelt_worktree::ProjectContext {
            project_name: "smelt".into(),
            active_root: std::path::PathBuf::from("/home/dev/dev/smelt/.worktrees/test"),
            branch: "test".into(),
            default_base: "main".into(),
            default_base_path: Some(std::path::PathBuf::from("/home/dev/dev/smelt")),
            managed_worktree: true,
            worktree_name: Some("test".into()),
            base_path: Some(std::path::PathBuf::from("/home/dev/dev/smelt")),
            repository_key: Some(std::path::PathBuf::from("/home/dev/dev/smelt/.git")),
            allowed_roots: Vec::new(),
        };

        assert_eq!(
            worktree_display_path(&context, std::path::Path::new("/home/dev")),
            ".worktrees/test"
        );
    }
}
