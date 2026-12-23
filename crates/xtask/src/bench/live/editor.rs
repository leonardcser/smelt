//! Files opened, typed into and scrolled in the built-in editor.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use super::pty::Session;
use super::screen::ms;
use super::{turn_wheel, type_keys, Lab, Running, TIMEOUT, WHEEL_DOWN, WHEEL_UP};

const FILE: &str = "bench.rs";
/// Lines in a file of 13 KiB.
pub const SMALL: usize = 500;
/// Lines in a file just below the 2 MiB editing limit.
pub const LARGE: usize = 80_000;
/// Lines of one generated function.
const BLOCK: usize = 10;

/// Rust source of `lines` lines. Each function starts with `fn item_NNNNNN`,
/// numbered by its first line.
fn source(lines: usize) -> String {
    let mut text = String::new();
    for first in (1..=lines).step_by(BLOCK) {
        let _ = write!(
            text,
            r#"fn item_{first:06}(count: usize) -> Option<String> {{
    // Ünïcode and "quotes" in a comment.
    let label = format!("item {{count}}");
    match count % 3 {{
        0 => return None,
        1 => log::debug!("{{label}}"),
        _ => {{}}
    }}
    Some(label)
}}
"#
        );
    }
    text
}

/// The function that starts closest above three quarters of the file.
fn target(lines: usize) -> usize {
    lines * 3 / 4 / BLOCK * BLOCK + 1
}

fn marker(line: usize) -> String {
    format!("fn item_{line:06}")
}

fn send(session: &mut Session, bytes: &[u8]) -> Result<Instant, String> {
    session.send(bytes).map_err(|error| error.to_string())
}

/// Run `/command bench.rs:LINE` and return when Enter was sent.
fn enter(running: &mut Running, command: &str, line: usize) -> Result<Instant, String> {
    send(
        &mut running.session,
        format!("/{command} {FILE}:{line}").as_bytes(),
    )?;
    std::thread::sleep(Duration::from_millis(200));
    send(&mut running.session, b"\r")
}

/// A session showing a file of `lines` lines at `target`, with its background
/// work done.
fn opened(lab: &Lab, command: &str, lines: usize) -> Result<Running, String> {
    let mut running = lab.settled([])?;
    running.write_file(FILE, &source(lines))?;
    let line = target(lines);
    enter(&mut running, command, line)?;
    running.session.wait_for(&marker(line), TIMEOUT)?;
    std::thread::sleep(Duration::from_millis(1500));
    Ok(running)
}

pub fn open(lab: &Lab) -> Result<(), String> {
    const OPENS: usize = 8;
    for (size, lines) in [("small", SMALL), ("large", LARGE)] {
        for command in ["open", "edit"] {
            let mut running = lab.settled([])?;
            running.write_file(FILE, &source(lines))?;
            let line = target(lines);
            let (mut text, mut color, mut cpu) = (vec![], vec![], vec![]);
            for _ in 0..OPENS {
                let from = running.session.usage();
                let sent = enter(&mut running, command, line)?;
                let shown = running.session.wait_for(&marker(line), TIMEOUT)?;
                text.push(ms(shown - sent));
                let colored = running.session.wait_for_color(&marker(line), TIMEOUT)?;
                color.push(ms(colored - sent));
                std::thread::sleep(Duration::from_millis(400));
                cpu.push(ms(running.session.usage().cpu - from.cpu));
                // Alt-Q closes both the viewer and the editor.
                send(
                    &mut running.session,
                    if command == "open" { b"q" } else { b"\x1bq" },
                )?;
                running.session.wait_for(super::READY, TIMEOUT)?;
                std::thread::sleep(Duration::from_millis(100));
            }
            let case = format!("editor-{command}-{size}");
            lab.record(&case, "text", "ms", &text);
            lab.record(&case, "color", "ms", &color);
            lab.record(&case, "cpu", "ms", &cpu);
        }
    }
    Ok(())
}

pub fn idle(lab: &Lab) -> Result<(), String> {
    let running = opened(lab, "edit", LARGE)?;
    let (from, chunk) = (running.session.usage(), running.session.chunks());
    std::thread::sleep(Duration::from_secs_f64(lab.seconds));
    lab.cost("editor-idle", &running, from, chunk);
    Ok(())
}

pub fn typing(lab: &Lab, case: &str, lines: usize) -> Result<(), String> {
    let mut running = opened(lab, "edit", lines)?;
    type_keys(lab, case, &mut running)?;
    // smelt does not quit while a file has unsaved edits.
    send(&mut running.session, b"\x1bD")?;
    running.session.wait_for(super::READY, TIMEOUT).map(drop)
}

pub fn scroll(lab: &Lab, case: &str, command: &str) -> Result<(), String> {
    let mut running = opened(lab, command, LARGE)?;
    turn_wheel(lab, case, &mut running, WHEEL_UP, WHEEL_DOWN)
}
