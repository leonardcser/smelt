//! The smelt process under test, in a pseudo-terminal of its own.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const ROWS: u16 = 40;
pub const COLS: u16 = 120;

/// Ends the color queries smelt sends at launch. Without an answer smelt waits
/// for its timeout.
const STATUS_QUERY: &[u8] = b"\x1b[5n";
const DARK_BACKGROUND: &[u8] = b"\x1b]11;rgb:0000/0000/0000\x1b\\\x1b[0n";

/// Terminal output and when the terminal received it.
#[derive(Clone)]
pub struct Output {
    pub at: Instant,
    pub bytes: Vec<u8>,
}

pub struct Session {
    child: Child,
    master: File,
    output: Arc<Mutex<Vec<Output>>>,
    /// The screen after the first `replayed` chunks of output.
    screen: vt100::Parser,
    replayed: usize,
    pub started: Instant,
}

/// Resources a process used up to one moment.
#[derive(Clone, Copy)]
pub struct Usage {
    pub at: Instant,
    pub cpu: Duration,
    /// Times a thread slept and woke again.
    pub wakeups: u64,
}

impl Session {
    /// Launch smelt in a terminal that answers its queries after `round_trip`.
    pub fn launch(
        binary: &Path,
        args: &[&str],
        home: &Path,
        cpus: &[usize],
        round_trip: Duration,
    ) -> std::io::Result<Self> {
        let (master, slave) = open_pty()?;
        let mut command = Command::new(binary);
        command
            .args(args)
            .current_dir(home.join("workspace"))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", home)
            .env("LANG", "C.UTF-8")
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .env("BENCH_KEY", "bench")
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        let cpus = cpus.to_vec();
        // SAFETY: only async-signal-safe calls run between fork and exec.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                #[cfg(target_os = "linux")]
                if !cpus.is_empty() {
                    let mut set: libc::cpu_set_t = std::mem::zeroed();
                    for cpu in &cpus {
                        libc::CPU_SET(*cpu, &mut set);
                    }
                    if libc::sched_setaffinity(0, size_of_val(&set), &set) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let started = Instant::now();
        let child = command.spawn()?;
        let output = Arc::new(Mutex::new(Vec::new()));
        let mut reader = master.try_clone()?;
        let mut answers = Some(master.try_clone()?);
        let sink = Arc::clone(&output);
        std::thread::spawn(move || {
            let mut buffer = vec![0; 256 * 1024];
            let mut seen = Vec::new();
            while let Ok(read @ 1..) = reader.read(&mut buffer) {
                let at = Instant::now();
                if answers.is_some() {
                    seen.extend_from_slice(&buffer[..read]);
                }
                if super::find(&seen, STATUS_QUERY).is_some() {
                    if let Some(mut answers) = answers.take() {
                        seen.clear();
                        std::thread::spawn(move || {
                            std::thread::sleep(round_trip);
                            let _ = answers.write_all(DARK_BACKGROUND);
                        });
                    }
                }
                sink.lock().unwrap().push(Output {
                    at,
                    bytes: buffer[..read].to_vec(),
                });
            }
        });
        Ok(Self {
            child,
            master,
            output,
            screen: super::screen::terminal(),
            replayed: 0,
            started,
        })
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Send `bytes` as if typed and return when.
    pub fn send(&mut self, bytes: &[u8]) -> std::io::Result<Instant> {
        let at = Instant::now();
        self.master.write_all(bytes)?;
        Ok(at)
    }

    pub fn output(&self) -> Vec<Output> {
        self.output.lock().unwrap().clone()
    }

    /// Wait until the screen shows `marker` and return when it did.
    pub fn wait_for(&mut self, marker: &str, timeout: Duration) -> Result<Instant, String> {
        self.wait_until(&format!("`{marker}` on the screen"), timeout, |session| {
            session.shows(marker)
        })
    }

    /// Wait until the screen no longer shows `marker` and return when.
    pub fn wait_for_gone(&mut self, marker: &str, timeout: Duration) -> Result<Instant, String> {
        self.wait_until(&format!("screen without `{marker}`"), timeout, |session| {
            !session.shows(marker)
        })
    }

    /// Wait until `marker` is on the screen in more than one color, as
    /// highlighted source is.
    pub fn wait_for_color(&mut self, marker: &str, timeout: Duration) -> Result<Instant, String> {
        self.wait_until(
            &format!("colored `{marker}` on the screen"),
            timeout,
            |session| session.shows_colored(marker),
        )
    }

    fn wait_until(
        &mut self,
        what: &str,
        timeout: Duration,
        reached: impl Fn(&Self) -> bool,
    ) -> Result<Instant, String> {
        let deadline = Instant::now() + timeout;
        let mut shown_at = Instant::now();
        loop {
            let fresh = self.output.lock().unwrap()[self.replayed..].to_vec();
            if self.replayed == 0 || !fresh.is_empty() {
                for chunk in fresh {
                    self.screen.process(&chunk.bytes);
                    self.replayed += 1;
                    shown_at = chunk.at;
                    if reached(self) {
                        return Ok(shown_at);
                    }
                }
            } else if reached(self) {
                return Ok(shown_at);
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "no {what} within {timeout:?}:\n{}",
                    self.screen.screen().contents()
                ));
            }
            std::thread::sleep(Duration::from_micros(500));
        }
    }

