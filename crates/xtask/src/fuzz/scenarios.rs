//! Session turns that run random inputs through `fuzz_tool explore`, which
//! saves one input per failure and steps over the ones already saved.

use super::build::Project;
use super::process::{Output, OutputMode, Termination};
use super::{FuzzData, INPUT_TIMEOUT};
use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use serde_json::Value;
use smelt_test_support::checks::Count;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

/// Time a worker gets to replay the saved failures before its turn starts.
const STARTUP: Duration = Duration::from_secs(120);

/// A line `fuzz_tool explore` prints.
#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event {
    Failure {
        fingerprint: String,
        artifact: PathBuf,
    },
    Done {
        runs: u64,
        known: BTreeSet<String>,
        checks: BTreeMap<String, Count>,
    },
}

/// What the workers of one turn found.
#[derive(Default)]
pub(super) struct Turn {
    pub runs: u64,
    /// Failures no saved input showed, with the input that shows each.
    pub failures: BTreeMap<String, PathBuf>,
    /// Failures of the inputs that were saved when a worker started.
    pub known: BTreeSet<String>,
    pub checks: BTreeMap<String, Count>,
    /// Why workers ended before their time.
    pub errors: Vec<anyhow::Error>,
}

impl Turn {
    /// Adds what a worker printed. Fails unless that ends with its result, so
    /// one that stopped reporting does not pass for one that found nothing.
    fn add(&mut self, output: &str) -> Result<()> {
        let mut done = false;
        for line in output.lines() {
            // Targets can print too, so other lines are not events.
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if value.get("event").is_none() {
                continue;
            }
            match serde_json::from_value(value).with_context(|| format!("read event {line}"))? {
                Event::Failure {
                    fingerprint,
                    artifact,
                } => {
                    self.failures.insert(fingerprint, artifact);
                }
                Event::Done {
                    runs,
                    known,
                    checks,
                } => {
                    done = true;
                    self.runs += runs;
                    self.known.extend(known);
                    for (check, count) in checks {
                        *self.checks.entry(check).or_default() += count;
                    }
                }
            }
        }
        anyhow::ensure!(done, "explore: a worker ended without its result");
        Ok(())
    }
}

/// Runs `workers` explorers of `target` for `duration`. An explorer that dies
/// or hangs leaves the input it was running with the saved ones.
pub(super) fn turn(
    project: &Project,
    data: &FuzzData,
    target: &str,
    workers: usize,
    duration: Duration,
) -> Result<Turn> {
    let scratch = data.scratch()?;
    let scratch = |worker: usize| scratch.path().join(worker.to_string());
    let outputs: Vec<Result<Output>> = thread::scope(|scope| {
        let workers: Vec<_> = (0..workers)
            .map(|worker| {
                let scratch = scratch(worker);
                scope.spawn(move || explore(project, data, target, duration, &scratch))
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("explorer thread panicked"))
            .collect()
    });
    project.runner.check_cancelled()?;
    let mut turn = Turn::default();
    for (worker, output) in outputs.into_iter().enumerate() {
        let ended = output.and_then(|output| {
            let complete = output
                .stdout
                .complete()
                .and_then(|bytes| turn.add(&String::from_utf8_lossy(&bytes)));
            if output.termination.success() {
                return complete;
            }
            output.print_diagnostics();
            Err(keep_input(project, data, target, &output, &scratch(worker)))
        });
        turn.errors.extend(ended.err());
    }
    Ok(turn)
}

fn explore(
    project: &Project,
    data: &FuzzData,
    target: &str,
    duration: Duration,
    scratch: &Path,
) -> Result<Output> {
    std::fs::create_dir_all(scratch)?;
    let mut command = Command::new(project.tool()?);
    command
        .args(["explore", target])
        .arg(random_seed().to_string())
        .arg(duration.as_secs().to_string())
        .arg(data.artifacts(target))
        .arg(scratch.join("current"))
        .env("TMPDIR", scratch)
        .current_dir(&project.root);
    let watchdog = STARTUP + duration + INPUT_TIMEOUT;
    project
        .runner
        .run(command, Some(watchdog), OutputMode::Capture)
}

/// Saves the input an explorer was running when it died or hung, and says how
/// it ended.
fn keep_input(
    project: &Project,
    data: &FuzzData,
    target: &str,
    output: &Output,
    scratch: &Path,
) -> anyhow::Error {
    let kind = match output.termination {
        Termination::TimedOut => "timeout",
        Termination::Interrupted(_) | Termination::Exited(_) => "crash",
    };
    let keep = || -> Result<PathBuf> {
        let current = scratch.join("current");
        let input = std::fs::read(&current).context("before any input ran")?;
        let mut hash = super::HASH_START;
        super::hash_bytes(&mut hash, &input);
        let artifact = data.artifacts(target).join(format!("{kind}-{hash:016x}"));
        super::copy_noclobber(&current, &artifact, &project.runner)?;
        Ok(artifact)
    };
    match keep() {
        Ok(artifact) => anyhow!(
            "explore: {}; the input it ran is {}",
            output.termination,
            artifact.display()
        ),
        Err(error) => error.context(format!("explore: {}", output.termination)),
    }
}

/// A new seed for every worker, so no two explore the same inputs.
fn random_seed() -> u64 {
    use std::hash::{BuildHasher, RandomState};
    RandomState::new().hash_one(std::process::id())
}
