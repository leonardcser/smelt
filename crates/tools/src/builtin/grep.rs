use crate::grep::{self, Mode};
use crate::tool::{bool_arg, int_arg, str_arg};
use crate::{process, Args, Context, Tool};
use futures_util::future::BoxFuture;
use protocol::{Access, ToolOutcome};
use serde_json::{json, Value};
use std::time::Duration;

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_HEAD_LIMIT: usize = 250;

/// Searches file contents with ripgrep, or with `grep` where ripgrep is
/// missing.
pub struct Grep;

impl Tool for Grep {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search file contents with ripgrep: full regex, type/glob filters, and output modes."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Regex to match in file contents." },
                "path": { "type": "string", "description": "Search file or directory; default: current working directory." },
                "glob": { "type": "string", "description": "File glob, e.g. \"*.js\" or \"*.{ts,tsx}\"." },
                "type": { "type": "string", "description": "rg --type filter; e.g. js, py, rust, go, java." },
                "output_mode": {
                    "type": "string",
                    "enum": ["content", "files_with_matches", "count"],
                    "description": "content: matching lines; files_with_matches: paths (default); count: match counts. -n, -A, -B, -C, and context apply only to content; ignored otherwise.",
                },
                "-i": { "type": "boolean", "description": "Case-insensitive search (rg -i)." },
                "-n": { "type": "boolean", "description": "Line numbers (rg -n); default: true." },
                "-A": { "type": "integer", "description": "Lines after each match (rg -A)." },
                "-B": { "type": "integer", "description": "Lines before each match (rg -B)." },
                "-C": { "type": "integer", "description": "Alias for context." },
                "context": { "type": "integer", "description": "Lines before and after each match." },
                "multiline": { "type": "boolean", "description": "Regex `.` matches newlines; patterns may span lines." },
                "head_limit": { "type": "integer", "description": "First N output lines/entries; default: 250; 0: unlimited." },
                "offset": { "type": "integer", "description": "Skip N lines/entries before head_limit." },
                "include_ignored": { "type": "boolean", "description": "Search ignored files/directories; default: false." },
                "timeout_ms": { "type": "integer", "description": "Timeout (ms); default: 30000." },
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
        Box::pin(search(args, cx))
    }
}

/// What a search lists, which sets the unit it counts.
#[derive(Clone, Copy)]
enum Listing {
    Files,
    Lines,
    Counts,
}

impl Listing {
    fn unit(self) -> &'static str {
        match self {
            Self::Files => "file",
            Self::Lines => "line",
            Self::Counts => "match",
        }
    }
}

async fn search(args: &Args, cx: &Context) -> ToolOutcome {
    let count = |key| int_arg(args, key).and_then(|n| usize::try_from(n).ok());
    let offset = count("offset").unwrap_or(0);
    let head_limit = count("head_limit").unwrap_or(DEFAULT_HEAD_LIMIT);
    let timeout_ms = int_arg(args, "timeout_ms")
        .and_then(|ms| u64::try_from(ms).ok())
        .filter(|ms| *ms > 0)
        .unwrap_or(DEFAULT_TIMEOUT_MS);
    let mode = match str_arg(args, "output_mode") {
        "content" => Mode::Content,
        "count" => Mode::Count,
        _ => Mode::FilesWithMatches,
    };

    let searched = async {
        match ripgrep(args, cx, mode, timeout_ms).await {
            Ok(output) => Ok((
                output,
                match mode {
                    Mode::Content => Listing::Lines,
                    Mode::FilesWithMatches => Listing::Files,
                    Mode::Count => Listing::Counts,
                },
            )),
            Err(_) => fallback(args, cx, timeout_ms)
                .await
                .map(|output| (output, Listing::Lines)),
        }
    };
    // Dropping the search kills it.
    let (output, listing) = tokio::select! {
        searched = searched => match searched {
            Ok(searched) => searched,
            Err(error) => return ToolOutcome::error(error),
        },
        () = cx.cancel.cancelled() => return ToolOutcome::error("cancelled"),
    };

    let relative = |text: &str| -> String {
        text.split_inclusive('\n')
            .map(|line| cx.relative(line))
            .collect()
    };
    let mut combined = output.stdout.clone();
    if !output.stderr.is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(&output.stderr);
    }
    let combined = relative(&combined);
    let counted = display_count(&relative(&output.stdout), listing);

    if output.timed_out {
        return ToolOutcome::new(
            format!("timed out after {}s", (timeout_ms + 500) / 1000),
            true,
            Some(counted),
        );
    }
    if combined.is_empty() {
        return ToolOutcome::new(
            "no matches found".to_string(),
            false,
            Some(super::display_count(0, listing.unit())),
        );
    }
    let content = window(&combined, offset, head_limit);
    if output.exit_code != 0 {
        return ToolOutcome::error(content);
    }
    ToolOutcome::new(content, false, Some(counted))
}

