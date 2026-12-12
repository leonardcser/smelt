use crate::tool::{blocking, str_arg};
use crate::{Args, Context, Tool};
use futures_util::future::BoxFuture;
use protocol::{Access, ToolOutcome};
use serde_json::{json, Value};

/// Writes a whole file. Refuses to replace a file the model has not read, or
/// that changed since it read it.
pub struct WriteFile;

impl Tool for WriteFile {
    fn name(&self) -> &str {
        "write_file"
    }

    fn description(&self) -> &str {
        "Writes a file to the local filesystem. This tool will overwrite the existing file if there is one at the provided path."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "file_path": {
                    "type": "string",
                    "description": "The absolute path to the file to write (must be absolute, not relative)",
                },
                "content": {
                    "type": "string",
                    "description": "The content to write to the file",
                },
            },
            "required": ["file_path", "content"],
        })
    }

    fn access(&self, _args: &Args) -> Access {
        Access::Write
    }

    fn paths(&self, args: &Args) -> Vec<String> {
        vec![str_arg(args, "file_path").to_string()]
    }

    fn call<'a>(&'a self, args: &'a Args, cx: &'a Context) -> BoxFuture<'a, ToolOutcome> {
        let shown = str_arg(args, "file_path").to_string();
        let content = str_arg(args, "content").to_string();
        let path = cx.resolve(&shown).to_string_lossy().into_owned();
        let files = cx.env.files.clone();
        let workspace = cx.env.workspace.clone();
        Box::pin(async move {
            if shown.is_empty() {
                return ToolOutcome::error("missing required parameter: file_path");
            }
            if crate::notebook::is_notebook_path(&path) {
                return ToolOutcome::error(
                    "cannot use write_file on a Jupyter notebook; use edit_notebook instead",
                );
            }
            let written = path.clone();
            match blocking(move || {
                crate::fs::checked_write_file(workspace.as_ref(), &written, &content, &files)
            })
            .await
            {
                Ok(bytes) => {
                    ToolOutcome::ok(format!("wrote {bytes} bytes to {}", cx.relative(&path)))
                }
                Err(error) => ToolOutcome::error(error),
            }
        })
    }
}
