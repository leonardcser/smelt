//! The log files under the state directory: one JSONL file per process, and
//! what each started session printed. Keep recent logs within an age and total size budget.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

const MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
const MAX_BYTES: u64 = 100_000_000;

/// Send `protocol::log` entries to this process's log file.
pub fn install() {
    protocol::log::set_sink(write);
}

pub fn logs_dir() -> PathBuf {
    let dir = smelt_paths::state_dir().join("logs");
    let _ = fs::create_dir_all(&dir);
    dir
}

fn write(record: &protocol::log::Record<'_>) {
    let ts = protocol::clock::unix_ms(SystemTime::now());
    let payload = serde_json::json!({
        "ts": ts,
        "level": record.level.as_str(),
        "event": record.event,
        "data": record.data,
    });
    let Ok(line) = serde_json::to_string(&payload) else {
        return;
    };
    let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path())
    else {
        return;
    };
    let _ = writeln!(file, "{line}");

    // Recheck during long sessions without scanning the directory per event.
    static WRITTEN: AtomicUsize = AtomicUsize::new(0);
    const INTERVAL: usize = 1_000_000;
    let bytes = line.len() + 1;
    if WRITTEN.fetch_add(bytes, Ordering::Relaxed) % INTERVAL + bytes >= INTERVAL {
        rotate_logs(&logs_dir());
    }
}

fn log_path() -> &'static PathBuf {
    static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
    LOG_PATH.get_or_init(|| {
        let dir = logs_dir();
        rotate_logs(&dir);
        let ts = protocol::clock::unix_secs(SystemTime::now());
        dir.join(format!("{ts}-{}.jsonl", std::process::id()))
    })
}

fn rotate_logs(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut logs: Vec<_> = entries
        .flatten()
        .filter(|e| {
            e.path()
                .extension()
                .is_some_and(|ext| ext == "jsonl" || ext == "stderr")
        })
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            Some((meta.modified().ok()?, meta.len(), e.path()))
        })
        .collect();
    // A process may keep appending long after its filename timestamp.
    logs.sort_unstable_by_key(|(modified, ..)| *modified);
    let now = SystemTime::now();
    let mut remaining = MAX_BYTES;
    for (modified, size, path) in logs.into_iter().rev() {
        let expired = now.duration_since(modified).is_ok_and(|age| age > MAX_AGE);
        if expired || size > remaining {
            let _ = fs::remove_file(path);
        }
        remaining = remaining.saturating_sub(size);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_keeps_recent_logs_within_budget() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let log = |name: &str, size, age| {
            let path = dir.path().join(name);
            let file = fs::File::create(&path).unwrap();
            file.set_len(size).unwrap();
            file.set_modified(now - age).unwrap();
            path
        };
        let stale = log("old.jsonl", 10, MAX_AGE + Duration::from_secs(60));
        let printed = log("1.stderr", 10, MAX_AGE + Duration::from_secs(60));
        let other = log("notes.log", 10, MAX_AGE + Duration::from_secs(60));
        let active = log("1.jsonl", 10, Duration::ZERO);
        rotate_logs(dir.path());
        assert!(!stale.exists());
        assert!(!printed.exists());
        assert!(other.exists());
        assert!(active.exists());

        let large = log("2.jsonl", MAX_BYTES, Duration::from_secs(60));
        rotate_logs(dir.path());
        assert!(!large.exists());
        assert!(active.exists());
    }
}
