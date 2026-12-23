//! Repository facts: root, branch, upstream, remotes and the default branch.

use super::*;
use lua_doc_derive::LuaRecord;

/// Facts about the repository that contains a directory, from `git.repo`.
#[derive(Debug, PartialEq, Eq, LuaRecord)]
#[lua(name = "smelt.git.Repo")]
pub struct Repo {
    /// Absolute path of the worktree root.
    pub root: PathBuf,
    /// Checked-out branch; nil when `HEAD` is detached.
    pub branch: Option<String>,
    /// The branch's upstream; nil when it has none.
    pub upstream: Option<Upstream>,
    /// The branch's remote: its upstream's remote, else `remote.pushDefault`,
    /// else `origin`, else the only remote. Nil when several remotes leave it
    /// ambiguous.
    pub remote: Option<String>,
    /// The `HEAD` branch of `remote`, else a local `main` or `master`.
    pub default_branch: Option<String>,
    /// Every remote, in `git remote` order.
    pub remotes: Vec<Remote>,
}

/// The upstream branch a local branch tracks.
#[derive(Debug, PartialEq, Eq, LuaRecord)]
#[lua(name = "smelt.git.Upstream")]
pub struct Upstream {
    /// Short name such as `origin/main`.
    pub name: String,
    /// Remote name; nil when the upstream is a local branch.
    pub remote: Option<String>,
    /// Branch name on the remote, such as `main`.
    pub branch: String,
    /// The upstream ref does not exist, e.g. the branch was never pushed or
    /// was deleted on the remote.
    pub gone: bool,
}

/// A configured Git remote.
#[derive(Debug, PartialEq, Eq, LuaRecord)]
#[lua(name = "smelt.git.Remote")]
pub struct Remote {
    /// Remote name, such as `origin`.
    pub name: String,
    /// Fetch URL.
    pub url: String,
    /// Browser URL `https://host/owner/repo` derived from `url`; nil for
    /// local paths.
    pub web_url: Option<String>,
}

/// Read the repository that contains `cwd`. Reads local refs and config only;
/// no fetch runs.
pub async fn repo(cwd: PathBuf, cancel: CancellationToken) -> Result<Repo, String> {
    let root = text(git(&cwd, &args(&["rev-parse", "--show-toplevel"]), &cancel).await?)
        .map_err(|_| "not a Git repository".to_string())?;
    let root = PathBuf::from(root);
    let branch = text(
        git(
            &root,
            &args(&["symbolic-ref", "--quiet", "--short", "HEAD"]),
            &cancel,
        )
        .await?,
    )
    .ok();
    let upstream = match &branch {
        Some(branch) => upstream(&root, branch, &cancel).await?,
        None => None,
    };
    let remotes = remotes(&root, &cancel).await?;
    let remote = match upstream
        .as_ref()
        .and_then(|upstream| upstream.remote.clone())
    {
        Some(remote) => Some(remote),
        None => text(
            git(
                &root,
                &args(&["config", "--get", "remote.pushDefault"]),
                &cancel,
            )
            .await?,
        )
        .ok()
        .or_else(|| {
            let origin = remotes.iter().find(|remote| remote.name == "origin");
            let only = (remotes.len() == 1).then(|| &remotes[0]);
            origin.or(only).map(|remote| remote.name.clone())
        }),
    };
    let default_branch = default_branch(&root, remote.as_deref(), &cancel).await?;
    Ok(Repo {
        root,
        branch,
        upstream,
        remote,
        default_branch,
        remotes,
    })
}

async fn upstream(
    root: &Path,
    branch: &str,
    cancel: &CancellationToken,
) -> Result<Option<Upstream>, String> {
    let output = git(
        root,
        &args(&[
            "for-each-ref",
            "--format=%(upstream:short)%00%(upstream:remotename)%00%(upstream:remoteref)%00%(upstream:track)",
            &format!("refs/heads/{branch}"),
        ]),
        cancel,
    )
    .await?;
    let line = text(output)?;
    let mut fields = line.split('\0');
    let name = fields.next().unwrap_or_default();
    if name.is_empty() {
        return Ok(None);
    }
    let remote = fields
        .next()
        .filter(|remote| !remote.is_empty() && *remote != ".");
    let remote_ref = fields.next().unwrap_or_default();
    let track = fields.next().unwrap_or_default();
    Ok(Some(Upstream {
        name: name.to_string(),
        remote: remote.map(str::to_string),
        branch: remote_ref
            .strip_prefix("refs/heads/")
            .unwrap_or(remote_ref)
            .to_string(),
        gone: track == "[gone]",
    }))
}

async fn remotes(root: &Path, cancel: &CancellationToken) -> Result<Vec<Remote>, String> {
    let names = text(git(root, &args(&["remote"]), cancel).await?)?;
    let mut remotes = Vec::new();
    for name in names.lines().filter(|name| !name.is_empty()) {
        let url = text(git(root, &args(&["remote", "get-url", name]), cancel).await?)?;
        remotes.push(Remote {
            name: name.to_string(),
            web_url: web_url(&url),
            url,
        });
    }
    Ok(remotes)
}

