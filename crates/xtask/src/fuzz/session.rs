//! Rotate targets through a shared worker budget, past the failures they find.
//!
//! Targets that drive the whole app explore random scenarios; the rest run
//! under libFuzzer. libFuzzer stops at its first failure and would stop at it
//! again, so a target it fails on explores scenarios for the rest of the
//! session. Corpora and artifacts stay in place.

use super::build::Project;
use super::process::{OutputMode, Termination};
use super::run::{prepare, prepare_replay, replay_timeout, workers};
use super::{input_files, scenarios, FuzzData, INPUT_TIMEOUT};
use anyhow::{bail, Context, Result};
use smelt_cli::{Flag, Matches};
use smelt_test_support::checks::Count;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

const SLICE_SECONDS: u64 = 300;
/// A turn lasts this many times its corpus replay, which libFuzzer repeats at
/// the start of every turn, so replay stays near a tenth of the turn.
const TURN_PER_STARTUP: u64 = 10;

pub(super) struct Options {
    targets: Vec<String>,
    sanitizer: String,
    cpus: usize,
    duration: Option<Duration>,
}

impl Options {
    pub(super) fn read(matches: &Matches) -> Self {
        Self {
            targets: matches.values("targets"),
            sanitizer: super::required(matches, "sanitizer"),
            cpus: matches.get("cpus").unwrap_or_else(|| {
                thread::available_parallelism().map_or(1, |n| n.get().div_ceil(2))
            }),
            duration: matches
                .value("duration")
                .map(|_| super::seconds(matches, "duration")),
        }
    }
}

pub(super) fn command() -> smelt_cli::Command {
    smelt_cli::Command::new("session")
        .about("Rotate selected targets (default: all) and collect the failures they find")
        .operand(super::targets())
        .flag(
            Flag::new("cpus")
                .value("N")
                .check(workers)
                .help("Total fuzz workers (default: half the available CPUs, rounded up)"),
        )
        .flag(
            Flag::new("duration")
                .value("SECONDS")
                .check(|s| super::parse_seconds(s).map(drop))
                .help("Wall time after building, including corpus replay (default: until stopped)"),
        )
        .flag(super::sanitizer())
}

