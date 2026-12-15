use crate::fs::{FileKind, TEXT_WINDOW_LINE_LIMIT};
use crate::tool::{blocking, int_arg, str_arg};
use crate::{Args, Context, Tool};
use futures_util::future::BoxFuture;
use protocol::image;
use protocol::{Access, ToolAttachment, ToolAttachmentModality, ToolOutcome};
use serde_json::{json, Value};

const UNCHANGED: &str =
    "file unchanged since last read; use the earlier read_file tool_result instead of re-reading";

/// Reads a text file as raw source, a notebook as rendered cells, and an
/// image or PDF as an attachment.
///
/// Re-reading the same range of an unchanged file returns a short note
/// instead of the content, to save prompt-cache tokens.
pub struct ReadFile;

impl Tool for ReadFile {
    fn name(&self) -> &str {
        "read_file"
    }

    fn description(&self) -> &str {
        "Reads a file from the local filesystem. Supports text files, provider-compatible image files (png, jpg/jpeg, gif, webp), SVG as text, and PDFs when the active model/provider can accept them."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "file_path": {
                    "type": "string",
                    "description": "The absolute path to the file to read",
                },
                "offset": {
                    "type": "integer",
                    "description": "The line number to start reading from (1-based). Only provide if the file is too large to read at once.",
                },
                "limit": {
                    "type": "integer",
                    "description": "The number of lines to read. Only provide if the file is too large to read at once.",
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "Timeout in milliseconds (default: 15000)",
                },
            },
            "required": ["file_path"],
        })
    }

    fn access(&self, _args: &Args) -> Access {
        Access::Read
    }

    fn paths(&self, args: &Args) -> Vec<String> {
        vec![str_arg(args, "file_path").to_string()]
    }

    fn call<'a>(&'a self, args: &'a Args, cx: &'a Context) -> BoxFuture<'a, ToolOutcome> {
        let shown = str_arg(args, "file_path").to_string();
        let offset = int_arg(args, "offset").unwrap_or(1).max(1) as usize;
        let limit = int_arg(args, "limit")
            .filter(|limit| *limit > 0)
            .map_or(TEXT_WINDOW_LINE_LIMIT, |limit| limit as usize);
        let cx = cx.clone();
        Box::pin(async move {
            if shown.is_empty() {
                return ToolOutcome::error("missing required parameter: file_path");
            }
            blocking(move || Ok(read(&shown, offset, limit, &cx)))
                .await
                .unwrap_or_else(ToolOutcome::error)
        })
    }
}

fn read(shown: &str, offset: usize, limit: usize, cx: &Context) -> ToolOutcome {
    let resolved = cx.resolve(shown);
    let path = resolved.to_string_lossy();
    let workspace = cx.env.workspace.as_ref();
    let kind = match crate::fs::file_kind(workspace, &resolved) {
        Ok(kind) => kind,
        Err(error) => return ToolOutcome::error(error),
    };

    if kind == FileKind::Image || image::has_image_extension(&path) {
        let mime = image::mime_from_path(&path);
        // SVG is text, and the model reads it as such.
        if mime != "image/svg+xml" {
            if !image::is_supported_image_tool_result_mime(mime) {
                return ToolOutcome::error(format!(
                    "cannot read image file {shown} ({mime}): supported image tool result formats are png, jpg/jpeg, gif, and webp"
                ));
            }
            return attach(cx, ToolAttachmentModality::Image, shown, &path, mime);
        }
    }
    if kind == FileKind::Pdf || path.to_lowercase().ends_with(".pdf") {
        return attach(
            cx,
            ToolAttachmentModality::Pdf,
            shown,
            &path,
            "application/pdf",
        );
    }
    if kind == FileKind::Binary {
        return ToolOutcome::error(format!("cannot read binary file as text: {shown}"));
    }

    let read = match workspace.read(&resolved, None) {
        Ok(read) => read,
        Err(error) => return ToolOutcome::error(error.to_string()),
    };
    let revision = read.revision;
    let raw = match read.into_text() {
        Ok(raw) => raw,
        Err(_) => return ToolOutcome::error(format!("cannot read binary file as text: {shown}")),
    };
    if cx
        .env
        .files
        .matches_read(&path, &raw, (offset, limit), revision)
    {
        return ToolOutcome::ok(UNCHANGED);
    }

    let mut numbered = String::new();
    let rendered = if crate::notebook::is_notebook_path(&path) {
        match crate::notebook::render_notebook_text_from_raw(&raw, offset, limit) {
            Ok(rendered) => Some(rendered),
            Err(error) => return ToolOutcome::error(error),
        }
    } else {
        crate::fs::text_window(&raw, offset, limit, |number, line| {
            use std::fmt::Write;
            if !numbered.is_empty() {
                numbered.push('\n');
            }
            write!(numbered, "{number:4}\t{line}").unwrap();
        })
    };
    let mut result =
        ToolOutcome::ok(rendered.unwrap_or_else(|| "offset beyond end of file".to_string()));
    if !numbered.is_empty() {
        result
            .display_content
            .push(protocol::ToolDisplayContent::new("numbered", numbered));
    }
    cx.env
        .files
        .record_read(&path, raw, (offset, limit), revision);
    result
}

/// The file at `path` as an attachment the model sees with the result.
/// Request building leaves it out, with a note, for a model or API that
/// cannot take it.
fn attach(
    cx: &Context,
    modality: ToolAttachmentModality,
    shown: &str,
    path: &str,
    mime: &str,
) -> ToolOutcome {
    let attachment = cx
        .env
        .workspace
        .read(std::path::Path::new(path), None)
        .map_err(|error| error.to_string())
        .and_then(|read| {
            ToolAttachment::new(
                modality,
                mime,
                image::data_url_from_bytes(&read.bytes, mime),
                Some(image::image_label_from_path(path)),
            )
            .map_err(|error| error.to_string())
        });
    let attachment = match attachment {
        Ok(attachment) => attachment,
        Err(error) => return ToolOutcome::error(error),
    };
    let mut outcome = ToolOutcome::new(
        format!("{} file attached: {shown}", modality.as_str()),
        false,
        Some(json!({ "path": shown, "mime": mime })),
    );
    outcome.attachments.push(attachment);
    outcome
}
