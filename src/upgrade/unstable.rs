//! Compare against the exact commit Cargo will install. Never use the user's
//! working tree: a source build may be running in an unrelated repository.
use serde::{Deserialize, Serialize};
use smelt_harness::releases::{lock, now, recent, HOUR, RETRY};
use std::{fs, path::Path, process::Stdio, time::Duration};

#[derive(Serialize, Deserialize)]
struct Check {
    base: String,
    result: Option<(String, bool)>,
    checked: u64,
}

fn valid(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) async fn check(
    dir: &Path,
    repo: &str,
    local: Option<&str>,
    force: bool,
) -> Result<(String, bool), String> {
    let base = local
        .ok_or("the unstable channel needs the build commit; this binary was built without git")?;
    if !valid(base) {
        return Err("invalid build commit".into());
    }
    let _guard = lock(dir, "unstable").await?;
    let path = dir.join("unstable.json");
    if !force {
        if let Some(cached) = fs::read(&path)
            .ok()
            .and_then(|v| serde_json::from_slice::<Check>(&v).ok())
        {
            if cached.base == base {
                match cached.result {
                    Some((head, update)) if valid(&head) && recent(cached.checked, HOUR) => {
                        return Ok((head, update))
                    }
                    None if recent(cached.checked, RETRY) => {
                        return Err("git check failed recently; retry later".into())
                    }
                    _ => {}
                }
            }
        }
    }
    let result = tokio::time::timeout(Duration::from_secs(40), compare(dir, repo, base))
        .await
        .unwrap_or_else(|_| Err("git check timed out".into()));
    let entry = Check {
        base: base.into(),
        result: result.as_ref().ok().cloned(),
        checked: now(),
    };
    let _ = smelt_paths::write_atomic(
        &path,
        &serde_json::to_vec(&entry).expect("check serializes"),
    );
    result
}

fn command(dir: &Path, args: &[&str]) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    cmd.current_dir(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    cmd
}

async fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = command(dir, args)
        .output()
        .await
        .map_err(|e| format!("cannot run git: {e}"))?;
    if !out.status.success() {
        return Err(format!("git {} failed ({})", args[0], out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

async fn compare(dir: &Path, repo: &str, base: &str) -> Result<(String, bool), String> {
    let remote = git(dir, &["ls-remote", "--exit-code", repo, "refs/heads/main"]).await?;
    let head = remote
        .split_whitespace()
        .next()
        .filter(|sha| valid(sha))
        .ok_or("invalid main commit")?;
    if head == base {
        return Ok((head.into(), false));
    }
    // Keep only main's commit history, without file trees or blobs.
    let graph = dir.join("main.git");
    if !graph.join("HEAD").exists() {
        git(dir, &["init", "--bare", "main.git"]).await?;
    }
    git(
        &graph,
        &[
            "fetch",
            "--no-tags",
            "--filter=tree:0",
            repo,
            "+refs/heads/main:refs/heads/main",
        ],
    )
    .await?;
    let fetched = git(&graph, &["rev-parse", "refs/heads/main"]).await?;
    if fetched != head {
        return Err("main changed during check; retry".into());
    }
    // An unpublished commit is absent from this repository. Neither a
    // missing commit nor a divergent one is safe to replace.
    let status = command(&graph, &["merge-base", "--is-ancestor", base, head])
        .output()
        .await
        .map_err(|e| format!("cannot check ancestry: {e}"))?
        .status;
    let update = match status.code() {
        Some(0) => true,
        Some(1 | 128) => false,
        _ => return Err(format!("git merge-base failed ({status})")),
    };
    Ok((head.into(), update))
}
