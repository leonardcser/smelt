//! Leveled, structured log events.
//!
//! Callers emit events with [`entry`]. Where they go is up to the program:
//! it installs one process-wide sink with [`set_sink`]. Without a sink,
//! entries are dropped after the level check, so libraries can log freely.

use serde::Serialize;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

static LOG_LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);
type Sink = Box<dyn Fn(&Record<'_>) + Send + Sync>;

static SINK: OnceLock<Sink> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Debug = 0,
    Info = 1,
    Warn = 2,
    Error = 3,
}

impl Level {
    pub fn enabled(self) -> bool {
        self as u8 >= LOG_LEVEL.load(Ordering::Relaxed)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// One log event, as handed to the sink.
#[derive(Debug)]
pub struct Record<'a> {
    pub level: Level,
    pub event: &'a str,
    pub data: serde_json::Value,
}

pub fn set_level(level: Level) {
    LOG_LEVEL.store(level as u8, Ordering::Relaxed);
}

pub fn parse_level(s: &str) -> Option<Level> {
    match s.trim().to_lowercase().as_str() {
        "debug" => Some(Level::Debug),
        "info" => Some(Level::Info),
        "warn" | "warning" => Some(Level::Warn),
        "error" => Some(Level::Error),
        _ => None,
    }
}

/// Install the process-wide sink that receives every enabled entry. Only
/// the first call takes effect; returns whether this call installed it.
pub fn set_sink(sink: impl Fn(&Record<'_>) + Send + Sync + 'static) -> bool {
    SINK.set(Box::new(sink)).is_ok()
}

pub fn entry(level: Level, event: &str, data: &impl Serialize) {
    if !level.enabled() {
        return;
    }
    let Some(sink) = SINK.get() else {
        return;
    };
    let Ok(data) = serde_json::to_value(data) else {
        return;
    };
    sink(&Record { level, event, data });
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- parse_level ----

    #[test]
    fn parse_level_matches_each_keyword_case_insensitively() {
        assert_eq!(parse_level("debug"), Some(Level::Debug));
        assert_eq!(parse_level("INFO"), Some(Level::Info));
        assert_eq!(parse_level("Warn"), Some(Level::Warn));
        assert_eq!(parse_level("warning"), Some(Level::Warn));
        assert_eq!(parse_level("error"), Some(Level::Error));
    }

    #[test]
    fn parse_level_trims_whitespace() {
        assert_eq!(parse_level("  info  "), Some(Level::Info));
    }

    #[test]
    fn parse_level_returns_none_for_unknown_values() {
        assert_eq!(parse_level(""), None);
        assert_eq!(parse_level("verbose"), None);
        assert_eq!(parse_level("???"), None);
    }

    // ---- Level ordering / enabled ----

    #[test]
    fn level_enabled_obeys_atomic_threshold() {
        let prev = LOG_LEVEL.load(Ordering::Relaxed);
        set_level(Level::Warn);
        assert!(!Level::Debug.enabled());
        assert!(!Level::Info.enabled());
        assert!(Level::Warn.enabled());
        assert!(Level::Error.enabled());
        LOG_LEVEL.store(prev, Ordering::Relaxed);
    }

    #[test]
    fn set_level_round_trips_through_load() {
        let prev = LOG_LEVEL.load(Ordering::Relaxed);
        set_level(Level::Debug);
        assert_eq!(LOG_LEVEL.load(Ordering::Relaxed), Level::Debug as u8);
        set_level(Level::Error);
        assert_eq!(LOG_LEVEL.load(Ordering::Relaxed), Level::Error as u8);
        LOG_LEVEL.store(prev, Ordering::Relaxed);
    }

    #[test]
    fn entries_reach_the_installed_sink_above_the_level() {
        use std::sync::Mutex;
        static SEEN: Mutex<Vec<(Level, String, serde_json::Value)>> = Mutex::new(Vec::new());
        let prev = LOG_LEVEL.load(Ordering::Relaxed);
        set_level(Level::Info);
        assert!(set_sink(|record| {
            SEEN.lock()
                .unwrap()
                .push((record.level, record.event.to_owned(), record.data.clone()));
        }));
        entry(Level::Debug, "hidden", &serde_json::json!({}));
        entry(Level::Warn, "shown", &serde_json::json!({ "n": 1 }));
        LOG_LEVEL.store(prev, Ordering::Relaxed);
        assert_eq!(
            *SEEN.lock().unwrap(),
            [(
                Level::Warn,
                "shown".to_owned(),
                serde_json::json!({ "n": 1 })
            )]
        );
    }
}
