use crate::fs::{checked_edit_file, checked_plan_edit_file};
use crate::tool::{blocking, bool_arg, str_arg};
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
    old: String,
    new: String,
    all: bool,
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
            old: str_arg(args, "old_string").to_string(),
            new: str_arg(args, "new_string").to_string(),
            all: bool_arg(args, "replace_all").unwrap_or(false),
        }
    }
}

impl Tool for EditFile {
    fn name(&self) -> &str {
        "edit_file"
    }

    fn description(&self) -> &str {
        "Perform exact string replacements in files. By default, old_string must be unique; set replace_all to replace every match."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "file_path": {
                    "type": "string",
                    "description": "The absolute path to the file to modify",
                },
                "old_string": {
                    "type": "string",
                    "description": "The text to replace",
                },
                "new_string": {
                    "type": "string",
                    "description": "Replacement text. Must differ from old_string.",
                },
                "replace_all": {
                    "type": "boolean",
                    "description": "Replace every old_string match. Defaults to false.",
                },
            },
            "required": ["file_path", "old_string", "new_string"],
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
                checked_plan_edit_file(
                    workspace.as_ref(),
                    &edit.path,
                    &edit.old,
                    &edit.new,
                    edit.all,
                    &files,
                )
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
                checked_edit_file(
                    workspace.as_ref(),
                    &edit.path,
                    &edit.old,
                    &edit.new,
                    edit.all,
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
