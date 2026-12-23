mod client;
mod http;
mod process;
mod schema;
pub mod tools;
mod unicode;

use client::McpClient;
use http::HttpServer;
use process::{spawn_local_process, LocalProcess, ProcessCleanup};
use protocol::log;
use schema::{ContentBlock, ResourceContents};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, RwLock as StdRwLock};
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::{watch, Mutex, RwLock};
use tokio_util::sync::CancellationToken;

/// How much of a server's instructions the model gets in every request.
const MAX_INSTRUCTIONS_BYTES: usize = 8 * 1024;

pub const STARTUP_DISCOVERY_WAIT: Duration = Duration::from_secs(3);

/// Configuration for a single MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct McpServerConfig {
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// How long connecting, listing tools or one tool call may take, in
    /// milliseconds.
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    #[serde(flatten)]
    pub transport: McpTransportConfig,
}

/// Transport-specific MCP server configuration.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type")]
pub enum McpTransportConfig {
    #[serde(rename = "local")]
    Local {
        command: Vec<String>,
        #[serde(default)]
        env: HashMap<String, String>,
    },
    /// A server reached over Streamable HTTP.
    #[serde(rename = "http")]
    Http {
        url: String,
        #[serde(default)]
        headers: HashMap<String, String>,
    },
}

fn default_timeout() -> u64 {
    30000
}

fn default_true() -> bool {
    true
}

/// Server metadata returned by the MCP initialization handshake.
#[derive(Debug, Clone, Default)]
pub struct McpServerInfo {
    pub name: String,
    pub version: String,
    pub instructions: String,
}

impl From<schema::InitializeResult> for McpServerInfo {
    fn from(result: schema::InitializeResult) -> Self {
        let (name, version) = result
            .server_info
            .map(|implementation| (implementation.name, implementation.version))
            .unwrap_or_default();
        Self {
            name,
            version,
            instructions: result.instructions.unwrap_or_default(),
        }
    }
}

/// A discovered MCP tool definition (before wrapping as a Tool trait object).
#[derive(Debug, Clone)]
pub struct McpToolDef {
    pub server_name: String,
    pub tool_name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub timeout: Duration,
    /// The server marks the tool read-only (`readOnlyHint`).
    pub read_only: bool,
}

impl McpToolDef {
    pub fn qualified_name(&self) -> String {
        sanitize_name(&format!("{}_{}", self.server_name, self.tool_name))
    }

    /// Read-only tools run at `read`. Anything else may change files
    /// anywhere, so it runs at `full`.
    pub fn access(&self) -> protocol::Access {
        if self.read_only {
            protocol::Access::Read
        } else {
            protocol::Access::Full
        }
    }
}

/// A tool smelt leaves out, since a model API would reject every request that
/// offers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedTool {
    pub name: String,
    pub reason: String,
}

/// The input schema as model APIs take it: one of type `object`.
fn object_schema(mut schema: serde_json::Value) -> Result<serde_json::Value, String> {
    let Some(fields) = schema.as_object_mut() else {
        return Err("its input schema is missing or not a JSON object".into());
    };
    match fields.get("type") {
        None => {
            fields.insert("type".into(), "object".into());
        }
        Some(kind) if kind == "object" => {}
        Some(kind) => return Err(format!("its input schema has type {kind}, not \"object\"")),
    }
    Ok(schema)
}

/// Per-server lifecycle state. Updated by `McpServer::connect`; read
/// synchronously by Lua introspection. Carries Unix-epoch timestamps so
/// callers can render "since 12s ago" without holding a clock.
#[derive(Debug, Clone)]
pub enum McpStatus {
    /// `enabled = false` in config; the connector never ran.
    Disabled,
    /// `connect_server` is in flight (between spawn and handshake).
    Connecting,
    /// Handshake + initial tool listing succeeded.
    Connected { since_ms: u64 },
    /// Spawn / handshake / list_tools failed.
    Error { message: String, at_ms: u64 },
}

impl McpStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Connecting => "connecting",
            Self::Connected { .. } => "connected",
            Self::Error { .. } => "error",
        }
    }
}

fn now_ms() -> u64 {
    protocol::clock::unix_ms(std::time::SystemTime::now())
}

/// What a server said about itself when it connected.
struct Discovered {
    info: McpServerInfo,
    tools: Vec<McpToolDef>,
    skipped_tools: Vec<SkippedTool>,
}

/// Per-server state. Splits sync-readable status and what the server offers
/// from the async-only connection (`tokio::RwLock`). Lua bindings never need
/// to enter the tokio runtime; `call_tool` uses the async lock once per
/// invocation.
pub struct McpServer {
    pub name: String,
    pub config: McpServerConfig,
    cwd: PathBuf,
    status: watch::Sender<McpStatus>,
    discovered: OnceLock<Discovered>,
    connection: RwLock<Option<Connection>>,
    process_cleanup: Mutex<Option<ProcessCleanup>>,
    cancel: CancellationToken,
}

/// A connected server: the MCP client and what it talks through.
struct Connection {
    client: McpClient,
    transport: Transport,
}

enum Transport {
    Local(LocalProcess),
    Http(Arc<HttpServer>),
}

impl Connection {
    /// Stop talking to the server, then let a local process exit or end the
    /// HTTP session.
    async fn close(self) {
        self.client.close().await;
        match self.transport {
            Transport::Local(process) => process.shutdown().await,
            Transport::Http(server) => server.end_session().await,
        }
    }
}

impl McpServer {
    fn new(name: String, config: McpServerConfig, cwd: PathBuf) -> Self {
        let initial = if config.enabled {
            McpStatus::Connecting
        } else {
            McpStatus::Disabled
        };
        let (status, _) = watch::channel(initial);
        Self {
            name,
            config,
            cwd,
            status,
            discovered: OnceLock::new(),
            connection: RwLock::new(None),
            process_cleanup: Mutex::new(None),
            cancel: CancellationToken::new(),
        }
    }

