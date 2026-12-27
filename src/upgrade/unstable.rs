//! Checks for builds of `main`. Processes share the last answer for an hour.

use super::{Build, Source};
use serde::{Deserialize, Serialize};
use smelt_harness::releases::{lock, now, recent, HOUR, RETRY};
use smelt_upgrade::main_build;
use std::fs;

#[derive(Serialize, Deserialize)]
struct Check {
    base: String,
    result: Option<(String, bool)>,
    checked: u64,
}

/// The commit of the newest build, and whether it is newer than `build`.
pub(super) async fn check(
    source: &Source,
    build: &Build,
    target: &str,
) -> Result<(String, bool), String> {
    let base = build
        .sha
        .as_deref()
        .ok_or("the unstable channel needs the build commit; this binary was built without git")?;
    let _guard = lock(&source.cache, "unstable").await?;
    let path = source.cache.join("unstable.json");
    if !source.force {
        let cached = fs::read(&path).ok();
        let cached = cached.and_then(|data| serde_json::from_slice::<Check>(&data).ok());
        match cached.filter(|cached| cached.base == base) {
            Some(Check {
                result: Some((commit, update)),
                checked,
                ..
            }) if main_build::is_commit(&commit) && recent(checked, HOUR) => {
                return Ok((commit, update));
            }
            Some(Check {
                result: None,
                checked,
                ..
            }) if recent(checked, RETRY) => {
                return Err("the last check failed; retry later".into());
            }
            _ => {}
        }
    }
    let result = compare(source, base, target).await;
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

async fn compare(source: &Source, base: &str, target: &str) -> Result<(String, bool), String> {
    let commit = main_build::newest(&source.web, "smelt", target).await?;
    let update = main_build::is_newer(&source.cache, &source.repo, base, &commit).await?;
    Ok((commit, update))
}
