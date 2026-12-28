//! What every smelt process of one home uses: a terminal has a UI and the
//! session that it shows, and the session outlives the UI.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Resources that processes used up to one moment.
#[derive(Clone, Copy)]
pub struct Usage {
    pub at: Instant,
    pub cpu: Duration,
    /// Times a thread slept and woke again.
    pub wakeups: u64,
}

pub struct Processes {
    binary: PathBuf,
    /// `HOME=` of the processes, as in their environment.
    home: Vec<u8>,
}

impl Processes {
    /// Those that run `binary` for the user of `home`.
    pub fn of(binary: &Path, home: &Path) -> Self {
        Self {
            binary: binary.canonicalize().unwrap_or_else(|_| binary.into()),
            home: [b"HOME=", home.as_os_str().as_encoded_bytes()].concat(),
        }
    }

    pub fn pids(&self) -> Vec<u32> {
        let running = std::fs::read_dir("/proc").into_iter().flatten().flatten();
        running
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
            .filter(|pid| {
                let exe = std::fs::read_link(format!("/proc/{pid}/exe"));
                exe.is_ok_and(|exe| exe == self.binary)
                    && std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(|environ| {
                        environ.split(|byte| *byte == 0).any(|var| var == self.home)
                    })
            })
            .collect()
    }

    pub fn usage(&self) -> Usage {
        let pids = self.pids();
        Usage {
            at: Instant::now(),
            cpu: pids.iter().copied().map(cpu_time).sum(),
            wakeups: pids.iter().copied().map(wakeups).sum(),
        }
    }

    /// Proportional memory, split into heap and file pages.
    pub fn memory(&self) -> (u64, u64) {
        let sizes = self.pids().into_iter().map(memory);
        sizes.fold((0, 0), |(heap, file), size| (heap + size.0, file + size.1))
    }

    pub fn kill(&self) {
        for pid in self.pids() {
            // SAFETY: only signals a smelt that this benchmark started.
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
    }
}

fn memory(pid: u32) -> (u64, u64) {
    let text = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).unwrap_or_default();
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
            .unwrap_or(0)
            * 1024
    };
    (field("Pss_Anon:"), field("Pss_File:"))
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
