use super::display_count;
use crate::tool::{blocking, int_arg, str_arg};
use crate::workspace::GlobLimits;
use crate::{Args, Context, Tool};
use futures_util::future::BoxFuture;
use protocol::{Access, ToolOutcome};
use serde_json::{json, Value};
use std::time::Duration;

const MAX_MATCHES: usize = 200;
const MAX_SCANNED: usize = 100_000;
const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// Lists the files matching a glob pattern, newest first, honoring
/// `.gitignore` and the file rules of the session.
pub struct Glob;

impl Tool for Glob {
    fn name(&self) -> &str {
        "glob"
    }

    fn description(&self) -> &str {
        "Fast file pattern matching tool that works with any codebase size. Returns matching file paths sorted by modification time."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "The glob pattern to match files against (supports **), e.g. **/*.rs",
                },
                "path": {
                    "type": "string",
                    "description": "The directory to search in. If not specified, the current working directory will be used.",
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "Timeout in milliseconds (default: 30000)",
                },
            },
            "required": ["pattern"],
        })
    }

    fn access(&self, _args: &Args) -> Access {
        Access::Read
    }

    fn paths(&self, args: &Args) -> Vec<String> {
        vec![match str_arg(args, "path") {
            "" => ".".to_string(),
            path => path.to_string(),
        }]
    }

    fn call<'a>(&'a self, args: &'a Args, cx: &'a Context) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let pattern = str_arg(args, "pattern").to_string();
            if pattern.is_empty() {
                return ToolOutcome::error("missing required parameter: pattern");
            }
            let timeout_ms = int_arg(args, "timeout_ms")
                .and_then(|ms| u64::try_from(ms).ok())
                .unwrap_or(DEFAULT_TIMEOUT_MS);
            let dir = cx.resolve(str_arg(args, "path"));
            let search_dir = dir.clone();
            let workspace = cx.env.workspace.clone();
            let rules = cx.file_rules();
            let search = blocking(move || {
                workspace.glob(
                    &pattern,
                    &search_dir,
                    &rules,
                    GlobLimits {
                        max: MAX_MATCHES,
                        max_scanned: Some(MAX_SCANNED),
                        timeout: Some(Duration::from_millis(timeout_ms)),
                    },
                )
            })
            .await;
            let mut search = match search {
                Ok(search) => search,
                Err(error) => return ToolOutcome::error(error),
            };
            search.matches.sort_by_key(|m| std::cmp::Reverse(m.mtime));
            let paths: Vec<String> = search
                .matches
                .iter()
                .filter(|m| cx.may_read(&dir.join(&m.path)))
                .map(|m| cx.relative(&m.path))
                .collect();
            let listing = |head: String| {
                if paths.is_empty() {
                    head
                } else {
                    format!("{head}\n{}", paths.join("\n"))
                }
            };
            let content = if search.timed_out {
                listing(format!(
                    "timed out after {:.1}s while scanning {} files",
                    timeout_ms as f64 / 1000.0,
                    search.scanned
                ))
            } else if search.scan_limit_hit {
                listing(format!(
                    "search stopped after scanning {} files",
                    search.scanned
                ))
            } else if search.match_limit_hit {
                listing(format!("showing first {} matches", paths.len()))
            } else if paths.is_empty() {
                "no matches found".to_string()
            } else {
                paths.join("\n")
            };
            ToolOutcome::new(
                content,
                search.timed_out,
                Some(display_count(paths.len(), "file")),
            )
        })
    }
}