struct Target {
    name: String,
    first: bool,
    engine: Engine,
    /// Seconds the target last took to replay its corpus.
    startup: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Engine {
    Scenarios,
    LibFuzzer,
}

struct Queue {
    pending: VecDeque<Target>,
    free: usize,
    found: BTreeMap<String, Found>,
}

/// What a session found out about a target.
#[derive(Default)]
struct Found {
    /// New failures, with the input that shows each when an explorer saved it.
    failures: BTreeMap<String, Option<PathBuf>>,
    /// Failures that inputs saved earlier still show.
    known: BTreeSet<String>,
    checks: BTreeMap<String, Count>,
}

impl Found {
    fn add(&mut self, turn: Found) {
        self.failures.extend(turn.failures);
        self.known.extend(turn.known);
        // What one turn finds is saved for the next.
        self.known
            .retain(|failure| !self.failures.contains_key(failure));
        for (check, count) in turn.checks {
            *self.checks.entry(check).or_default() += count;
        }
    }
}

/// How a target's turn went.
#[derive(Default)]
struct Turn {
    found: Found,
    /// Why the target could not go on.
    error: Option<anyhow::Error>,
}

impl Queue {
    fn take(&mut self) -> Option<(Target, usize)> {
        let target = self.pending.pop_front()?;
        let forks = self.free.div_ceil(self.pending.len() + 1);
        self.free -= forks;
        Some((target, forks))
    }
}

pub(super) fn run(project: &Project, options: Options) -> Result<()> {
    let targets = project.select(options.targets)?;
    let data = FuzzData::for_repo(project)?;
    let revision =
        super::git_text(project, &["rev-parse", "HEAD"]).unwrap_or_else(|_| "unknown".into());
    let (scenario_targets, fuzzed): (Vec<_>, Vec<_>) = targets
        .iter()
        .cloned()
        .partition(|target| project.runs_scenarios(target));
    project.build_targets(&fuzzed, &options.sanitizer)?;
    project.build_tool()?;
    let logs =
        data.root
            .join("sessions")
            .join(format!("{}-{}", super::stamp(), std::process::id()));
    std::fs::create_dir_all(&logs)?;
    let summary = format!(
        "HEAD {revision}, sanitizer {}, {} workers, duration {}, targets: {}",
        options.sanitizer,
        options.cpus,
        options
            .duration
            .map_or_else(|| "unlimited".into(), |d| format!("{}s", d.as_secs())),
        targets.join(", ")
    );
    std::fs::write(logs.join("session.txt"), format!("{summary}\n"))?;
    println!("session: {summary}\nfailure logs: {}", logs.display());

    let slots = options.cpus.min(targets.len());
    let waves = targets.len().div_ceil(slots) as u64;
    let seconds = options.duration.map_or(SLICE_SECONDS, |d| {
        d.as_secs().div_ceil(waves).min(SLICE_SECONDS)
    });
    let session = Session {
        project,
        data,
        logs,
        sanitizer: options.sanitizer,
        deadline: options.duration.map(|duration| Instant::now() + duration),
        seconds,
    };
    let queue = Mutex::new(Queue {
        pending: targets
            .into_iter()
            .map(|name| Target {
                engine: if scenario_targets.contains(&name) {
                    Engine::Scenarios
                } else {
                    Engine::LibFuzzer
                },
                name,
                first: true,
                startup: 0,
            })
            .collect(),
        free: options.cpus,
        found: BTreeMap::new(),
    });
    thread::scope(|scope| {
        for _ in 0..slots {
            scope.spawn(|| session.rotate(&queue));
        }
    });
    project.runner.check_cancelled()?;
    let queue = queue.into_inner().unwrap();
    let skipped: Vec<_> = queue
        .pending
        .iter()
        .filter(|t| t.first)
        .map(|t| t.name.as_str())
        .collect();
    if !skipped.is_empty() {
        eprintln!("session expired before running: {}", skipped.join(", "));
    }
    let report = report(&queue.found);
    print!("{report}");
    std::fs::write(
        session.logs.join("session.txt"),
        format!("{summary}\n{report}"),
    )?;
    let failed: Vec<_> = queue
        .found
        .iter()
        .filter(|(_, found)| !found.failures.is_empty())
        .map(|(name, _)| name.as_str())
        .collect();
    if !failed.is_empty() {
        bail!(
            "new failures: {}; inspect {}",
            failed.join(", "),
            session.logs.display()
        );
    }
    Ok(())
}

/// The failures of each target, and how often its checks compared something.
fn report(found: &BTreeMap<String, Found>) -> String {
    let mut lines = Vec::new();
    for (name, found) in found {
        let known = found.known.iter().map(|known| format!("known: {known}"));
        let new = found.failures.iter().map(|(failure, input)| match input {
            Some(input) => format!("new: {failure}\n  {}", input.display()),
            None => format!("new: {failure}"),
        });
        lines.extend(known.chain(new).map(|line| format!("{name}: {line}")));
    }
    for (name, found) in found {
        for (check, Count { compared, reached }) in &found.checks {
            let never = if *compared == 0 { "NEVER CHECKED " } else { "" };
            lines.push(format!("{name}: {never}{check}: {compared} of {reached}"));
        }
    }
    lines.into_iter().map(|line| line + "\n").collect()
}

struct Session<'a> {
    project: &'a Project,
    data: FuzzData,
    logs: PathBuf,
    sanitizer: String,
    deadline: Option<Instant>,
    seconds: u64,
}

