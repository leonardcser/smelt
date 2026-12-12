//! Grep capability - thin async wrapper over `rg` in a workspace. Pure
//! subprocess composition, no policy. Missing/failed `rg` surfaces as
//! `io::Error`; fallback is the caller's concern.

use crate::process::{run_task, LossyLines, MAX_OUTPUT_BYTES};
use crate::workspace::{ProcessKind, ProcessOutput, ProcessSpec, Workspace};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::BufReader;

/// Page by output lines, independently of the match total.
#[derive(Debug, Clone, Copy, Default)]
pub struct Page {
    pub offset: usize,
    /// Zero means all remaining lines, up to the output byte budget.
    pub limit: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Content,
    FilesWithMatches,
    Count,
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub mode: Mode,
    pub page: Page,
    pub case_insensitive: bool,
    pub multiline: bool,
    pub line_numbers: bool,
    pub before_context: u32,
    pub after_context: u32,
    pub context: u32,
    pub glob: Option<String>,
    pub file_type: Option<String>,
    pub include_ignored: bool,
    pub timeout: Option<Duration>,
    /// Run `rg` in this sandbox, so it skips the paths it hides.
    pub sandbox: Option<smelt_sandbox::Policy>,
}

#[derive(Debug, Clone)]
pub struct Output {
    /// Results before pagination, in the requested mode's units.
    pub total: usize,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub timed_out: bool,
}

/// Version-control folders that searches skip, and smelt's worktrees.
pub const VCS_DIRS: [&str; 6] = [".git", ".jj", ".hg", ".svn", ".sl", ".worktrees"];

fn append_hard_excludes(args: &mut Vec<String>, path: &Path) {
    for dir in VCS_DIRS {
        if !path_contains_component(path, dir) {
            args.push(format!("--glob=!**/{dir}/**"));
        }
    }
}

fn path_contains_component(path: &Path, needle: &str) -> bool {
    let needle = std::ffi::OsStr::new(needle);
    path.components()
        .any(|component| component.as_os_str() == needle)
}

fn is_noop_glob(glob: &str) -> bool {
    matches!(glob.trim(), "" | "*" | "**" | "**/*" | "./*" | "./**/*")
}

/// Run `rg <pattern> <path>` with the given options. `path` resolves
/// against `cwd` and defaults to it when empty. The child is killed on
/// timeout, and when the future is dropped.
pub async fn run(
    workspace: &dyn Workspace,
    pattern: &str,
    path: impl AsRef<Path>,
    cwd: &Path,
    opts: &Options,
) -> io::Result<Output> {
    let path: PathBuf = {
        let path = path.as_ref();
        if path.as_os_str().is_empty() {
            cwd.to_path_buf()
        } else if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        }
    };

    let mut args: Vec<String> = Vec::new();
    args.push("--max-columns=500".into());

    match opts.mode {
        Mode::Content => {
            if opts.line_numbers {
                args.push("--line-number".into());
            }
            if opts.before_context > 0 {
                args.push(format!("--before-context={}", opts.before_context));
            }
            if opts.after_context > 0 {
                args.push(format!("--after-context={}", opts.after_context));
            }
            if opts.context > 0 {
                args.push(format!("--context={}", opts.context));
            }
        }
        Mode::FilesWithMatches => args.push("--files-with-matches".into()),
        Mode::Count => args.push("--count".into()),
    }

    if opts.case_insensitive {
        args.push("--ignore-case".into());
    }
    if opts.multiline {
        args.push("--multiline".into());
        args.push("--multiline-dotall".into());
    }
    if opts.include_ignored {
        args.push("--no-ignore".into());
    }
    if let Some(g) = &opts.glob {
        if !is_noop_glob(g) {
            args.push(format!("--glob={g}"));
        }
    }
    if let Some(t) = &opts.file_type {
        args.push(format!("--type={t}"));
    }

    append_hard_excludes(&mut args, &path);
    args.push("--".into());
    args.push(pattern.to_string());
    args.push(path.to_string_lossy().into_owned());

    let mut spec = ProcessSpec::new("rg", cwd, ProcessKind::Task);
    spec.args = args;
    spec.sandbox = opts.sandbox.clone();
    let timeout = opts.timeout.unwrap_or(Duration::from_secs(30));
    let mut output = search(workspace, spec, opts.mode, opts.page, timeout).await?;
    if opts.sandbox.is_some() && !output.timed_out {
        skip_hidden_errors(&mut output);
    }
    Ok(output)
}

