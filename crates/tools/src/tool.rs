//! The `Tool` trait, and `Toolset`, which offers tools to a turn.

use crate::file_rules::{FileRules, RootedRules};
use crate::fs::FileStateCache;
use crate::process::{JobSupervisor, ShellSpec};
use crate::workspace::{LocalWorkspace, Workspace};
use futures_util::future::BoxFuture;
use protocol::clock::{Clock, RealClock};
use protocol::{Access, ToolExecutionMode, ToolOutcome};
use serde_json::Value;
use smelt_kernel::{ToolCall, Tools};
use smelt_llm::{FunctionSchema, ToolDefinition};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The arguments of a tool call.
pub type Args = HashMap<String, Value>;

/// What a call may touch, beyond its own checks.
pub trait Confinement: Send + Sync {
    /// What the call may change: the sandbox its commands run in.
    fn access(&self) -> Access;

    /// Whether the call may read `path`. Searches leave out the rest.
    fn may_read(&self, path: &Path) -> bool;

    /// The sandbox the commands of the call run in, hiding only what lies
    /// beneath `root` when set. `None` runs them unconfined.
    fn sandbox(&self, root: Option<&Path>) -> Result<Option<smelt_sandbox::Policy>, String>;
}

/// The session tools run in, shared by all their calls.
#[derive(Clone)]
pub struct Env {
    /// Relative paths resolve against it.
    pub cwd: PathBuf,
    /// Where the files are and the commands run.
    pub workspace: Arc<dyn Workspace>,
    /// The files the model has read, so an edit can refuse a file it has
    /// not read or that changed since.
    pub files: FileStateCache,
    /// Runs shell commands, and keeps those that go on in the background.
    pub jobs: JobSupervisor,
    /// The shell commands run in. Each call confines it on its own.
    pub shell: ShellSpec,
    /// What `grep` and `glob` leave out. Version-control folders by default.
    pub file_rules: Arc<FileRules>,
    pub clock: Arc<dyn Clock>,
}

impl Env {
    /// A session on this machine. Symlinks in `cwd` are resolved, so paths
    /// start with the directory that commands see.
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        let cwd = cwd.into();
        let cwd = smelt_paths::path::canonical(&cwd).unwrap_or(cwd);
        Self::in_workspace(cwd, Arc::new(LocalWorkspace::new()))
    }

    /// A session on `workspace`.
    pub fn in_workspace(cwd: impl Into<PathBuf>, workspace: Arc<dyn Workspace>) -> Self {
        Self {
            cwd: cwd.into(),
            jobs: JobSupervisor::new(Arc::clone(&workspace)),
            workspace,
            files: FileStateCache::new(),
            shell: ShellSpec::default(),
            file_rules: Arc::new(FileRules::version_control()),
            clock: Arc::new(RealClock),
        }
    }
}

/// One call: the session it runs in, and what holds for this call alone.
#[derive(Clone)]
pub struct Context {
    pub env: Env,
    /// What the call may touch. `None` leaves it unconfined.
    pub confinement: Option<Arc<dyn Confinement>>,
    /// What `Tool::prepare` returned for this call.
    pub prepared: Option<Value>,
    /// Fires when the call should stop. Work that dropping the call does not
    /// stop, such as blocking work, checks it.
    pub cancel: CancellationToken,
    /// The tool call being answered.
    pub call_id: Option<String>,
    /// Receives the output of the call as it runs, line by line.
    pub output: Option<Arc<dyn Fn(String) + Send + Sync>>,
}

impl Context {
    /// An unconfined call in `env` that nothing cancels.
    pub fn new(env: Env) -> Self {
        Self {
            env,
            confinement: None,
            prepared: None,
            cancel: CancellationToken::new(),
            call_id: None,
            output: None,
        }
    }

    /// What the call may change. Unconfined, it may change anything.
    pub fn access(&self) -> Access {
        self.confinement
            .as_ref()
            .map_or(Access::Full, |confinement| confinement.access())
    }

    /// What searches leave out. Path patterns start at the working directory.
    pub fn file_rules(&self) -> RootedRules {
        RootedRules::new(&self.env.cwd, Arc::clone(&self.env.file_rules))
    }

    /// `path` resolved against the working directory.
    pub fn resolve(&self, path: &str) -> PathBuf {
        let path = Path::new(path);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.env.cwd.join(path)
        }
    }

    /// `path` relative to the working directory when it is inside it.
    pub fn relative(&self, path: &str) -> String {
        crate::path_display::relative_to(path, &self.env.cwd)
    }

    pub fn may_read(&self, path: &Path) -> bool {
        self.confinement
            .as_ref()
            .is_none_or(|confinement| confinement.may_read(path))
    }

    /// The sandbox the commands of the call run in. See
    /// [`Confinement::sandbox`].
    pub fn sandbox(&self, root: Option<&Path>) -> Result<Option<smelt_sandbox::Policy>, String> {
        match &self.confinement {
            Some(confinement) => confinement.sandbox(root),
            None => Ok(None),
        }
    }
}

