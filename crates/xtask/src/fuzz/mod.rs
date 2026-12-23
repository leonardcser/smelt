//! `cargo xtask fuzz <subcommand>` - fuzz tooling.
//!
//! Targets are the `fuzz/fuzz_targets/*.rs` binaries. Every target decodes
//! libFuzzer bytes into a serde-serializable input, so one helper binary,
//! `fuzz_tool`, decodes artifacts to JSON, replays and shrinks them for all of
//! them, and every regression seed is JSON replayed in-process by the fuzz
//! crate's `regression` test.

mod build;
mod coverage;
mod process;
mod run;
mod scenarios;
mod session;
mod status;
mod triage;

#[cfg(test)]
mod cli_tests;

use anyhow::{bail, Context, Result};
use smelt_cli::{Flag, Matches, Operand};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub(super) use crate::repo_root;

const SANITIZERS: [&str; 5] = ["address", "leak", "memory", "thread", "none"];

struct Cli {
    build_timeout: Duration,
    command: FuzzCommand,
}

enum FuzzCommand {
    Run(run::Options),
    Session(session::Options),
    Status,
    List,
    Build {
        targets: Vec<String>,
        sanitizer: String,
    },
    Verify {
        targets: Vec<String>,
    },
    Triage(triage::Options),
    Coverage(coverage::Options),
}

impl Cli {
    /// Read the arguments after `fuzz`.
    fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, smelt_cli::Error> {
        let matches = command().parse(args)?;
        let (name, options) = matches.command().expect("fuzz requires a subcommand");
        let command = match name {
            "run" => FuzzCommand::Run(run::Options::read(options)),
            "session" => FuzzCommand::Session(session::Options::read(options)),
            "status" => FuzzCommand::Status,
            "list" => FuzzCommand::List,
            "build" => FuzzCommand::Build {
                targets: options.values("targets"),
                sanitizer: required(options, "sanitizer"),
            },
            "verify" => FuzzCommand::Verify {
                targets: options.values("targets"),
            },
            "triage" => FuzzCommand::Triage(triage::Options::read(options)),
            _ => FuzzCommand::Coverage(coverage::Options::read(options)),
        };
        Ok(Self {
            build_timeout: seconds(&matches, "build-timeout"),
            command,
        })
    }
}

fn command() -> smelt_cli::Command {
    smelt_cli::Command::new("cargo xtask fuzz")
        .about("Build, run, and maintain fuzz targets")
        .command_required()
        .flag(
            seconds_flag("build-timeout", "1800")
                .global()
                .help("Watchdog for each target or helper build"),
        )
        .command(run::command())
        .command(session::command())
        .command(
            smelt_cli::Command::new("status")
                .about("Summarize sessions, corpora, seeds, artifacts, and coverage"),
        )
        .command(smelt_cli::Command::new("list").about("Print every fuzz target name"))
        .command(
            smelt_cli::Command::new("build")
                .about("Build all targets or the selected targets")
                .operand(targets())
                .flag(sanitizer().help("Sanitizer to build for; matches the `run` default")),
        )
        .command(
            smelt_cli::Command::new("verify")
                .about("Build targets, then replay their regression seeds")
                .operand(targets()),
        )
        .command(triage::command())
        .command(coverage::command())
}

/// A watchdog in whole seconds, `default` unless given; the last one given wins.
fn seconds_flag(name: &str, default: &str) -> Flag {
    Flag::new(name)
        .value("SECONDS")
        .check(|value| parse_seconds(value).map(drop))
        .default_value(default)
        .multiple()
}

fn seconds(matches: &Matches, id: &str) -> Duration {
    let value = matches.value(id).expect("a watchdog has a default");
    parse_seconds(value).expect("the parser checked the watchdog")
}

/// The fuzz targets to act on, every one when none is named.
fn targets() -> Operand {
    Operand::new("targets", "TARGETS").multiple()
}

fn sanitizer() -> Flag {
    Flag::new("sanitizer")
        .value("SANITIZER")
        .choices(&SANITIZERS)
        .default_value("address")
}

/// The value of `id`, which is required or has a default.
fn required(matches: &Matches, id: &str) -> String {
    let value = matches.value(id);
    value
        .unwrap_or_else(|| panic!("`{id}` is required"))
        .to_string()
}

pub fn run(args: Vec<String>) {
    run_at(repo_root(), args);
}