pub(crate) async fn search(
    workspace: &dyn Workspace,
    spec: ProcessSpec,
    mode: Mode,
    page: Page,
    timeout: Duration,
) -> io::Result<Output> {
    let mut total = 0;
    let task = run_task(
        workspace,
        spec,
        |pipe| collect(pipe, mode, page, &mut total),
        |pipe| async move { collect(pipe, Mode::Content, Page::default(), &mut 0).await },
    );
    match tokio::time::timeout(timeout, task).await {
        Ok(result) => {
            let (code, stdout, stderr) = result?;
            Ok(Output {
                stdout,
                stderr,
                total,
                exit_code: code.unwrap_or(-1),
                timed_out: false,
            })
        }
        Err(_) => Ok(Output {
            stdout: String::new(),
            stderr: format!("search timed out after {}s", timeout.as_secs()),
            total,
            exit_code: -1,
            timed_out: true,
        }),
    }
}

async fn collect(
    pipe: ProcessOutput,
    mode: Mode,
    page: Page,
    total: &mut usize,
) -> io::Result<String> {
    let mut lines = LossyLines::new(BufReader::new(pipe));
    let mut output = String::new();
    let mut index = 0;
    let mut truncated = false;
    while let Some(line) = lines.next_line().await? {
        let count = match mode {
            Mode::Count => line
                .rsplit(':')
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0),
            _ => 1,
        };
        *total = total.saturating_add(count);
        let selected =
            index >= page.offset && (page.limit == 0 || index - page.offset < page.limit);
        index += 1;
        if !selected || truncated {
            continue;
        }
        if output.len() + line.len() + 1 > MAX_OUTPUT_BYTES {
            output.push_str("[search output truncated]\n");
            truncated = true;
        } else {
            output.push_str(&line);
            output.push('\n');
        }
    }
    Ok(output)
}

/// Drop the errors `rg` reports for paths the sandbox hides, so a search
/// skips them quietly. When nothing else failed, the exit code becomes the
/// usual match (0) or no-match (1).
fn skip_hidden_errors(output: &mut Output) {
    let hidden = |line: &str| {
        line.ends_with("Permission denied (os error 13)")
            || line.ends_with("Operation not permitted (os error 1)")
    };
    if !output.stderr.lines().any(hidden) {
        return;
    }
    let rest: Vec<&str> = output.stderr.lines().filter(|line| !hidden(line)).collect();
    let failed = !rest.is_empty();
    output.stderr = rest.join("\n");
    if output.exit_code == 2 && !failed {
        output.exit_code = if output.total == 0 { 1 } else { 0 };
    }
}