    pub fn status(&self) -> McpStatus {
        self.status.borrow().clone()
    }

    fn failed(&self) -> bool {
        matches!(*self.status.borrow(), McpStatus::Error { .. })
    }

    /// The tools the server offers, once it has connected.
    pub fn tools(&self) -> &[McpToolDef] {
        self.discovered.get().map_or(&[], |found| &found.tools)
    }

    /// Tools the server offers that smelt cannot use.
    pub fn skipped_tools(&self) -> &[SkippedTool] {
        self.discovered
            .get()
            .map_or(&[], |found| &found.skipped_tools)
    }

    pub fn info(&self) -> Option<&McpServerInfo> {
        self.discovered.get().map(|found| &found.info)
    }

    pub fn description(&self) -> String {
        self.config.description.clone()
    }

    fn set_status(&self, status: McpStatus) {
        self.status.send_replace(status);
    }

    async fn record_failure(&self, msg: String) {
        log::entry(
            log::Level::Warn,
            "mcp_error",
            &serde_json::json!({"server": &self.name, "error": &msg}),
        );
        self.set_status(McpStatus::Error {
            message: msg,
            at_ms: now_ms(),
        });
    }

    async fn connect(&self) {
        self.connect_inner().await;
        if self.cancel.is_cancelled() {
            self.set_status(McpStatus::Disabled);
        }
    }

    /// Starts talking to the server, or returns `None` once cancelled.
    async fn open(&self) -> Result<Option<Connection>, String> {
        match &self.config.transport {
            McpTransportConfig::Local { command, env } => {
                let Some((program, args)) = command.split_first() else {
                    return Err("missing command".into());
                };
                log::entry(
                    log::Level::Info,
                    "mcp_connecting",
                    &serde_json::json!({"server": &self.name, "command": command}),
                );
                let mut cmd = Command::new(program);
                cmd.args(args).envs(env).current_dir(&self.cwd);

                let mut process_cleanup = self.process_cleanup.lock().await;
                if self.cancel.is_cancelled() {
                    return Ok(None);
                }
                let spawned = spawn_local_process(cmd)
                    .map_err(|error| format!("failed to spawn: {error}"))?;
                *process_cleanup = Some(spawned.cleanup);
                Ok(Some(Connection {
                    client: McpClient::start(spawned.stdout, spawned.stdin),
                    transport: Transport::Local(spawned.process),
                }))
            }
            McpTransportConfig::Http { url, headers } => {
                let server = Arc::new(HttpServer::new(url, headers)?);
                log::entry(
                    log::Level::Info,
                    "mcp_connecting",
                    &serde_json::json!({"server": &self.name, "url": server.location()}),
                );
                Ok(Some(Connection {
                    client: McpClient::start_http(Arc::clone(&server)),
                    transport: Transport::Http(server),
                }))
            }
        }
    }

    async fn connect_inner(&self) {
        if !self.config.enabled {
            return;
        }
        let connection = match self.open().await {
            Ok(Some(opened)) => opened,
            Ok(None) => return,
            Err(error) => return self.record_failure(error).await,
        };
        let peer = connection.client.peer();
        let timeout_dur = Duration::from_millis(self.config.timeout);

        let info = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return,
            result = tokio::time::timeout(timeout_dur, peer.initialize()) => match result {
                Ok(Ok(info)) => info,
                Ok(Err(error)) => {
                    return self.record_failure(format!("handshake failed: {error}")).await;
                }
                Err(_) => return self.record_failure("connection timed out".into()).await,
            },
        };

        let mcp_tools = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return,
            result = tokio::time::timeout(timeout_dur, peer.list_tools()) => match result {
                Ok(Ok(tools)) => tools,
                Ok(Err(error)) => {
                    return self.record_failure(format!("list_tools failed: {error}")).await;
                }
                Err(_) => return self.record_failure("list_tools timed out".into()).await,
            },
        };

        let mut tools = Vec::new();
        let mut skipped_tools = Vec::new();
        for tool in mcp_tools {
            match object_schema(tool.input_schema) {
                Ok(input_schema) => tools.push(McpToolDef {
                    server_name: self.name.clone(),
                    tool_name: tool.name,
                    description: tool.description.unwrap_or_default(),
                    input_schema,
                    timeout: timeout_dur,
                    read_only: tool
                        .annotations
                        .and_then(|annotations| annotations.read_only_hint)
                        .unwrap_or(false),
                }),
                Err(reason) => skipped_tools.push(SkippedTool {
                    name: tool.name,
                    reason,
                }),
            }
        }
        for tool in &skipped_tools {
            log::entry(
                log::Level::Warn,
                "mcp_tool_skipped",
                &serde_json::json!({"server": &self.name, "tool": &tool.name, "reason": &tool.reason}),
            );
        }

        log::entry(
            log::Level::Info,
            "mcp_connected",
            &serde_json::json!({
                "server": &self.name,
                "tools": tools.iter().map(McpToolDef::qualified_name).collect::<Vec<_>>(),
            }),
        );

        let mut installed = self.connection.write().await;
        if self.cancel.is_cancelled() {
            return;
        }
        let _ = self.discovered.set(Discovered {
            info: info.into(),
            tools,
            skipped_tools,
        });
        *installed = Some(connection);
        self.set_status(McpStatus::Connected { since_ms: now_ms() });
    }

    async fn wait_until_settled(&self) {
        let mut status = self.status.subscribe();
        while matches!(*status.borrow_and_update(), McpStatus::Connecting) {
            if status.changed().await.is_err() {
                return;
            }
        }
    }

    async fn disconnect(&self) -> Result<(), String> {
        self.cancel.cancel();
        let connection = self.connection.write().await.take();
        if let Some(connection) = connection {
            connection.close().await;
        }
        let cleanup = self.process_cleanup.lock().await.take();
        let failure = match cleanup {
            Some(cleanup) => cleanup.wait().await.err(),
            None => None,
        };
        let Some(error) = failure else {
            self.set_status(McpStatus::Disabled);
            return Ok(());
        };
        let message = format!("process cleanup failed ({:?}): {error}", error.kind);
        self.record_failure(format!("disconnect failed: {message}"))
            .await;
        Err(message)
    }

    async fn call_tool(
        &self,
        tool_name: &str,
        args: serde_json::Value,
        timeout: Duration,
    ) -> Result<McpToolOutput, String> {
        let peer = {
            let guard = self.connection.read().await;
            guard
                .as_ref()
                .map(|connection| connection.client.peer().clone())
                .ok_or_else(|| format!("MCP server '{}' not connected", self.name))?
        };

        let arguments = match args {
            serde_json::Value::Object(arguments) => Some(arguments),
            _ => None,
        };
        let result = tokio::time::timeout(timeout, peer.call_tool(tool_name, arguments))
            .await
            .map_err(|_| "MCP tool call timed out".to_string())?
            .map_err(|e| format!("MCP tool call failed: {e}"))?;

        let attachments = image_attachments(&result.content);
        let text = format_call_tool_output(result.content, result.structured_content);

        if result.is_error.unwrap_or(false) {
            Err(text)
        } else {
            Ok(McpToolOutput { text, attachments })
        }
    }
}

