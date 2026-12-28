use super::*;
use std::path::Path;
use std::process::Output;

/// Runs `script` with `sh -c` inside a sandbox that may write only `writable`.
/// `None` when this machine has no backend, so the test has nothing to check.
fn run(writable: &[&Path], script: &str) -> Option<Output> {
    let writable: Vec<_> = writable.iter().map(|path| (*path, Reach::Write)).collect();
    run_with(&policy(&writable), script)
}

/// A policy that makes every other path read-only.
fn policy(paths: &[(&Path, Reach)]) -> Policy {
    Policy {
        paths: paths
            .iter()
            .map(|(path, reach)| (path.to_path_buf(), *reach))
            .collect(),
        ..Policy::default()
    }
}

fn run_with(policy: &Policy, script: &str) -> Option<Output> {
    if let Err(reason) = backend() {
        eprintln!("sandbox unavailable, skipping: {reason}");
        return None;
    }
    let output = command("sh", policy)
        .unwrap()
        .arg("-c")
        .arg(script)
        .output()
        .unwrap();
    Some(output)
}

fn succeeded(output: &Output) -> bool {
    output.status.success()
}

#[test]
fn writes_inside_a_writable_directory_succeed() {
    let dir = tempfile::tempdir().unwrap();
    let script = format!(
        "mkdir {0}/sub && echo hi > {0}/sub/a && mv {0}/sub/a {0}/b && rm {0}/b && rmdir {0}/sub",
        dir.path().display()
    );
    let Some(output) = run(&[dir.path()], &script) else {
        return;
    };
    assert!(succeeded(&output), "{output:?}");
}

#[test]
fn writes_outside_writable_directories_fail() {
    let allowed = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let target = other.path().join("a");
    let Some(output) = run(
        &[allowed.path()],
        &format!("echo hi > {}", target.display()),
    ) else {
        return;
    };
    assert!(!succeeded(&output));
    assert!(!target.exists());
}

#[test]
fn deleting_outside_writable_directories_fails() {
    let other = tempfile::tempdir().unwrap();
    let target = other.path().join("keep");
    std::fs::write(&target, "data").unwrap();
    let Some(output) = run(&[], &format!("rm -f {}", target.display())) else {
        return;
    };
    assert!(!succeeded(&output));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "data");
}

#[test]
fn reads_stay_unrestricted() {
    let other = tempfile::tempdir().unwrap();
    let target = other.path().join("a");
    std::fs::write(&target, "visible").unwrap();
    let Some(output) = run(&[], &format!("cat {}", target.display())) else {
        return;
    };
    assert!(succeeded(&output));
    assert_eq!(output.stdout, b"visible");
}

#[test]
fn standard_streams_and_null_device_stay_writable() {
    let Some(output) = run(
        &[],
        "echo out > /dev/stdout && echo err > /dev/stderr && echo x > /dev/null",
    ) else {
        return;
    };
    assert!(succeeded(&output), "{output:?}");
    assert_eq!(output.stdout, b"out\n");
    assert_eq!(output.stderr, b"err\n");
}

#[test]
fn sandboxed_processes_can_allocate_a_pty() {
    let Some(output) = run(&[], "python3 -c 'import os; os.openpty()'") else {
        return;
    };
    assert!(succeeded(&output), "{output:?}");
}

#[test]
fn child_processes_inherit_the_sandbox() {
    let other = tempfile::tempdir().unwrap();
    let target = other.path().join("a");
    let script = format!("sh -c 'sh -c \"echo hi > {}\"'", target.display());
    let Some(output) = run(&[], &script) else {
        return;
    };
    assert!(!succeeded(&output));
    assert!(!target.exists());
}

#[test]
fn missing_writable_paths_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    let Some(output) = run(
        &[&missing, dir.path()],
        &format!("touch {}/a", dir.path().display()),
    ) else {
        return;
    };
    assert!(succeeded(&output), "{output:?}");
}

#[test]
fn hidden_paths_can_be_neither_read_nor_written() {
    let home = tempfile::tempdir().unwrap();
    let secrets = home.path().join("secrets");
    let open = home.path().join("open");
    std::fs::create_dir(&secrets).unwrap();
    std::fs::create_dir(&open).unwrap();
    std::fs::write(secrets.join("key"), "secret").unwrap();
    std::fs::write(open.join("notes"), "visible").unwrap();
    let policy = Policy {
        write_elsewhere: true,
        ..policy(&[(&secrets, Reach::Hidden)])
    };
    let read_secret = format!("cat {}", secrets.join("key").display());
    let Some(output) = run_with(&policy, &read_secret) else {
        return;
    };
    assert!(!succeeded(&output));
    assert!(output.stdout.is_empty());

    let write_secret = format!("echo x > {}", secrets.join("new").display());
    let output = run_with(&policy, &write_secret).unwrap();
    assert!(!succeeded(&output));
    assert!(!secrets.join("new").exists());

    // Writes stay unrestricted outside hidden paths.
    let other = format!(
        "cat {} && echo x > {}",
        open.join("notes").display(),
        open.join("new").display()
    );
    let output = run_with(&policy, &other).unwrap();
    assert!(succeeded(&output), "{output:?}");
    assert_eq!(output.stdout, b"visible");
    assert!(open.join("new").exists());
}

