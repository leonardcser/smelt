//! Shared harness runtime helpers.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;

/// Directory that never exists, so `PATH` lookups fail immediately.
const EMPTY_PATH: &str = "/nonexistent-smelt-fuzz";

/// Make every child-process spawn fail fast and identically on all machines.
///
/// The app probes `git`, `tput` and `systemd-inhibit` while building and
/// running. Left alone, those cost several milliseconds per spawn (roughly 28
/// processes per scenario), depend on the host's repository and installed
/// tools, and take a real sleep inhibitor on the machine running the fuzzer.
/// Scenarios exercise the "tool unavailable" paths instead.
fn isolate_child_processes() {
    std::env::set_var("PATH", EMPTY_PATH);
}

/// Engine simulations run serially, on paused time. Keep native session
/// files, model caches and logs inside this input's temporary directory.
pub fn with_engine_runtime<T>(body: impl AsyncFnOnce(&std::path::Path) -> T) -> T {
    let root = tempfile::Builder::new()
        .prefix("smelt-sim-")
        .tempdir()
        .expect("create simulation directory");
    let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
    for (name, dir) in [
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_STATE_HOME", "state"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_RUNTIME_DIR", "runtime"),
        ("CLAUDE_CONFIG_DIR", "claude"),
    ] {
        let path = root.path().join(dir);
        std::fs::create_dir(&path).expect("create simulation path");
        environment.set_var(name, path);
    }
    environment.set_var("PATH", EMPTY_PATH);
    environment.remove_var("SMELT_CLAUDE_CODE_EXECUTABLE");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("build simulation runtime");
    runtime.block_on(body(root.path()))
}

/// Restores the process environment and working directory from before an input
/// when dropped. Lua changes both for real (`smelt.os.setenv`), and the next
/// input in the same process must start from the same ones.
struct EnvironmentGuard {
    variables: BTreeMap<OsString, OsString>,
    directory: PathBuf,
}

impl EnvironmentGuard {
    fn capture() -> Self {
        Self {
            variables: environment(),
            directory: std::env::current_dir().expect("read working directory"),
        }
    }
}

fn environment() -> BTreeMap<OsString, OsString> {
    std::env::vars_os().collect()
}

impl Drop for EnvironmentGuard {
    fn drop(&mut self) {
        let current = environment();
        for name in current.keys() {
            if !self.variables.contains_key(name) {
                std::env::remove_var(name);
            }
        }
        for (name, value) in &self.variables {
            if current.get(name) != Some(value) {
                std::env::set_var(name, value);
            }
        }
        std::env::set_current_dir(&self.directory).expect("restore working directory");
    }
}

/// The app harness blocks its caller while waiting for spawned tasks. The
/// runtime stops before the environment is restored.
pub fn with_app_runtime<T>(label: &str, body: impl FnOnce() -> T) -> T {
    let _environment = EnvironmentGuard::capture();
    isolate_child_processes();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap_or_else(|e| panic!("test app setup failed: build tokio runtime for {label}: {e}"));
    let _guard = runtime.enter();
    body()
}
