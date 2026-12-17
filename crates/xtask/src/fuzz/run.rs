//! `cargo xtask fuzz run <target> [--fork N] [--cmin]` - fuzz a single target.
//!
//! Builds once, then runs the target directly with the operational flags:
//!   - preflight corpus replay without `-fork`, so stale corpus crashes fail
//!     before libFuzzer's fork-mode merge can keep going after writing artifacts.
//!   - `-ignore_crashes=0`, `-ignore_ooms=0`, and `-ignore_timeouts=0` so
//!     the first new fork-worker hard failure drops an artifact and exits.
//!   - `-fork=N` for parallel workers (default 1).
//!   - `-dict=fuzz/dicts/<target>.dict` when that dictionary exists.
//!   - optional `--cmin` minimizes an independently replayed corpus snapshot.
//!
//! No time budget - runs until crash or Ctrl-C. To bound a run, pass
//! `-max_total_time=<secs>` after the target. Only numeric tuning flags pass through.

use super::build::{path_arg, Project};
use super::process::OutputMode;
use super::{copy_noclobber, files_equal, input_files, snapshot_corpus, FuzzData};
use anyhow::{bail, Context, Result};
use smelt_cli::{Flag, Matches, Operand};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const MAINTENANCE_TIMEOUT: Duration = Duration::from_secs(300);
/// Floor for replaying a small corpus of slow, structured inputs.
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(1800);
const FAIL_FAST: [&str; 3] = ["-ignore_crashes=0", "-ignore_ooms=0", "-ignore_timeouts=0"];

pub(super) struct Options {
    target: String,
    fork: i32,
    cmin: bool,
    sanitizer: String,
    extra: Vec<String>,
}

impl Options {
    pub(super) fn read(matches: &Matches) -> Self {
        Self {
            target: super::required(matches, "target"),
            fork: matches.get("fork").expect("`--fork` has a default"),
            cmin: matches.flag("cmin"),
            sanitizer: super::required(matches, "sanitizer"),
            extra: matches.values("extra"),
        }
    }
}

pub(super) fn command() -> smelt_cli::Command {
    smelt_cli::Command::new("run")
        .about("Fuzz until crash, OOM, timeout, or cancellation")
        .operand(Operand::new("target", "TARGET").required())
        .flag(
            Flag::new("fork")
                .value("FORK")
                .check(workers)
                .default_value("1")
                .help("Parallel worker count"),
        )
        .flag(Flag::new("cmin").help("Minimize a corpus snapshot before fuzzing"))
        .flag(super::sanitizer())
        .operand(
            Operand::new("extra", "-flag=value")
                .trailing()
                .check(tuning_flag)
                .help("Trailing libFuzzer options; place wrapper options before these"),
        )
}

pub(super) fn workers(value: &str) -> Result<(), String> {
    match value.parse::<i32>() {
        Ok(count) if count >= 1 => Ok(()),
        Ok(_) => Err("expected at least 1 worker".into()),
        Err(error) => Err(error.to_string()),
    }
}

fn tuning_flag(arg: &str) -> Result<(), String> {
    let Some((flag, value)) = arg.split_once('=') else {
        return Err(format!("expected a libFuzzer -flag=value, got `{arg}`"));
    };
    // Fork workers receive an unquoted shell command. Accept only numeric
    // tuning options, never arbitrary strings, modes, exit codes or paths.
    let valid = match flag {
        "-runs" => value.parse::<i32>().is_ok_and(|n| n >= -1),
        "-seed" => value.parse::<u32>().is_ok(),
        "-mutate_depth" | "-timeout" | "-max_total_time" => {
            value.parse::<i32>().is_ok_and(|n| n > 0)
        }
        "-max_len"
        | "-len_control"
        | "-rss_limit_mb"
        | "-malloc_limit_mb"
        | "-reload"
        | "-report_slow_units"
        | "-verbosity"
        | "-print_funcs"
        | "-entropic_feature_frequency_threshold"
        | "-entropic_number_of_rarest_features" => value.parse::<i32>().is_ok_and(|n| n >= 0),
        "-cross_over"
        | "-cross_over_uniform_dist"
        | "-reduce_inputs"
        | "-keep_seed"
        | "-shuffle"
        | "-prefer_small"
        | "-only_ascii"
        | "-use_counters"
        | "-use_memmem"
        | "-use_value_profile"
        | "-use_cmp"
        | "-entropic"
        | "-entropic_scale_per_exec_time"
        | "-fork_corpus_groups"
        | "-print_pcs"
        | "-print_final_stats"
        | "-print_corpus_stats"
        | "-print_coverage"
        | "-print_full_coverage" => matches!(value, "0" | "1"),
        _ => {
            return Err(format!(
                "unsupported libFuzzer tuning flag `{flag}`; use --fork for parallelism"
            ))
        }
    };
    if !valid {
        return Err(format!("invalid value for libFuzzer tuning flag `{arg}`"));
    }
    Ok(())
}