fn run_at(root: PathBuf, args: Vec<String>) {
    let cli = Cli::parse(args).unwrap_or_else(|error| error.exit());
    if let Err(error) = dispatch(root, cli) {
        eprintln!("xtask fuzz: {error:#}");
        let code = error
            .downcast_ref::<process::CommandFailure>()
            .map_or(2, |failure| failure.termination.code());
        std::process::exit(code);
    }
}

fn dispatch(root: PathBuf, cli: Cli) -> Result<()> {
    let project = build::Project::load(root, cli.build_timeout)?;
    let result = (|| match cli.command {
        FuzzCommand::Run(options) => run::run(&project, options),
        FuzzCommand::Session(options) => session::run(&project, options),
        FuzzCommand::Build { targets, sanitizer } => {
            project.build_targets(&project.select(targets)?, &sanitizer)
        }
        FuzzCommand::Verify { targets } => verify(&project, targets),
        FuzzCommand::Triage(options) => triage::run(&project, options),
        FuzzCommand::Coverage(options) => coverage::run(&project, options),
        FuzzCommand::Status => status::run(&project),
        FuzzCommand::List => {
            project.targets.iter().for_each(|name| println!("{name}"));
            Ok(())
        }
    })();
    project.runner.check_cancelled()?;
    result
}

/// Prove the selected targets build under cargo-fuzz, then replay their
/// regression seeds in-process. The seed replay needs no nightly toolchain; CI
/// runs it on its own for every change.
fn verify(project: &build::Project, targets: Vec<String>) -> Result<()> {
    let targets = project.select(targets)?;
    project.build_targets(&targets, "none")?;
    let mut command = Command::new("cargo");
    command
        .args(["test", "--package", "smelt-fuzz", "--lib", "regression"])
        .current_dir(&project.root);
    command.env_remove("SMELT_FUZZ_TARGETS");
    if targets.len() != project.targets.len() {
        command.env("SMELT_FUZZ_TARGETS", targets.join(","));
    }
    project.run_build(command, "build and replay regression seeds")
}

fn parse_seconds(value: &str) -> Result<Duration, String> {
    value
        .parse::<std::num::NonZeroU32>()
        .map(|seconds| Duration::from_secs(u64::from(seconds.get())))
        .map_err(|_| "expected a positive 32-bit integer in seconds".to_string())
}

/// libFuzzer's fork and merge modes run workers through a shell command line
/// without quoting, so every path they receive must survive word splitting.
pub(super) fn ensure_shell_safe(path: &Path) -> Result<()> {
    let text = path.to_string_lossy();
    if let Some(bad) = text
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || "/._-+@:,=%~".contains(*c)))
    {
        bail!(
            "fuzzing paths must not contain {bad:?}, which libFuzzer passes to a shell unquoted: {text}"
        );
    }
    Ok(())
}

/// Sorted recursive inputs. Only a missing root means empty; unreadable entries,
/// symlinks and special files must not silently disappear from replay or counts.
pub(super) fn input_files(dir: &Path) -> Result<Vec<PathBuf>> {
    input_files_filtered(dir, |_| true)
}

fn input_files_filtered(
    dir: &Path,
    include: impl Fn(&std::fs::DirEntry) -> bool,
) -> Result<Vec<PathBuf>> {
    match std::fs::symlink_metadata(dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("inspect {}", dir.display())),
        Ok(metadata) if !metadata.is_dir() => bail!("expected directory: {}", dir.display()),
        Ok(_) => {}
    }
    fn collect(
        dir: &Path,
        files: &mut Vec<PathBuf>,
        include: &impl Fn(&std::fs::DirEntry) -> bool,
    ) -> Result<()> {
        for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
            let entry = entry?;
            if !include(&entry) {
                continue;
            }
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                collect(&path, files, include)?;
            } else if kind.is_file() {
                files.push(path);
            } else {
                bail!("expected regular file or directory: {}", path.display());
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    collect(dir, &mut files, &include)?;
    files.sort();
    Ok(files)
}

struct SnapshotInput {
    live: PathBuf,
    copied: PathBuf,
}

/// Copy a corpus to flat, deterministic names, retaining each source/copy pair.
fn snapshot_corpus(
    corpus: &Path,
    snapshot: &Path,
    runner: &process::Runner,
) -> Result<Vec<SnapshotInput>> {
    input_files(corpus)?
        .into_iter()
        .enumerate()
        .map(|(index, live)| {
            runner.check_cancelled()?;
            let copied = snapshot.join(format!("{index:08}"));
            std::fs::copy(&live, &copied)
                .with_context(|| format!("snapshot {}", live.display()))?;
            Ok(SnapshotInput { live, copied })
        })
        .collect()
}