/// Owns the set of `McpServer`s. Held by both `Core` (for Lua
/// introspection) and `McpTools` (for tool calls) via `Arc`.
/// The server map sits behind a `std::sync::RwLock` so Lua callers can
/// snapshot it without entering the tokio runtime; reconcile mutates
/// the map under the same lock and only holds it for the swap, not
/// across `connect()` awaits.
pub struct McpManager {
    servers: StdRwLock<HashMap<String, Arc<McpServer>>>,
    controller: StdMutex<McpControllerState>,
    observed: watch::Sender<u64>,
}

#[derive(Default)]
struct McpControllerState {
    desired: HashMap<String, McpServerConfig>,
    cwd: PathBuf,
    desired_revision: u64,
    last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpControllerStatus {
    pub desired_revision: u64,
    pub observed_revision: u64,
    pub error: Option<String>,
}

impl McpControllerStatus {
    pub fn is_ready(&self) -> bool {
        self.observed_revision == self.desired_revision
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpReadiness {
    Ready { revision: u64 },
    TimedOut { revision: u64 },
}

pub struct McpReconcile {
    manager: Arc<McpManager>,
    revision: u64,
    desired: HashMap<String, McpServerConfig>,
    cwd: PathBuf,
    removed_servers: Vec<Arc<McpServer>>,
}

struct McpConnections {
    manager: Arc<McpManager>,
    revision: u64,
    removed_servers: Vec<Arc<McpServer>>,
    new_servers: Vec<Arc<McpServer>>,
    retained_servers: Vec<Arc<McpServer>>,
}

impl McpManager {
    fn new() -> Self {
        let (observed, _) = watch::channel(0);
        Self {
            servers: StdRwLock::new(HashMap::new()),
            controller: StdMutex::new(McpControllerState::default()),
            observed,
        }
    }

    /// Connect to every configured server concurrently. Returns once
    /// every connector future has resolved (success or failure); status
    /// is queryable via [`McpServer::status`] afterwards.
    pub async fn start(configs: &HashMap<String, McpServerConfig>, cwd: &Path) -> Arc<Self> {
        let manager = Arc::new(Self::new());
        manager.reconcile(configs.clone(), cwd.to_path_buf()).await;
        manager
    }

    /// Start connecting to configured servers without waiting for discovery.
    pub fn start_detached(configs: &HashMap<String, McpServerConfig>, cwd: &Path) -> Arc<Self> {
        let manager = Arc::new(Self::new());
        manager.reconcile_detached(configs.clone(), cwd.to_path_buf());
        manager
    }

    /// Snapshot of all servers in arbitrary order. Acquires the read
    /// lock briefly; the returned `Vec` is independent of the live map
    /// so callers can iterate without holding the lock.
    pub fn servers_snapshot(&self) -> Vec<Arc<McpServer>> {
        match self.servers.read() {
            Ok(guard) => guard.values().cloned().collect(),
            Err(poisoned) => poisoned.get_ref().values().cloned().collect(),
        }
    }

    /// Enabled servers whose initial tool discovery has not succeeded.
    pub fn unavailable_servers(&self) -> Vec<(String, McpStatus)> {
        let mut unavailable = self
            .servers_snapshot()
            .into_iter()
            .filter(|server| server.config.enabled)
            .filter_map(|server| {
                let status = server.status();
                (!matches!(status, McpStatus::Connected { .. }))
                    .then(|| (server.name.clone(), status))
            })
            .collect::<Vec<_>>();
        unavailable.sort_by(|left, right| left.0.cmp(&right.0));
        unavailable
    }

    /// What to tell the user about enabled servers still without tools
    /// after `readiness`, or `None` when every one has them.
    pub fn unavailable_warning(&self, readiness: McpReadiness) -> Option<String> {
        let unavailable = self
            .unavailable_servers()
            .into_iter()
            .map(|(name, status)| format!("{name} ({})", status.as_str()))
            .collect::<Vec<_>>();
        if unavailable.is_empty() {
            return None;
        }
        let reason = match readiness {
            McpReadiness::TimedOut { .. } => "discovery is still in progress",
            McpReadiness::Ready { .. } => "discovery failed",
        };
        Some(format!(
            "MCP tool {reason} for {}; continuing without those tools",
            unavailable.join(", ")
        ))
    }

    /// Look up one server by registered name. Returns `None` when no
    /// server is registered under that name.
    pub fn server(&self, name: &str) -> Option<Arc<McpServer>> {
        let guard = self
            .servers
            .read()
            .map_err(|e| e.into_inner())
            .unwrap_or_else(|e| e);
        guard.get(name).cloned()
    }

    /// Reserve a desired revision and remove obsolete servers before returning so
    /// new dispatches cannot reach them. Equal desired maps only start failed
    /// servers again.
    pub fn prepare_reconcile(
        self: &Arc<Self>,
        desired: HashMap<String, McpServerConfig>,
        cwd: PathBuf,
    ) -> Option<McpReconcile> {
        let mut controller = self
            .controller
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let unchanged = controller.desired == desired && controller.cwd == cwd;
        if unchanged && !self.servers_snapshot().iter().any(|server| server.failed()) {
            return None;
        }
        controller.desired_revision = controller.desired_revision.wrapping_add(1);
        controller.last_error = None;
        controller.desired = desired.clone();
        controller.cwd = cwd.clone();
        let revision = controller.desired_revision;
        let mut removed_servers = Vec::new();
        self.servers
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|name, server| {
                let keep = desired
                    .get(name)
                    .is_some_and(|config| config == &server.config)
                    && server.cwd == cwd
                    && !server.failed();
                if !keep {
                    server.cancel.cancel();
                    removed_servers.push(Arc::clone(server));
                }
                keep
            });
        drop(controller);
        Some(McpReconcile {
            manager: Arc::clone(self),
            revision,
            desired,
            cwd,
            removed_servers,
        })
    }

    /// Diff the live server map against the latest desired set and wait until
    /// every connection attempt and disconnection has resolved.
    pub async fn reconcile(
        self: &Arc<Self>,
        desired: HashMap<String, McpServerConfig>,
        cwd: PathBuf,
    ) {
        if let Some(reconcile) = self.prepare_reconcile(desired, cwd) {
            reconcile.apply().await;
        }
    }

    /// Publish the desired server set synchronously, then finish lifecycle work
    /// without waiting for process launch, handshake, or tool discovery.
    pub fn reconcile_detached(
        self: &Arc<Self>,
        desired: HashMap<String, McpServerConfig>,
        cwd: PathBuf,
    ) {
        let Some(connections) = self
            .prepare_reconcile(desired, cwd)
            .and_then(McpReconcile::install)
        else {
            return;
        };
        if connections.has_async_work() {
            tokio::spawn(connections.finish());
        } else {
            connections.observe();
        }
    }

    pub fn controller_status(&self) -> McpControllerStatus {
        let controller = self
            .controller
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        McpControllerStatus {
            desired_revision: controller.desired_revision,
            observed_revision: *self.observed.borrow(),
            error: controller.last_error.clone(),
        }
    }

    /// Wait until `revision` or a newer desired revision has finished reconciling.
    /// Connection failures count as observed because discovery has reached a
    /// stable result and callers can inspect each server's status.
    pub async fn wait_for_revision(&self, revision: u64) {
        let mut observed = self.observed.subscribe();
        loop {
            if *observed.borrow_and_update() >= revision {
                return;
            }
            if observed.changed().await.is_err() {
                return;
            }
        }
    }

    /// Wait for the current desired server set, but never longer than `wait`.
    pub async fn wait_until_ready(&self, wait: Duration) -> McpReadiness {
        let revision = self.controller_status().desired_revision;
        if tokio::time::timeout(wait, self.wait_for_revision(revision))
            .await
            .is_ok()
        {
            McpReadiness::Ready { revision }
        } else {
            McpReadiness::TimedOut { revision }
        }
    }

    fn observe_revision(&self, revision: u64, error: Option<String>) {
        let mut controller = self
            .controller
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if controller.desired_revision == revision {
            controller.last_error = error;
            self.observed.send_replace(revision);
        }
    }

    /// The tool `qualified_name`, when a connected server offers it.
    pub fn tool(&self, qualified_name: &str) -> Option<McpToolDef> {
        self.tool_defs()
            .into_iter()
            .find(|def| def.qualified_name() == qualified_name)
    }

    /// What connected servers tell the model about using their tools, as a
    /// system prompt section.
    pub fn prompt_section(&self) -> Option<String> {
        let mut instructions: Vec<_> = self
            .servers_snapshot()
            .iter()
            .filter(|server| !server.tools().is_empty())
            .filter_map(|server| Some((server.name.clone(), server.info()?.instructions.clone())))
            .filter(|(_, text)| !text.trim().is_empty())
            .collect();
        if instructions.is_empty() {
            return None;
        }
        instructions.sort();
        let mut section = "# MCP servers\n\nHow each server says to use its tools:".to_owned();
        for (name, text) in instructions {
            let text = smelt_text::truncate_middle(
                text.trim(),
                MAX_INSTRUCTIONS_BYTES,
                "\n[instructions shortened]\n",
            );
            section.push_str(&format!("\n\n## {name}\n\n{text}"));
        }
        Some(section)
    }

    /// Snapshot of every discovered tool across every connected server.
    /// Sorted by `(server_name, tool_name)` so callers see a stable order
    /// despite the underlying `HashMap`.
    pub fn tool_defs(&self) -> Vec<McpToolDef> {
        let mut defs: Vec<McpToolDef> = self
            .servers_snapshot()
            .iter()
            .flat_map(|s| s.tools().to_vec())
            .collect();
        defs.sort_by(|a, b| {
            (a.server_name.as_str(), a.tool_name.as_str())
                .cmp(&(b.server_name.as_str(), b.tool_name.as_str()))
        });
        defs
    }

    /// Runs the tool `qualified_name` on its server. Dropping the call cancels
    /// it there.
    pub async fn call(
        &self,
        qualified_name: &str,
        args: serde_json::Value,
    ) -> Result<McpToolOutput, String> {
        let def = self
            .tool(qualified_name)
            .ok_or_else(|| format!("tool not found: {qualified_name}"))?;
        let server = self
            .server(&def.server_name)
            .ok_or_else(|| format!("MCP server '{}' not connected", def.server_name))?;
        server.call_tool(&def.tool_name, args, def.timeout).await
    }
}

impl McpReconcile {
    fn install(self) -> Option<McpConnections> {
        let controller = self
            .manager
            .controller
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if controller.desired_revision != self.revision {
            return None;
        }
        let mut servers = self
            .manager
            .servers
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let mut new_servers = Vec::new();
        let mut retained_servers = Vec::new();
        for (name, config) in self.desired {
            if let Some(server) = servers.get(&name) {
                if matches!(server.status(), McpStatus::Connecting) {
                    retained_servers.push(Arc::clone(server));
                }
                continue;
            }
            let server = Arc::new(McpServer::new(name.clone(), config, self.cwd.clone()));
            servers.insert(name, Arc::clone(&server));
            if server.config.enabled {
                new_servers.push(server);
            }
        }
        drop(servers);
        drop(controller);
        Some(McpConnections {
            manager: self.manager,
            revision: self.revision,
            removed_servers: self.removed_servers,
            new_servers,
            retained_servers,
        })
    }

