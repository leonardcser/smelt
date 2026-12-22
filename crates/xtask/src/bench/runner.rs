//! Builds the test binaries that hold the in-process workloads and runs one
//! workload per process.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};
use smelt_test_support::bench::{record_to, OUT_VAR};

/// Release code generation with symbols, so a profile explains the same code
/// that was timed.
const PROFILE: &str = "bench-cpu";
/// Names a directory from `bench bundle` to run instead of building.
const BUNDLE_VAR: &str = "SMELT_BENCH_BUNDLE";

/// One ignored test that measures something.
#[derive(Clone, Copy, Debug)]
pub struct Workload {
    pub package: &'static str,
    pub test: &'static str,
    pub features: &'static [&'static str],
    /// The integration test file that holds it, or the library.
    file: Option<&'static str>,
}

impl Workload {
    pub const fn new(
        package: &'static str,
        test: &'static str,
        features: &'static [&'static str],
    ) -> Self {
        Self {
            package,
            test,
            features,
            file: None,
        }
    }

    /// A workload in `tests/<file>.rs` that drives the smelt binary.
    pub const fn integration(file: &'static str, test: &'static str) -> Self {
        Self {
            package: "smelt-agent",
            test,
            features: &[],
            file: Some(file),
        }
    }
}

/// Run `workload` in a process of its own, on `cpus` unless empty.
pub fn run(workload: &Workload, env: &[(String, String)], cpus: &[usize]) -> Result<(), String> {
    let executable = executable(workload)?;
    let name = resolve(&executable, workload.test)?;
    eprintln!("running {} from {}", workload.test, executable.display());
    let mut command = Command::new(&executable);
    command
        .arg(name)
        .args(["--exact", "--ignored", "--nocapture", "--test-threads=1"])
        .env("LC_ALL", "C")
        .envs(env.iter().map(|(key, value)| (key, value)));
    if let Some(bundle) = std::env::var_os(BUNDLE_VAR) {
        command.env(
            "SMELT_LIFECYCLE_BENCH_TARGET",
            Path::new(&bundle).join("smelt"),
        );
    }
    pin(&mut command, cpus);
    let child = command
        .spawn()
        .map_err(|error| format!("spawn {}: {error}", executable.display()))?;
    let (success, usage) = wait(child)?;
    if !success {
        return Err("the workload failed".into());
    }
    if let Some((peak_rss_mib, cpu_seconds)) = usage {
        let out = env
            .iter()
            .find(|(var, _)| var == OUT_VAR)
            .map(|(_, path)| PathBuf::from(path))
            .or_else(|| std::env::var_os(OUT_VAR).map(PathBuf::from));
        // Includes the fixtures, so compare it only with the same workload.
        for (metric, unit, value) in [("peak_rss", "MiB", peak_rss_mib), ("cpu", "s", cpu_seconds)]
        {
            record_to(
                out.as_deref(),
                "process",
                workload.test,
                metric,
                unit,
                &[value],
            );
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn pin(command: &mut Command, cpus: &[usize]) {
    use std::os::unix::process::CommandExt;

    if cpus.is_empty() {
        return;
    }
    let cpus = cpus.to_vec();
    // SAFETY: sched_setaffinity is async-signal-safe and reads only `set`.
    unsafe {
        command.pre_exec(move || {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            for cpu in &cpus {
                libc::CPU_SET(*cpu, &mut set);
            }
            match libc::sched_setaffinity(0, size_of_val(&set), &set) {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            }
        });
    }
}

#[cfg(not(target_os = "linux"))]
pub fn pin(_command: &mut Command, _cpus: &[usize]) {}

/// Whether the child succeeded, its peak memory in MiB and its CPU seconds.
///
/// The peak in `rusage` starts at the memory this process had when it forked,
/// so the peak comes from `/proc`, which starts over at exec. It misses only
/// growth in the last milliseconds before the exit.
#[cfg(unix)]
pub fn wait(child: std::process::Child) -> Result<(bool, Option<(f64, f64)>), String> {
    let (mut status, mut peak_kib) = (0, 0);
    // SAFETY: `usage` is plain data that wait4 fills.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let path = format!("/proc/{}/status", child.id());
    loop {
        if let Some(kib) = std::fs::read_to_string(&path).ok().and_then(|text| {
            let line = text.lines().find_map(|line| line.strip_prefix("VmHWM:"))?;
            line.split_whitespace().next()?.parse::<u64>().ok()
        }) {
            peak_kib = kib;
        }
        // SAFETY: both pointers outlive the call.
        match unsafe { libc::wait4(child.id() as i32, &mut status, libc::WNOHANG, &mut usage) } {
            0 => std::thread::sleep(std::time::Duration::from_millis(1)),
            -1 => return Err(format!("wait: {}", std::io::Error::last_os_error())),
            _ => break,
        }
    }
    let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
    Ok((
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        Some((
            peak_kib as f64 / 1024.0,
            seconds(usage.ru_utime) + seconds(usage.ru_stime),
        )),
    ))
}

#[cfg(not(unix))]
pub fn wait(mut child: std::process::Child) -> Result<(bool, Option<(f64, f64)>), String> {
    let status = child.wait().map_err(|error| format!("wait: {error}"))?;
    Ok((status.success(), None))
}

/// Build the binaries that `workloads` need.
pub fn prepare(workloads: &[Workload]) -> Result<(), String> {
    workloads
        .iter()
        .try_for_each(|workload| executable(workload).map(drop))
}

/// Copy the binaries of `workloads`, smelt and this tool to `dir`, to run on
/// a machine without a toolchain: `SMELT_BENCH_BUNDLE=DIR DIR/xtask bench ...`.
pub fn bundle(dir: &Path, workloads: &[Workload]) {
    let copy = || -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        for workload in workloads {
            let target = dir.join(workload.package);
            if !target.exists() {
                std::fs::copy(executable(workload)?, target).map_err(|error| error.to_string())?;
            }
        }
        for (package, binary) in [("smelt-agent", "smelt"), ("xtask", "xtask")] {
            let built = build(&["build", "-p", package, "--bin", binary], package)?;
            std::fs::copy(built, dir.join(binary)).map_err(|error| error.to_string())?;
        }
        std::fs::write(dir.join("commit"), commit()).map_err(|error| error.to_string())
    };
    if let Err(error) = copy() {
        eprintln!("bench bundle: {error}");
        std::process::exit(1);
    }
}

fn executable(workload: &Workload) -> Result<PathBuf, String> {
    if let Some(bundle) = std::env::var_os(BUNDLE_VAR) {
        let path = Path::new(&bundle).join(workload.package);
        return path
            .is_file()
            .then_some(path)
            .ok_or_else(|| format!("the bundle lacks {}", workload.package));
    }
    static BUILT: OnceLock<Mutex<HashMap<&'static str, PathBuf>>> = OnceLock::new();
    let mut built = BUILT.get_or_init(Mutex::default).lock().unwrap();
    if let Some(path) = built.get(workload.package) {
        return Ok(path.clone());
    }
    let mut args = vec!["test", "-p", workload.package, "--no-run"];
    match workload.file {
        Some(file) => args.extend(["--test", file]),
        None => args.push("--lib"),
    }
    let features = workload.features.join(",");
    if !features.is_empty() {
        args.extend(["--features", &features]);
    }
    let path = build(&args, workload.package)?;
    built.insert(workload.package, path.clone());
    Ok(path)
}

/// Run a Cargo build and return the executable it made for `package`.
fn build(args: &[&str], package: &str) -> Result<PathBuf, String> {
    let output = Command::new("cargo")
        .args(args)
        .args([
            "--profile",
            PROFILE,
            "--message-format=json-render-diagnostics",
        ])
        .stderr(std::process::Stdio::inherit())
        .output()
        .map_err(|error| format!("spawn cargo: {error}"))?;
    if !output.status.success() {
        return Err(format!("cargo {} failed", args.join(" ")));
    }
    let manifest = |value: &Value| {
        value["manifest_path"]
            .as_str()
            .map(Path::new)
            .and_then(Path::parent)
            .map(Path::to_path_buf)
    };
    let root = package_root(package)?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|value| manifest(value).as_deref() == Some(&root))
        // An integration test builds the binaries it drives as well.
        .filter(|value| value["profile"]["test"] == (args[0] == "test"))
        .filter_map(|value| value["executable"].as_str().map(PathBuf::from))
        .next_back()
        .ok_or_else(|| format!("cargo reported no executable for {package}"))
}

fn package_root(package: &str) -> Result<PathBuf, String> {
    let root = crate::repo_root();
    let directory = match package {
        "smelt-agent" => root.clone(),
        name => root
            .join("crates")
            .join(name.strip_prefix("smelt-").unwrap_or(name)),
    };
    directory
        .canonicalize()
        .map_err(|error| format!("{}: {error}", directory.display()))
}

/// The full name of the one ignored test that `filter` matches.
fn resolve(executable: &Path, filter: &str) -> Result<String, String> {
    let output = Command::new(executable)
        .args([filter, "--ignored", "--list", "--format=terse"])
        .output()
        .map_err(|error| format!("list workloads in {}: {error}", executable.display()))?;
    if !output.status.success() {
        return Err(format!(
            "list workloads: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let listing = String::from_utf8_lossy(&output.stdout);
    let matches: Vec<_> = listing
        .lines()
        .filter_map(|line| line.strip_suffix(": test"))
        .collect();
    match matches.as_slice() {
        [name] => Ok((*name).to_owned()),
        _ => Err(format!(
            "`{filter}` matched {} ignored tests; expected exactly one",
            matches.len()
        )),
    }
}

/// Start the results in `out` with what they were measured on.
pub fn write_provenance(out: &Path) -> std::io::Result<()> {
    let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    let cpu = read("/proc/cpuinfo")
        .lines()
        .find_map(|line| line.strip_prefix("model name")?.split_once(": "))
        .map(|(_, name)| name.to_owned());
    let commit = std::env::var_os(BUNDLE_VAR)
        .and_then(|bundle| std::fs::read_to_string(Path::new(&bundle).join("commit")).ok())
        .unwrap_or_else(commit);
    let line = json!({
        "type": "run",
        "commit": commit,
        "profile": PROFILE,
        "host": read("/proc/sys/kernel/hostname").trim(),
        "kernel": read("/proc/sys/kernel/osrelease").trim(),
        "cpu": cpu,
        "cpus": std::thread::available_parallelism().map_or(0, usize::from),
        "load": read("/proc/loadavg").trim(),
        "unix_time": std::time::UNIX_EPOCH.elapsed().map_or(0, |since| since.as_secs()),
    });
    writeln!(std::fs::File::create_new(out)?, "{line}")
}

fn commit() -> String {
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(crate::repo_root())
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .unwrap_or_default()
    };
    let dirty = !git(&["status", "--porcelain"]).is_empty();
    format!(
        "{}{}",
        git(&["rev-parse", "HEAD"]),
        if dirty { "-dirty" } else { "" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filter_must_match_one_ignored_test() {
        let executable = std::env::current_exe().unwrap();
        assert_eq!(
            resolve(&executable, "selection_fixture_one").unwrap(),
            "bench::runner::tests::selection_fixture_one"
        );
        for filter in [
            "missing_workload",
            "selection_fixture_",
            "a_filter_must_match_one_ignored_test",
        ] {
            assert!(resolve(&executable, filter).is_err(), "accepted {filter}");
        }
    }

    #[test]
    #[ignore = "selection fixture, not a workload"]
    fn selection_fixture_one() {}

    #[test]
    #[ignore = "selection fixture, not a workload"]
    fn selection_fixture_two() {}
}
