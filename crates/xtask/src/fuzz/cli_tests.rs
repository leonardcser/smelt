//! Subprocess tests exercise the CLI dispatcher with real Cargo metadata and
//! scripted tools. Each test owns a repository, build directory and data root.

use super::process::{self, Output, OutputMode};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const TARGETS: [&str; 3] = ["ansi_parser", "smelt_loop", "text_ops"];

#[test]
fn cli_entry() {
    let Some(root) = std::env::var_os("FUZZ_CLI_TEST_ROOT") else {
        return;
    };
    std::fs::write(
        Path::new(&root).join("cli.pid"),
        format!("{}\n", std::process::id()),
    )
    .unwrap();
    let args = serde_json::from_str(&std::env::var("FUZZ_CLI_TEST_ARGS").unwrap()).unwrap();
    super::run_at(root.into(), args);
}

struct Fixture {
    directory: tempfile::TempDir,
    runner: process::Runner,
}

impl Fixture {
    fn new() -> Self {
        Self::with_prefix("smelt-fuzz-cli-")
    }

    fn with_prefix(prefix: &str) -> Self {
        let directory = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
        let root = directory.path();
        for name in [
            "fuzz/fuzz_targets",
            "tools",
            "invocation",
            "llvm/lib/rustlib/test-host/bin",
        ] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        let mut manifest =
            "[package]\nname = 'smelt-fuzz'\nversion = '0.0.0'\nedition = '2021'\n[package.metadata]\nscenario-targets = ['smelt_loop']\n[workspace]\n"
                .to_string();
        for target in TARGETS {
            manifest.push_str(&format!(
                "[[bin]]\nname = '{target}'\npath = 'fuzz_targets/{target}.rs'\n"
            ));
            std::fs::write(
                root.join(format!("fuzz/fuzz_targets/{target}.rs")),
                "fn main() {}\n",
            )
            .unwrap();
        }
        std::fs::write(root.join("fuzz/Cargo.toml"), manifest).unwrap();
        script(&root.join("tools/cargo"), CARGO);
        script(&root.join("tools/rustc"), RUSTC);
        script(&root.join("tools/git"), "printf '0123456789abcdef\\n'\n");
        script(&root.join("tools/fuzz_tool"), FUZZ_TOOL);
        script(&root.join("tools/target"), TARGET);
        script(
            &root.join("tools/descendants"),
            "sleep 60 &\nprintf '%s\\n' \"$!\" > \"$FUZZ_CLI_TEST_ROOT/grandchild.pid\"\nwait\n",
        );
        script(&root.join("llvm/lib/rustlib/test-host/bin/llvm-cov"), LLVM);
        Self {
            directory,
            runner: process::Runner::new().unwrap(),
        }
    }

    fn root(&self) -> &Path {
        self.directory.path()
    }

    fn data(&self) -> PathBuf {
        self.root().join("invocation/relative-data")
    }

    fn command(&self, args: &[&str], mode: &str) -> Command {
        let executable = std::env::current_exe().unwrap();
        let mut command = Command::new(executable);
        let path = std::env::join_paths(
            std::iter::once(self.root().join("tools"))
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        command
            .args(["--exact", "fuzz::cli_tests::cli_entry", "--nocapture"])
            .current_dir(self.root().join("invocation"))
            .env("FUZZ_CLI_TEST_ROOT", self.root())
            .env("FUZZ_CLI_TEST_ARGS", serde_json::to_string(args).unwrap())
            .env("FUZZ_CLI_TEST_MODE", mode)
            .env("CARGO_TARGET_DIR", "relative-build")
            .env("SMELT_FUZZ_HOME", "relative-data")
            .env("REAL_CARGO", env!("CARGO"))
            .env("PATH", path);
        command
    }

    fn run(&self, args: &[&str], mode: &str) -> Output {
        self.runner
            .run(
                self.command(args, mode),
                Some(Duration::from_secs(20)),
                OutputMode::Capture,
            )
            .unwrap()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.root().join("log")).unwrap_or_default()
    }

    fn coverage_results(&self) -> Vec<PathBuf> {
        let mut paths: Vec<_> = std::fs::read_dir(self.data().join("coverage-history"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                !path
                    .file_name()
                    .unwrap()
                    .as_encoded_bytes()
                    .starts_with(b".")
            })
            .collect();
        paths.sort();
        paths
    }