    pub async fn apply(self) {
        if let Some(connections) = self.install() {
            connections.finish().await;
        }
    }
}

impl McpConnections {
    fn has_async_work(&self) -> bool {
        !self.removed_servers.is_empty()
            || !self.new_servers.is_empty()
            || !self.retained_servers.is_empty()
    }

    fn observe(self) {
        self.manager.observe_revision(self.revision, None);
    }

    async fn finish(self) {
        let mut handles = Vec::new();
        let mut failures = Vec::new();
        for server in self.new_servers {
            handles.push(tokio::spawn(async move { server.connect().await }));
        }
        for server in self.removed_servers {
            if let Err(error) = server.disconnect().await {
                failures.push(format!("{}: {error}", server.name));
            }
            server.wait_until_settled().await;
        }
        for server in self.retained_servers {
            server.wait_until_settled().await;
        }
        for handle in handles {
            if let Err(error) = handle.await {
                failures.push(format!("connector task failed: {error}"));
            }
        }
        let error = (!failures.is_empty()).then(|| failures.join("; "));
        if let Some(error) = error.as_ref() {
            log::entry(
                log::Level::Warn,
                "mcp_reconcile_error",
                &serde_json::json!({"revision": self.revision, "error": error}),
            );
        }
        self.manager.observe_revision(self.revision, error);
    }
}

/// What a successful MCP tool call returned: its content flattened to text,
/// and its images as attachments for the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolOutput {
    pub text: String,
    pub attachments: Vec<protocol::ToolAttachment>,
}

fn image_attachments(content: &[ContentBlock]) -> Vec<protocol::ToolAttachment> {
    content
        .iter()
        .filter_map(|item| match item {
            ContentBlock::Image { data, mime_type } => {
                protocol::image::image_attachment_from_base64(data, mime_type)
            }
            _ => None,
        })
        .collect()
}

/// Flatten MCP tool content into a single text payload. Text and embedded
/// text resources are kept verbatim; binary and linked content become labels.
/// Empty parts are skipped so the joined output never contains blank lines.
fn format_call_tool_content(content: Vec<ContentBlock>) -> String {
    let mut parts = Vec::new();
    for item in content {
        let part = match item {
            ContentBlock::Text { text } => text,
            ContentBlock::Image { mime_type, .. } => format!("[image: {mime_type}]"),
            ContentBlock::Audio { mime_type } => format!("[audio: {mime_type}]"),
            ContentBlock::Resource { resource } => match resource {
                ResourceContents::Text { text } => text,
                ResourceContents::Blob { blob } => format!("[blob: {} bytes]", blob.len()),
                ResourceContents::Unknown(_) => continue,
            },
            ContentBlock::ResourceLink { uri } => format!("[resource: {uri}]"),
            ContentBlock::Unknown => continue,
        };
        if !part.is_empty() {
            parts.push(part);
        }
    }
    parts.join("\n")
}

fn format_call_tool_output(
    content: Vec<ContentBlock>,
    structured_content: Option<serde_json::Value>,
) -> String {
    let output = format_call_tool_content(content);
    if output.is_empty() {
        structured_content
            .map(|value| value.to_string())
            .unwrap_or_default()
    } else {
        output
    }
}

fn sanitize_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_cwd() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    // ── sanitize_name ────────────────────────────────────────────────

