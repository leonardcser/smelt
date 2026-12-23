use crate::process::{with_ending, JobRunConfig, ShellSpec};
use crate::tool::{bool_arg, int_arg, str_arg};
use crate::{shell, Args, Context, Tool};
use futures_util::future::BoxFuture;
use protocol::{Access, JobTermination, ToolOutcome};
use serde_json::{json, Map, Value};
use std::time::Duration;

/// Foreground timeout when the call sets none.
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
pub const MAX_TIMEOUT_MS: u64 = 600_000;

macro_rules! description {
    () => {
        "Run non-interactive Bash in the session directory. `cd` resets each call. Avoid editors, pagers and interactive rebases. Large results include a preview and log path."
    };
}

/// Runs a shell command in the working directory, in the call's sandbox.
///
/// A foreground command streams its output to `Context::output`. With
/// `background`, a command may also run as a job in `Context::jobs`, which
/// [`super::StopProcess`] can stop, and a
/// command that outlives its timeout keeps running there. Without it, every
/// command runs in the foreground and stops at its timeout.
#[derive(Clone, Copy, Debug)]
pub struct Bash {
    pub background: bool,
}

impl Default for Bash {
    fn default() -> Self {
        Self { background: true }
    }
}

impl Tool for Bash {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        if self.background {
            concat!(
                description!(),
                " Use run_mode, not &. Do other work or end the turn instead of polling. Use read_file on logs, stop_process on job IDs. For other processes verify the PID; avoid pkill -f and killall."
            )
        } else {
            description!()
        }
    }

    fn parameters(&self) -> Value {
        let mut parameters = json!({
            "type": "object",
            "properties": {
                // First, so a streamed call says what it is for before its command.
                "description": { "type": "string", "description": "Summary, max 10 words." },
                "command": { "type": "string" },
                "timeout_ms": { "type": "integer", "description": "Foreground: default 120000, max 600000." },
                "run_mode": {
                    "type": "string",
                    "enum": ["foreground", "background", "background_no_followup"],
                    "description": "Default: foreground. Both background modes return a job ID. background reports on exit even after this turn; background_no_followup never notifies (servers, watchers).",
                },
                "background_on_timeout": { "type": "boolean", "description": "Keep running on timeout (default true)." },
                "access": {
                    "type": "string",
                    "enum": ["read", "write", "full"],
                    "description": "Omit unless escalating. read writes only to temp; write adds workspace and caches. Both hide protected paths. full disables sandbox and may require approval.",
                },
            },
            "required": ["command"],
        });
        if !self.background {
            let properties = parameters["properties"].as_object_mut().unwrap();
            properties.remove("run_mode");
            properties.remove("background_on_timeout");
        }
        parameters
    }

    /// A command may do anything its sandbox allows, which only the host
    /// knows; unconfined, that is everything.
    fn access(&self, _args: &Args) -> Access {
        Access::Full
    }

    /// The sandbox confines every write, so a command names no paths.
    fn paths(&self, _args: &Args) -> Vec<String> {
        Vec::new()
    }

    fn call<'a>(&'a self, args: &'a Args, cx: &'a Context) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(run(self.background, args, cx))
    }
}

/// The foreground timeout a call asks for, within bounds.
pub fn timeout_ms(args: &Args) -> u64 {
    int_arg(args, "timeout_ms")
        .map_or(DEFAULT_TIMEOUT_MS, |ms| ms.max(1) as u64)
        .min(MAX_TIMEOUT_MS)
}

fn background_result(cx: &Context, id: &str, mut content: String) -> ToolOutcome {
    let mut metadata = json!({ "background": true, "background_id": id });
    match cx.env.jobs.output_path(id) {
        Some(path) => {
            content.push_str(&format!("\nOutput (read_file): {}", path.display()));
            metadata["output_path"] = json!(path.to_string_lossy());
        }
        None => content.push_str("\nOutput file unavailable"),
    }
    ToolOutcome::new(content, false, Some(metadata))
}