    fn metadata(&self) -> Vec<serde_json::Value> {
        self.coverage_results()
            .iter()
            .map(|path| {
                serde_json::from_slice(&std::fs::read(path.join("metadata.json")).unwrap()).unwrap()
            })
            .collect()
    }

    fn assert_descendants_stopped(&self) {
        for name in ["child.pid", "grandchild.pid"] {
            let pid = recorded_pid(&self.root().join(name)).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while live(pid) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(!live(pid), "descendant {pid} ({name}) survived CLI exit");
        }
    }
}

/// The process ID in the file at `path`, once its writer is done.
fn recorded_pid(path: &Path) -> Option<i32> {
    std::fs::read_to_string(path)
        .ok()?
        .strip_suffix('\n')?
        .parse()
        .ok()
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for name in ["child.pid", "grandchild.pid"] {
            if let Some(pid) = recorded_pid(&self.root().join(name)) {
                if live(pid) {
                    // SAFETY: the fixture records only its own subprocess IDs.
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                }
            }
        }
    }
}

fn live(pid: i32) -> bool {
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        if stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
        {
            return false;
        }
    }
    // SAFETY: signal zero only tests existence; it does not alter the process.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\nset -eu\n{body}")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn triage_writes_decoded_and_minimized_seeds_with_one_identity() {
    let fixture = Fixture::new();
    let artifact = fixture.root().join("invocation/crash-1");
    std::fs::write(&artifact, b"original").unwrap();
    let output = fixture
        .run(&["triage", "text_ops", "crash-1"], "ok")
        .success("triage")
        .unwrap();
    assert!(output
        .stderr
        .text()
        .contains("fingerprint: example.rs:42:7: value # failed"));
    assert_eq!(
        std::fs::read_to_string(fixture.root().join("invocation/crash-1.json")).unwrap(),
        "{\"decoded\":\"original\"}"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root().join("invocation/crash-1.min.json")).unwrap(),
        "{\"decoded\":\"original\"}"
    );
    assert!(fixture
        .root()
        .join("invocation/relative-build/smelt-fuzz/tools/test-host/release/fuzz_tool")
        .is_file());

    let output = fixture.run(&["triage", "text_ops", "crash-1"], "changed-identity");
    assert_eq!(output.termination.code(), 2);
    assert!(output
        .stderr
        .text()
        .contains("changed the failure identity"));

    assert_eq!(
        std::fs::read_to_string(artifact.with_extension("min.json")).unwrap(),
        "{\"decoded\":\"original\"}"
    );
}

#[test]
fn triage_keeps_decoded_input_when_replay_passes() {
    let fixture = Fixture::new();
    let artifact = fixture.root().join("invocation/crash-1");
    std::fs::write(&artifact, b"original").unwrap();
    let output = fixture.run(&["triage", "text_ops", "crash-1"], "passes");
    assert_eq!(output.termination.code(), 2);
    assert!(output.stderr.text().contains("does not fail in-process"));
    assert_eq!(
        std::fs::read_to_string(artifact.with_extension("json")).unwrap(),
        r#"{"decoded":"original"}"#
    );
    assert!(!artifact.with_extension("min.json").exists());
}

#[test]
fn run_preflights_then_fuzzes_with_a_private_tmpdir_and_dictionary() {
    let fixture = Fixture::new();
    let args = ["run", "text_ops", "-max_total_time=1"];
    let output = fixture.run(&args, "preflight-fail");
    assert_eq!(output.termination.code(), 77);
    assert_eq!(fixture.log(), "preflight\n");

    std::fs::create_dir_all(fixture.root().join("fuzz/dicts")).unwrap();
    std::fs::write(fixture.root().join("fuzz/dicts/text_ops.dict"), "\"a\"\n").unwrap();
    let output = fixture.run(&args, "ok");
    assert_eq!(output.termination.code(), 43, "{}", output.stderr.text());
    let log = fixture.log();
    let session = log.lines().last().unwrap();
    assert!(session.starts_with("fuzz "), "{log}");
    for expected in [
        "-fork=1",
        "-ignore_crashes=0",
        "-timeout=75",
        "-max_total_time=1",
        "/fuzz/dicts/text_ops.dict",
    ] {
        assert!(session.contains(expected), "{session}");
    }
    let tmpdir = session.split_whitespace().nth(1).unwrap();
    assert!(
        tmpdir.starts_with("/dev/shm/smelt-fuzz-")
            || Path::new(tmpdir).starts_with(fixture.data().join("tmp")),
        "{tmpdir}"
    );
    assert!(!Path::new(tmpdir).exists(), "scratch outlived the session");

    let output = fixture.run(&["run", "text_ops", "-ignore_crashes=1"], "ok");
    assert_eq!(output.termination.code(), 2);
}

