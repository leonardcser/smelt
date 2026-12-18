use crate::grep::{self, Mode};
use crate::tool::{bool_arg, int_arg, str_arg};
use crate::workspace::{ProcessKind, ProcessSpec};
use crate::{Args, Context, Tool};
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

async fn search(args: &Args, cx: &Context) -> ToolOutcome {
    let count = |key| int_arg(args, key).and_then(|n| usize::try_from(n).ok());
    let page = grep::Page {
        offset: count("offset").unwrap_or(0),
        limit: count("head_limit").unwrap_or(DEFAULT_HEAD_LIMIT),
    };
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
        match ripgrep(args, cx, mode, page, timeout_ms).await {
            Ok(output) => Ok((output, mode)),
            Err(_) => fallback(args, cx, page, timeout_ms)
                .await
                .map(|output| (output, Mode::Content)),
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

    let unit = match listing {
        Mode::FilesWithMatches => "file",
        Mode::Content => "line",
        Mode::Count => "match",
    };
    let counted = super::display_count(output.total, unit);

    if output.timed_out {
        return ToolOutcome::new(
            format!("timed out after {}s", (timeout_ms + 500) / 1000),
            true,
            Some(counted),
        );
    }
    if output.total == 0 && output.stderr.is_empty() && output.exit_code == 1 {
        return ToolOutcome::new("no matches found".into(), false, Some(counted));
    }
    let mut content = String::new();
    for (index, line) in output
        .stdout
        .lines()
        .chain(output.stderr.lines())
        .enumerate()
    {
        if index > 0 {
            content.push('\n');
        }
        content.push_str(&cx.relative(line));
    }
    if output.exit_code != 0 {
        return ToolOutcome::error(content);
    }
    ToolOutcome::new(content, false, Some(counted))
}

async fn ripgrep(
    args: &Args,
    cx: &Context,
    mode: Mode,
    page: grep::Page,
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
        page,
        case_insensitive: bool_arg(args, "-i").unwrap_or(false),
        multiline: bool_arg(args, "multiline").unwrap_or(false),
        line_numbers: bool_arg(args, "-n").unwrap_or(true),
        before_context: lines("-B"),
        after_context: lines("-A"),
        context: context.and_then(|n| u32::try_from(n).ok()).unwrap_or(0),
        glob: Some(str_arg(args, "glob").to_string()).filter(|glob| !glob.is_empty()),
        file_type: Some(str_arg(args, "type").to_string()).filter(|t| !t.is_empty()),
        include_ignored: bool_arg(args, "include_ignored").unwrap_or(false),
        rules: cx.file_rules(),
        timeout: Some(Duration::from_millis(timeout_ms)),
        sandbox,
    };
    grep::run(
        cx.env.workspace.as_ref(),
        str_arg(args, "pattern"),
        path,
        &cx.env.cwd,
        &opts,
    )
    .await
    .map_err(|error| error.to_string())
}

/// Searches with `grep` where ripgrep is missing. Lists matching lines.
async fn fallback(
    args: &Args,
    cx: &Context,
    page: grep::Page,
    timeout_ms: u64,
) -> Result<grep::Output, String> {
    let mut argv = vec!["-rn".to_string(), "--max-count=200".to_string()];
    let path = str_arg(args, "path");
    let rules = cx.file_rules().starting_at(&cx.resolve(path));
    argv.extend(rules.rules().grep_args());
    // `grep` reads no `.gitignore`, so leave out what it usually names.
    if !bool_arg(args, "include_ignored").unwrap_or(false) {
        argv.extend(["target", "node_modules"].map(|dir| format!("--exclude-dir={dir}")));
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
    argv.push(if path.is_empty() { "." } else { path }.to_string());
    let mut spec = ProcessSpec::new("grep", &cx.env.cwd, ProcessKind::Task);
    spec.args = argv;
    spec.sandbox = cx.sandbox(None)?;
    grep::search(
        cx.env.workspace.as_ref(),
        spec,
        Mode::Content,
        page,
        Duration::from_millis(timeout_ms),
    )
    .await
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_rules::{FileRule, FileRules};

    #[tokio::test]
    async fn grep_leaves_out_skipped_names_and_usual_build_output() {
        if std::process::Command::new("grep")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        for path in ["a.rs", "a.snap", ".git/a", "target/a"] {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "needle\n").unwrap();
        }
        let skip_snap = [("*.snap".to_string(), Some(FileRule::Skip))];
        let mut env = crate::Env::new(dir.path());
        env.file_rules = FileRules::version_control().with(skip_snap).unwrap().into();
        let cx = Context::new(env);
        let found = async |args: Value| {
            let args: Args = serde_json::from_value(args).unwrap();
            let output = fallback(&args, &cx, grep::Page::default(), 10_000).await;
            let mut lines: Vec<_> = output.unwrap().stdout.lines().map(String::from).collect();
            lines.sort();
            lines
        };
        assert_eq!(
            found(json!({ "pattern": "needle" })).await,
            ["./a.rs:1:needle"]
        );
        assert_eq!(
            found(json!({ "pattern": "needle", "include_ignored": true })).await,
            ["./a.rs:1:needle", "./target/a:1:needle"]
        );
        assert_eq!(
            found(json!({ "pattern": "needle", "path": ".git" })).await,
            [".git/a:1:needle"]
        );
    }
}