pub fn run(project: &Project, options: Options) -> Result<()> {
    let Options {
        target,
        fork,
        cmin,
        sanitizer,
        extra,
    } = options;
    let target = project.select(vec![target])?.remove(0);
    let data = FuzzData::for_repo(project)?;
    data.prepare_target(&target)?;
    project.build_targets(std::slice::from_ref(&target), &sanitizer)?;
    let worker = prepare(project, &data, &target, &sanitizer, cmin)?;
    preflight(project, &data, &target, &worker.corpus, worker.replay)?;
    println!(">>> fuzz {target} (fork={fork}, sanitizer={sanitizer})");
    let mut command = worker.command;
    command.arg(format!("-fork={fork}")).args(extra);
    project
        .runner
        .run(command, None, OutputMode::Inherit)?
        .success(&format!(
            "fuzz {target}; triage the artifact in {}",
            data.artifacts(&target).display()
        ))?;
    Ok(())
}

/// Keep the private directory and its path aliases alive for both commands.
pub(super) struct Worker {
    _scratch: tempfile::TempDir,
    pub corpus: PathBuf,
    pub replay: Command,
    pub command: Command,
}

pub(super) fn prepare(
    project: &Project,
    data: &FuzzData,
    target: &str,
    sanitizer: &str,
    cmin: bool,
) -> Result<Worker> {
    let scratch = data.scratch()?;
    // libFuzzer passes its argv to a shell without quoting. Use private
    // aliases for paths that cannot be passed literally, never copied data.
    let worker_path = |path: PathBuf, name: &str| -> Result<PathBuf> {
        if super::ensure_shell_safe(&path).is_ok() {
            return Ok(path);
        }
        let alias = scratch.path().join(name);
        super::ensure_shell_safe(&alias)?;
        std::os::unix::fs::symlink(path, &alias)?;
        Ok(alias)
    };
    let binary = worker_path(
        project.binary(sanitizer, "release", target)?,
        &format!("worker-{target}"),
    )?;
    let worker_data = FuzzData {
        root: worker_path(data.root.clone(), "data")?,
    };
    let corpus = worker_data.corpus(target);
    let fuzzer = || -> Result<Command> {
        let mut command = project.target_command(target, sanitizer, &worker_data, &binary)?;
        command
            .env("TMPDIR", scratch.path())
            .arg(format!("-timeout={}", super::INPUT_TIMEOUT.as_secs()));
        Ok(command)
    };
    if cmin {
        minimize_corpus(project, &worker_data, target, &fuzzer)?;
    }
    let replay = fuzzer()?;
    let mut command = fuzzer()?;
    command.arg(&corpus).args(FAIL_FAST);
    let dict = project
        .root
        .join("fuzz/dicts")
        .join(format!("{target}.dict"));
    if dict.is_file() {
        command.arg(path_arg("-dict=", &worker_path(dict, "tokens.dict")?));
    }
    Ok(Worker {
        _scratch: scratch,
        corpus,
        replay,
        command,
    })
}

/// Replay limit that grows with the corpus by the per-input allowance.
pub(super) fn replay_timeout(floor: Duration, inputs: usize) -> Duration {
    let inputs = u32::try_from(inputs).unwrap_or(u32::MAX);
    floor.max(super::REPLAY_PER_INPUT.saturating_mul(inputs))
}

pub(super) fn prepare_replay(command: &mut Command, corpus: &Path) -> Result<Duration> {
    command.arg(corpus).arg("-runs=0").args(FAIL_FAST);
    Ok(replay_timeout(
        PREFLIGHT_TIMEOUT,
        input_files(corpus)?.len(),
    ))
}

fn preflight(
    project: &Project,
    data: &FuzzData,
    target: &str,
    corpus: &Path,
    mut command: Command,
) -> Result<()> {
    println!("xtask fuzz: preflight corpus {target}");
    let timeout = prepare_replay(&mut command, corpus)?;
    project
        .runner
        .run(command, Some(timeout), OutputMode::Inherit)?
        .success(&format!(
            "{target} corpus preflight; inspect {}",
            data.artifacts(target).display()
        ))?;
    Ok(())
}