    #[test]
    fn sanitize_name_keeps_alphanumerics_and_underscores() {
        assert_eq!(sanitize_name("foo_bar123"), "foo_bar123");
    }

    #[test]
    fn sanitize_name_replaces_punctuation_with_underscore() {
        assert_eq!(sanitize_name("foo-bar.baz"), "foo_bar_baz");
        assert_eq!(sanitize_name("a/b\\c"), "a_b_c");
        assert_eq!(sanitize_name("hello world"), "hello_world");
    }

    #[test]
    fn sanitize_name_handles_empty_string() {
        assert_eq!(sanitize_name(""), "");
    }

    #[test]
    fn sanitize_name_preserves_unicode_alphanumerics() {
        assert_eq!(sanitize_name("café_λ"), "café_λ");
    }

    // ── McpToolDef::qualified_name ───────────────────────────────────

    fn tool_def(server: &str, tool: &str) -> McpToolDef {
        McpToolDef {
            server_name: server.into(),
            tool_name: tool.into(),
            description: String::new(),
            input_schema: serde_json::Value::Null,
            timeout: Duration::from_millis(30000),
            read_only: false,
        }
    }

    #[test]
    fn qualified_name_joins_server_and_tool_with_underscore() {
        let def = tool_def("github", "create_issue");
        assert_eq!(def.qualified_name(), "github_create_issue");
    }

