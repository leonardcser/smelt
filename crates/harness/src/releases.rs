//! Shared release discovery. Offline notes are always readable without taking
//! the refresh lock. Only a successful online check can authorize an install.
use mlua::prelude::*;
use semver::Version;
use serde::{Deserialize, Serialize};
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;
use smelt_core::lua::LuaShared;
use std::fs::{self, File};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

pub const FEED_URL: &str = "https://smeltagent.dev/releases.json";
pub const HOUR: u64 = 3600;
pub const RETRY: u64 = 300;

pub fn cache_dir() -> std::path::PathBuf {
    smelt_paths::cache_dir().join("upgrade")
}

pub fn now() -> u64 {
    protocol::clock::unix_secs(SystemTime::now())
}

pub fn recent(timestamp: u64, seconds: u64) -> bool {
    timestamp != 0
        && now()
            .checked_sub(timestamp)
            .is_some_and(|age| age < seconds)
}

// Re-read after acquiring: another process may just have finished refreshing.
pub async fn lock(dir: &Path, channel: &str) -> Result<File, String> {
    if dir.as_os_str().is_empty() {
        return Err("no cache directory".into());
    }
    let open = || -> std::io::Result<File> {
        fs::create_dir_all(dir)?;
        File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(format!("{channel}.lock")))
    };
    let file = open().map_err(|e| format!("cannot open update cache: {e}"))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => return Err(format!("cannot lock update cache: {e}")),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Release {
    version: Version,
    date: String,
    notes: String,
}

#[derive(Serialize, Deserialize)]
struct Feed {
    releases: Vec<Release>,
}

impl Feed {
    fn newest(&self) -> Option<&Version> {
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

#[derive(Default, Serialize, Deserialize)]
pub struct Cache {
    feed: Option<Feed>,
    checked: u64,
    failed: bool,
}

impl Cache {
    pub fn read(dir: &Path) -> Self {
        if dir.as_os_str().is_empty() {
            return Self::default();
        }
        fs::read(dir.join("stable.json"))
            .ok()
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default()
    }

    // Stale notes are still readable, but cannot authorize an upgrade.
    pub fn latest(&self) -> Option<&Version> {
        if self.failed {
            return None;
        }
        self.feed.as_ref()?.newest()
    }

    fn due(&self) -> bool {
        if self.failed {
            !recent(self.checked, RETRY)
        } else {
            self.feed.as_ref().and_then(Feed::newest).is_none() || !recent(self.checked, HOUR)
        }
    }

    pub fn notes(mut self, running: &Version) -> serde_json::Value {
        let bundled: Feed =
            serde_json::from_str(include_str!("releases.json")).expect("bundled releases");
        self.feed = self.feed.filter(|feed| feed.newest() >= bundled.newest());
        let refresh = self.due();
        let releases = self.feed.unwrap_or(bundled).notes(running);
        serde_json::json!({"releases": releases, "refresh": refresh})
    }
}

async fn fetch(client: &reqwest::Client, url: &str) -> Option<Feed> {
    client
        .get(url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()
}

pub async fn refresh(client: &reqwest::Client, dir: &Path, url: &str, force: bool) -> Cache {
    // Automatic refreshes share a request. Explicit checks and installs
    // fetch independently and only serialize the cache update.
    let (guard, mut cache, response) = if force {
        let response = fetch(client, url).await;
        let guard = lock(dir, "stable").await.ok();
        (guard, Cache::read(dir), response)
    } else {
        let guard = lock(dir, "stable").await.ok();
        let cache = Cache::read(dir);
        if !cache.due() {
            return cache;
        }
        (guard, cache, fetch(client, url).await)
    };
    let previous = cache.feed.as_ref().and_then(Feed::newest);
    let fresh = response.filter(|feed| feed.newest().is_some_and(|v| Some(v) >= previous));
    cache.failed = fresh.is_none();
    cache.checked = now();
    if fresh.is_some() {
        cache.feed = fresh;
    }
    if guard.is_some() {
        let _ = smelt_paths::write_atomic(
            &dir.join("stable.json"),
            &serde_json::to_vec(&cache).expect("release cache serializes"),
        );
    }
    cache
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
        Ok(1000 * if failed { RETRY } else { HOUR })
    })
}

/// The release notes to show. `online` asks for new ones first if it is time.
async fn changelog(online: bool) -> serde_json::Value {
    let running = Version::parse(smelt_core::build_info::current().release_version())
        .unwrap_or_else(|_| Version::new(0, 0, 0));
    let dir = cache_dir();
    let cache = if online {
        refresh(&smelt_llm::http_client(), &dir, FEED_URL, false).await
    } else {
        Cache::read(&dir)
    };
    cache.notes(&running)
}
