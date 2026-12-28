//! Real CLI processes against isolated installations and a local HTTPS proxy.
//! No test contacts GitHub or replaces an installed executable.
#![cfg(unix)]

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;

struct Installation {
    _dir: tempfile::TempDir,
    exe: PathBuf,
    config: PathBuf,
}

impl Installation {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("smelt");
        fs::copy(env!("CARGO_BIN_EXE_smelt"), &exe).unwrap();
        let config = dir.path().join("config");
        fs::create_dir_all(config.join("smelt")).unwrap();
        Self {
            _dir: dir,
            exe,
            config,
        }
    }

    fn with_init_lua(source: &str) -> Self {
        let install = Self::new();
        fs::write(install.config.join("smelt/init.lua"), source).unwrap();
        install
    }

    /// `program` with this installation's private config, routing HTTPS
    /// through `proxy` when given.
    fn command(&self, program: &Path, proxy: Option<&str>) -> Command {
        let mut command = Command::new(program);
        command
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_CACHE_HOME", self._dir.path().join("cache"))
            .stdin(Stdio::null())
            .kill_on_drop(true);
        if let Some(proxy) = proxy {
            command
                .env("HTTPS_PROXY", proxy)
                .env("https_proxy", proxy)
                .env("NO_PROXY", "")
                .env("no_proxy", "");
        }
        command
    }

    async fn cli(&self, args: &[&str]) -> Value {
        self.cli_via(args, None).await
    }

    async fn cli_via(&self, args: &[&str], proxy: Option<&str>) -> Value {
        let mut command = self.command(&self.exe, proxy);
        command.args(args);
        let output = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, command.output())
            .await
            .expect("CLI deadline")
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("JSON report")
    }
}

struct Worker(u32);

impl Worker {
    /// The installer that `reply` tells of.
    fn of(reply: &Value) -> Self {
        let operation = reply["status"]["operation_id"].as_str().unwrap();
        let (_, pid) = operation.rsplit_once('-').unwrap();
        Self(pid.parse().unwrap())
    }

    fn kill(&mut self) {
        if self.0 != 0 {
            // This PID comes from the worker this test started in its private installation.
            assert_eq!(unsafe { libc::kill(self.0 as i32, libc::SIGKILL) }, 0);
            self.0 = 0;
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                libc::kill(self.0 as i32, libc::SIGKILL);
            }
        }
    }
}

async fn start(install: &Installation) -> (Worker, Value, TcpStream) {
    let (worker, report, connection, request) =
        start_with(install, &["upgrade", "--background", "--json"]).await;
    assert!(
        request.starts_with("CONNECT smeltagent.dev:443"),
        "{request}"
    );
    (worker, report, connection)
}

/// Start a background upgrade whose worker blocks on a local proxy. Returns
/// the worker, its acknowledgement, the held connection and the proxy request.
async fn start_with(install: &Installation, args: &[&str]) -> (Worker, Value, TcpStream, String) {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", proxy.local_addr().unwrap());
    let report = install.cli_via(args, Some(&url)).await;
    let worker = Worker::of(&report);
    let (stream, _) = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, proxy.accept())
        .await
        .expect("worker connects to local proxy")
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut request = String::new();
    loop {
        let mut line = String::new();
        tokio::time::timeout(
            smelt_test_support::wait::WATCHDOG,
            reader.read_line(&mut line),
        )
        .await
        .expect("proxy request deadline")
        .unwrap();
        assert!(!line.is_empty(), "worker closed proxy connection");
        if line == "\r\n" {
            break;
        }
        request.push_str(&line);
    }
    // Keep the response pending so the worker remains in a deterministic stage.
    (worker, report, reader.into_inner(), request)
}

async fn wait_for_unlock(exe: &Path) {
    let lock_path = exe.with_file_name(".smelt-upgrade.lock");
    tokio::time::timeout(
        smelt_test_support::wait::WATCHDOG,
        tokio::task::spawn_blocking(move || {
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(lock_path)
                .unwrap();
            file.lock().unwrap();
        }),
    )
    .await
    .expect("killed worker releases OS lock")
    .unwrap();
}

