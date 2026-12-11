use crate::process::JobOutput;
use crate::tool::str_arg;
use crate::{Args, Context, Tool};
use futures_util::future::BoxFuture;
use protocol::{Access, JobTermination, ToolOutcome};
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
                Ok(output) => ToolOutcome::ok(with_status(output)),
                Err(error) => ToolOutcome::error(error),
            },
        };
        Box::pin(std::future::ready(outcome))
    }
}

/// The output of a job, followed by how it ended once it has.
fn with_status(output: JobOutput) -> String {
    if output.running {
        return output.text;
    }
    let status = match (output.termination, output.exit_code) {
        (Some(JobTermination::OutOfMemory), _) => {
            "process was terminated after an out-of-memory event".to_string()
        }
        (Some(JobTermination::Stopped), _) => "process was stopped".to_string(),
        (Some(JobTermination::Signaled), _) => "process was terminated by a signal".to_string(),
        (_, Some(code)) => format!("process exited with code {code}"),
        (_, None) => "process exited".to_string(),
    };
    if output.text.is_empty() {
        status
    } else {
        format!("{}\n\n{status}", output.text)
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
    use super::*;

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
        assert_eq!(with_status(output(true, None, None)), "partial");
        assert_eq!(
            with_status(output(false, Some(JobTermination::OutOfMemory), None)),
            "partial\n\nprocess was terminated after an out-of-memory event"
        );
        assert_eq!(
            with_status(output(false, Some(JobTermination::Exited), Some(2))),
            "partial\n\nprocess exited with code 2"
        );
    }
}
