//! Clipboard subsystem: kill ring + platform sink.

use super::kill_ring::KillRing;
use base64::Engine;

/// Abstraction over the platform clipboard.
pub trait Sink {
    /// Read the current clipboard text. `None` on failure or non-text data.
    fn read(&mut self) -> Option<String>;

    /// Write `text` to the clipboard.
    fn write(&mut self, text: &str) -> Result<(), String>;
}

/// Keeps text from the platform clipboard.
struct NullSink;

impl Sink for NullSink {
    fn read(&mut self) -> Option<String> {
        None
    }
    fn write(&mut self, _text: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Unified clipboard: kill ring + platform sink.
pub struct Clipboard {
    pub kill_ring: KillRing,
    sink: Box<dyn Sink + Send>,
}

impl Clipboard {
    pub fn new(sink: Box<dyn Sink + Send>) -> Self {
        Self {
            kill_ring: KillRing::new(),
            sink,
        }
    }

    /// Only the kill ring. Nothing reaches the platform or comes from it.
    pub fn internal() -> Self {
        Self::new(Box::new(NullSink))
    }

    /// Joins the kill ring with the clipboard of the terminal, or keeps it to
    /// itself.
    pub fn use_terminal(&mut self, enabled: bool) {
        self.sink = if enabled {
            Box::new(Osc52Sink)
        } else {
            Box::new(NullSink)
        };
    }

    pub fn read(&mut self) -> Option<String> {
        self.sink.read()
    }

    pub fn write(&mut self, text: &str) -> Result<(), String> {
        self.sink.write(text)
    }
}

fn paste_from_clipboard() -> Option<String> {
    use std::process::{Command, Stdio};

    let (cmd, args): (&str, &[&str]) = if cfg!(target_os = "macos") {
        ("pbpaste", &[])
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        ("wl-paste", &["--no-newline"])
    } else {
        ("xclip", &["-selection", "clipboard", "-o"])
    };

    let output = Command::new(cmd)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// OSC 52 clipboard sink. Writes `\x1b]52;c;<base64>\x07` to stdout;
/// works over SSH/tmux with terminals that support OSC 52. Read falls
/// back to subprocess helpers.
struct Osc52Sink;

/// Encode `text` as the OSC 52 byte sequence terminals consume to update
/// the system clipboard: `\x1b]52;c;<base64>\x07`.
pub fn osc52_payload(text: &str) -> Vec<u8> {
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    format!("\x1b]52;c;{encoded}\x07").into_bytes()
}

impl Sink for Osc52Sink {
    fn read(&mut self) -> Option<String> {
        paste_from_clipboard()
    }
    fn write(&mut self, text: &str) -> Result<(), String> {
        use std::io::Write;
        let payload = osc52_payload(text);
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&payload).map_err(|e| e.to_string())?;
        stdout.flush().map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    // ── osc52_payload (pure encoder) ──────────────────────────────────────

    #[test]
    fn osc52_payload_encodes_text_as_base64() {
        // "hello" → base64 "aGVsbG8="
        let p = osc52_payload("hello");
        let s = std::str::from_utf8(&p).unwrap();
        assert!(s.contains("aGVsbG8="), "got {s:?}");
    }

    #[test]
    fn osc52_payload_round_trips_unicode_text() {
        // Decode the base64 middle and confirm we get our input back.
        let text = "日本語 + emoji 🦀";
        let p = osc52_payload(text);
        let s = std::str::from_utf8(&p).unwrap();
        let inner = s.trim_start_matches("\x1b]52;c;").trim_end_matches('\x07');
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(inner)
            .unwrap();
        assert_eq!(std::str::from_utf8(&decoded).unwrap(), text);
    }

    #[test]
    fn osc52_payload_for_empty_text_is_just_the_envelope() {
        // Empty input → empty base64 → "\x1b]52;c;\x07".
        let p = osc52_payload("");
        assert_eq!(p, b"\x1b]52;c;\x07");
    }

    // ── Clipboard + Sink seam ─────────────────────────────────────────────

    struct CountingSink {
        writes: Arc<AtomicUsize>,
    }
    impl Sink for CountingSink {
        fn read(&mut self) -> Option<String> {
            None
        }
        fn write(&mut self, _text: &str) -> Result<(), String> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn clipboard_write_dispatches_to_installed_sink() {
        let writes = Arc::new(AtomicUsize::new(0));
        let mut c = Clipboard::new(Box::new(CountingSink {
            writes: writes.clone(),
        }));
        c.write("a").unwrap();
        c.write("b").unwrap();
        c.write("c").unwrap();
        assert_eq!(writes.load(Ordering::SeqCst), 3);
    }
}
