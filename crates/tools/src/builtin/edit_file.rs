use crate::fs::{checked_edit_batch, checked_plan_edit_batch, Replacement};
use crate::tool::{blocking, str_arg};
use crate::{Args, Context, Tool};
use futures_util::future::BoxFuture;
use protocol::ToolExecutionMode;
use protocol::{Access, ToolDisplayContent, ToolOutcome};
use serde_json::{json, Value};

/// Replaces exact text in a file the model has read and that has not
/// changed since.
///
/// Preparing plans the edit, so the person allowing it sees the change; the
/// call then refuses a file that changed after preparation.
pub struct EditFile;

struct Edit {
    path: String,
    replacements: Result<Vec<Replacement>, String>,
}

impl Edit {
    fn new(args: &Args, cx: &Context) -> Self {
        let path = str_arg(args, "file_path");
        Self {
            path: if path.is_empty() {
                String::new()
            } else {
                cx.resolve(path).to_string_lossy().into_owned()
            },
            replacements: match args.get("edits") {
                Some(_)
                    if ["old_string", "new_string", "replace_all"]
                        .iter()
                        .any(|key| args.contains_key(*key)) =>
                {
                    Err("put all replacements inside edits".into())
                }
                Some(value) => serde_json::from_value(value.clone()).map_err(|err| err.to_string()),
                None => serde_json::from_value(json!(args))
                    .map(|one| vec![one])
                    .map_err(|err| err.to_string()),
            },
        }
    }
}

impl Tool for EditFile {
    fn name(&self) -> &str {
        "edit_file"
    }

    fn description(&self) -> &str {
        "Batch exact replacements in one file. Match short, unique, non-overlapping regions of the original file. All edits succeed or none do."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "file_path": {
                    "type": "string",
                    "description": "The absolute path to the file to modify",
                },
                "edits": {
                    "type": "array", "minItems": 1,
                    "items": {
                        "type": "object",
                        "properties": {
                            "old_string": {"type": "string"},
                            "new_string": {"type": "string"},
                            "replace_all": {"type": "boolean", "description": "Replace every match. Defaults to false."}
                        },
                        "required": ["old_string", "new_string"]
                    }
                }
            },
            "required": ["file_path", "edits"],
        })
    }

    fn access(&self, _args: &Args) -> Access {
        Access::Write
    }

    fn paths(&self, args: &Args) -> Vec<String> {
        vec![str_arg(args, "file_path").to_string()]
    }

    fn execution(&self) -> ToolExecutionMode {
        ToolExecutionMode::Sequential
    }

    fn prepares(&self) -> bool {
        true
    }

    fn prepare<'a>(
        &'a self,
        args: &'a Args,
        cx: &'a Context,
    ) -> BoxFuture<'a, Result<Value, String>> {
        let edit = Edit::new(args, cx);
        let files = cx.env.files.clone();
        let workspace = cx.env.workspace.clone();
        Box::pin(async move {
            let plan = blocking(move || {
                checked_plan_edit_batch(workspace.as_ref(), &edit.path, &edit.replacements?, &files)
            })
            .await?;
            Ok(json!({
                "old_content": plan.outcome.old_content,
                "new_content": plan.outcome.new_content,
                "revision": plan.revision,
            }))
        })
    }

    fn call<'a>(&'a self, args: &'a Args, cx: &'a Context) -> BoxFuture<'a, ToolOutcome> {
        let edit = Edit::new(args, cx);
        let shown = str_arg(args, "file_path").to_string();
        let files = cx.env.files.clone();
        let workspace = cx.env.workspace.clone();
        let expected_revision = cx
            .prepared
            .as_ref()
            .and_then(|prepared| prepared.get("revision"))
            .and_then(Value::as_u64);
        Box::pin(async move {
            let edited = blocking(move || {
                checked_edit_batch(
                    workspace.as_ref(),
                    &edit.path,
                    &edit.replacements?,
                    &files,
                    expected_revision,
                )
            })
            .await;
            match edited {
                Ok(outcome) => ToolOutcome::from_parts(
                    format!("edited {}", cx.relative(&shown)),
                    false,
                    Some(json!({ "path": shown })),
                    vec![
                        ToolDisplayContent::new("new_content", outcome.new_content),
                        ToolDisplayContent::new("old_content", outcome.old_content),
                    ],
                    Vec::new(),
                ),
                Err(error) => ToolOutcome::error(error),
            }
        })
    }
}
