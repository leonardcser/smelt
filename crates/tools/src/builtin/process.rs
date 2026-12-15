use crate::tool::str_arg;
use crate::{Args, Context, Tool};
use futures_util::future::BoxFuture;
use protocol::{Access, ToolOutcome};
use serde_json::{json, Value};

fn id_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": { "type": "string" },
        },
        "required": ["id"],
    })
}

/// Stops a background command.
pub struct StopProcess;

impl Tool for StopProcess {
    fn name(&self) -> &str {
        "stop_process"
    }

    fn description(&self) -> &str {
        "Stop a background bash job by ID and return captured output."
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
            let log = cx.env.jobs.output_log(id);
            let content = if before.running {
                match cx.env.jobs.stop(id).await {
                    Ok(output) => with_output("process stopped", &output.text),
                    Err(error) => return ToolOutcome::error(error),
                }
            } else {
                with_output("process already exited", &before.text)
            };
            let result = ToolOutcome::ok(content);
            if let Some(log) = log {
                if let Some(path) = log.finished_path() {
                    let result = preview_result(result, path);
                    if before.running {
                        cx.env.jobs.retain_log(log);
                    }
                    return result;
                }
            }
            shell_result(cx, result).await
        })
    }
}

pub(super) async fn shell_result(cx: &Context, result: ToolOutcome) -> ToolOutcome {
    if result.content.len() <= INLINE_OUTPUT_BYTES {
        return result;
    }
    let jobs = cx.env.jobs.clone();
    crate::tool::blocking(move || {
        // Never discard output when the temporary file cannot be written.
        Ok(match jobs.save_output(&result.content) {
            Ok(path) => preview_result(result, &path),
            Err(_) => result,
        })
    })
    .await
    .unwrap_or_else(ToolOutcome::error)
}

const INLINE_OUTPUT_BYTES: usize = 8 * 1024;

fn preview_result(mut result: ToolOutcome, path: &std::path::Path) -> ToolOutcome {
    if result.content.len() > INLINE_OUTPUT_BYTES {
        let preview = output_preview(&result.content, path);
        let captured = std::mem::replace(&mut result.content, preview);
        result
            .display_content
            .push(protocol::ToolDisplayContent::new("captured", captured));
        result.metadata.get_or_insert_with(|| json!({}))["output_path"] =
            json!(path.to_string_lossy());
    }
    result
}

fn output_preview(text: &str, path: &std::path::Path) -> String {
    let notice = format!(
        "\n[preview of {} bytes; read_file: {}]\n",
        text.len(),
        path.display()
    );
    smelt_text::truncate_middle(text, INLINE_OUTPUT_BYTES, &notice)
}

impl crate::process::JobCompletion {
    /// Keep the supervisor's captured output intact until delivery to the model.
    pub fn into_model_output(self, jobs: &crate::process::JobSupervisor) -> String {
        if self.output.len() > INLINE_OUTPUT_BYTES {
            if let Some(log) = jobs.output_log(&self.id) {
                if let Some(path) = log.finished_path() {
                    return output_preview(&self.output, path);
                }
            }
        }
        self.output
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