#[test]
fn session_rejects_invalid_budgets_before_building() {
    for (flag, value) in [("--cpus", "0"), ("--duration", "0"), ("--duration", "1h")] {
        let args = ["session", flag, value];
        assert!(
            super::Cli::parse(args.map(String::from)).is_err(),
            "{args:?}"
        );
    }
}

#[test]
fn session_goes_on_past_failures_and_reports_them_at_the_end() {
    let fixture = Fixture::new();
    let output = fixture.run(
        &[
            "session",
            "--cpus",
            "1",
            "--duration",
            "4",
            "--sanitizer",
            "none",
        ],
        "rotate",
    );
    assert_eq!(output.termination.code(), 2, "{}", output.stderr.text());
    let log = fixture.log();
    assert!(
        log.starts_with(concat!(
            "build none ansi_parser\nbuild none text_ops\nreplay ansi_parser\n",
            "explore smelt_loop\nreplay text_ops\nturn text_ops\nexplore ansi_parser\n",
            "explore smelt_loop\nturn text_ops\nexplore ansi_parser\n"
        )),
        "{log}"
    );
    let stdout = output.stdout.text();
    assert!(
        stdout.contains("smelt_loop: known: b.rs:2:2: known\nsmelt_loop: new: a.rs:1:1: broke"),
        "{stdout}"
    );
    assert!(
        stdout.contains("smelt_loop: NEVER CHECKED b: 0 of "),
        "{stdout}"
    );
    assert!(output
        .stderr
        .text()
        .contains("new failures: ansi_parser, smelt_loop, text_ops"));
    let logs = std::fs::read_dir(fixture.data().join("sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let session = std::fs::read_to_string(logs.join("session.txt")).unwrap();
    assert!(session.starts_with("HEAD 0123456789abcdef"), "{session}");
    assert!(session.contains("new: a.rs:1:1: broke"), "{session}");
    assert!(std::fs::read_to_string(logs.join("text_ops.log"))
        .unwrap()
        .contains("diagnostic for text_ops"));
    assert!(fixture
        .data()
        .join("artifacts/text_ops/crash-test")
        .is_file());
}

#[test]
fn session_keeps_the_input_that_took_an_explorer_down() {
    let fixture = Fixture::new();
    let output = fixture.run(
        &["session", "--cpus", "1", "--duration", "5", "smelt_loop"],
        "explorer-dies",
    );
    assert_eq!(output.termination.code(), 2, "{}", output.stderr.text());
    assert_eq!(fixture.log(), "explore smelt_loop\n");
    let artifacts: Vec<_> = std::fs::read_dir(fixture.data().join("artifacts/smelt_loop"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let [artifact] = artifacts.as_slice() else {
        panic!("expected one artifact, got {artifacts:?}");
    };
    assert_eq!(std::fs::read(artifact).unwrap(), b"fatal");
}

#[test]
fn session_fails_when_an_explorer_ends_without_its_result() {
    let fixture = Fixture::new();
    let output = fixture.run(
        &["session", "--cpus", "1", "--duration", "5", "smelt_loop"],
        "explorer-silent",
    );
    assert_eq!(output.termination.code(), 2, "{}", output.stderr.text());
    assert!(output.stderr.text().contains("ended without its result"));
}

#[test]
fn session_shares_workers_and_stops_at_deadline() {
    let fixture = Fixture::with_prefix("session path ");
    let output = fixture.run(
        &[
            "session",
            "--cpus",
            "5",
            "--duration",
            "1",
            "text_ops",
            "ansi_parser",
            "text_ops",
        ],
        "countdown",
    );
    output.success("bounded session").unwrap();
    let log = fixture.log();
    assert_eq!(log.matches("preflight").count(), 2, "{log}");
    assert_eq!(log.matches("-fork=3").count(), 1, "{log}");
    assert_eq!(log.matches("-fork=2").count(), 1, "{log}");
    assert_eq!(log.matches("-max_total_time=1").count(), 2, "{log}");
    for path in log.lines().filter_map(|line| line.strip_prefix("fuzz ")) {
        assert!(!Path::new(path.split_whitespace().next().unwrap()).exists());
    }
}

#[test]
fn session_aliases_paths_with_spaces_for_workers() {
    let fixture = Fixture::with_prefix("smelt fuzz (test) ");
    let corpus = fixture.data().join("corpus/text_ops");
    std::fs::create_dir_all(&corpus).unwrap();
    std::fs::write(corpus.join("input"), b"seed").unwrap();
    let dict = fixture.root().join("fuzz/dicts");
    std::fs::create_dir(&dict).unwrap();
    std::fs::write(dict.join("text_ops.dict"), "\"a\"\n").unwrap();
    let output = fixture.run(&["run", "text_ops", "--cmin", "-max_total_time=1"], "ok");
    assert_eq!(output.termination.code(), 43, "{}", output.stderr.text());
    let log = fixture.log();
    let session = log.lines().last().unwrap();
    assert!(session.starts_with("fuzz "), "{log}");
    assert!(!session.contains("smelt fuzz"), "{session}");
    assert!(session.contains("/tokens.dict"), "{session}");
    assert_eq!(std::fs::read(corpus.join("selected")).unwrap(), b"seed");
}

#[test]
fn cmin_preserves_inputs_on_failure_and_concurrent_corpus_updates() {
    let fixture = Fixture::new();
    let corpus = fixture.data().join("corpus/text_ops");
    std::fs::create_dir_all(&corpus).unwrap();
    std::fs::write(corpus.join("a"), b"seed").unwrap();
    std::fs::write(corpus.join("b"), b"redundant").unwrap();
    let args = [
        "run",
        "text_ops",
        "--cmin",
        "--sanitizer",
        "none",
        "-max_total_time=1",
    ];
    let output = fixture.run(&args, "merge-fail");
    assert_eq!(output.termination.code(), 64, "{}", output.stderr.text());
    assert_eq!(std::fs::read(corpus.join("a")).unwrap(), b"seed");
    assert_eq!(std::fs::read(corpus.join("b")).unwrap(), b"redundant");
    assert!(!fixture.log().contains("fuzz"));

    let output = fixture.run(&args, "merge-updates");
    assert_eq!(output.termination.code(), 43, "{}", output.stderr.text());
    assert!(!corpus.join("a").exists());
    assert_eq!(std::fs::read(corpus.join("selected")).unwrap(), b"seed");
    assert_eq!(std::fs::read(corpus.join("b")).unwrap(), b"changed");
    assert_eq!(std::fs::read(corpus.join("new")).unwrap(), b"new seed");
}

#[test]
fn verify_builds_then_replays_seeds_for_the_selected_targets() {
    let fixture = Fixture::new();
    fixture
        .run(&["verify", "text_ops"], "ok")
        .success("verify one target")
        .unwrap();
    fixture
        .run(&["verify"], "ok")
        .success("verify every target")
        .unwrap();
    assert_eq!(
        fixture.log(),
        "build none text_ops\ntest text_ops\nbuild none all\ntest all\n"
    );
    let output = fixture.run(&["verify", "unknown"], "ok");
    assert_eq!(output.termination.code(), 2);
    assert!(output
        .stderr
        .text()
        .contains("unknown fuzz target `unknown`"));
}

#[test]
fn coverage_publishes_typed_results_that_status_compares() {
    let fixture = Fixture::new();
    for _ in 0..2 {
        fixture
            .run(&["coverage", "text_ops"], "ok")
            .success("coverage")
            .unwrap();
    }
    let metadata = fixture.metadata();
    assert_eq!(metadata.len(), 2);
    let record = &metadata[1]["targets"][0];
    assert_eq!(record["corpus_files"], super::BOOTSTRAP_INPUTS);
    assert_eq!(record["totals"]["lines"]["covered"], 95);
    assert!(!fixture.root().join("fuzz/coverage/text_ops").exists());
    let status = fixture.run(&["status"], "ok").success("status").unwrap();
    let row = status
        .stdout
        .text()
        .lines()
        .find(|line| line.starts_with("text_ops"))
        .unwrap()
        .to_string();
    assert!(row.ends_with("95 (+0)"), "{row}");
}

#[test]
fn coverage_timeout_stops_descendants_and_records_the_failure() {
    let fixture = Fixture::new();
    let output = fixture.run(&["coverage", "--timeout", "1", "text_ops"], "hang");
    assert_eq!(output.termination.code(), 124);
    fixture.assert_descendants_stopped();
    assert_eq!(fixture.metadata()[0]["targets"][0]["status"], "timeout");
}

#[test]
fn signal_cancellation_cleans_up_the_tree_and_preserves_exit_code() {
    let fixture = Fixture::new();
    interrupt(&fixture, &["coverage", "text_ops"], libc::SIGTERM);
    assert_eq!(fixture.metadata()[0]["targets"][0]["status"], "interrupted");
}

#[test]
fn session_hangup_cleans_up_workers() {
    let fixture = Fixture::new();
    interrupt(&fixture, &["session", "text_ops"], libc::SIGHUP);
}

fn interrupt(fixture: &Fixture, args: &[&str], signal: i32) {
    let command = fixture.command(args, "hang");
    let [cli, child, grandchild] =
        ["cli.pid", "child.pid", "grandchild.pid"].map(|name| fixture.root().join(name));
    let worker = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let launched = || recorded_pid(&child).is_some() && recorded_pid(&grandchild).is_some();
        while !launched() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(launched(), "command did not launch its worker");
        let pid = recorded_pid(&cli).unwrap();
        // SAFETY: signal the isolated CLI fixture, never the test runner.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    });
    let output = fixture
        .runner
        .run(command, Some(Duration::from_secs(15)), OutputMode::Capture)
        .unwrap();
    worker.join().unwrap();
    assert_eq!(output.termination.code(), 128 + signal);
    fixture.assert_descendants_stopped();
}

#[test]
fn build_watchdog_bounds_each_build() {
    let fixture = Fixture::new();
    let output = fixture.run(&["build", "text_ops", "--build-timeout", "1"], "slow-build");
    assert_eq!(output.termination.code(), 124, "{}", output.stderr.text());
    assert!(output.stderr.text().contains("--build-timeout"));
}

const RUSTC: &str = r#"
case "$*" in
  *sysroot*) printf '%s\n' "$FUZZ_CLI_TEST_ROOT/llvm" ;;
  *) printf 'host: test-host\n' ;;
esac
"#;

const CARGO: &str = r#"
if [ "$1" = metadata ]; then exec "$REAL_CARGO" "$@"; fi
if [ "$1" = test ]; then
  printf 'test %s\n' "${SMELT_FUZZ_TARGETS:-all}" >> "$FUZZ_CLI_TEST_ROOT/log"
  exit 0
fi
mode=; directory=; host=; target=all; sanitizer=; tool=
while [ "$#" -gt 0 ]; do
  case "$1" in
    build|coverage) mode=$1 ;;
    --target-dir) shift; directory=$1 ;;
    --target) shift; host=$1 ;;
    --sanitizer) shift; sanitizer=$1 ;;
    --bin) shift; tool=$1 ;;
    text_ops|smelt_loop|ansi_parser) target=$1 ;;
  esac
  shift
