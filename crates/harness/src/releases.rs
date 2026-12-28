//! The feed of releases: what the newest one is, and what changed. The notes are
//! always readable, also offline.
use mlua::prelude::*;
use semver::Version;
use serde::{Deserialize, Serialize};
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;
use smelt_core::lua::LuaShared;
use smelt_upgrade::{Check, HOUR, RETRY};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub const FEED_URL: &str = "https://smeltagent.dev/releases.json";
/// Names what the stable channel shares.
const CHANNEL: &str = "stable";

pub fn cache_dir() -> std::path::PathBuf {
    smelt_paths::cache_dir().join("upgrade")
}

#[derive(Serialize, Deserialize)]
struct Release {
    version: Version,
    date: String,
    notes: String,
}

/// Releases with their notes, the newest first.
#[derive(Serialize, Deserialize)]
pub struct Feed {
    releases: Vec<Release>,
}

impl Feed {
    /// Nothing if the feed is not in order.
    pub fn newest(&self) -> Option<&Version> {
        let mut previous = None;
        for item in &self.releases {
            let version = &item.version;
            if !version.pre.is_empty()
                || !version.build.is_empty()
                || item.notes.trim().is_empty()
                || item.date.trim().is_empty()
                || previous.is_some_and(|prev| prev <= version)
            {
                return None;
            }
            previous = Some(version);
        }
        Some(&self.releases.first()?.version)
    }

    fn notes(self, running: &Version) -> serde_json::Value {
        serde_json::Value::Array(
            self.releases
                .into_iter()
                .map(|item| {
                    serde_json::json!({
                        "version": item.version, "date": item.date, "notes": item.notes,
                        "running": item.version == *running, "new": item.version > *running,
                    })
                })
                .collect(),
        )
    }
}

/// The releases to show with `check`, or the bundled ones if they are newer.
/// Tells which of them runs, and whether it is time to check again.
pub fn notes(check: Check<Feed>, running: &Version) -> serde_json::Value {
    let bundled: Feed =
        serde_json::from_str(include_str!("releases.json")).expect("bundled releases");
    let is_due = check.is_due();
    let known = check
        .last()
        .filter(|feed| feed.newest() >= bundled.newest());
    let refresh = is_due || known.is_none();
    let releases = known.unwrap_or(bundled).notes(running);
    serde_json::json!({"releases": releases, "refresh": refresh})
}

/// What the last check found, without a new one.
pub fn known(dir: &Path) -> Check<Feed> {
    Check::read(dir, CHANNEL)
}

pub async fn refresh(client: &reqwest::Client, dir: &Path, url: &str, force: bool) -> Check<Feed> {
    Check::refresh(dir, CHANNEL, force, fetch(client, url), |new, last| {
        new.newest() < last.newest()
    })
    .await
}

async fn fetch(client: &reqwest::Client, url: &str) -> Result<Feed, String> {
    let request = client.get(url).timeout(Duration::from_secs(10));
    let feed: Feed = async { request.send().await?.error_for_status()?.json().await }
        .await
        .map_err(|e| format!("cannot read the releases: {e}"))?;
    match feed.newest() {
        Some(_) => Ok(feed),
        None => Err("the list of releases is not valid".into()),
    }
}

/// What the upgrade plugin needs to know of releases.
pub(crate) fn register(lua: &Lua, smelt: &LuaTable, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let root = LuaMod::extend(lua, smelt.clone(), "smelt", Tier::Host);
    let sink = shared.resume_sink();
    root.private_live_only_fn(
        "__release_notes",
        &["task_id", "refresh"],
        move |_, (id, refresh): (u64, bool)| {
            sink.clone().spawn_resolve(id, changelog(refresh));
            Ok(())
        },
    )?;
    root.private_fn("__check_delay_ms", &["failed"], |_, failed: bool| {
        let delay = if failed { RETRY } else { HOUR };
        Ok(delay.as_millis() as u64)
    })
}

/// The release notes to show. `online` asks for new ones first if it is time.
async fn changelog(online: bool) -> serde_json::Value {
    let running = Version::parse(smelt_core::build_info::current().release_version())
        .unwrap_or_else(|_| Version::new(0, 0, 0));
    let dir = cache_dir();
    let check = if online {
        refresh(&smelt_llm::http_client(), &dir, FEED_URL, false).await
    } else {
        known(&dir)
    };
    notes(check, &running)
}
