//! Builds of `main`, which its repository publishes under one tag.
//!
//! The name of an archive ends in its commit. `SHA256SUMS` lists the newest
//! build last, and the few before it so that a download which started stays
//! valid.

use crate::install::{download, Archive, Identity};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

const TAG: &str = "unstable";
const GIT_TIMEOUT: Duration = Duration::from_secs(40);

/// The commit of the newest build of the program `name` for `target`. `web` is
/// the page of its repository.
pub async fn newest(web: &str, name: &str, target: &str) -> Result<String, String> {
    let sums = download(&format!("{web}/releases/download/{TAG}/SHA256SUMS")).await?;
    let sums = String::from_utf8_lossy(&sums);
    newest_in(&sums, name, target)
        .map(str::to_owned)
        .ok_or_else(|| format!("no build of main is published for {target}"))
}

fn newest_in<'a>(sums: &'a str, name: &str, target: &str) -> Option<&'a str> {
    let start = format!("{name}-{target}-");
    let files = sums
        .lines()
        .filter_map(|line| line.split_whitespace().last());
    let mut commits = files.filter_map(|file| {
        let file = file.trim_start_matches('*');
        file.strip_prefix(&start)?.strip_suffix(".tar.gz")
    });
    commits.rfind(|commit| is_commit(commit))
}

/// Where the build of `commit` is.
pub fn archive(web: &str, name: &str, target: &str, commit: &str) -> Archive {
    Archive {
        release: format!("{web}/releases/download/{TAG}"),
        file: format!("{name}-{target}-{commit}.tar.gz"),
        identity: Identity::Commit(commit.to_owned()),
    }
}

/// Whether `commit` came to the `main` of `repo` after `running`. It did not if
/// `running` is on no such branch: nobody published it, and replacing it would
/// lose it. `cache` keeps the history of `main`, without any files.
pub async fn is_newer(
    cache: &Path,
    repo: &str,
    running: &str,
    commit: &str,
) -> Result<bool, String> {
    if running == commit {
        return Ok(false);
    }
    if !is_commit(running) {
        return Err("invalid build commit".into());
    }
    tokio::time::timeout(GIT_TIMEOUT, is_ancestor(cache, repo, running, commit))
        .await
        .unwrap_or_else(|_| Err("git check timed out".into()))
}

pub fn is_commit(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

async fn is_ancestor(
    cache: &Path,
    repo: &str,
    running: &str,
    commit: &str,
) -> Result<bool, String> {
    std::fs::create_dir_all(cache).map_err(|e| format!("cannot open update cache: {e}"))?;
    let graph = cache.join("main.git");
    if !graph.join("HEAD").exists() {
        git(cache, &["init", "--bare", "main.git"]).await?;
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
    let status = command(&graph, &["merge-base", "--is-ancestor", running, commit])
        .output()
        .await
        .map_err(|e| format!("cannot check ancestry: {e}"))?
        .status;
    match status.code() {
        Some(0) => Ok(true),
        // It fails with 128 for a commit that this history does not have.
        Some(1 | 128) => Ok(false),
        _ => Err(format!("git merge-base failed ({status})")),
    }
}

async fn git(dir: &Path, args: &[&str]) -> Result<(), String> {
    let out = command(dir, args)
        .output()
        .await
        .map_err(|e| format!("cannot run git: {e}"))?;
    if !out.status.success() {
        return Err(format!("git {} failed ({})", args[0], out.status));
    }
    Ok(())
}

fn command(dir: &Path, args: &[&str]) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("git");
    command
        .current_dir(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_build_listed_for_a_target_is_the_newest() {
        let [old, new, other] = ["a", "b", "c"].map(|digit| digit.repeat(40));
        let sums = format!(
            "00  smelt-x86_64-unknown-linux-musl-{old}.tar.gz\n\
             00 *smelt-x86_64-unknown-linux-musl-{new}.tar.gz\n\
             00  smelt-aarch64-apple-darwin-{other}.tar.gz\n\
             00  smelt-x86_64-unknown-linux-musl-abc.tar.gz\n"
        );
        let newest = |target| newest_in(&sums, "smelt", target);
        assert_eq!(newest("x86_64-unknown-linux-musl"), Some(&*new));
        assert_eq!(newest("aarch64-apple-darwin"), Some(&*other));
        assert_eq!(newest("x86_64-pc-windows-msvc"), None);
    }

    #[tokio::test]
    async fn only_a_later_commit_of_main_is_newer() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().to_str().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(repo)
                .args(["-c", "user.name=test"])
                .args(["-c", "user.email=test@example.org"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let commit = |message| {
            git(&["commit", "--allow-empty", "-m", message]);
            git(&["rev-parse", "HEAD"])
        };
        git(&["init", "-b", "main"]);
        let old = commit("old");
        let built = commit("built");
        let untested = commit("untested");
        git(&["checkout", "-b", "local", &old]);
        let local = commit("unpublished");

        let cache = dir.path().join("cache");
        for (running, expected) in [
            (&old, true),
            (&built, false),
            (&untested, false),
            (&local, false),
        ] {
            let newer = is_newer(&cache, repo, running, &built).await;
            assert_eq!(newer, Ok(expected));
        }
        assert!(is_newer(&cache, repo, "unknown", &built).await.is_err());
        assert!(is_newer(&cache, "missing", &old, &built).await.is_err());
    }
}