done
if [ "$FUZZ_CLI_TEST_MODE" = slow-build ]; then sleep 2; fi
if [ "$mode" = coverage ] && [ "$FUZZ_CLI_TEST_MODE" = hang ]; then
  sh "$FUZZ_CLI_TEST_ROOT/tools/descendants" &
  printf '%s\n' "$!" > "$FUZZ_CLI_TEST_ROOT/child.pid"
  wait
fi
directory="$directory/$host/release"
mkdir -p "$directory"
if [ -n "$tool" ]; then
  cp "$FUZZ_CLI_TEST_ROOT/tools/fuzz_tool" "$directory/fuzz_tool"
  exit 0
fi
if [ "$mode" = build ] && [ "$sanitizer" = none ]; then
  printf 'build none %s\n' "$target" >> "$FUZZ_CLI_TEST_ROOT/log"
fi
for name in text_ops smelt_loop ansi_parser; do
  cp "$FUZZ_CLI_TEST_ROOT/tools/target" "$directory/$name"
done
if [ "$mode" = coverage ]; then
  mkdir -p "$FUZZ_CLI_TEST_ROOT/fuzz/coverage/$target"
  printf fresh > "$FUZZ_CLI_TEST_ROOT/fuzz/coverage/$target/coverage.profdata"
fi
"#;