fn corpus_digest(
    corpus: &Path,
    inputs: &[SnapshotInput],
    runner: &process::Runner,
) -> Result<String> {
    let mut hash = HASH_START;
    let mut buffer = [0; 64 * 1024];
    for input in inputs {
        runner.check_cancelled()?;
        let name = input
            .live
            .strip_prefix(corpus)?
            .as_os_str()
            .as_encoded_bytes();
        let mut file = std::fs::File::open(&input.copied)?;
        // Frame names and content lengths so boundaries cannot alias one another.
        hash_bytes(&mut hash, &(name.len() as u64).to_le_bytes());
        hash_bytes(&mut hash, name);
        hash_bytes(&mut hash, &file.metadata()?.len().to_le_bytes());
        loop {
            runner.check_cancelled()?;
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hash_bytes(&mut hash, &buffer[..count]);
        }
    }
    Ok(format!("fnv1a64:{hash:016x}"))
}

const HASH_START: u64 = 0xcbf2_9ce4_8422_2325;

fn hash_bytes(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

fn git_text(project: &build::Project, args: &[&str]) -> Result<String> {
    let mut command = Command::new("git");
    command.args(args).current_dir(&project.root);
    let output = project
        .runner
        .run(
            command,
            Some(process::QUERY_TIMEOUT),
            process::OutputMode::Capture,
        )?
        .success("query repository")?;
    Ok(String::from_utf8(output.stdout.complete()?)?
        .trim_end_matches(['\r', '\n'])
        .to_string())
}

/// Average time one input may take when a corpus replays. App-driving targets
/// build a whole app per input, so the allowance covers the slowest target.
pub(super) const REPLAY_PER_INPUT: Duration = Duration::from_secs(6);

/// Longest one input may run before it fails as a timeout and is saved. Longer
/// than the 60 seconds the app harness waits for background work, so a stuck
/// wait fails with its own message first, and short enough that a session
/// turn's watchdog never stops a worker before it reports a hang.
pub(super) const INPUT_TIMEOUT: Duration = Duration::from_secs(75);

fn metadata_target_is_fuzz_bin(target: &serde_json::Value) -> bool {
    let is_bin = target
        .get("kind")
        .and_then(|v| v.as_array())
        .is_some_and(|kinds| kinds.iter().any(|kind| kind.as_str() == Some("bin")));
    if !is_bin {
        return false;
    }
    target
        .get("src_path")
        .and_then(|v| v.as_str())
        .map(|path| path.replace('\\', "/").contains("/fuzz_targets/"))
        .unwrap_or(false)
}

/// Random inputs an empty corpus starts with, each this much longer than the
/// one before.
const BOOTSTRAP_INPUTS: u64 = 8;
const BOOTSTRAP_BYTES: usize = 512;

#[derive(Clone, Debug)]
pub(super) struct FuzzData {
    pub root: PathBuf,
}

impl FuzzData {
    fn for_repo(project: &build::Project) -> Result<Self> {
        let repo = &project.root;
        let cwd = std::env::current_dir()?;
        if let Some(path) = std::env::var_os("SMELT_FUZZ_HOME") {
            if path.is_empty() {
                bail!("SMELT_FUZZ_HOME must not be empty");
            }
            return Ok(Self {
                root: cwd.join(path),
            });
        }

        let cache = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
            .unwrap_or_else(std::env::temp_dir);
        let identity = git_common_dir(project)?;
        let repository = if identity.file_name().and_then(|name| name.to_str()) == Some(".git") {
            identity.parent().unwrap_or(&identity)
        } else {
            repo
        };
        let name = repository
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("repository");
        Ok(Self {
            root: cwd
                .join(cache)
                .join("smelt")
                .join("fuzz")
                .join(format!("{name}-{:016x}", stable_path_hash(&identity))),
        })
    }

    pub fn corpus(&self, target: &str) -> PathBuf {
        self.root.join("corpus").join(target)
    }

    pub fn artifacts(&self, target: &str) -> PathBuf {
        self.root.join("artifacts").join(target)
    }

    pub fn coverage_history(&self) -> PathBuf {
        self.root.join("coverage-history")
    }

    /// A private `TMPDIR` for one invocation's fuzz processes. Targets create
    /// scratch directories and SQLite files per input, and libFuzzer keeps its
    /// fork and merge directories there, leaving them behind when stopped. It
    /// lives on tmpfs when the host has one, since per-input fsyncs otherwise
    /// dominate the cost of storage-backed targets. Only remove our own directory.
    pub fn scratch(&self) -> Result<tempfile::TempDir> {
        use std::os::unix::fs::PermissionsExt;
        let mut builder = tempfile::Builder::new();
        builder
            .prefix("smelt-fuzz-")
            .permissions(std::fs::Permissions::from_mode(0o700));
        if let Ok(dir) = builder.tempdir_in("/dev/shm") {
            return Ok(dir);
        }
        // Worker argv may include TMPDIR, even when the data path needs quoting.
        let tmp = if ensure_shell_safe(&self.root).is_ok() {
            self.root.join("tmp")
        } else {
            PathBuf::from("/tmp")
        };
        std::fs::create_dir_all(&tmp)?;
        Ok(builder.tempdir_in(tmp)?)
    }

    pub fn prepare_target(&self, target: &str) -> Result<()> {
        for path in [self.corpus(target), self.artifacts(target)] {
            std::fs::create_dir_all(&path).with_context(|| format!("create {}", path.display()))?;
        }
        let corpus = self.corpus(target);
        if input_files(&corpus)?.is_empty() {
            // Structured inputs decode a short or uniform input to nearly
            // nothing, so start from random ones of growing length.
            let mut bytes = Vec::new();
            for index in 0..BOOTSTRAP_INPUTS {
                let mut hash = HASH_START;
                hash_bytes(&mut hash, &index.to_le_bytes());
                while bytes.len() < BOOTSTRAP_BYTES * (index as usize + 1) {
                    hash_bytes(&mut hash, &[0]);
                    bytes.push((hash >> 32) as u8);
                }
                let mut seed = tempfile::NamedTempFile::new_in(&corpus)?;
                seed.write_all(&bytes)?;
                match seed.persist_noclobber(corpus.join(format!("bootstrap-{index}"))) {
                    Ok(_) => {}
                    Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error).context("publish bootstrap seed"),
                }
            }
        }
        Ok(())
    }
}

