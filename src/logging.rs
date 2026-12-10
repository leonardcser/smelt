//! The JSONL log files smelt writes under its state directory: one file per
//! process, keeping the newest [`MAX_LOG_FILES`].

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOG_FILES: usize = 20;

/// Send `protocol::log` entries to this process's log file.
pub fn install() {
    protocol::log::set_sink(write);
}

pub fn logs_dir() -> PathBuf {
    let dir = dir();
    let _ = fs::create_dir_all(&dir);
    dir
}

fn dir() -> PathBuf {
    smelt_paths::state_dir().join("logs")
}

fn write(record: &protocol::log::Record<'_>) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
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
}

fn log_path() -> &'static PathBuf {
    static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
    LOG_PATH.get_or_init(|| {
        let dir = dir();
        let _ = fs::create_dir_all(&dir);
        rotate_logs(&dir);
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        dir.join(format!("{ts}-{}.jsonl", std::process::id()))
    })
}

fn rotate_logs(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut logs: Vec<_> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "jsonl"))
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            Some((name, e.path()))
        })
        .collect();
    if logs.len() <= MAX_LOG_FILES {
        return;
    }
    logs.sort_by(|a, b| a.0.cmp(&b.0));
    let to_remove = logs.len() - MAX_LOG_FILES;
    for (_, path) in &logs[..to_remove] {
        let _ = fs::remove_file(path);
    }
}
