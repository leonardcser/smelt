//! Program Resume Protocol (OSC 7577): tells the terminal the command that
//! reopens the session after the terminal restarts. The terminal decides
//! whether to run it.

use std::io::IsTerminal;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use sha2::{Digest, Sha256};

pub const TOKEN_ENV: &str = "OSC7577_TOKEN";
const MAX_SEQUENCE_BYTES: usize = 2048;

/// A resume command and the directory it runs in.
pub(crate) type Target = (Vec<String>, Option<String>);

pub(crate) struct ProgramResume {
    token: String,
    /// The process that the terminal runs.
    pid: u32,
    reported: Option<Target>,
}

impl ProgramResume {
    pub fn new(token: String, pid: u32) -> Option<Self> {
        if !std::io::stdout().is_terminal()
            || !(22..=64).contains(&token.len())
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return None;
        }
        Some(Self {
            token,
            pid,
            reported: None,
        })
    }

    /// Report `target`, or clear the record when it is `None`, unless the
    /// terminal already has it.
    pub(crate) fn sync(&mut self, target: Option<Target>, mut write: impl FnMut(&[u8]) -> bool) {
        if target == self.reported {
            return;
        }
        let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
            return;
        };
        let (pid, time) = (self.pid, now.as_secs());
        match target
            .as_ref()
            .and_then(|target| self.report(pid, time, target))
        {
            Some(sequence) => {
                if write(sequence.as_bytes()) {
                    self.reported = target;
                }
            }
            // An unreportable command must not leave a stale record behind.
            None => {
                if self.reported.is_some() && write(self.clear(pid, time).as_bytes()) {
                    self.reported = None;
                }
            }
        }
    }

    fn report(&self, pid: u32, time: u64, (argv, cwd): &Target) -> Option<String> {
        let reportable = |value: &str| !value.chars().any(char::is_control);
        if !argv.iter().all(|arg| reportable(arg))
            || !cwd
                .as_deref()
                .is_none_or(|cwd| reportable(cwd) && Path::new(cwd).is_absolute())
        {
            return None;
        }
        let argv: Vec<_> = argv.iter().map(|arg| STANDARD.encode(arg)).collect();
        let mut body = format!("pid={pid}:time={time}:argv={}", argv.join(","));
        if let Some(cwd) = cwd {
            body = format!("{body}:cwd={}", STANDARD.encode(cwd));
        }
        let sequence = self.sequence(body);
        (sequence.len() <= MAX_SEQUENCE_BYTES).then_some(sequence)
    }

    fn clear(&self, pid: u32, time: u64) -> String {
        self.sequence(format!("pid={pid}:time={time}:clear=1"))
    }

    fn sequence(&self, body: String) -> String {
        let mut digest = Sha256::new();
        digest.update(body.as_bytes());
        digest.update(b":");
        digest.update(self.token.as_bytes());
        let mac = smelt_buffer::text::hex_lower(&digest.finalize());
        format!("\x1b]7577;{body}:mac={mac}\x1b\\")
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn reporter() -> ProgramResume {
        ProgramResume {
            token: "fixture-token-0123456789".into(),
            pid: 42,
            reported: None,
        }
    }

    fn target(cwd: &str) -> Target {
        (
            vec!["smelt".into(), "--resume".into(), "a".repeat(64)],
            Some(cwd.into()),
        )
    }

    #[test]
    fn authenticates_exact_wire_body() {
        let resume = reporter();
        assert_eq!(
            resume.report(42, 123, &target("/some project/é")).unwrap(),
            format!(
                "\x1b]7577;pid=42:time=123:argv=c21lbHQ=,LS1yZXN1bWU=,{}YQ==:cwd=L3NvbWUgcHJvamVjdC/DqQ==:mac=3c80c578b954065bd12dab8658efcee7b97fafe3eaa011c73567090d7b3b6f29\x1b\\",
                "YWFh".repeat(21)
            )
        );
        assert_eq!(
            resume.clear(42, 123),
            "\x1b]7577;pid=42:time=123:clear=1:mac=c7c52259e43635127347d8e4ab8babffbdf7a62e357b61f691a66872c2c45826\x1b\\"
        );
    }

    #[test]
    fn clears_old_report_when_new_directory_does_not_fit() {
        let mut resume = reporter();
        resume.sync(Some(target("/project")), |_| true);
        let mut output = Vec::new();
        resume.sync(Some(target(&format!("/{}", "a".repeat(1500)))), |bytes| {
            output.extend_from_slice(bytes);
            true
        });
        let output = std::str::from_utf8(&output).unwrap();
        assert!(output.contains(":clear=1:mac="));
        assert!(!output.contains(":argv="));
    }
}