fn git_common_dir(project: &build::Project) -> Result<PathBuf> {
    let path = git_text(project, &["rev-parse", "--git-common-dir"])?;
    project
        .root
        .join(path)
        .canonicalize()
        .context("resolve repository identity")
}

fn stable_path_hash(path: &Path) -> u64 {
    let mut hash = HASH_START;
    hash_bytes(&mut hash, path.as_os_str().as_encoded_bytes());
    hash
}

/// Publish a complete copy without replacing existing data. Return whether added.
fn copy_noclobber(source: &Path, destination: &Path, runner: &process::Runner) -> Result<bool> {
    runner.check_cancelled()?;
    let parent = destination.parent().context("destination has no parent")?;
    std::fs::create_dir_all(parent)?;
    let file = tempfile::NamedTempFile::new_in(parent)?;
    std::fs::copy(source, file.path()).with_context(|| format!("copy {}", source.display()))?;
    runner.check_cancelled()?;
    match file.persist_noclobber(destination) {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            if !files_equal(error.file.path(), destination, runner)? {
                bail!(
                    "refusing to overwrite different fuzz data: {}",
                    destination.display()
                );
            }
            Ok(false)
        }
        Err(error) => Err(error).with_context(|| format!("publish {}", destination.display())),
    }
}

fn files_equal(left: &Path, right: &Path, runner: &process::Runner) -> Result<bool> {
    match std::fs::symlink_metadata(right) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("inspect {}", right.display())),
        Ok(metadata) if !metadata.is_file() => return Ok(false),
        Ok(_) => {}
    }
    let mut left = std::fs::File::open(left)?;
    let mut right = std::fs::File::open(right)?;
    if left.metadata()?.len() != right.metadata()?.len() {
        return Ok(false);
    }
    let mut a = [0; 64 * 1024];
    let mut b = [0; 64 * 1024];
    loop {
        runner.check_cancelled()?;
        let count = left.read(&mut a)?;
        if count == 0 {
            return Ok(right.read(&mut b)? == 0);
        }
        if let Err(error) = right.read_exact(&mut b[..count]) {
            if error.kind() == std::io::ErrorKind::UnexpectedEof {
                return Ok(false);
            }
            return Err(error.into());
        }
        if a[..count] != b[..count] {
            return Ok(false);
        }
    }
}

