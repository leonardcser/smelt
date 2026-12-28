//! What the last check for new builds found. All processes share it, so they
//! ask the server once an hour together.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// How long an answer counts.
pub const HOUR: Duration = Duration::from_secs(60 * 60);
/// How long to wait after a check that failed.
pub const RETRY: Duration = Duration::from_secs(5 * 60);
const LOCK_TIMEOUT: Duration = Duration::from_secs(45);

/// The last check of one channel.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Check<T> {
    /// The last good answer. It stays when a later check fails.
    answer: Option<T>,
    /// Unix seconds.
    checked: u64,
    error: Option<String>,
}

impl<T> Default for Check<T> {
    fn default() -> Self {
        Self {
            answer: None,
            checked: 0,
            error: None,
        }
    }
}

impl<T> Check<T> {
    /// The last good answer, however old it is.
    pub fn last(self) -> Option<T> {
        self.answer
    }

    /// What the check found, or why it failed.
    pub fn found(self) -> Result<T, String> {
        match (self.error, self.answer) {
            (Some(error), _) => Err(error),
            (None, Some(answer)) => Ok(answer),
            (None, None) => Err("nothing was checked yet".into()),
        }
    }

    /// Whether it is time to check again.
    pub fn is_due(&self) -> bool {
        let counts = match (&self.error, &self.answer) {
            (Some(_), _) => RETRY,
            (None, Some(_)) => HOUR,
            (None, None) => return true,
        };
        now()
            .checked_sub(self.checked)
            .is_none_or(|age| age >= counts.as_secs())
    }
}

impl<T: Serialize + DeserializeOwned> Check<T> {
    /// The last check of `channel`, which `directory` keeps. Never waits.
    pub fn read(directory: &Path, channel: &str) -> Self {
        path(directory, channel)
            .and_then(|path| fs::read(path).ok())
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default()
    }

    /// Asks the server if it is time to, or always with `force`. An answer that
    /// `goes_back` behind the last one counts as a failure. A directory that
    /// cannot be written only means that nobody shares the answer.
    pub async fn refresh(
        directory: &Path,
        channel: &str,
        force: bool,
        ask: impl Future<Output = Result<T, String>>,
        goes_back: impl Fn(&T, &T) -> bool,
    ) -> Self {
        // Who waited for the lock may find a fresh answer. A forced check asks
        // for itself, and only takes the lock to save what it got.
        let (guard, mut check, asked) = if force {
            let asked = ask.await;
            let guard = lock(directory, channel).await;
            (guard, Self::read(directory, channel), asked)
        } else {
            let guard = lock(directory, channel).await;
            let check = Self::read(directory, channel);
            if !check.is_due() {
                return check;
            }
            (guard, check, ask.await)
        };
        check.checked = now();
        check.error = match asked {
            Ok(new)
                if check
                    .answer
                    .as_ref()
                    .is_some_and(|last| goes_back(&new, last)) =>
            {
                Some("the server answered with an older version than before".into())
            }
            Ok(new) => {
                check.answer = Some(new);
                None
            }
            Err(error) => Some(error),
        };
        if let (Some(_), Some(path)) = (&guard, path(directory, channel)) {
            let data = serde_json::to_vec(&check).expect("a check serializes");
            let _ = smelt_paths::write_atomic(&path, &data);
        }
        check
    }
}

fn now() -> u64 {
    SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_secs()
}

/// Nothing without a cache directory.
fn path(directory: &Path, channel: &str) -> Option<PathBuf> {
    (!directory.as_os_str().is_empty()).then(|| directory.join(format!("{channel}.json")))
}

/// Held until dropped. Nothing if the directory cannot be used, or another
/// process keeps the lock for too long.
async fn lock(directory: &Path, channel: &str) -> Option<File> {
    let path = path(directory, channel)?.with_extension("lock");
    fs::create_dir_all(directory).ok()?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .ok()?;
    let deadline = tokio::time::Instant::now() + LOCK_TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(file),
            Err(fs::TryLockError::WouldBlock) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn processes_share_answers_and_failures_until_someone_forces_a_check() {
        let directory = tempfile::tempdir().unwrap();
        let check = async |force, answer: Result<u32, &str>| {
            let ask = async { answer.map_err(str::to_owned) };
            Check::refresh(directory.path(), "main", force, ask, |new, last| new < last).await
        };
        assert!(Check::<u32>::read(directory.path(), "main").is_due());
        assert_eq!(check(false, Ok(2)).await.found(), Ok(2));
        assert_eq!(check(false, Ok(3)).await.found(), Ok(2));

        let failed = check(true, Err("offline")).await;
        assert_eq!(failed.clone().found(), Err("offline".into()));
        assert_eq!(failed.last(), Some(2));
        assert_eq!(check(false, Ok(3)).await.found(), Err("offline".into()));

        assert!(check(true, Ok(1)).await.found().is_err());
        assert_eq!(check(true, Ok(3)).await.found(), Ok(3));
        assert_eq!(Check::read(directory.path(), "main").found(), Ok(3));
    }

    #[tokio::test]
    async fn a_check_works_without_a_cache_directory() {
        let ask = async { Ok(1) };
        let check = Check::refresh(Path::new(""), "main", false, ask, |_, _| false).await;
        assert_eq!(check.found(), Ok(1));
    }
}
