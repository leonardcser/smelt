//! Builds of `main`, which its repository publishes under one tag.
//!
//! The name of an archive ends in its commit. `SHA256SUMS` lists the newest
//! build last, and the few before it so that a download which started stays
//! valid. A line `# <commit> <order>` in it gives the place of each commit in
//! `main`: the number of commits up to it, as `git rev-list --count` prints it.
//! A program embeds its own to know whether a build is newer.

use crate::install::{download, Archive, Identity};
use serde::{Deserialize, Serialize};

const TAG: &str = "unstable";

/// A published build of `main`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Build {
    pub commit: String,
    /// Greater than that of every commit it contains.
    pub order: u32,
}

/// The newest build of the program `name` for `target`. `web` is the page of
/// its repository.
pub async fn newest(web: &str, name: &str, target: &str) -> Result<Build, String> {
    let sums = download(&format!("{web}/releases/download/{TAG}/SHA256SUMS")).await?;
    newest_in(&String::from_utf8_lossy(&sums), name, target)
        .ok_or_else(|| format!("no build of main is published for {target}"))
}

fn newest_in(sums: &str, name: &str, target: &str) -> Option<Build> {
    let start = format!("{name}-{target}-");
    let files = sums
        .lines()
        .filter_map(|line| line.split_whitespace().last());
    let mut commits = files.filter_map(|file| {
        let file = file.trim_start_matches('*');
        file.strip_prefix(&start)?.strip_suffix(".tar.gz")
    });
    let commit = commits.rfind(|commit| is_commit(commit))?;
    let order = sums.lines().find_map(|line| {
        let place = line.strip_prefix("# ")?.strip_prefix(commit)?;
        place.trim().parse().ok()
    })?;
    Some(Build {
        commit: commit.to_owned(),
        order,
    })
}

/// Where the build of `commit` is.
pub fn archive(web: &str, name: &str, target: &str, commit: &str) -> Archive {
    Archive {
        release: format!("{web}/releases/download/{TAG}"),
        file: format!("{name}-{target}-{commit}.tar.gz"),
        identity: Identity::Commit(commit.to_owned()),
    }
}

fn is_commit(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_build_listed_for_a_target_is_the_newest() {
        let [old, new, other] = ["a", "b", "c"].map(|digit| digit.repeat(40));
        let sums = format!(
            "# {old} 41\n\
             00  smelt-x86_64-unknown-linux-musl-{old}.tar.gz\n\
             # {new} 43\n\
             00 *smelt-x86_64-unknown-linux-musl-{new}.tar.gz\n\
             00  smelt-aarch64-apple-darwin-{other}.tar.gz\n\
             00  smelt-x86_64-unknown-linux-musl-abc.tar.gz\n"
        );
        let newest = |target| newest_in(&sums, "smelt", target);
        let build = Build {
            commit: new,
            order: 43,
        };
        assert_eq!(newest("x86_64-unknown-linux-musl"), Some(build));
        assert_eq!(newest("aarch64-apple-darwin"), None, "it has no place");
        assert_eq!(newest("x86_64-pc-windows-msvc"), None);
    }
}