    fn shows(&self, marker: &str) -> bool {
        self.screen
            .screen()
            .rows(0, COLS)
            .any(|row| row.contains(marker))
    }

    fn shows_colored(&self, marker: &str) -> bool {
        let screen = self.screen.screen();
        screen.rows(0, COLS).zip(0..).any(|(text, row)| {
            text.split_once(marker).is_some_and(|(before, _)| {
                let first = before.chars().count() as u16;
                let color = |col| screen.cell(row, col).map(vt100::Cell::fgcolor);
                // The cursor may recolor the first cell.
                let start = color(first + 1);
                (first + 2..first + marker.len() as u16).any(|col| color(col) != start)
            })
        })
    }

    pub fn chunks(&self) -> usize {
        self.output.lock().unwrap().len()
    }

    pub fn usage(&self) -> Usage {
        Usage {
            at: Instant::now(),
            cpu: cpu_time(self.pid()),
            wakeups: wakeups(self.pid()),
        }
    }

    /// Proportional memory of the process, split into heap and file pages.
    pub fn memory(&self) -> (u64, u64) {
        let text = std::fs::read_to_string(format!("/proc/{}/smaps_rollup", self.pid()))
            .unwrap_or_default();
        let field = |name: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(name))
                .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
                .unwrap_or(0)
                * 1024
        };
        (field("Pss_Anon:"), field("Pss_File:"))
    }

    /// Quit from the prompt and return how long the process took to exit.
    pub fn quit(mut self) -> Result<Duration, String> {
        let sent = self.send(b"\x03\x03").map_err(|error| error.to_string())?;
        let status = self.wait_exit(Duration::from_secs(10))?;
        let elapsed = sent.elapsed();
        if status.success() {
            Ok(elapsed)
        } else {
            Err(format!("smelt exited with {status}"))
        }
    }

    /// Leave whatever runs and return what smelt printed after `marker`.
    pub fn closing_output(&mut self, marker: &str) -> Option<String> {
        // The first presses stop a turn or clear the prompt.
        for _ in 0..8 {
            self.send(b"\x03").ok()?;
            if self.wait_exit(Duration::from_millis(400)).is_ok() {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
        let bytes: Vec<u8> = self.output().into_iter().flat_map(|o| o.bytes).collect();
        let text = String::from_utf8_lossy(&bytes);
        text.rfind(marker).map(|start| text[start..].to_owned())
    }

    fn wait_exit(&mut self, timeout: Duration) -> Result<ExitStatus, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().map_err(|error| error.to_string())? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(format!("smelt did not exit within {timeout:?}"));
            }
            std::thread::sleep(Duration::from_micros(200));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            // SAFETY: the child leads its own session, so this signals only
            // the processes it started.
            unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
        }
        let _ = self.child.wait();
    }
}

fn open_pty() -> std::io::Result<(File, File)> {
    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize {
        ws_row: ROWS,
        ws_col: COLS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty fills both descriptors, which the files then own.
    unsafe {
        if libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut size,
        ) == -1
        {
            return Err(std::io::Error::last_os_error());
        }
        libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(slave, libc::F_SETFD, libc::FD_CLOEXEC);
        Ok((File::from_raw_fd(master), File::from_raw_fd(slave)))
    }
}

/// CPU time of every thread the process ever had, to the nanosecond. The
/// counters in `/proc/PID/stat` only tick every 10 ms.
fn cpu_time(pid: u32) -> Duration {
    let mut clock = 0;
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: both calls only write to the values passed in.
    let read = unsafe {
        libc::clock_getcpuclockid(pid as i32, &mut clock) == 0
            && libc::clock_gettime(clock, &mut time) == 0
    };
    if read {
        Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
    } else {
        Duration::ZERO
    }
}

fn wakeups(pid: u32) -> u64 {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return 0;
    };
    tasks
        .flatten()
        .filter_map(|task| std::fs::read_to_string(task.path().join("status")).ok())
        .filter_map(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
                .and_then(|value| value.trim().parse::<u64>().ok())
        })
        .sum()
}
