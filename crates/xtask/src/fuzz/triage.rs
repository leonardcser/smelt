//! `cargo xtask fuzz triage <target> <artifact>` - turn a libFuzzer artifact into
//! a minimal JSON regression seed with the same failure identity.
//!
//! Every target's input is serde-serializable, so triage is the same for all of
//! them: decode the artifact to JSON, replay it to learn its fingerprint, shrink
//! it structurally, and replay the result in a fresh process to confirm the
//! fingerprint survived.

use super::build::Project;
use super::process::{Output, OutputMode, Termination};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub(super) struct Options {
    target: String,
    artifact: PathBuf,
    timeout: Duration,
}

impl Options {
    pub(super) fn read(matches: &smelt_cli::Matches) -> Self {
        Self {
            target: super::required(matches, "target"),
            artifact: matches.path("artifact").expect("`artifact` is required"),
            timeout: super::seconds(matches, "timeout"),
        }
    }
}

pub(super) fn command() -> smelt_cli::Command {
    smelt_cli::Command::new("triage")
        .about("Decode and minimize a crash into a JSON regression seed")
        .operand(smelt_cli::Operand::new("target", "TARGET").required())
        .operand(
            smelt_cli::Operand::new("artifact", "ARTIFACT")
                .required()
                .path(),
        )
        .flag(
            super::seconds_flag("timeout", "300")
                .help("Watchdog for each decode, shrink, or replay step, excluding builds"),
        )
}

pub fn run(project: &Project, options: Options) -> Result<()> {
    let target = project.select(vec![options.target])?.remove(0);
    let artifact = options
        .artifact
        .canonicalize()
        .context("locate crash artifact")?;
    if !artifact.is_file() {
        bail!("artifact is not a regular file: {}", artifact.display());
    }
    project.build_tool()?;
    let tool = Tool {
        project,
        target: &target,
        timeout: options.timeout,
    };

    // A failed or interrupted retry must not replace a verified reproducer.
    let staging = tempfile::Builder::new()
        .prefix(".triage-")
        .tempdir_in(artifact.parent().context("artifact has no parent")?)?;
    let decoded = staging.path().join("decoded.json");
    let output = tool.run(
        &["decode".as_ref(), artifact.as_os_str()],
        "decode artifact",
    )?;
    let output = output.success("decode artifact")?;
    std::fs::write(&decoded, output.stdout.complete()?)
        .with_context(|| format!("write {}", decoded.display()))?;

    // Timeouts and sanitizer-only failures still need a readable case.
    let decoded_path = with_suffix(&artifact, ".json");
    super::copy_noclobber(&decoded, &decoded_path, &project.runner)?;
    eprintln!("decoded: {}", decoded_path.display());

    let fingerprint = tool.fingerprint(&decoded).with_context(|| {
        format!(
            "decoded input does not fail in-process with a fingerprint; the failure may need the \
             sanitizer build or depend on timing. Reproduce it with the fuzz binary: \
             {} -runs=1 {}",
            project
                .build_dir("address")
                .join(project.host().unwrap_or("<host>"))
                .join("release")
                .join(&target)
                .display(),
            artifact.display()
        )
    })?;

    let minimized = staging.path().join("minimized.json");
    tool.run(
        &[
            "shrink".as_ref(),
            decoded.as_os_str(),
            minimized.as_os_str(),
        ],
        "shrink input",
    )?
    .success("shrink input")?;
    let shrunk = tool.fingerprint(&minimized)?;
    if shrunk != fingerprint {
        bail!(
            "shrinking changed the failure identity\noriginal:  {fingerprint}\nminimized: {shrunk}"
        );
    }

    let minimized_path = with_suffix(&artifact, ".min.json");
    super::copy_noclobber(&minimized, &minimized_path, &project.runner)?;
    eprintln!("fingerprint: {fingerprint}");
    eprintln!("minimized: {}", minimized_path.display());
    eprintln!("after the fix, commit it as fuzz/seeds/{target}/<bug-slug>.json");
    Ok(())
}

struct Tool<'a> {
    project: &'a Project,
    target: &'a str,
    timeout: Duration,
}

impl Tool<'_> {
    fn run(&self, args: &[&std::ffi::OsStr], label: &str) -> Result<Output> {
        let (subcommand, rest) = args.split_first().expect("a fuzz_tool subcommand");
        let mut command = Command::new(self.project.tool()?);
        command
            .arg(subcommand)
            .arg(self.target)
            .args(rest)
            .current_dir(&self.project.root);
        let output = self
            .project
            .runner
            .run(command, Some(self.timeout), OutputMode::Capture)?;
        if matches!(output.termination, Termination::TimedOut) {
            output.print_diagnostics();
            bail!(
                "{label} exceeded {}s; a hang cannot be shrunk in-process",
                self.timeout.as_secs()
            );
        }
        Ok(output)
    }

    /// Replay `case` in a fresh process and return its failure fingerprint.
    fn fingerprint(&self, case: &Path) -> Result<String> {
        let output = self.run(&["replay".as_ref(), case.as_os_str()], "replay input")?;
        if output.termination.success() {
            bail!("{} passes when replayed", case.display());
        }
        fingerprint(&String::from_utf8_lossy(&output.stderr.complete()?)).with_context(|| {
            output.print_diagnostics();
            "failing replay printed no fingerprint"
        })
    }
}

fn fingerprint(stderr: &str) -> Option<String> {
    stderr
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("fingerprint: "))
        .map(str::to_string)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_is_the_last_reported_identity() {
        assert_eq!(
            fingerprint("noise\nfingerprint: a.rs:1:2: first\nfingerprint: a.rs:3:4: last\n"),
            Some("a.rs:3:4: last".into())
        );
        assert_eq!(fingerprint("thread panicked\n"), None);
    }
}
