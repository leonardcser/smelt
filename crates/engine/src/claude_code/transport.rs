//! Claude Code's NDJSON control channel, as used by the official Agent SDK.

use protocol::{AgentMode, ModelTarget, ReasoningEffort};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::external::stdio::{AgentLauncher, Stdio};

/// What an exit without stderr suggests checking.
const EXIT_HINT: &str = "Check `claude auth status` and the installed CLI version.";

pub(super) struct LaunchOptions<'a> {
    pub cwd: &'a Path,
    pub target: &'a ModelTarget,
    pub mode: &'a AgentMode,
    pub effort: &'a ReasoningEffort,
    pub resume: Option<&'a str>,
    /// Forks the resumed session after this assistant message.
    pub resume_at: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub override_prompt: Option<&'a str>,
    pub plans_directory: Option<&'a Path>,
    /// Instruction files smelt already sent in `prompt`. Claude Code skips
    /// them in its own `CLAUDE.md` discovery and `@` imports.
    pub loaded_files: &'a [PathBuf],
    pub disallowed_tools: &'a [String],
    pub tools: bool,
    pub persist_session: bool,
    pub fast_mode: bool,
    /// Set on the process and inherited by the shells it runs.
    pub env: &'a HashMap<String, String>,
    pub schema: Option<&'a Value>,
    /// Connects the agent in place of spawning it.
    pub launcher: Option<&'a dyn AgentLauncher>,
}

pub(super) struct Process(Stdio);

pub(super) fn control(id: &str, request: Value) -> Value {
    json!({"type":"control_request", "request_id":id, "request":request})
}

pub(super) fn reply(id: &str, response: Value) -> Value {
    json!({"type":"control_response", "response":{
        "subtype":"success", "request_id":id, "response":response
    }})
}

pub(super) fn permission_mode(mode: &AgentMode) -> &'static str {
    if *mode == AgentMode::plan() {
        "plan"
    } else {
        "default"
    }
}

/// `SMELT_CLAUDE_CODE_EXECUTABLE`, or `claude` on `PATH`.
fn executable() -> std::ffi::OsString {
    std::env::var_os("SMELT_CLAUDE_CODE_EXECUTABLE")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "claude.exe"
            } else {
                "claude"
            }
            .into()
        })
}

/// The Claude Code executable's path, found without starting it.
pub(super) fn locate() -> Option<PathBuf> {
    let executable = PathBuf::from(executable());
    if executable.components().count() > 1 {
        return executable.is_file().then_some(executable);
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|directory| directory.join(&executable))
        .find(|path| path.is_file())
}

/// The installed Claude Code's version, asked without starting a session.
pub(super) async fn version() -> Result<String, String> {
    let path = locate().ok_or("Claude Code is not installed")?;
    let mut command = tokio::process::Command::new(path);
    command.arg("--version").kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), command.output())
        .await
        .map_err(|_| "Claude Code did not report its version in time")?
        .map_err(|error| format!("Claude Code could not start: {error}"))?;
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .map(str::to_owned)
        .ok_or_else(|| "Claude Code did not report its version".into())
}

/// Whether the Claude Code executable exists, without starting it.
pub fn installed() -> bool {
    locate().is_some()
}