impl Session<'_> {
    fn remaining(&self) -> Duration {
        self.deadline.map_or(Duration::MAX, |end| {
            end.saturating_duration_since(Instant::now())
        })
    }

    fn rotate(&self, queue: &Mutex<Queue>) {
        while !self.remaining().is_zero() && self.project.runner.check_cancelled().is_ok() {
            let Some((mut target, forks)) = queue.lock().unwrap().take() else {
                return;
            };
            let turn = match target.engine {
                Engine::Scenarios => {
                    self.explore(&mut target, forks)
                        .unwrap_or_else(|error| Turn {
                            error: Some(error),
                            ..Turn::default()
                        })
                }
                Engine::LibFuzzer => Turn {
                    error: self.fuzz(&mut target, forks).err(),
                    ..Turn::default()
                },
            };
            if self.project.runner.check_cancelled().is_err() {
                return;
            }
            let mut queue = queue.lock().unwrap();
            queue.free += forks;
            let found = queue.found.entry(target.name.clone()).or_default();
            found.add(turn.found);
            match turn.error {
                None => queue.pending.push_back(target),
                Some(error) => {
                    eprintln!("{}: {error:#}", target.name);
                    found.failures.insert(format!("{error:#}"), None);
                    // An explorer steps over failures, so only one that takes
                    // the process down or hangs it ends up here again.
                    if target.engine == Engine::LibFuzzer {
                        target.engine = Engine::Scenarios;
                        queue.pending.push_back(target);
                    }
                }
            }
        }
    }

    fn explore(&self, target: &mut Target, workers: usize) -> Result<Turn> {
        let name = &target.name;
        self.data.prepare_target(name)?;
        let seconds = self.seconds.min(self.remaining().as_secs().max(1));
        println!(">>> explore {name} ({workers} workers, {seconds}s)");
        let mut turn = scenarios::turn(
            self.project,
            &self.data,
            name,
            workers,
            Duration::from_secs(seconds),
        )?;
        println!(
            "{name}: {} scenarios, {} new failures, {} known",
            turn.runs,
            turn.failures.len(),
            turn.known.len()
        );
        target.first = false;
        let error = turn.errors.pop();
        let others = turn.errors.iter().map(|error| (format!("{error:#}"), None));
        let failures = turn
            .failures
            .into_iter()
            .map(|(fingerprint, artifact)| (fingerprint, Some(artifact)))
            .chain(others)
            .collect();
        Ok(Turn {
            found: Found {
                failures,
                known: turn.known,
                checks: turn.checks,
            },
            error,
        })
    }

    /// A turn can end before fuzzing starts if replay consumes the budget.
    fn fuzz(&self, target: &mut Target, forks: usize) -> Result<()> {
        let name = &target.name;
        if target.first {
            self.data.prepare_target(name)?;
        }
        let mut worker = prepare(self.project, &self.data, name, &self.sanitizer, false)?;
        if target.first {
            let timeout = prepare_replay(&mut worker.replay, &worker.corpus)?;
            let started = Instant::now();
            self.execute(name, "preflight", worker.replay, timeout)?;
            target.startup = started.elapsed().as_secs();
        }
        let remaining = self.remaining();
        if remaining.is_zero() {
            return Ok(());
        }
        target.first = false;
        let seconds = self
            .seconds
            .max(TURN_PER_STARTUP * target.startup)
            .min(remaining.as_secs().max(1));
        println!(">>> fuzz {name} (fork={forks}, {seconds}s)");
        worker
            .command
            .arg(format!("-fork={forks}"))
            .arg(format!("-max_total_time={seconds}"));
        // Fork mode replays the whole corpus before it fuzzes, and the replay
        // counts toward -max_total_time, so a large corpus overruns the turn.
        // libFuzzer checks for a hung input every half limit, so it reports
        // one within one and a half limits of the input starting.
        let replay = replay_timeout(Duration::ZERO, input_files(&worker.corpus)?.len());
        let log = self.execute(
            name,
            "fuzz",
            worker.command,
            Duration::from_secs(seconds) + replay + 2 * INPUT_TIMEOUT,
        )?;
        if let Some(startup) = first_job_seconds(&log) {
            target.startup = startup;
        }
        Ok(())
    }

    /// Runs a worker and returns its libFuzzer log.
    fn execute(
        &self,
        name: &str,
        phase: &str,
        command: Command,
        watchdog: Duration,
    ) -> Result<String> {
        let remaining = self.remaining();
        if remaining.is_zero() {
            return Ok(String::new());
        }
        let output =
            self.project
                .runner
                .run(command, Some(remaining.min(watchdog)), OutputMode::Capture)?;
        self.project.runner.check_cancelled()?;
        // The session's deadline is not a target timeout. A libFuzzer timeout
        // still exits the binary unsuccessfully and leaves a diagnostic input.
        if output.termination.success()
            || (matches!(output.termination, Termination::TimedOut) && remaining <= watchdog)
        {
            return Ok(output.stderr.text());
        }
        let log = self.logs.join(format!("{name}.log"));
        std::fs::write(
            &log,
            format!(
                "{phase}: {}\n{}\n{}",
                output.termination,
                output.stdout.text(),
                output.stderr.text()
            ),
        )
        .with_context(|| format!("write {}", log.display()))?;
        bail!(
            "{phase}: {}; see {} and {}",
            output.termination,
            log.display(),
            self.data.artifacts(name).display()
        )
    }
}

/// Seconds from start until fork mode finished its first job, which is how
/// long the corpus replay took before fuzzing began. Each job reports
/// `... time: 339s job: 1 ...`.
fn first_job_seconds(log: &str) -> Option<u64> {
    log.lines().find_map(|line| {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let field = |name: &str| {
            let at = tokens.iter().position(|token| *token == name)?;
            tokens.get(at + 1).copied()
        };
        if field("job:")? != "1" {
            return None;
        }
        field("time:")?.strip_suffix('s')?.parse().ok()
    })
}

#[cfg(test)]
mod tests {
    use super::first_job_seconds;

    #[test]
    fn startup_is_the_time_fork_mode_finished_its_first_job() {
        let log = concat!(
            "INFO: -fork=1: 315 seed inputs, starting to fuzz in /dev/shm/x\n",
            "#27: cov: 57129 ft: 94664 corp: 315 exec/s: 2 oom/timeout/crash: 0/0/0 time: 339s job: 1 dft_time: 0\n",
            "#61: cov: 57130 ft: 94670 corp: 316 exec/s: 3 oom/timeout/crash: 0/0/0 time: 352s job: 2 dft_time: 0\n",
        );
        assert_eq!(first_job_seconds(log), Some(339));
        let later = "#90: cov: 1 ft: 1 corp: 1 exec/s: 1 oom/timeout/crash: 0/0/0 time: 400s job: 10 dft_time: 0";
        assert_eq!(first_job_seconds(later), None);
        assert_eq!(
            first_job_seconds("INFO: -fork=1: fuzzing in separate process(s)"),
            None
        );
    }
}