/// A tool the model can call.
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;

    fn description(&self) -> &str;

    /// The JSON schema of the arguments.
    fn parameters(&self) -> Value;

    /// What a call may change.
    fn access(&self, args: &Args) -> Access;

    /// The paths a read call reads, or that any other call changes.
    fn paths(&self, args: &Args) -> Vec<String>;

    fn execution(&self) -> ToolExecutionMode {
        ToolExecutionMode::Concurrent
    }

    /// Whether the tool has work to do before a call is allowed.
    fn prepares(&self) -> bool {
        false
    }

    /// Work done before a call is allowed, such as planning an edit so the
    /// person allowing it sees the change. An error rejects the call. `call`
    /// gets the result in `Context::prepared`; a call without one does the
    /// work itself.
    fn prepare<'a>(
        &'a self,
        _args: &'a Args,
        _cx: &'a Context,
    ) -> BoxFuture<'a, Result<Value, String>> {
        Box::pin(std::future::ready(Ok(Value::Null)))
    }

    fn call<'a>(&'a self, args: &'a Args, cx: &'a Context) -> BoxFuture<'a, ToolOutcome>;

    /// This tool, described to the model as `description` instead.
    fn describe(self, description: impl Into<String>) -> Described<Self>
    where
        Self: Sized,
    {
        Described {
            tool: self,
            description: description.into(),
        }
    }
}

/// A tool under a description of your own; see [`Tool::describe`].
pub struct Described<T> {
    tool: T,
    description: String,
}

impl<T: Tool> Tool for Described<T> {
    fn name(&self) -> &str {
        self.tool.name()
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        self.tool.parameters()
    }

    fn access(&self, args: &Args) -> Access {
        self.tool.access(args)
    }

    fn paths(&self, args: &Args) -> Vec<String> {
        self.tool.paths(args)
    }

    fn execution(&self) -> ToolExecutionMode {
        self.tool.execution()
    }

    fn prepares(&self) -> bool {
        self.tool.prepares()
    }

    fn prepare<'a>(
        &'a self,
        args: &'a Args,
        cx: &'a Context,
    ) -> BoxFuture<'a, Result<Value, String>> {
        self.tool.prepare(args, cx)
    }

    fn call<'a>(&'a self, args: &'a Args, cx: &'a Context) -> BoxFuture<'a, ToolOutcome> {
        self.tool.call(args, cx)
    }
}

/// Tools offered to a turn, all running in one session.
pub struct Toolset {
    tools: Vec<Arc<dyn Tool>>,
    env: Env,
}

impl Toolset {
    /// No tools, running in `env`.
    pub fn new(env: Env) -> Self {
        Self {
            tools: Vec::new(),
            env,
        }
    }

    /// The built-in tools, running in `cwd`.
    pub fn builtin(cwd: impl Into<PathBuf>) -> Self {
        Self::builtin_in(Env::new(cwd))
    }

    /// The built-in tools sharing the caller's workspace, jobs and file observations.
    pub fn builtin_in(env: Env) -> Self {
        Self {
            tools: crate::builtin::defaults(),
            env,
        }
    }

    /// Adds `tool`, replacing a tool of the same name.
    pub fn with(mut self, tool: impl Tool + 'static) -> Self {
        self.tools.retain(|existing| existing.name() != tool.name());
        self.tools.push(Arc::new(tool));
        self
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.iter().find(|tool| tool.name() == name)
    }

    pub fn env(&self) -> &Env {
        &self.env
    }
}

impl Tools for Toolset {
    fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools
            .iter()
            .map(|tool| {
                ToolDefinition::new(FunctionSchema {
                    name: tool.name().to_string(),
                    description: tool.description().to_string(),
                    parameters: tool.parameters(),
                })
            })
            .collect()
    }

    fn execution(&self, name: &str) -> Option<ToolExecutionMode> {
        self.get(name).map(|tool| tool.execution())
    }

    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, smelt_kernel::ToolResult> {
        match self.get(&call.name) {
            Some(tool) => {
                let tool = Arc::clone(tool);
                let output = call.output.clone();
                let cx = Context {
                    cancel: call.context.cancel.clone(),
                    call_id: Some(call.call_id.clone()),
                    output: Some(Arc::new(move |line| output.line(line))),
                    ..Context::new(self.env.clone())
                };
                Box::pin(async move { tool.call(&call.args, &cx).await.into() })
            }
            None => smelt_kernel::NoTools.call(call),
        }
    }
}

/// The string argument `key`, or `""`.
pub(crate) fn str_arg<'a>(args: &'a Args, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or("")
}

/// The integer argument `key`, or `None`. Accepts whole floats and numeric
/// strings, as models send both.
pub(crate) fn int_arg(args: &Args, key: &str) -> Option<i64> {
    match args.get(key)? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.floor() as i64)),
        Value::String(s) => s.trim().parse::<f64>().ok().map(|f| f.floor() as i64),
        _ => None,
    }
}

/// The boolean argument `key`, or `None`. Accepts `"true"` and `"false"`.
pub(crate) fn bool_arg(args: &Args, key: &str) -> Option<bool> {
    match args.get(key)? {
        Value::Bool(b) => Some(*b),
        Value::String(s) if s == "true" => Some(true),
        Value::String(s) if s == "false" => Some(false),
        _ => None,
    }
}

/// Runs blocking `work` off the async runtime.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|error| Err(error.to_string()))
}
