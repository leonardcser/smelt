//! Cargo-aware paths shared by builds, replay, triage, and coverage.

use super::process::{self, OutputMode, Termination, QUERY_TIMEOUT};
use super::{ensure_shell_safe, metadata_target_is_fuzz_bin, FuzzData};
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

pub(super) struct Project {
    pub root: PathBuf,
    /// Sorted fuzz target names: the `fuzz/fuzz_targets/*.rs` binaries.
    pub targets: Vec<String>,
    /// The targets sessions explore with random scenarios.
    scenario_targets: Vec<String>,
    target_dir: PathBuf,
    host: OnceLock<String>,
    pub runner: process::Runner,
    build_timeout: Duration,
}

impl Project {
    pub fn load(root: PathBuf, build_timeout: Duration) -> Result<Self> {
        let runner = process::Runner::new()?;
        let mut command = Command::new("cargo");
        command
            .args([
                "metadata",
                "--format-version",
                "1",
                "--no-deps",
                "--manifest-path",
            ])
            .arg(root.join("fuzz/Cargo.toml"))
            .current_dir(&root);
        // Resolve a relative override before changing the child's working directory.
        if let Some(path) = std::env::var_os("CARGO_TARGET_DIR") {
            command.env("CARGO_TARGET_DIR", std::env::current_dir()?.join(path));
        }
        let output = runner
            .run(command, Some(QUERY_TIMEOUT), OutputMode::Capture)?
            .success("read fuzz Cargo metadata")?;
        let metadata: Value = serde_json::from_slice(&output.stdout.complete()?)
            .context("parse fuzz Cargo metadata")?;
        Self::from_metadata(root, &metadata, runner, build_timeout)
    }

    fn from_metadata(
        root: PathBuf,
        metadata: &Value,
        runner: process::Runner,
        build_timeout: Duration,
    ) -> Result<Self> {
        let package = metadata["packages"]
            .as_array()
            .and_then(|packages| {
                packages
                    .iter()
                    .find(|package| package["name"] == "smelt-fuzz")
            })
            .context("Cargo metadata missing smelt-fuzz package")?;
        let targets = package["targets"]
            .as_array()
            .context("Cargo metadata missing fuzz targets")?;
        let mut names = targets
            .iter()
            .filter(|target| metadata_target_is_fuzz_bin(target))
            .map(|target| {
                target["name"]
                    .as_str()
                    .map(str::to_string)
                    .context("fuzz target missing name")
            })
            .collect::<Result<Vec<_>>>()?;
        names.sort_unstable();
        if names.is_empty() {
            bail!("fuzz/Cargo.toml declares no fuzz targets");
        }
        let scenario_targets: Vec<String> = match &package["metadata"]["scenario-targets"] {
            Value::Null => Vec::new(),
            declared => serde_json::from_value(declared.clone())
                .context("parse scenario-targets in fuzz/Cargo.toml")?,
        };
        if let Some(unknown) = scenario_targets.iter().find(|name| !names.contains(name)) {
            bail!("scenario-targets in fuzz/Cargo.toml names unknown target `{unknown}`");
        }
        let target_dir = PathBuf::from(
            metadata["target_directory"]
                .as_str()
                .context("Cargo metadata missing target_directory")?,
        );
        if !target_dir.is_absolute() {
            bail!(
                "Cargo metadata returned a relative target directory: {}",
                target_dir.display()
            );
        }
        for name in &names {
            ensure_shell_safe(Path::new(name))?;
        }
        Ok(Self {
            root,
            targets: names,
            scenario_targets,
            target_dir,
            host: OnceLock::new(),
            runner,
            build_timeout,
        })
    }

    /// Validate target names; none selects every target.
    pub fn select(&self, names: Vec<String>) -> Result<Vec<String>> {
        if names.is_empty() {
            return Ok(self.targets.clone());
        }
        let mut selected = Vec::new();
        for name in names {
            if !self.targets.contains(&name) {
                bail!(
                    "unknown fuzz target `{name}`. Known: {}",
                    self.targets.join(", ")
                );
            }
            if !selected.contains(&name) {
                selected.push(name);
            }
        }
        Ok(selected)
    }