impl Process {
    pub(super) fn spawn(options: LaunchOptions<'_>) -> Result<Self, String> {
        let LaunchOptions {
            cwd,
            target,
            mode,
            effort,
            resume,
            resume_at,
            prompt,
            override_prompt,
            plans_directory,
            loaded_files,
            disallowed_tools,
            tools,
            persist_session,
            fast_mode,
            env,
            schema,
            launcher,
        } = options;
        if !target.api_base.is_empty() || !target.api_key.is_empty() {
            return Err("claude-code uses Claude Code's own authentication and endpoint configuration; remove api_base and api_key_env".into());
        }
        let executable = executable();
        #[cfg(windows)]
        if Path::new(&executable).extension().is_some_and(|extension| {
            ["cmd", "bat", "ps1"]
                .iter()
                .any(|blocked| extension.eq_ignore_ascii_case(blocked))
        }) {
            return Err("Use the native claude.exe executable, not a shell launcher".into());
        }
        let mut command = crate::external::stdio::command(executable);
        command
            .args([
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--replay-user-messages",
                "--permission-prompt-tool",
                "stdio",
                "--model",
            ])
            .arg(&target.model)
            .args(["--permission-mode", permission_mode(mode)])
            .args(["--tools", if tools { "default" } else { "" }])
            .current_dir(cwd)
            .env("CLAUDE_CODE_SDK_READS_SESSION_STATE", "1")
            .envs(env);
        if !persist_session {
            command.arg("--no-session-persistence");
        }
        if let Some(session) = resume {
            command.arg(format!("--resume={session}"));
            if let Some(message) = resume_at {
                command
                    .arg(format!("--resume-session-at={message}"))
                    .arg("--fork-session");
            }
        }
        if let Some(prompt) = override_prompt {
            // smelt owns the whole prompt, so keep the user's CLAUDE.md and
            // other Claude Code customizations out of it.
            command
                .arg("--safe-mode")
                .arg("--system-prompt")
                .arg(prompt);
        }
        if let Some(prompt) = prompt.filter(|s| !s.is_empty()) {
            // Keep the native Claude Code preset; do not impersonate it with smelt's prompt.
            command.arg("--append-system-prompt").arg(prompt);
        }
        if !matches!(effort, ReasoningEffort::Off) {
            // Claude Code omits thinking text unless asked for summaries.
            command
                .arg("--effort")
                .arg(effort.label())
                .args(["--thinking-display", "summarized"]);
        }
        if let Some(schema) = schema {
            command.arg("--json-schema").arg(schema.to_string());
        }
        let mut settings = json!({
            "alwaysThinkingEnabled": !matches!(effort, ReasoningEffort::Off),
            "fastMode": fast_mode && target.config.supports_fast_mode == Some(true),
            "disableAllHooks": !tools,
        });
        if let Some(directory) = plans_directory {
            settings["plansDirectory"] = json!(directory);
        }
        if !loaded_files.is_empty() {
            settings["claudeMdExcludes"] = json!(memory_excludes(loaded_files));
        }
        command.arg("--settings").arg(settings.to_string());
        if tools {
            if !disallowed_tools.is_empty() {
                command
                    .arg("--disallowedTools")
                    .arg(disallowed_tools.join(","));
            }
            command.arg("--mcp-config").arg(
                json!({"mcpServers":{
                    "smelt":{"type":"sdk", "name":"smelt"}
                }})
                .to_string(),
            );
        } else {
            command
                .arg("--strict-mcp-config")
                .arg("--mcp-config")
                .arg("{\"mcpServers\":{}}");
        }
        Stdio::launch("Claude Code", command, launcher).map(Self).map_err(|e| format!(
            "could not start Claude Code: {e}. Install Claude Code, run `claude auth login`, or set SMELT_CLAUDE_CODE_EXECUTABLE to its executable path"
        ))
    }

    /// Starts Claude Code on `model` without tools, persistence or a
    /// conversation, to ask it about its installation, account or model.
    pub(super) fn spawn_bare(model: &str) -> Result<Self, String> {
        Self::spawn(LaunchOptions {
            cwd: &std::env::temp_dir(),
            target: &ModelTarget {
                model: model.into(),
                api_base: String::new(),
                api_key: String::new(),
                provider_type: "claude-code".into(),
                provider: "claude-code".into(),
                config: Default::default(),
                agent: None,
            },
            mode: &AgentMode::read(),
            effort: &ReasoningEffort::Off,
            resume: None,
            resume_at: None,
            prompt: None,
            override_prompt: None,
            plans_directory: None,
            loaded_files: &[],
            disallowed_tools: &[],
            tools: false,
            persist_session: false,
            fast_mode: false,
            env: &HashMap::new(),
            schema: None,
            launcher: None,
        })
    }

    /// Sends a control request and returns its response, skipping other output.
    pub(super) async fn ask(&mut self, id: &str, request: Value) -> Result<Value, String> {
        self.write(control(id, request)).await?;
        loop {
            let Some(mut frame) = self.read().await? else {
                return Err(self.exited("Claude Code exited before it answered").await);
            };
            if frame["type"] != "control_response" || frame["response"]["request_id"] != id {
                continue;
            }
            if frame["response"]["subtype"] == "error" {
                return Err(frame["response"]["error"]
                    .as_str()
                    .unwrap_or("Claude Code rejected the request")
                    .to_owned());
            }
            return Ok(frame["response"]["response"].take());
        }
    }

    pub(super) async fn write(&mut self, message: Value) -> Result<(), String> {
        self.0.write(&message).await
    }

    pub(super) async fn read(&mut self) -> Result<Option<Value>, String> {
        self.0.read().await
    }

    /// Describes an exit that closed the output channel: `what`, then how the
    /// process ended and the last lines it wrote to stderr.
    pub(super) async fn exited(&mut self, what: &str) -> String {
        self.0.exited(what, EXIT_HINT).await
    }

    pub(super) async fn close(&mut self) {
        self.0.close().await;
    }
}

/// `claudeMdExcludes` entries for `files`. Claude Code matches the path it
/// discovered, so a file reached through a symlink is listed by both paths.
fn memory_excludes(files: &[PathBuf]) -> Vec<PathBuf> {
    let mut excludes = Vec::new();
    for file in files {
        let canonical = std::fs::canonicalize(file).ok();
        for path in std::iter::once(file.clone()).chain(canonical) {
            if !excludes.contains(&path) {
                excludes.push(path);
            }
        }
    }
    excludes
}