#[test]
fn readable_paths_inside_hidden_ones_stay_readable() {
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join("ssh");
    std::fs::create_dir(&ssh).unwrap();
    std::fs::write(ssh.join("id"), "secret").unwrap();
    std::fs::write(ssh.join("known_hosts"), "hosts").unwrap();
    let policy = policy(&[
        (home.path(), Reach::Write),
        (&ssh, Reach::Hidden),
        (&ssh.join("known_hosts"), Reach::Read),
    ]);
    let Some(output) = run_with(
        &policy,
        &format!("cat {}", ssh.join("known_hosts").display()),
    ) else {
        return;
    };
    assert!(succeeded(&output), "{output:?}");
    assert_eq!(output.stdout, b"hosts");
    let write = format!("echo changed > {}", ssh.join("known_hosts").display());
    assert!(!succeeded(&run_with(&policy, &write).unwrap()));
    let output = run_with(&policy, &format!("cat {}", ssh.join("id").display())).unwrap();
    assert!(!succeeded(&output));
}

#[test]
fn hidden_paths_inside_writable_ones_stay_hidden_without_blocking_new_entries() {
    let workspace = tempfile::tempdir().unwrap();
    let ws = workspace.path();
    std::fs::create_dir(ws.join("secrets")).unwrap();
    std::fs::write(ws.join("secrets/key"), "secret").unwrap();
    std::fs::write(ws.join(".env"), "KEY=secret").unwrap();
    let policy = policy(&[
        (ws, Reach::Write),
        (&ws.join("secrets"), Reach::Hidden),
        (&ws.join(".env"), Reach::Hidden),
    ]);
    let script = format!(
        "echo x > {0}/new && mkdir {0}/target && grep -r KEY {0}",
        ws.display()
    );
    let Some(output) = run_with(&policy, &script) else {
        return;
    };
    assert!(ws.join("new").exists(), "{output:?}");
    assert!(ws.join("target").is_dir(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    for secret in ["secrets/key", ".env"] {
        let script = format!("cat {0} || echo x >> {0}", ws.join(secret).display());
        let output = run_with(&policy, &script).unwrap();
        assert!(!succeeded(&output), "{secret}: {output:?}");
    }
    assert_eq!(
        std::fs::read_to_string(ws.join(".env")).unwrap(),
        "KEY=secret"
    );
}

/// A test binary cannot rely on a socket client being installed, so it runs
/// itself inside the sandbox as one.
#[test]
fn sockets_in_hidden_directories_cannot_be_reached() {
    use std::os::unix::net::{UnixListener, UnixStream};
    const SOCKET: &str = "SMELT_SANDBOX_TEST_SOCKET";
    if let Some(path) = std::env::var_os(SOCKET) {
        UnixStream::connect(path).unwrap();
        return;
    }
    if backend().is_err() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let hidden = dir.path().join("hidden");
    let shown = hidden.join("shown");
    std::fs::create_dir_all(&shown).unwrap();
    let connects = |socket: &Path| {
        let _listener = UnixListener::bind(socket).unwrap();
        let policy = policy(&[(&hidden, Reach::Hidden), (&shown, Reach::Read)]);
        let output = command(std::env::current_exe().unwrap(), &policy)
            .unwrap()
            .args([
                "--exact",
                "tests::sockets_in_hidden_directories_cannot_be_reached",
            ])
            .env(SOCKET, socket)
            .output()
            .unwrap();
        succeeded(&output)
    };
    assert!(connects(&dir.path().join("open")));
    assert!(!connects(&hidden.join("control")));
    assert!(connects(&shown.join("completion")));
}

#[test]
fn hidden_environment_variables_are_removed() {
    let policy = Policy {
        hidden_env: vec!["SMELT_SANDBOX_TEST_KEY".into()],
        ..Policy::default()
    };
    if backend().is_err() {
        return;
    }
    // Inherited, as a key exported in the user's shell is. nextest runs
    // each test in its own process.
    std::env::set_var("SMELT_SANDBOX_TEST_KEY", "secret");
    std::env::set_var("SMELT_SANDBOX_TEST_KEEP", "kept");
    let output = command("sh", &policy)
        .unwrap()
        .arg("-c")
        .arg("echo \"[$SMELT_SANDBOX_TEST_KEY][$SMELT_SANDBOX_TEST_KEEP]\"")
        .output()
        .unwrap();
    assert_eq!(output.stdout, b"[][kept]\n");
}

#[test]
fn readonly_paths_inside_writable_ones_cannot_change() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("file"), "kept").unwrap();
    let policy = policy(&[(temp.path(), Reach::Write), (&project, Reach::Read)]);
    let script = format!(
        "echo x > {0}/other && ! echo x > {1}/file && ! echo x > {1}/new && ! rm {1}/file && cat {1}/file",
        temp.path().display(),
        project.display()
    );
    let Some(output) = run_with(&policy, &script) else {
        return;
    };
    assert!(succeeded(&output), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(project.join("file")).unwrap(),
        "kept"
    );
    assert!(temp.path().join("other").exists());
    assert!(!project.join("new").exists());
}

#[test]
fn only_entries_that_change_what_they_inherit_are_enforced() {
    let policy = policy(&[
        (Path::new("/tmp"), Reach::Write),
        (Path::new("/tmp/ws"), Reach::Write),
        (Path::new("/tmp-other"), Reach::Read),
        (Path::new("/home/u/ws"), Reach::Write),
        (Path::new("/home/u/ws/.env"), Reach::Hidden),
        (Path::new("/home/u/.ssh"), Reach::Hidden),
        (Path::new("/home/u/.ssh/id"), Reach::Hidden),
        (Path::new("/home/u/.ssh/known_hosts"), Reach::Read),
    ]);
    let changes: Vec<_> = policy.changes().collect();
    assert_eq!(
        changes,
        [
            (Path::new("/home/u/.ssh"), Reach::Hidden),
            (Path::new("/home/u/.ssh/known_hosts"), Reach::Read),
            (Path::new("/home/u/ws"), Reach::Write),
            (Path::new("/home/u/ws/.env"), Reach::Hidden),
            (Path::new("/tmp"), Reach::Write),
        ]
    );
}