async fn run(background: bool, args: &Args, cx: &Context) -> ToolOutcome {
    let command = str_arg(args, "command");
    let error = shell::check_interactive(command)
        .or_else(|| shell::check_background_operator(command).filter(|_| background));
    if let Some(error) = error {
        return ToolOutcome::error(error);
    }
    let shell = match cx.sandbox(None) {
        Ok(sandbox) => ShellSpec {
            sandbox,
            ..cx.env.shell.clone()
        },
        Err(error) => return ToolOutcome::error(error),
    };

    let run_mode = if background {
        str_arg(args, "run_mode")
    } else {
        "foreground"
    };
    let description = Some(str_arg(args, "description"))
        .filter(|description| !description.trim().is_empty())
        .map(str::to_owned);
    let notify = match run_mode {
        "" | "foreground" => None,
        "background" => Some(true),
        "background_no_followup" => Some(false),
        _ => {
            return ToolOutcome::error(
                "run_mode must be foreground, background, or background_no_followup",
            )
        }
    };
    if let Some(notify) = notify {
        let started = cx
            .env
            .jobs
            .spawn_background_with_notification(
                command,
                description,
                &shell,
                &cx.env.cwd,
                cx.env.clock.instant_now(),
                notify,
            )
            .await;
        return match started {
            Ok(id) => {
                let notice = if notify {
                    "you'll be notified when it completes"
                } else {
                    "completion notification disabled"
                };
                background_result(
                    cx,
                    &id,
                    format!("started background process {id}, {notice}"),
                )
            }
            Err(error) => ToolOutcome::error(error.to_string()),
        };
    }

    let config = JobRunConfig {
        description,
        timeout: Some(Duration::from_millis(timeout_ms(args))),
        shell,
        cwd: cx.env.cwd.clone(),
        started_at: cx.env.clock.instant_now(),
        cancel: Some(cx.cancel.clone()),
        background_on_timeout: background
            && bool_arg(args, "background_on_timeout").unwrap_or(true),
        waiting_call: cx.call_id.clone().filter(|_| background),
    };
    let on_line = |line: String| {
        if let Some(output) = &cx.output {
            output(line);
        }
    };
    let out = cx.env.jobs.run(command, config, on_line).await;

    let mut metadata = Map::new();
    if let Some(id) = &out.background_id {
        let mut result = background_result(cx, id, out.content);
        result.is_error = out.is_error;
        return result;
    }
    if let Some(termination) = out.termination {
        metadata.insert(
            "termination".into(),
            JobTermination::as_str(termination).into(),
        );
    }
    let mut content = out.content;
    if out.is_error {
        // The model sees only the text: a failed command says how it ended.
        if matches!(
            out.termination,
            Some(JobTermination::Exited | JobTermination::Signaled)
        ) {
            content = with_ending(content, out.termination, out.exit_code);
        }
        if let Some(hint) = sandbox_hint(cx.access(), &content) {
            content = format!("{content}\n\n{hint}");
        }
    }
    let outcome = ToolOutcome::new(
        content,
        out.is_error,
        (!metadata.is_empty()).then_some(Value::Object(metadata)),
    );
    super::process::shell_result(cx, outcome).await
}

/// A note for a sandboxed command that failed on a blocked path, so the
/// model asks for more access instead of working around the error.
fn sandbox_hint(access: Access, content: &str) -> Option<&'static str> {
    const BLOCKED: [&str; 3] = [
        "Permission denied",
        "Read-only file system",
        "Operation not permitted",
    ];
    if !BLOCKED.iter().any(|error| content.contains(error)) {
        return None;
    }
    match access {
        Access::Read => Some(
            "This command ran in the read sandbox, which may write only temp directories \
             and cannot see protected paths such as credentials. If the sandbox caused the \
             error, run it again with access = \"write\" (workspace, temp directories and \
             tool caches) or \"full\" (protected paths and anywhere else).",
        ),
        Access::Write => Some(
            "This command ran in the write sandbox, which may write only the workspace, \
             temp directories and tool caches, and cannot see protected paths such as \
             credentials. If the sandbox caused the error, run it again with access = \"full\".",
        ),
        Access::Full => None,
    }
}