    pub fn runs_scenarios(&self, target: &str) -> bool {
        self.scenario_targets.iter().any(|name| name == target)
    }

    pub fn host(&self) -> Result<&str> {
        if self.host.get().is_none() {
            let mut command = Command::new("rustc");
            command.args(["+nightly", "-vV"]).current_dir(&self.root);
            let output = self
                .runner
                .run(command, Some(QUERY_TIMEOUT), OutputMode::Capture)?
                .success("query nightly host")?;
            let text = String::from_utf8(output.stdout.complete()?)?;
            let host = text
                .lines()
                .find_map(|line| line.strip_prefix("host: "))
                .filter(|host| !host.is_empty())
                .context("rustc did not report its host triple")?;
            let _ = self.host.set(host.to_string());
        }
        Ok(self.host.get().expect("host initialized"))
    }

    pub fn build_dir(&self, mode: &str) -> PathBuf {
        self.target_dir.join("smelt-fuzz").join(mode)
    }

    pub(super) fn binary(&self, mode: &str, profile: &str, name: &str) -> Result<PathBuf> {
        Ok(self
            .build_dir(mode)
            .join(self.host()?)
            .join(profile)
            .join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
    }

    /// `fuzz_tool`, which decodes, replays, shrinks and explores inputs of
    /// every target.
    pub fn tool(&self) -> Result<PathBuf> {
        self.binary("tools", "release", "fuzz_tool")
    }

    /// Cargo building optimized fuzz code. cargo-fuzz only offers the `release`
    /// profile, whose stripping and LTO would hide symbols and slow rebuilds. It
    /// also turns debug assertions on; replays need them to fail the same way.
    fn release_cargo(&self) -> Command {
        let mut command = Command::new("cargo");
        command
            .current_dir(&self.root)
            .env("CARGO_PROFILE_RELEASE_DEBUG", "1")
            .env("CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS", "true")
            .env("CARGO_PROFILE_RELEASE_STRIP", "none")
            .env("CARGO_PROFILE_RELEASE_LTO", "false");
        command
    }

    pub fn build_tool(&self) -> Result<()> {
        let mut command = self.release_cargo();
        command
            .args(["build", "--package", "smelt-fuzz"])
            .args([
                "--release",
                "--bin",
                "fuzz_tool",
                "--features",
                "scenario-tools",
                "--target",
                self.host()?,
                "--target-dir",
            ])
            .arg(self.build_dir("tools"));
        self.run_build(command, "build fuzz_tool")
    }

    pub fn cargo_fuzz(&self, subcommand: &str, sanitizer: &str) -> Result<Command> {
        let mut command = self.release_cargo();
        command
            .args(["+nightly", "fuzz", subcommand, "--fuzz-dir"])
            .arg(self.root.join("fuzz"))
            .args([
                "--target",
                self.host()?,
                "--sanitizer",
                sanitizer,
                "--target-dir",
            ])
            .arg(self.build_dir(if subcommand == "coverage" {
                "coverage"
            } else {
                sanitizer
            }));
        Ok(command)
    }

    pub fn build_targets(&self, targets: &[String], sanitizer: &str) -> Result<()> {
        if targets.len() == self.targets.len() {
            let command = self.cargo_fuzz("build", sanitizer)?;
            self.run_build(command, "build all fuzz targets")?;
        } else {
            for target in targets {
                let mut command = self.cargo_fuzz("build", sanitizer)?;
                command.arg(target);
                self.run_build(command, &format!("build {target}"))?;
            }
        }
        Ok(())
    }

    pub(super) fn run_build(&self, command: Command, label: &str) -> Result<()> {
        let output = self
            .runner
            .run(command, Some(self.build_timeout), OutputMode::Inherit)?;
        let timed_out = matches!(output.termination, Termination::TimedOut);
        let result = output.success(label).map(|_| ());
        if timed_out {
            result.with_context(|| {
                format!(
                    "{}s build watchdog expired; increase --build-timeout SECONDS for a cold build",
                    self.build_timeout.as_secs()
                )
            })
        } else {
            result
        }
    }

    pub fn target_command(
        &self,
        target: &str,
        sanitizer: &str,
        data: &FuzzData,
        binary: &Path,
    ) -> Result<Command> {
        if !binary.is_file() {
            bail!("built fuzz target not found: {}", binary.display());
        }
        let mut command = Command::new(binary);
        command.current_dir(&self.root).arg(path_arg(
            "-artifact_prefix=",
            &data.artifacts(target).join(""),
        ));
        let options = match sanitizer {
            "address" => Some(("ASAN_OPTIONS", "detect_odr_violation=0")),
            "thread" => Some(("TSAN_OPTIONS", "report_signal_unsafe=0")),
            _ => None,
        };
        if let Some((name, extra)) = options {
            let mut value = std::env::var_os(name).unwrap_or_default();
            if !value.is_empty() {
                value.push(":");
            }
            value.push(extra);
            command.env(name, value);
        }
        Ok(command)
    }

    pub fn coverage_binary(&self, target: &str) -> Result<PathBuf> {
        self.binary("coverage", "release", target)
    }

    pub fn llvm_cov(&self) -> Result<PathBuf> {
        let mut command = Command::new("rustc");
        command
            .args(["+nightly", "--print", "sysroot"])
            .current_dir(&self.root);
        let output = self
            .runner
            .run(command, Some(QUERY_TIMEOUT), OutputMode::Capture)?
            .success("query nightly sysroot")?;
        let sysroot = String::from_utf8(output.stdout.complete()?)?;
        let path = Path::new(sysroot.trim())
            .join("lib/rustlib")
            .join(self.host()?)
            .join("bin")
            .join(format!("llvm-cov{}", std::env::consts::EXE_SUFFIX));
        if !path.is_file() {
            bail!("nightly llvm-cov not found at {}; run: rustup component add llvm-tools-preview --toolchain nightly", path.display());
        }
        Ok(path)
    }
}

pub(super) fn path_arg(prefix: &str, path: &Path) -> OsString {
    let mut arg = OsString::from(prefix);
    arg.push(path);
    arg
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(target_dir: &Path, names: &[&str]) -> Value {
        serde_json::json!({
            "target_directory": target_dir,
            "packages": [{"name": "smelt-fuzz", "targets": names.iter().map(|name| {
                serde_json::json!({"name": name, "kind": ["bin"],
                    "src_path": format!("/repo/fuzz/fuzz_targets/{name}.rs")})
            }).chain([serde_json::json!({"name": "fuzz_tool", "kind": ["bin"],
                "src_path": "/repo/fuzz/src/bin/fuzz_tool.rs"})]).collect::<Vec<_>>()}]
        })
    }

    fn project(metadata: &Value, root: &Path) -> Result<Project> {
        Project::from_metadata(
            root.into(),
            metadata,
            process::Runner::new().unwrap(),
            Duration::from_secs(1800),
        )
    }

    #[test]
    fn targets_are_the_fuzz_target_binaries_and_build_modes_stay_apart() {
        let dir = tempfile::tempdir().unwrap();
        let configured = dir.path().join("custom-target");
        let project = project(
            &metadata(&configured, &["b_target", "a_target"]),
            dir.path(),
        )
        .unwrap();
        assert_eq!(project.targets, ["a_target", "b_target"]);
        project.host.set("test-host".into()).unwrap();
        assert_eq!(
            project.tool().unwrap(),
            configured
                .join("smelt-fuzz/tools/test-host/release")
                .join(format!("fuzz_tool{}", std::env::consts::EXE_SUFFIX))
        );
        assert_ne!(project.build_dir("none"), project.build_dir("address"));
        assert_ne!(project.build_dir("address"), project.build_dir("coverage"));
        assert_eq!(
            project
                .select(vec!["b_target".into(), "b_target".into()])
                .unwrap(),
            ["b_target"]
        );
        assert!(project.select(vec!["fuzz_tool".into()]).is_err());
        assert_eq!(project.select(Vec::new()).unwrap().len(), 2);
    }

    #[test]
    fn metadata_queries_do_not_need_shell_safe_directories() {
        let dir = tempfile::tempdir().unwrap();
        assert!(project(&metadata(&dir.path().join("a b"), &["t"]), dir.path()).is_ok());
    }
}