fn minimize_corpus(
    project: &Project,
    data: &FuzzData,
    target: &str,
    fuzzer: &impl Fn() -> Result<Command>,
) -> Result<()> {
    let corpus = data.corpus(target);
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(data.root.join(format!(".{target}.cmin.lock")))?;
    lock.try_lock()
        .context("corpus minimization already running or lock unavailable")?;
    let temporary = tempfile::Builder::new()
        .prefix(".cmin-")
        .tempdir_in(&data.root)?;
    let snapshot = temporary.path().join("inputs");
    let minimized = temporary.path().join("minimized");
    std::fs::create_dir(&snapshot)?;
    std::fs::create_dir(&minimized)?;
    let originals = snapshot_corpus(&corpus, &snapshot, &project.runner)?;
    // libFuzzer's merge mode can skip crashing inputs. Replay exactly the snapshot
    // being minimized before allowing it to remove anything from the live corpus.
    preflight(project, data, target, &snapshot, fuzzer()?)?;
    println!(">>> cmin {target}");
    let mut command = fuzzer()?;
    command
        .arg("-merge=1")
        .arg(&minimized)
        .arg(&snapshot)
        .arg(path_arg(
            "-merge_control_file=",
            &temporary.path().join("merge-control"),
        ));
    project
        .runner
        .run(
            command,
            Some(replay_timeout(MAINTENANCE_TIMEOUT, originals.len())),
            OutputMode::Inherit,
        )?
        .success("minimize corpus")?;
    let selected = input_files(&minimized)?;
    if selected.is_empty() {
        bail!("corpus minimizer produced no inputs; leaving the live corpus unchanged");
    }
    let mut published = HashSet::new();
    // Publish every selected input before pruning. Interruption or a copy failure
    // can leave extra inputs, but can never remove the only copy of selected coverage.
    for source in selected {
        project.runner.check_cancelled()?;
        let destination = corpus.join(source.strip_prefix(&minimized)?);
        copy_noclobber(&source, &destination, &project.runner)?;
        published.insert(destination);
    }
    for input in originals {
        project.runner.check_cancelled()?;
        if !published.contains(&input.live)
            && files_equal(&input.copied, &input.live, &project.runner)?
        {
            std::fs::remove_file(&input.live)
                .with_context(|| format!("prune {}", input.live.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{Cli, FuzzCommand};
    use super::*;

    fn parse(args: Vec<String>) -> Result<Options> {
        let cli = Cli::parse(std::iter::once("run".to_string()).chain(args))?;
        let FuzzCommand::Run(options) = cli.command else {
            unreachable!()
        };
        Ok(options)
    }

    #[test]
    fn replay_timeout_grows_with_the_corpus() {
        for floor in [MAINTENANCE_TIMEOUT, PREFLIGHT_TIMEOUT] {
            assert_eq!(replay_timeout(floor, 0), floor);
            assert_eq!(replay_timeout(floor, 10), floor);
        }
        assert_eq!(
            replay_timeout(PREFLIGHT_TIMEOUT, 1111),
            Duration::from_secs(6666)
        );
        assert_eq!(
            replay_timeout(PREFLIGHT_TIMEOUT, usize::MAX),
            super::super::REPLAY_PER_INPUT.saturating_mul(u32::MAX)
        );
    }

    #[test]
    fn rejects_zero_forks_and_supervised_flags() {
        for flags in [
            vec!["--fork", "0"],
            vec!["--fork", "-1"],
            vec!["--fork", "4294967295"],
            vec!["-fork=0"],
            vec!["-ignore_crashes=1"],
            vec!["-timeout_exitcode=0"],
            vec!["-seed=1;echo"],
            vec!["-max_total_time=1 -help=1"],
            vec!["-unknown=1"],
            vec!["-dict=other.dict"],
            vec!["--", "-artifact_prefix=/tmp/"],
            vec!["other-corpus"],
            vec!["--sanitizer", "bogus"],
        ] {
            let args = std::iter::once("text_ops")
                .chain(flags)
                .map(str::to_string)
                .collect();
            assert!(parse(args).is_err());
        }
    }

    #[test]
    fn passes_tuning_flags_through() {
        let options = parse(
            [
                "text_ops",
                "--fork",
                "2",
                "--sanitizer",
                "none",
                "--",
                "-max_total_time=10",
                "-use_value_profile=1",
            ]
            .map(str::to_string)
            .to_vec(),
        )
        .unwrap();
        assert_eq!(options.fork, 2);
        assert_eq!(options.sanitizer, "none");
        assert_eq!(
            options.extra,
            ["-max_total_time=10", "-use_value_profile=1"]
        );
    }
}