const FUZZ_TOOL: &str = r#"
case "$1" in
  decode) printf '{"decoded":"%s"}' "$(cat "$3")" ;;
  shrink)
    if [ "$FUZZ_CLI_TEST_MODE" = changed-identity ]; then printf changed > "$4"; else cp "$3" "$4"; fi ;;
  replay)
    if [ "$FUZZ_CLI_TEST_MODE" = passes ]; then exit 0; fi
    line=42
    if [ "$(cat "$3")" = changed ]; then line=43; fi
    printf 'fingerprint: example.rs:%s:7: value # failed\n' "$line" >&2
    exit 1 ;;
  explore)
    printf 'explore %s\n' "$2" >> "$FUZZ_CLI_TEST_ROOT/log"
    if [ "$FUZZ_CLI_TEST_MODE" = explorer-dies ]; then printf fatal > "$6"; exit 134; fi
    if [ "$FUZZ_CLI_TEST_MODE" = explorer-silent ]; then exit 0; fi
    known=
    if [ "$2" = smelt_loop ]; then
      known='"b.rs:2:2: known"'
      if mkdir "$FUZZ_CLI_TEST_ROOT/explored" 2>/dev/null; then
        printf '{"event":"failure","fingerprint":"a.rs:1:1: broke","artifact":"crash-a"}\n'
      fi
    fi
    sleep 0.1
    printf 'not an event\n{"event":"done","runs":3,"known":[%s],"checks":{"a":{"compared":1,"reached":2},"b":{"compared":0,"reached":2}}}\n' "$known" ;;