/// `YYYYMMDD-HHMMSS` UTC stamp without pulling chrono into xtask.
pub(super) fn stamp() -> String {
    let (y, mo, d, h, mi, s) = unix_to_civil(unix_now());
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

pub(super) fn iso_utc() -> String {
    let (y, mo, d, h, mi, s) = unix_to_civil(unix_now());
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}+00:00")
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Howard Hinnant's `civil_from_days` - convert UNIX seconds (UTC) into
/// `(year, month, day, hour, minute, second)` without a dependency.
fn unix_to_civil(secs: i64) -> (i32, u32, u32, u32, u32, u32) {
    let day = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400) as u32;
    let hour = tod / 3600;
    let min = (tod / 60) % 60;
    let sec = tod % 60;
    let z = day + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i32 + era as i32 * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d, hour, min, sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_target_bootstraps_only_an_empty_corpus() {
        let directory = tempfile::tempdir().unwrap();
        let data = FuzzData {
            root: directory.path().to_path_buf(),
        };

        data.prepare_target("example").unwrap();
        let corpus = data.corpus("example");
        assert_eq!(input_files(&corpus).unwrap().len() as u64, BOOTSTRAP_INPUTS);
        assert!(data.artifacts("example").is_dir());

        std::fs::remove_dir_all(&corpus).unwrap();
        std::fs::create_dir(&corpus).unwrap();
        std::fs::write(corpus.join("existing"), b"seed").unwrap();
        data.prepare_target("example").unwrap();
        assert_eq!(input_files(&corpus).unwrap(), [corpus.join("existing")]);
    }

    #[test]
    fn shell_safe_paths_reject_word_splitting_and_expansion() {
        ensure_shell_safe(Path::new("/home/dev/.cache/smelt/fuzz/smelt-0a1b/corpus")).unwrap();
        for bad in ["/a b", "/a;b", "/a$b", "/a'b", "/a\"b", "/a*b"] {
            assert!(ensure_shell_safe(Path::new(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn sessions_have_independent_private_scratch() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let data = FuzzData {
            root: directory.path().to_owned(),
        };
        let first = data.scratch().unwrap();
        let second = data.scratch().unwrap();
        assert_ne!(first.path(), second.path());
        drop(first);
        assert_eq!(
            second.path().metadata().unwrap().permissions().mode() & 0o077,
            0
        );
    }

    #[test]
    fn inputs_distinguish_missing_directories_from_invalid_roots() {
        let directory = tempfile::tempdir().unwrap();
        assert!(input_files(&directory.path().join("missing"))
            .unwrap()
            .is_empty());
        let file = directory.path().join("seed");
        std::fs::write(&file, b"seed").unwrap();
        assert!(input_files(&file).is_err());
    }

    #[test]
    fn inputs_reject_symlinks_and_special_files() {
        let directory = tempfile::tempdir().unwrap();
        let link = directory.path().join("link");
        std::os::unix::fs::symlink(directory.path(), &link).unwrap();
        assert!(input_files(&link).is_err());
        assert!(input_files(directory.path()).is_err());
        std::fs::remove_file(link).unwrap();
        let _socket =
            std::os::unix::net::UnixListener::bind(directory.path().join("socket")).unwrap();
        assert!(input_files(directory.path()).is_err());
    }

    #[test]
    fn snapshots_and_comparisons_handle_inputs_larger_than_the_copy_buffer() {
        let directory = tempfile::tempdir().unwrap();
        let snapshot = tempfile::tempdir().unwrap();
        let runner = process::Runner::new().unwrap();
        let source = directory.path().join("large");
        let bytes = vec![42; 131073];
        std::fs::write(&source, &bytes).unwrap();
        let inputs = snapshot_corpus(directory.path(), snapshot.path(), &runner).unwrap();
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].live, source);
        let copied = &inputs[0].copied;
        assert!(files_equal(copied, &source, &runner).unwrap());
        assert_eq!(std::fs::read(copied).unwrap(), bytes);
        let mut changed = bytes;
        *changed.last_mut().unwrap() = 43;
        std::fs::write(&source, changed).unwrap();
        assert!(!files_equal(copied, &source, &runner).unwrap());
    }
}
