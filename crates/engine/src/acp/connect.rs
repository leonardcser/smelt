//! Starting an ACP agent: its process, the protocol handshake and new sessions.

use super::rpc::Rpc;
use super::schema as acp;
use crate::external::stdio::AgentLauncher;
use crate::external::Failure;
use protocol::AgentCommand;
use serde_json::{json, Value};
use smelt_jsonrpc::RpcError;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// ACP's "authentication required" error code.
const AUTH_REQUIRED: i64 = -32000;

/// The ACP version smelt speaks.
const PROTOCOL_VERSION: u64 = 1;
/// How long an agent may take to start and open a session, which can
/// include its first login check.
pub(super) const SETUP_TIMEOUT: Duration = Duration::from_secs(120);

/// What an agent process runs with. A turn that needs another launch starts
/// a new process.
#[derive(Clone, PartialEq)]
pub(super) struct Launch {
    pub(super) agent: AgentCommand,
    pub(super) cwd: PathBuf,
    pub(super) ephemeral: bool,
    /// The smelt tools offered to the agent; `None` when the turn runs no tools.
    pub(super) smelt_tools: Option<Vec<String>>,
}

/// An agent process past the handshake.
pub(super) struct Connection {
    pub(super) rpc: Rpc,
    pub(super) capabilities: acp::AgentCapabilities,
    auth_methods: Value,
    name: String,
}

impl Connection {
    /// Starts `agent` for provider `name` in `cwd`, through `launcher` when
    /// there is one, and agrees on the protocol.
    pub(super) async fn open(
        name: &str,
        agent: &AgentCommand,
        cwd: &Path,
        control_env: &HashMap<String, String>,
        launcher: Option<&dyn AgentLauncher>,
    ) -> Result<Self, Failure> {
        let mut process = crate::external::stdio::command(&agent.program);
        process
            .args(&agent.args)
            .envs(&agent.env)
            .envs(control_env)
            .current_dir(cwd);
        let mut rpc = Rpc::spawn(name, process, launcher).map_err(|error| {
            format!(
                "could not start the {name} agent `{}`: {error}",
                agent.program
            )
        })?;
        let initialized = rpc
            .call(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "clientCapabilities": {
                        "fs": {"readTextFile": false, "writeTextFile": false},
                        "terminal": false,
                    },
                    "clientInfo": {"name": "smelt", "title": "smelt", "version": env!("CARGO_PKG_VERSION")},
                }),
                SETUP_TIMEOUT,
                |_, _| {},
            )
            .await?
            .map_err(|error| format!("the {name} agent could not start: {error}"))?;
        // Some agents report a newer version yet answer in version 1's shape,
        // which is all smelt reads.
        if initialized["protocolVersion"].as_u64().unwrap_or(0) < PROTOCOL_VERSION {
            return Err(format!(
                "the {name} agent speaks ACP version {}, and smelt needs {PROTOCOL_VERSION}",
                initialized["protocolVersion"]
            )
            .into());
        }
        Ok(Self {
            rpc,
            capabilities: serde_json::from_value(initialized["agentCapabilities"].clone())
                .unwrap_or_default(),
            auth_methods: initialized["authMethods"].clone(),
            name: name.to_owned(),
        })
    }

    /// Opens a new session with `params`. Returns its ID and the agent's answer.
    pub(super) async fn new_session(&mut self, params: Value) -> Result<(String, Value), Failure> {
        let response = self
            .rpc
            .call("session/new", params, SETUP_TIMEOUT, |_, _| {})
            .await?
            .map_err(|error| self.session_error(&error))?;
        let session_id = response["sessionId"]
            .as_str()
            .ok_or_else(|| format!("the {} agent opened a session without an ID", self.name))?
            .to_owned();
        Ok((session_id, response))
    }

    fn session_error(&self, error: &RpcError) -> Failure {
        let name = &self.name;
        if error.code != AUTH_REQUIRED {
            return format!("the {name} agent could not open a session: {error}").into();
        }
        let methods: Vec<String> = self
            .auth_methods
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|method| {
                let name = method["name"].as_str()?;
                Some(match method["description"].as_str() {
                    Some(description) => format!("{name} ({description})"),
                    None => name.to_owned(),
                })
            })
            .collect();
        let mut message = format!(
            "the {name} agent needs you to sign in. Sign in with its own CLI, then try again."
        );
        if !methods.is_empty() {
            message.push_str(&format!(" It offers: {}.", methods.join("; ")));
        }
        message.into()
    }
}