/// Whether ripgrep is installed.
pub fn rg_available() -> bool {
    std::process::Command::new("rg")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    async fn search(pattern: &str, path: &Path, opts: &Options) -> Output {
        run(
            &crate::workspace::LocalWorkspace::new(),
            pattern,
            path,
            path,
            opts,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn count_pages_keep_the_requested_lines_and_count_all_matches() {
        let pipe = Box::pin(&b"first:4\nsecond:2\nthird:3\n"[..]);
        let mut total = 0;
        let result = collect(
            pipe,
            Mode::Count,
            Page {
                offset: 1,
                limit: 1,
            },
            &mut total,
        )
        .await
        .unwrap();
        assert_eq!(result, "second:2\n");
        assert_eq!(total, 9);
    }

    #[tokio::test]
    async fn content_mode_finds_matches() {
        if !rg_available() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "alpha\nbeta\ngamma\n").unwrap();
        let opts = Options {
            line_numbers: true,
            ..Default::default()
        };
        let out = search("beta", tmp.path(), &opts).await;
        assert!(out.stdout.contains("beta"));
        assert_eq!(out.exit_code, 0);
        assert!(!out.timed_out);
    }

    #[tokio::test]
    async fn files_with_matches_lists_paths() {
        if !rg_available() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "alpha\n").unwrap();
        std::fs::write(tmp.path().join("b.txt"), "alpha\n").unwrap();
        std::fs::write(tmp.path().join("c.txt"), "beta\n").unwrap();
        let opts = Options {
            mode: Mode::FilesWithMatches,
            ..Default::default()
        };
        let out = search("alpha", tmp.path(), &opts).await;
        assert!(out.stdout.contains("a.txt"));
        assert!(out.stdout.contains("b.txt"));
        assert!(!out.stdout.contains("c.txt"));
    }

    #[tokio::test]
    async fn glob_filters_do_not_search_ignored_dirs_by_default() {
        if !rg_available() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join(".ignore"), "target/\n").unwrap();
        std::fs::create_dir(tmp.path().join("src")).unwrap();
        std::fs::create_dir(tmp.path().join("target")).unwrap();
        std::fs::write(tmp.path().join("src").join("a.txt"), "needle\n").unwrap();
        std::fs::write(tmp.path().join("src").join("a.rs"), "needle\n").unwrap();
        std::fs::write(tmp.path().join("target").join("generated.txt"), "needle\n").unwrap();
        std::fs::write(tmp.path().join("target").join("generated.rs"), "needle\n").unwrap();

        let broad = Options {
            mode: Mode::FilesWithMatches,
            glob: Some("*".into()),
            ..Default::default()
        };
        let rust = Options {
            mode: Mode::FilesWithMatches,
            glob: Some("*.rs".into()),
            ..Default::default()
        };

        let (first, second) = tokio::join!(
            search("needle", tmp.path(), &broad),
            search("needle", tmp.path(), &broad)
        );
        for out in [first, second] {
            assert!(out.stdout.contains("src/a.txt"), "stdout: {}", out.stdout);
            assert!(
                !out.stdout.contains("target/generated.txt"),
                "glob=* must not re-include ignored build output: {}",
                out.stdout
            );
            assert_eq!(out.exit_code, 0);
            assert!(!out.timed_out);
        }

        let out = search("needle", tmp.path(), &rust).await;
        assert!(out.stdout.contains("src/a.rs"), "stdout: {}", out.stdout);
        assert!(
            !out.stdout.contains("target/generated.rs"),
            "glob=*.rs must not search ignored build output: {}",
            out.stdout
        );
    }

    #[tokio::test]
    async fn include_ignored_searches_ignored_dirs() {
        if !rg_available() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join(".ignore"), "target/\n").unwrap();
        std::fs::create_dir(tmp.path().join("src")).unwrap();
        std::fs::create_dir(tmp.path().join("target")).unwrap();
        std::fs::write(tmp.path().join("src").join("a.txt"), "needle\n").unwrap();
        std::fs::write(tmp.path().join("target").join("generated.txt"), "needle\n").unwrap();
        let opts = Options {
            mode: Mode::FilesWithMatches,
            include_ignored: true,
            ..Default::default()
        };

        let out = search("needle", tmp.path(), &opts).await;
        assert!(out.stdout.contains("src/a.txt"), "stdout: {}", out.stdout);
        assert!(
            out.stdout.contains("target/generated.txt"),
            "include_ignored=true should search ignored output: {}",
            out.stdout
        );
        assert_eq!(out.exit_code, 0);
        assert!(!out.timed_out);
    }

    #[tokio::test]
    async fn explicit_path_inside_hard_excluded_dir_is_searchable() {
        if !rg_available() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join(".worktrees/session/src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), "needle\n").unwrap();

        let out = search("needle", &src, &Options::default()).await;
        assert!(out.stdout.contains("needle"), "stdout: {}", out.stdout);
        assert_eq!(out.exit_code, 0);
        assert!(!out.timed_out);
    }

    #[tokio::test]
    async fn no_match_exit_code_is_one() {
        if !rg_available() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "alpha\n").unwrap();
        let out = search("zzznomatch", tmp.path(), &Options::default()).await;
        assert_eq!(out.exit_code, 1);
    }

    #[tokio::test]
    async fn relative_search_path_uses_explicit_runtime_cwd() {
        if !rg_available() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("runtime.txt"), "cwd needle\n").unwrap();

        let output = run(
            &crate::workspace::LocalWorkspace::new(),
            "cwd needle",
            ".",
            tmp.path(),
            &Options::default(),
        )
        .await
        .unwrap();
        assert!(output.stdout.contains("runtime.txt"), "{}", output.stdout);
    }
}