#[tokio::test]
async fn standalone_check_does_not_publish_status_or_block_installer() {
    let install = Installation::new();
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", proxy.local_addr().unwrap());
    let check = install
        .command(&install.exe, Some(&url))
        .args(["upgrade", "check", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (connection, _) = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, proxy.accept())
        .await
        .expect("check reaches local proxy")
        .unwrap();
    let mut reader = BufReader::new(connection);
    loop {
        let mut line = String::new();
        let bytes = tokio::time::timeout(
            smelt_test_support::wait::WATCHDOG,
            reader.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(bytes > 0);
        if line == "\r\n" {
            break;
        }
    }
    assert!(!install.exe.with_file_name(".smelt-upgrade.lock").exists());
    assert!(!install
        .exe
        .with_file_name(".smelt-upgrade.status.json")
        .exists());
    assert!(install.cli(&["upgrade", "status", "--json"]).await["status"].is_null());

    // The check is still pending, but another session can start an installer.
    let (mut worker, started, _worker_connection) = start(&install).await;
    let status_path = install.exe.with_file_name(".smelt-upgrade.status.json");
    let before = fs::read(&status_path).unwrap();
    // Refuse the GitHub fallback after rejecting the feed request.
    drop(proxy);
    reader
        .get_mut()
        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
        .await
        .unwrap();
    let output = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, check.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !output.status.success(),
        "local proxy rejects the standalone check"
    );
    assert_eq!(
        fs::read(&status_path).unwrap(),
        before,
        "check failure must not overwrite installer status"
    );
    let status = install.cli(&["upgrade", "status", "--json"]).await;
    assert_eq!(
        status["status"]["operation_id"],
        started["status"]["operation_id"]
    );
    assert_eq!(status["status"]["running"], true);
    worker.kill();
    wait_for_unlock(&install.exe).await;
}

#[tokio::test]
async fn killing_initiating_process_group_does_not_kill_worker() {
    let install = Installation::new();
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", proxy.local_addr().unwrap());
    let mut parent = install.command(Path::new("sh"), Some(&url));
    parent
        .args([
            "-c",
            "\"$1\" upgrade --background --json; read hold",
            "upgrade-parent",
        ])
        .arg(&install.exe)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut parent = parent.spawn().unwrap();
    let group = parent.id().unwrap() as i32;
    let mut output = BufReader::new(parent.stdout.take().unwrap());
    let mut line = String::new();
    tokio::time::timeout(
        smelt_test_support::wait::WATCHDOG,
        output.read_line(&mut line),
    )
    .await
    .expect("parent receives worker acknowledgement")
    .unwrap();
    let report: Value = serde_json::from_str(&line).unwrap();
    let mut worker = Worker::of(&report);
    let (_connection, _) = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, proxy.accept())
        .await
        .expect("worker reaches proxy")
        .unwrap();
    // Kill exactly the fresh process group this test created, like UI task cancellation.
    assert_eq!(unsafe { libc::kill(-group, libc::SIGKILL) }, 0);
    parent.wait().await.unwrap();
    let status = install.cli(&["upgrade", "status", "--json"]).await;
    assert_eq!(status["status"]["running"], true);
    assert_eq!(
        status["status"]["operation_id"],
        report["status"]["operation_id"]
    );
    worker.kill();
    wait_for_unlock(&install.exe).await;
}

