use crate::tool::str_arg;
use crate::{Args, Context, Tool};
use futures_util::future::BoxFuture;
use protocol::{Access, ToolOutcome};
use serde_json::{json, Value};

fn id_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": { "type": "string", "description": "Opaque background job id returned by bash, e.g. proc_123" },
        },
        "required": ["id"],
    })
}

/// Reads the output of a background command so far.
pub struct ReadProcessOutput;

impl Tool for ReadProcessOutput {
    fn name(&self) -> &str {
        "read_process_output"
    }

    fn description(&self) -> &str {
        "Read the captured output snapshot from a background bash process by id without draining or waiting. Running processes return only buffered stdout/stderr, which may be empty; exited processes append the exit status."
    }

    fn parameters(&self) -> Value {
        id_parameters()
    }

    fn access(&self, _args: &Args) -> Access {
        Access::Read
    }

    fn paths(&self, _args: &Args) -> Vec<String> {
        Vec::new()
    }

    fn call<'a>(&'a self, args: &'a Args, cx: &'a Context) -> BoxFuture<'a, ToolOutcome> {
        let outcome = match str_arg(args, "id") {
            "" => ToolOutcome::error("missing required parameter: id"),
            id => match cx.env.jobs.snapshot_output(id) {
                Ok(output) => ToolOutcome::ok(output.with_ending()),
                Err(error) => ToolOutcome::error(error),
            },
        };
        Box::pin(std::future::ready(outcome))
    }
}

/// Stops a background command.
pub struct StopProcess;

impl Tool for StopProcess {
    fn name(&self) -> &str {
        "stop_process"
    }

    fn description(&self) -> &str {
        "Stop a running background bash process by id and return its buffered output."
    }

    fn parameters(&self) -> Value {
        id_parameters()
    }

    /// Stopping a job changes no files, but it is an action.
    fn access(&self, _args: &Args) -> Access {
        Access::Write
    }

    fn paths(&self, _args: &Args) -> Vec<String> {
        Vec::new()
    }

    fn call<'a>(&'a self, args: &'a Args, cx: &'a Context) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let id = str_arg(args, "id");
            if id.is_empty() {
                return ToolOutcome::error("missing required parameter: id");
            }
            let before = match cx.env.jobs.snapshot_output(id) {
                Ok(output) => output,
                Err(error) => return ToolOutcome::error(error),
            };
            if !before.running {
                return ToolOutcome::ok(with_output("process already exited", &before.text));
            }
            match cx.env.jobs.stop(id).await {
                Ok(output) => ToolOutcome::ok(with_output("process stopped", &output.text)),
                Err(error) => ToolOutcome::error(error),
            }
        })
    }
}

fn with_output(head: &str, text: &str) -> String {
    if text.is_empty() {
        format!("{head} (no output)")
    } else {
        format!("{head}\n{text}")
    }
}

#[cfg(test)]
mod tests {
    use crate::process::JobOutput;
    use protocol::JobTermination;

    fn output(
        running: bool,
        termination: Option<JobTermination>,
        exit_code: Option<i32>,
    ) -> JobOutput {
        JobOutput {
            text: "partial".into(),
            running,
            exit_code,
            termination,
            elapsed_ms: 0,
            pid: None,
        }
    }

    #[test]
    fn status_follows_the_output_once_the_job_ended() {
        assert_eq!(output(true, None, None).with_ending(), "partial");
        assert_eq!(
            output(false, Some(JobTermination::OutOfMemory), None).with_ending(),
            "partial\n\nprocess was terminated after an out-of-memory event"
        );
        assert_eq!(
            output(false, Some(JobTermination::Exited), Some(2)).with_ending(),
            "partial\n\nprocess exited with code 2"
        );
    }
}