async fn ripgrep(
    args: &Args,
    cx: &Context,
    mode: Mode,
    timeout_ms: u64,
) -> Result<grep::Output, String> {
    let path = str_arg(args, "path");
    let context = int_arg(args, "context")
        .filter(|n| *n != 0)
        .or_else(|| int_arg(args, "-C"));
    let lines = |key| {
        int_arg(args, key)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0)
    };
    let sandbox = if smelt_sandbox::backend().is_ok() {
        cx.sandbox(Some(&cx.resolve(path)))?
    } else {
        None
    };
    let opts = grep::Options {
        mode,
        case_insensitive: bool_arg(args, "-i").unwrap_or(false),
        multiline: bool_arg(args, "multiline").unwrap_or(false),
        line_numbers: bool_arg(args, "-n").unwrap_or(true),
        before_context: lines("-B"),
        after_context: lines("-A"),
        context: context.and_then(|n| u32::try_from(n).ok()).unwrap_or(0),
        glob: Some(str_arg(args, "glob").to_string()).filter(|glob| !glob.is_empty()),
        file_type: Some(str_arg(args, "type").to_string()).filter(|t| !t.is_empty()),
        include_ignored: bool_arg(args, "include_ignored").unwrap_or(false),
        timeout: Some(Duration::from_millis(timeout_ms)),
        sandbox,
    };
    grep::run(str_arg(args, "pattern"), path, &cx.env.cwd, &opts)
        .await
        .map_err(|error| error.to_string())
}

/// Searches with `grep` where ripgrep is missing. Lists matching lines.
async fn fallback(args: &Args, cx: &Context, timeout_ms: u64) -> Result<grep::Output, String> {
    let mut argv = vec!["-rn".to_string(), "--max-count=200".to_string()];
    if !bool_arg(args, "include_ignored").unwrap_or(false) {
        for dir in grep::VCS_DIRS.iter().chain(&["target", "node_modules"]) {
            argv.push(format!("--exclude-dir={dir}"));
        }
    }
    if bool_arg(args, "-i").unwrap_or(false) {
        argv.push("-i".into());
    }
    let glob = str_arg(args, "glob");
    if !matches!(glob, "" | "*" | "**" | "**/*" | "./*" | "./**/*") {
        argv.push(format!("--include={glob}"));
    }
    argv.push("--".into());
    argv.push(str_arg(args, "pattern").to_string());
    argv.push(match str_arg(args, "path") {
        "" => ".".to_string(),
        path => path.to_string(),
    });
    let opts = process::Options {
        cwd: cx.env.cwd.clone(),
        env: Default::default(),
        timeout: Some(Duration::from_millis(timeout_ms)),
        stdin: None,
        max_output_bytes: None,
        sandbox: cx.sandbox(None)?,
    };
    let outcome = process::run_async("grep", &argv, &opts, Default::default())
        .await
        .map_err(|error| error.to_string())?;
    let process::RunOutcome::Done(output) = outcome else {
        return Err("grep was cancelled".into());
    };
    Ok(grep::Output {
        stdout: output.stdout,
        stderr: output.stderr,
        exit_code: output.exit_code,
        timed_out: output.timed_out,
    })
}

/// Lines `offset..offset + limit` of `content`; a `limit` of 0 runs to the
/// end.
fn window(content: &str, offset: usize, limit: usize) -> String {
    if offset == 0 && limit == 0 {
        return content.to_string();
    }
    let lines = content.lines().skip(offset);
    let lines: Vec<&str> = if limit == 0 {
        lines.collect()
    } else {
        lines.take(limit).collect()
    };
    lines.join("\n")
}

/// The number of results in `stdout`: its lines, or for counts the sum of
/// the `path:N` or bare `N` lines.
fn display_count(stdout: &str, listing: Listing) -> Value {
    let lines = stdout.lines();
    let value = match listing {
        Listing::Counts => lines
            .filter_map(|line| {
                let n = line.rsplit_once(':').map_or(line, |(_, n)| n);
                n.parse::<usize>().ok()
            })
            .sum(),
        Listing::Files | Listing::Lines => lines.count(),
    };
    super::display_count(value, listing.unit())
}