    #[test]
    fn qualified_name_sanitizes_invalid_characters() {
        let def = tool_def("my-server", "tool.name");
        assert_eq!(def.qualified_name(), "my_server_tool_name");
    }

    // ── McpServerConfig deserialization ──────────────────────────────

    #[test]
    fn deserialize_local_config_with_all_fields() {
        let json = json!({
            "type": "local",
            "command": ["node", "server.js"],
            "description": "Node tools",
            "env": {"API_KEY": "secret"},
            "timeout": 5000,
            "enabled": false,
        });
        let config: McpServerConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.description, "Node tools");
        assert!(!config.enabled);
        assert_eq!(config.timeout, 5000);
        match config.transport {
            McpTransportConfig::Local { command, env } => {
                assert_eq!(command, vec!["node", "server.js"]);
                assert_eq!(env.get("API_KEY").map(String::as_str), Some("secret"));
            }
            other => panic!("expected a local server, got {other:?}"),
        }
    }

    #[test]
    fn deserialize_local_config_uses_defaults_when_omitted() {
        let json = json!({
            "type": "local",
            "command": ["mcp-server"],
        });
        let config: McpServerConfig = serde_json::from_value(json).unwrap();
        assert!(config.description.is_empty());
        assert!(config.enabled);
        assert_eq!(config.timeout, 30000);
        match config.transport {
            McpTransportConfig::Local { command, env } => {
                assert_eq!(command, vec!["mcp-server"]);
                assert!(env.is_empty());
            }
            other => panic!("expected a local server, got {other:?}"),
        }
    }

    #[test]
    fn deserialize_unknown_type_fails() {
        let json = json!({"type": "remote", "url": "https://example.com"});
        assert!(serde_json::from_value::<McpServerConfig>(json).is_err());
    }

    // ── object_schema ────────────────────────────────────────────────

    #[test]
    fn object_schema_accepts_only_what_a_model_api_takes() {
        assert_eq!(
            object_schema(json!({"properties": {}})),
            Ok(json!({"properties": {}, "type": "object"}))
        );
        for unusable in [json!({"type": "string"}), json!(null), json!([])] {
            assert!(object_schema(unusable.clone()).is_err(), "{unusable}");
        }
    }

    // ── format_call_tool_content ─────────────────────────────────────

    /// Content blocks as a server sends them.
    fn content(blocks: serde_json::Value) -> Vec<ContentBlock> {
        serde_json::from_value(blocks).unwrap()
    }

    fn text(text: &str) -> serde_json::Value {
        json!({"type": "text", "text": text})
    }

    fn image(data: &str, mime_type: &str) -> serde_json::Value {
        json!({"type": "image", "data": data, "mimeType": mime_type})
    }

    fn text_resource(text: &str) -> serde_json::Value {
        json!({"type": "resource", "resource": {"uri": "file:///x", "mimeType": "text/plain", "text": text}})
    }

    #[test]
    fn format_empty_content_returns_empty_string() {
        assert_eq!(format_call_tool_content(vec![]), "");
    }

    #[test]
    fn format_text_content_passes_through_verbatim() {
        let items = content(json!([text("hello world")]));
        assert_eq!(format_call_tool_content(items), "hello world");
    }

    #[test]
    fn format_image_content_emits_mime_placeholder() {
        let items = content(json!([image("base64data", "image/png")]));
        assert_eq!(format_call_tool_content(items), "[image: image/png]");
    }

    #[test]
    fn image_content_becomes_attachments() {
        let items = content(json!([text("caption"), image("AAAA", "image/png")]));
        let images = image_attachments(&items);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime(), "image/png");
        assert_eq!(images[0].data_url(), "data:image/png;base64,AAAA");
    }

    #[test]
    fn format_audio_content_emits_mime_placeholder() {
        let items =
            content(json!([{"type": "audio", "data": "base64data", "mimeType": "audio/wav"}]));
        assert_eq!(format_call_tool_content(items), "[audio: audio/wav]");
    }

    #[test]
    fn format_resource_link_emits_uri_placeholder() {
        let items = content(json!([
            {"type": "resource_link", "uri": "file:///report.txt", "name": "report.txt"}
        ]));
        assert_eq!(
            format_call_tool_content(items),
            "[resource: file:///report.txt]"
        );
    }

    #[test]
    fn format_skips_unknown_content_types() {
        let items = content(json!([{"type": "hologram", "data": "?"}, text("kept")]));
        assert_eq!(format_call_tool_content(items), "kept");
    }

    #[test]
    fn structured_content_is_used_when_text_content_is_empty() {
        let output = format_call_tool_output(vec![], Some(json!({"answer": 42})));
        assert_eq!(output, r#"{"answer":42}"#);
    }

    #[test]
    fn text_content_takes_precedence_over_structured_content() {
        let output = format_call_tool_output(
            content(json!([text("human-readable")])),
            Some(json!({"answer": 42})),
        );
        assert_eq!(output, "human-readable");
    }

    #[test]
    fn format_text_resource_keeps_inner_text() {
        let items = content(json!([text_resource("resource body")]));
        assert_eq!(format_call_tool_content(items), "resource body");
    }

    #[test]
    fn format_blob_resource_emits_byte_count_placeholder() {
        let items = content(json!([
            {"type": "resource", "resource": {"uri": "file:///x", "blob": "abcdefghij"}}
        ]));
        assert_eq!(format_call_tool_content(items), "[blob: 10 bytes]");
    }

    #[test]
    fn format_joins_parts_with_newline() {
        let items = content(json!([
            text("first"),
            text("second"),
            image("data", "image/jpeg")
        ]));
        assert_eq!(
            format_call_tool_content(items),
            "first\nsecond\n[image: image/jpeg]"
        );
    }

    #[test]
    fn format_skips_empty_text_parts() {
        let items = content(json!([text(""), text("only"), text("")]));
        assert_eq!(format_call_tool_content(items), "only");
    }

    #[test]
    fn format_skips_empty_resource_text_parts() {
        let items = content(json!([text_resource(""), text("kept")]));
        assert_eq!(format_call_tool_content(items), "kept");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn detached_start_publishes_connecting_and_has_bounded_readiness() {
        let desired = HashMap::from([(
            "stalled".into(),
            McpServerConfig {
                description: String::new(),
                enabled: true,
                timeout: 30_000,
                transport: McpTransportConfig::Local {
                    command: vec!["sleep".into(), "30".into()],
                    env: HashMap::new(),
                },
            },
        )]);

        let started = std::time::Instant::now();
        let manager = McpManager::start_detached(&desired, &test_cwd());
        assert!(started.elapsed() < Duration::from_secs(1));

        let server = manager
            .server("stalled")
            .expect("detached reconciliation installs desired slots synchronously");
        assert!(matches!(server.status(), McpStatus::Connecting));
        let status = manager.controller_status();
        assert!(!status.is_ready());
        assert_eq!(
            manager.wait_until_ready(Duration::from_millis(10)).await,
            McpReadiness::TimedOut {
                revision: status.desired_revision
            }
        );

        manager.reconcile(HashMap::new(), test_cwd()).await;
        assert!(manager.server("stalled").is_none());
        assert!(manager.controller_status().is_ready());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_server_process_starts_in_explicit_runtime_cwd() {
        let runtime = tempfile::tempdir().unwrap();
        let cwd = runtime.path().join("workspace");
        std::fs::create_dir(&cwd).unwrap();
        let marker = runtime.path().join("mcp-cwd");
        let desired = HashMap::from([(
            "cwd-probe".into(),
            McpServerConfig {
                description: String::new(),
                enabled: true,
                timeout: 30_000,
                transport: McpTransportConfig::Local {
                    command: vec![
                        "sh".into(),
                        "-c".into(),
                        // Renamed into place, so the marker never exists empty.
                        "pwd > \"$MCP_CWD_MARKER.tmp\"; mv \"$MCP_CWD_MARKER.tmp\" \"$MCP_CWD_MARKER\"; sleep 30".into(),
                    ],
                    env: HashMap::from([(
                        "MCP_CWD_MARKER".into(),
                        marker.to_string_lossy().into_owned(),
                    )]),
                },
            },
        )]);

        let manager = McpManager::start_detached(&desired, &cwd);
        let server = manager.server("cwd-probe").expect("installed MCP server");
        tokio::time::timeout(Duration::from_secs(2), async {
            while !marker.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("MCP child writes cwd marker");
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            cwd.to_string_lossy()
        );
        let cleanup = server
            .process_cleanup
            .lock()
            .await
            .clone()
            .expect("spawned process cleanup");

        manager.reconcile(HashMap::new(), cwd).await;

        assert!(cleanup.is_finished());
        assert!(server.process_cleanup.lock().await.is_none());
    }

    /// A server named "sh" that answers `initialize` and `tools/list` (ids 0
    /// and 1) with one read-only tool `echo` and two unusable ones, then runs `rest`.
    #[cfg(unix)]
    fn scripted_server(rest: &str) -> HashMap<String, McpServerConfig> {
        let script = format!(
            r#"
            read -r _; printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{"protocolVersion":"2025-06-18","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"sh","version":"1"}},"instructions":"be nice"}}}}'
            read -r _
            read -r _; printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"tools":[{{"name":"echo","description":"Echoes","inputSchema":{{"type":"object"}},"annotations":{{"readOnlyHint":true}}}},{{"name":"broken","inputSchema":{{"type":"string"}}}},{{"name":"bare"}}]}}}}'
            {rest}
            "#
        );
        HashMap::from([(
            "sh".into(),
            McpServerConfig {
                description: String::new(),
                enabled: true,
                timeout: 30_000,
                transport: McpTransportConfig::Local {
                    command: vec!["sh".into(), "-c".into(), script],
                    env: HashMap::new(),
                },
            },
        )])
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_server_tools_are_discovered_and_called() {
        // One tools/call (id 2) whose result holds a lone surrogate, then an
        // exit once input ends.
        let desired = scripted_server(
            r#"read -r _; printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"cut \ud83d"}]}}'
            cat > /dev/null"#,
        );
        let manager = McpManager::start(&desired, &test_cwd()).await;
        let server = manager.server("sh").unwrap();
        assert!(
            matches!(server.status(), McpStatus::Connected { .. }),
            "{:?}",
            server.status()
        );
        let info = server.info().unwrap();
        assert_eq!(
            (info.name.as_str(), info.instructions.as_str()),
            ("sh", "be nice")
        );
        let tools = manager.tool_defs();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].qualified_name(), "sh_echo");
        assert_eq!(tools[0].access(), protocol::Access::Read);
        let skipped: Vec<_> = server
            .skipped_tools()
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(skipped, ["broken", "bare"]);

        let output = manager.call("sh_echo", json!({})).await.unwrap();
        assert_eq!(output.text, "cut \u{fffd}");

        let cleanup = server.process_cleanup.lock().await.clone().unwrap();
        manager.reconcile(HashMap::new(), test_cwd()).await;
        assert!(cleanup.is_finished());
        assert!(matches!(server.status(), McpStatus::Disabled));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn connected_server_that_exits_is_reaped_and_fails_calls() {
        let manager = McpManager::start(&scripted_server("exit 0"), &test_cwd()).await;
        let server = manager.server("sh").unwrap();
        assert!(matches!(server.status(), McpStatus::Connected { .. }));
        let cleanup = server.process_cleanup.lock().await.clone().unwrap();

        tokio::time::timeout(Duration::from_secs(10), cleanup.wait())
            .await
            .expect("the exited server is reaped without a disconnect")
            .unwrap();
        let error = manager.call("sh_echo", json!({})).await.unwrap_err();
        assert!(error.starts_with("MCP tool call failed"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exited_local_server_reconciles_without_waiting_forever() {
        let desired = HashMap::from([(
            "exits".into(),
            McpServerConfig {
                description: String::new(),
                enabled: true,
                timeout: 30_000,
                transport: McpTransportConfig::Local {
                    command: vec!["sh".into(), "-c".into(), "exit 0".into()],
                    env: HashMap::new(),
                },
            },
        )]);
        let cwd = test_cwd();
        let manager = McpManager::start_detached(&desired, &cwd);
        let server = manager.server("exits").expect("installed MCP server");
        tokio::time::timeout(Duration::from_secs(2), async {
            while matches!(server.status(), McpStatus::Connecting) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("exited MCP child reaches an error state");

        tokio::time::timeout(
            Duration::from_secs(2),
            manager.reconcile(HashMap::new(), cwd),
        )
        .await
        .expect("exited MCP child cleanup completes");

        assert!(server.process_cleanup.lock().await.is_none());
    }

    #[tokio::test]
    async fn cwd_change_restarts_retained_server_configuration() {
        let first_cwd = PathBuf::from("/first");
        let second_cwd = PathBuf::from("/second");
        let desired = HashMap::from([(
            "disabled".into(),
            McpServerConfig {
                description: String::new(),
                enabled: false,
                timeout: 30_000,
                transport: McpTransportConfig::Local {
                    command: vec!["unused".into()],
                    env: HashMap::new(),
                },
            },
        )]);
        let manager = McpManager::start(&desired, &first_cwd).await;
        let first = manager.server("disabled").unwrap();

        manager.reconcile(desired, second_cwd.clone()).await;

        let second = manager.server("disabled").unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(second.cwd, second_cwd);
    }

    #[tokio::test]
    async fn older_reconcile_cannot_replace_newer_mcp_desired_state() {
        let manager = McpManager::start(&HashMap::new(), &test_cwd()).await;
        let old_desired = HashMap::from([(
            "old".into(),
            McpServerConfig {
                description: String::new(),
                enabled: false,
                timeout: 30_000,
                transport: McpTransportConfig::Local {
                    command: vec!["unused".into()],
                    env: HashMap::new(),
                },
            },
        )]);
        let old_reconcile = manager
            .prepare_reconcile(old_desired, test_cwd())
            .expect("old desired revision");
        let (control, completion) = smelt_test_support::controlled_completion(());
        let old_task = tokio::spawn(async move {
            completion.complete().await;
            old_reconcile.apply().await;
        });

        let release = control.wait_started().await;
        manager.reconcile(HashMap::new(), test_cwd()).await;
        release.send(()).unwrap();
        old_task.await.unwrap();

        assert!(
            manager.server("old").is_none(),
            "an older reconcile completion must not reinstall a removed server"
        );
        let status = manager.controller_status();
        assert!(manager
            .prepare_reconcile(HashMap::new(), test_cwd())
            .is_none());
        assert_eq!(manager.controller_status(), status);
    }

    #[tokio::test]
    async fn newer_revision_waits_for_retained_server_discovery() {
        let manager = McpManager::start(&HashMap::new(), &test_cwd()).await;
        let retained_config = McpServerConfig {
            description: String::new(),
            enabled: true,
            timeout: 30_000,
            transport: McpTransportConfig::Local {
                command: vec!["unused".into()],
                env: HashMap::new(),
            },
        };
        let first = manager
            .prepare_reconcile(
                HashMap::from([("retained".into(), retained_config.clone())]),
                test_cwd(),
            )
            .unwrap()
            .install()
            .unwrap();
        let retained = manager.server("retained").unwrap();
        let second = manager
            .prepare_reconcile(
                HashMap::from([
                    ("retained".into(), retained_config),
                    (
                        "disabled".into(),
                        McpServerConfig {
                            description: String::new(),
                            enabled: false,
                            timeout: 30_000,
                            transport: McpTransportConfig::Local {
                                command: vec!["unused".into()],
                                env: HashMap::new(),
                            },
                        },
                    ),
                ]),
                test_cwd(),
            )
            .unwrap()
            .install()
            .unwrap();
        drop(first);

        let mut finish = tokio::spawn(second.finish());
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut finish)
            .await
            .is_err());
        assert!(!manager.controller_status().is_ready());

        retained.set_status(McpStatus::Connected { since_ms: now_ms() });
        finish.await.unwrap();
        assert!(manager.controller_status().is_ready());
    }

    #[tokio::test]
    async fn stale_connection_completion_cannot_publish_after_server_removal() {
        let manager = McpManager::start(&HashMap::new(), &test_cwd()).await;
        let desired = HashMap::from([(
            "old".into(),
            McpServerConfig {
                description: String::new(),
                enabled: false,
                timeout: 30_000,
                transport: McpTransportConfig::Local {
                    command: vec!["unused".into()],
                    env: HashMap::new(),
                },
            },
        )]);
        let connections = manager
            .prepare_reconcile(desired, test_cwd())
            .unwrap()
            .install()
            .unwrap();
        let old_server = manager.server("old").expect("installed old server");
        assert!(!old_server.cancel.is_cancelled());
        let (control, completion) = smelt_test_support::controlled_completion(());
        let old_task = tokio::spawn(async move {
            completion.complete().await;
            connections.finish().await;
        });

        let release = control.wait_started().await;
        let current_reconcile = manager
            .prepare_reconcile(HashMap::new(), test_cwd())
            .expect("new desired revision");
        assert!(manager.server("old").is_none());
        assert!(old_server.cancel.is_cancelled());
        current_reconcile.apply().await;
        let current_status = manager.controller_status();
        release.send(()).unwrap();
        old_task.await.unwrap();

        assert!(manager.server("old").is_none());
        assert!(old_server.cancel.is_cancelled());
        assert_eq!(manager.controller_status(), current_status);
    }
}