esac
"#;

const TARGET: &str = r#"
last=; previous=; merge=; preflight=; fork=
for arg in "$@"; do
  case "$arg" in
    -merge=1) merge=yes ;;
    -runs=0) preflight=yes ;;
    -fork=*) fork=yes ;;
    -*) ;;
    *) previous=$last; last=$arg ;;
  esac
done
if [ "$FUZZ_CLI_TEST_MODE" = rotate ]; then
  name=${last##*/}
  if [ -n "$preflight" ]; then
    printf 'replay %s\n' "$name" >> "$FUZZ_CLI_TEST_ROOT/log"
    if [ "$name" = ansi_parser ]; then exit 77; fi
    exit 0
  fi
  printf 'turn %s\n' "$name" >> "$FUZZ_CLI_TEST_ROOT/log"
  if [ "$name" = text_ops ] && mkdir "$FUZZ_CLI_TEST_ROOT/first" 2>/dev/null; then exit 0; fi
  printf 'diagnostic for %s\n' "$name" >&2
  printf seed > "$FUZZ_CLI_TEST_ROOT/invocation/relative-data/artifacts/$name/crash-test"
  exit 43
fi
if [ -n "$preflight" ]; then
  printf 'preflight\n' >> "$FUZZ_CLI_TEST_ROOT/log"
  if [ "$FUZZ_CLI_TEST_MODE" = preflight-fail ]; then exit 77; fi
  exit 0
fi
if [ -n "$merge" ]; then
  printf 'merge\n' >> "$FUZZ_CLI_TEST_ROOT/log"
  if [ "$FUZZ_CLI_TEST_MODE" = merge-fail ]; then exit 64; fi
  cp "$last/00000000" "$previous/selected"
  if [ "$FUZZ_CLI_TEST_MODE" = merge-updates ]; then
    live="$FUZZ_CLI_TEST_ROOT/invocation/relative-data/corpus/text_ops"
    printf changed > "$live/b"
    printf 'new seed' > "$live/new"
  fi
  exit 0
fi
if [ -n "$fork" ]; then
  printf 'fuzz %s %s\n' "$TMPDIR" "$*" >> "$FUZZ_CLI_TEST_ROOT/log"
  if [ "$FUZZ_CLI_TEST_MODE" = countdown ]; then sleep 30; fi
  if [ "$FUZZ_CLI_TEST_MODE" = hang ]; then
    sh "$FUZZ_CLI_TEST_ROOT/tools/descendants" &
    printf '%s\n' "$!" > "$FUZZ_CLI_TEST_ROOT/child.pid"
    wait
  fi
  exit 43
fi
"#;

const LLVM: &str = r#"
if [ "$1" != export ] || [ "$2" != --summary-only ]; then echo unexpected-llvm-command >&2; exit 53; fi
printf '{"data":[{"totals":{"lines":{"count":100,"covered":95,"percent":95.0},"functions":{"count":10,"covered":8,"percent":80.0},"regions":{"count":50,"covered":25,"percent":50.0},"branches":{"count":0,"covered":0,"percent":0.0}}}]}\n'
"#;
