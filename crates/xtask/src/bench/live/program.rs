//! Programs that print a lot on a page of their own, as `/shell` runs them.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use super::screen::{self, ms};
use super::{turn_wheel, Lab, Running, WHEEL_DOWN, WHEEL_UP};

const TIMEOUT: Duration = Duration::from_secs(120);
const FILE: &str = "output";
/// Shown above the output once the program ended.
const ENDED: &str = "exit 0";
/// Shown above the output while the program still runs.
const BROWSING: &str = "output so far";
const BROWSE: &[u8] = b"\x1c\x0e";
const RESUME: &[u8] = b"i";

pub fn plain() -> String {
    repeat(64 << 20, |text, n| {
        let _ = writeln!(text, "line {n:07} of the noisy build output");
    })
}

/// Every word in a color of its own, over the full width.
pub fn color() -> String {
    repeat(64 << 20, |text, n| {
        for word in 0..14 {
            let red = (n * 7 + word * 31) % 256;
            let green = 255 - red;
            let _ = write!(text, "\x1b[38;2;{red};{green};90mw{:05} ", n % 100_000);
        }
        text.push_str("\x1b[0m\n");
    })
}

pub fn unicode() -> String {
    repeat(32 << 20, |text, n| {
        let _ = writeln!(
            text,
            "{n:07} 日本語のテキスト 👩\u{200d}👩\u{200d}👧 é ünïcode 한국어 ✅ done"
        );
    })
}

pub fn one_line() -> String {
    repeat(32 << 20, |text, n| {
        let _ = write!(text, "{{\"key\":{n},\"value\":\"text\"}},");
    })
}

pub fn bells() -> String {
    repeat(1 << 20, |text, n| {
        let _ = writeln!(text, "step {n}\x07");
    })
}

pub fn titles() -> String {
    repeat(256 << 10, |text, n| {
        let _ = writeln!(text, "\x1b]2;step {n}\x07step {n}");
    })
}

fn repeat(bytes: usize, each: fn(&mut String, usize)) -> String {
    let mut text = String::with_capacity(bytes + 1024);
    let mut n = 0;
    while text.len() < bytes {
        each(&mut text, n);
        n += 1;
    }
    text
}

fn send(running: &mut Running, bytes: &[u8]) -> Result<Instant, String> {
    running
        .session
        .send(bytes)
        .map_err(|error| error.to_string())
}

/// Run `command` on a page and return when Enter was sent.
fn shell(running: &mut Running, command: &str) -> Result<Instant, String> {
    send(running, format!("/shell {command}").as_bytes())?;
    std::thread::sleep(Duration::from_millis(200));
    send(running, b"\r")
}

/// Print a text as fast as smelt reads it, then scroll through what is left.
pub fn flood(lab: &Lab, case: &str, text: fn() -> String) -> Result<(), String> {
    let mut running = lab.settled([])?;
    let text = text();
    running.write_file(FILE, &text)?;
    let from = running.session.usage();
    let started = shell(&mut running, &format!("cat {FILE}"))?;
    let done = running.session.wait_for(ENDED, TIMEOUT)?;
    let seconds = (done - started).as_secs_f64();
    lab.record(case, "run", "ms", &[seconds * 1000.0]);
    let mib = text.len() as f64 / 1048576.0;
    lab.record(case, "run_per_mib", "ms", &[seconds * 1000.0 / mib]);
    let used = running.session.usage().cpu - from.cpu;
    lab.record(case, "cpu", "ms", &[ms(used)]);
    let mut frames = screen::frames(&running.session.output());
    frames.retain(|frame| frame.at >= started && frame.at <= done);
    lab.record(case, "frame_interval", "ms", &screen::intervals(&frames));
    let (heap, _) = running.session.memory();
    lab.record(case, "memory_heap", "MiB", &[heap as f64 / 1048576.0]);
    std::thread::sleep(Duration::from_millis(500));
    turn_wheel(
        lab,
        &format!("{case}-scroll"),
        &mut running,
        WHEEL_UP,
        WHEEL_DOWN,
    )
}

/// A program that never stops printing: what it costs, and how soon its output
/// can be browsed and left again.
pub fn endless(lab: &Lab) -> Result<(), String> {
    const CASE: &str = "program-endless";
    let mut running = lab.settled([])?;
    shell(
        &mut running,
        "seq -f 'line %.0f of the output' 1 9999999999",
    )?;
    running.session.wait_for("of the output", TIMEOUT)?;
    std::thread::sleep(Duration::from_secs(1));
    let (from, chunk) = (running.session.usage(), running.session.chunks());
    std::thread::sleep(Duration::from_secs_f64(lab.seconds));
    let frames = lab.cost(CASE, &running, from, chunk);
    lab.record(CASE, "frame_interval", "ms", &screen::intervals(&frames));
    browse(lab, CASE, &mut running)?;

    // Ctrl-C goes to the program.
    let sent = send(&mut running, b"\x03")?;
    let ended = running.session.wait_for("ended by signal", TIMEOUT)?;
    lab.record(CASE, "interrupt", "ms", &[ms(ended - sent)]);
    Ok(())
}

/// A quiet program with colored output that fills the scrollback.
pub fn browse_color(lab: &Lab) -> Result<(), String> {
    let mut running = lab.settled([])?;
    running.write_file(FILE, &color())?;
    shell(&mut running, &format!("cat {FILE}; echo printed; exec cat"))?;
    running.session.wait_for("printed", TIMEOUT)?;
    browse(lab, "program-browse", &mut running)
}

/// Switch between the program and its output.
fn browse(lab: &Lab, case: &str, running: &mut Running) -> Result<(), String> {
    const ROUNDS: usize = 20;
    let (mut browse, mut resume) = (Vec::new(), Vec::new());
    for round in 0..ROUNDS {
        // Keys land at different points of the frame grid.
        let pause = Duration::from_micros(150_000 + round as u64 * 1370 % 16_000);
        std::thread::sleep(pause);
        let sent = send(running, BROWSE)?;
        browse.push(ms(running.session.wait_for(BROWSING, TIMEOUT)? - sent));
        std::thread::sleep(pause);
        let sent = send(running, RESUME)?;
        resume.push(ms(running.session.wait_for_gone(BROWSING, TIMEOUT)? - sent));
    }
    lab.record(case, "browse", "ms", &browse);
    lab.record(case, "resume", "ms", &resume);
    Ok(())
}