async fn default_branch(
    root: &Path,
    remote: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Option<String>, String> {
    if let Some(remote) = remote {
        let head = git(
            root,
            &args(&[
                "symbolic-ref",
                "--quiet",
                "--short",
                &format!("refs/remotes/{remote}/HEAD"),
            ]),
            cancel,
        )
        .await?;
        if let Ok(head) = text(head) {
            if let Some(branch) = head.strip_prefix(&format!("{remote}/")) {
                return Ok(Some(branch.to_string()));
            }
        }
    }
    for name in ["main", "master"] {
        let local = git(
            root,
            &args(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{name}"),
            ]),
            cancel,
        )
        .await?;
        if local.status.success() {
            return Ok(Some(name.to_string()));
        }
    }
    Ok(None)
}

/// Trimmed stdout of a successful command.
fn text(output: std::process::Output) -> Result<String, String> {
    checked(output).map(|stdout| String::from_utf8_lossy(&stdout).trim().to_string())
}

/// `https://host/owner/repo` for scp-style (`git@host:owner/repo.git`),
/// `ssh://`, `git://` and `http(s)://` remote URLs. Credentials, ports and the
/// `.git` suffix are dropped.
pub fn web_url(url: &str) -> Option<String> {
    let (host, path) = match url.split_once("://") {
        Some((_, rest)) => {
            let (authority, path) = rest.split_once('/')?;
            let host = authority.rsplit('@').next()?;
            let host = host.split(':').next()?;
            (host, path)
        }
        None => {
            let (user_host, path) = url.split_once(':')?;
            if user_host.contains('/') {
                return None;
            }
            (user_host.rsplit('@').next()?, path)
        }
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if host.is_empty() || path.is_empty() {
        return None;
    }
    Some(format!("https://{host}/{path}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(root: &Path, argv: &[&str]) {
        let output = std::process::Command::new("git")
            .current_dir(root)
            .args(argv)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn web_url_normalizes_common_remote_forms() {
        for url in [
            "git@github.com:owner/repo.git",
            "ssh://git@github.com:22/owner/repo.git",
            "https://user:token@github.com/owner/repo",
            "git://github.com/owner/repo.git/",
        ] {
            assert_eq!(
                web_url(url).as_deref(),
                Some("https://github.com/owner/repo"),
                "{url}"
            );
        }
        assert_eq!(web_url("/srv/git/repo.git"), None);
        assert_eq!(web_url("../repo"), None);
    }

    #[tokio::test]
    async fn repo_reads_branch_upstream_remotes_and_default_branch() {
        let origin = tempfile::tempdir().unwrap();
        run(origin.path(), &["init", "--quiet", "--bare", "-b", "trunk"]);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run(root, &["init", "--quiet", "-b", "trunk"]);
        run(root, &["config", "user.email", "test@example.com"]);
        run(root, &["config", "user.name", "test"]);
        run(root, &["commit", "--quiet", "--allow-empty", "-m", "first"]);
        run(
            root,
            &["remote", "add", "origin", "git@example.com:owner/repo.git"],
        );
        run(
            root,
            &["remote", "add", "local", origin.path().to_str().unwrap()],
        );
        run(root, &["push", "--quiet", "-u", "local", "trunk"]);
        run(root, &["remote", "set-head", "local", "trunk"]);
        run(
            root,
            &[
                "switch",
                "--quiet",
                "-c",
                "feature",
                "--track",
                "local/trunk",
            ],
        );

        let repo = repo(root.join("."), CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(repo.root, std::fs::canonicalize(root).unwrap());
        assert_eq!(repo.branch.as_deref(), Some("feature"));
        assert_eq!(
            repo.upstream,
            Some(Upstream {
                name: "local/trunk".into(),
                remote: Some("local".into()),
                branch: "trunk".into(),
                gone: false,
            })
        );
        assert_eq!(repo.remote.as_deref(), Some("local"));
        assert_eq!(repo.default_branch.as_deref(), Some("trunk"));
        let names: Vec<_> = repo
            .remotes
            .iter()
            .map(|remote| remote.name.as_str())
            .collect();
        assert_eq!(names, ["local", "origin"]);
        assert_eq!(
            repo.remotes[1].web_url.as_deref(),
            Some("https://example.com/owner/repo")
        );
    }

    #[tokio::test]
    async fn remote_follows_push_default_and_is_none_when_ambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run(root, &["init", "--quiet", "-b", "main"]);
        run(root, &["remote", "add", "a", "git@example.com:owner/a.git"]);
        run(root, &["remote", "add", "b", "git@example.com:owner/b.git"]);
        let ambiguous = repo(root.to_path_buf(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(ambiguous.remote, None);

        run(root, &["config", "remote.pushDefault", "b"]);
        let configured = repo(root.to_path_buf(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(configured.remote.as_deref(), Some("b"));
    }

    #[tokio::test]
    async fn repo_outside_git_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let error = repo(dir.path().to_path_buf(), CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(error, "not a Git repository");
    }
}
