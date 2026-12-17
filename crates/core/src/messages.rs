//! Persistent message log. Lua errors, warnings, and diagnostics that should
//! outlive a toast land here; full bodies are accessible via `/messages`.

use std::time::SystemTime;

const MAX_ENTRIES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageKind {
    Info,
    /// An action finished. Logged and shown like info, with a success mark.
    Success,
    Warning,
    Error,
}

impl MessageKind {
    pub fn parse(kind: &str) -> Option<Self> {
        match kind {
            "info" => Some(MessageKind::Info),
            "success" => Some(MessageKind::Success),
            "warn" => Some(MessageKind::Warning),
            "error" => Some(MessageKind::Error),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            MessageKind::Info => "info",
            MessageKind::Success => "success",
            MessageKind::Warning => "warn",
            MessageKind::Error => "error",
        }
    }
}

/// A message Lua raised for the user, before the log stamps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub kind: MessageKind,
    /// Who raised it, as [`MessageEntry::source`].
    pub source: String,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct MessageEntry {
    pub kind: MessageKind,
    /// Coarse origin label (`"lua"`, `"engine"`, …). Free-form;
    /// shown verbatim in the `/messages` overlay.
    pub source: String,
    /// First line; shown in the toast.
    pub summary: String,
    /// Full body (multi-line for tracebacks; same as `summary` for short messages).
    pub full: String,
    /// When the message last arrived.
    pub ts: SystemTime,
    /// Times the message arrived in a row. A message that repeats the newest
    /// entry folds into it, so a callback failing on every repaint keeps one
    /// entry.
    pub count: u32,
}

/// Append-only message ring, read by `/messages`.
#[derive(Default)]
pub struct Messages {
    entries: Vec<MessageEntry>,
}

impl Messages {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn append(&mut self, kind: MessageKind, source: String, full: String) {
        if let Some(newest) = self
            .entries
            .last_mut()
            .filter(|e| e.kind == kind && e.source == source && e.full == full)
        {
            newest.count = newest.count.saturating_add(1);
            newest.ts = SystemTime::now();
            return;
        }
        let summary = full.lines().next().unwrap_or("").to_string();
        self.entries.push(MessageEntry {
            kind,
            source,
            summary,
            full,
            ts: SystemTime::now(),
            count: 1,
        });
        if self.entries.len() > MAX_ENTRIES {
            let drop = self.entries.len() - MAX_ENTRIES;
            self.entries.drain(0..drop);
        }
    }

    pub fn entries(&self) -> &[MessageEntry] {
        &self.entries
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_splits_summary_from_full() {
        let mut m = Messages::new();
        m.append(
            MessageKind::Error,
            "lua".into(),
            "first line\nsecond line\nthird".into(),
        );
        assert_eq!(m.entries()[0].summary, "first line");
        assert_eq!(m.entries()[0].full, "first line\nsecond line\nthird");
    }

    #[test]
    fn a_repeat_of_the_newest_entry_folds_into_it() {
        let mut m = Messages::new();
        for _ in 0..3 {
            m.append(MessageKind::Error, "lua".into(), "boom".into());
        }
        assert_eq!(m.entries().len(), 1);
        assert_eq!(m.entries()[0].count, 3);

        m.append(MessageKind::Error, "other".into(), "boom".into());
        m.append(MessageKind::Error, "lua".into(), "boom".into());
        assert_eq!(m.entries().len(), 3, "only consecutive repeats fold");
    }

    #[test]
    fn ring_caps_at_max() {
        let mut m = Messages::new();
        for i in 0..MAX_ENTRIES + 50 {
            m.append(MessageKind::Info, "x".into(), format!("msg {i}"));
        }
        assert_eq!(m.entries().len(), MAX_ENTRIES);
        assert_eq!(m.entries()[0].full, format!("msg {}", 50));
    }
}