#[tokio::test]
async fn sessions_follow_detached_worker_without_network_or_duplicate_installs() {
    let install = Installation::new();
    assert!(install.cli(&["upgrade", "status", "--json"]).await["status"].is_null());
    let (mut worker, started, _connection) = start(&install).await;
    assert!(
        started["latest"].is_null(),
        "startup does not wait for the check"
    );
    assert!(
        started["status"]["target"].is_null(),
        "checking has no target yet"
    );

    // The initiating CLI has already exited. The detached installer still owns the lock.
    let status = install.cli(&["upgrade", "status", "--json"]).await;
    assert_eq!(status["status"]["running"], true);
    assert_eq!(
        status["status"]["operation_id"],
        started["status"]["operation_id"]
    );

    for args in [
        vec!["upgrade", "--json"],
        vec!["upgrade", "--background", "--json", "--channel", "unstable"],
    ] {
        let attached = install.cli(&args).await;
        assert_eq!(
            attached["status"]["operation_id"],
            started["status"]["operation_id"]
        );
        assert_eq!(
            attached["status"]["channel"], "stable",
            "report actual active channel"
        );
    }
    worker.kill();
    wait_for_unlock(&install.exe).await;
    let interrupted = install.cli(&["upgrade", "status", "--json"]).await;
    assert_eq!(interrupted["status"]["running"], false);
    assert_eq!(interrupted["status"]["stage"], "interrupted");

    // Both files still exist. Neither prevents a new operation taking ownership.
    let (mut replacement, restarted, _connection) = start(&install).await;
    assert_ne!(
        restarted["status"]["operation_id"],
        started["status"]["operation_id"]
    );
    assert_eq!(restarted["status"]["stage"], "checking");
    replacement.kill();
    wait_for_unlock(&install.exe).await;
}

#[tokio::test]
async fn upgrade_without_channel_flag_follows_the_configured_channel() {
    // Real configs draw on the screen; the CLI evaluates them without a terminal.
    let install = Installation::with_init_lua(
        r#"
            require("smelt.plugins.which_key")
            require("smelt.plugins.goal")
            smelt.theme.apply("catppuccin-latte")
            assert(smelt.theme.current().light)
            smelt.theme.set("Normal", { fg = { light = 81, dark = 33 }, bold = true })
            assert(smelt.theme.get("Normal").fg == 81)
            assert(not smelt.theme.session().theme)
            smelt.paint.frame(function() end, { name = "tint" })
            smelt.ui.leaf(smelt.paint.new(function() end))
            smelt.settings.autoupgrade_channel = "unstable"
        "#,
    );
    // This binary is built from source, which only the unstable channel refuses.
    let unreachable = Some("http://127.0.0.1:9");
    let output = install
        .command(&install.exe, unreachable)
        .args(["upgrade", "check", "--json"])
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("the unstable channel only upgrades published builds"),
        "{stderr}"
    );
    let status = install.cli(&["upgrade", "status", "--json"]).await;
    assert!(status["current_order"].is_null(), "{status}");

    let (mut worker, started, _connection, request) = start_with(
        &install,
        &["upgrade", "--background", "--json", "--channel", "stable"],
    )
    .await;
    assert_eq!(started["status"]["channel"], "stable", "the flag wins");
    assert!(
        request.starts_with("CONNECT smeltagent.dev:443"),
        "{request}"
    );
    worker.kill();
    wait_for_unlock(&install.exe).await;
}

#[tokio::test]
async fn upgrade_without_channel_flag_refuses_a_broken_config() {
    let install = Installation::with_init_lua("error('broken config')");
    let output = install
        .command(&install.exe, None)
        .args(["upgrade", "check", "--json"])
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("broken config") && stderr.contains("pass --channel"),
        "{stderr}"
    );
    assert!(install.cli(&["upgrade", "status", "--json"]).await["status"].is_null());
}

/// Another program may let smelt upgrade by itself. It reads these fields.
#[tokio::test]
async fn upgrade_by_itself_follows_the_autoupgrade_setting() {
    let install = Installation::with_init_lua(r#"smelt.settings.autoupgrade = "off""#);
    let cache = install._dir.path().join("cache/smelt/upgrade");
    fs::create_dir_all(&cache).unwrap();
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let releases = serde_json::json!({
        "answer": { "releases": [{ "version": "99.0.0", "date": "2026-12-27", "notes": "New" }] },
        "checked": now,
    });
    fs::write(cache.join("stable.json"), releases.to_string()).unwrap();
    // Without the setting, this starts a worker.
    let args = ["upgrade", "--background", "--policy", "auto", "--json"];
    let report = install.cli(&args).await;
    assert_eq!(report["latest"], "v99.0.0");
    assert_eq!(report["update"], true);
    assert!(report["current"].is_string() && report["installed"].is_null());
    assert!(install.cli(&["upgrade", "status", "--json"]).await["status"].is_null());
}
