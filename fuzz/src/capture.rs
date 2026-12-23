//! In-process panic capture for replaying and shrinking inputs.
//!
//! libFuzzer aborts on the first panic from any thread, so a replay must fail
//! the same way: a process-global hook records the first panic of the current
//! run, whether it unwound the caller or a spawned task or background thread.
//! The recorded fingerprint identifies the failure across shrink candidates.

use std::any::Any;
use std::panic::{self, AssertUnwindSafe, PanicHookInfo};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once, PoisonError};

/// Longest message prefix that contributes to a fingerprint.
const MESSAGE_CHARS: usize = 512;

/// Fingerprint of an input whose JSON form its target refuses.
pub const INVALID_INPUT: &str = "decoded input is not valid JSON input";

static FIRST_PANIC: Mutex<Option<String>> = Mutex::new(None);
static QUIET: AtomicBool = AtomicBool::new(false);

/// Suppress the default panic output, for example during shrink trials.
pub fn set_quiet(quiet: bool) {
    QUIET.store(quiet, Ordering::Relaxed);
}

/// Run `body` and return `Err(fingerprint)` if it, or any other thread,
/// panicked while it ran. Only the first panic counts.
pub fn run<T>(body: impl FnOnce() -> T) -> Result<T, String> {
    install_hook();
    first_panic().take();
    let result = panic::catch_unwind(AssertUnwindSafe(body));
    let recorded = first_panic().take();
    match (result, recorded) {
        (_, Some(fingerprint)) => Err(fingerprint),
        (Err(payload), None) => Err(format!(
            "<unknown location>: {}",
            normalize_message(&payload_message(payload.as_ref()))
        )),
        (Ok(value), None) => Ok(value),
    }
}

fn first_panic() -> std::sync::MutexGuard<'static, Option<String>> {
    FIRST_PANIC.lock().unwrap_or_else(PoisonError::into_inner)
}

fn install_hook() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            first_panic().get_or_insert_with(|| fingerprint(info));
            if !QUIET.load(Ordering::Relaxed) {
                previous(info);
            }
        }));
    });
}

/// `<file>:<line>:<col>: <message>`, with the data in the message left out so
/// it does not split one bug into many.
fn fingerprint(info: &PanicHookInfo<'_>) -> String {
    let location = info.location().map_or_else(
        || "<unknown location>".to_string(),
        |location| {
            format!(
                "{}:{}:{}",
                location.file(),
                location.line(),
                location.column()
            )
        },
    );
    let message = normalize_message(&payload_message(info.payload()));
    format!("{location}: {message}")
}

fn payload_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

/// The first line of `message`, which says what failed, with `#` for each digit
/// run and `"…"` for each quoted string. Assertions print the values they
/// compared on the lines after it.
fn normalize_message(message: &str) -> String {
    let first_line = message.trim_start().lines().next().unwrap_or_default();
    let mut normalized = String::with_capacity(first_line.len().min(MESSAGE_CHARS));
    let mut chars = first_line.chars().take(MESSAGE_CHARS).peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '0'..='9' => {
                while chars.next_if(char::is_ascii_digit).is_some() {}
                normalized.push('#');
            }
            '"' => {
                while let Some(quoted) = chars.next_if(|ch| *ch != '"') {
                    if quoted == '\\' {
                        chars.next();
                    }
                }
                chars.next();
                normalized.push_str("\"…\"");
            }
            ch if ch.is_control() => normalized.extend(ch.escape_default()),
            ch => normalized.push(ch),
        }
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_leave_out_the_data_of_a_failure() {
        assert_eq!(
            normalize_message("row 12 is \"a \\\"b\\\" 3\", not \"c\"\n  left: 450"),
            "row # is \"…\", not \"…\""
        );
        assert_eq!(normalize_message("\nopen \"quote"), "open \"…\"");
    }

    #[test]
    fn panics_on_other_threads_fail_the_run() {
        let _guard = crate::serial_test_guard();
        set_quiet(true);
        let outcome = run(|| {
            let _ = std::thread::spawn(|| panic!("worker 7 failed")).join();
        });
        set_quiet(false);
        let fingerprint = outcome.expect_err("background panic must fail the run");
        assert!(fingerprint.ends_with(": worker # failed"), "{fingerprint}");
        assert!(fingerprint.starts_with(file!()), "{fingerprint}");
    }
}
