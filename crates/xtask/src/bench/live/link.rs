//! A stand-in for `ssh` to a machine that is as far away as a benchmark wants.
//!
//! It runs the command on this machine, as the user of another home, and holds
//! back what passes in either direction by the delay and the speed of the link.
//! It logs every chunk, so a benchmark knows what an interaction sent.
//!
//! It models a connection that is open and at full speed: no handshake, loss or
//! slow start.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use flate2::{Compress, Compression, FlushCompress};
use serde::{Deserialize, Serialize};

use super::pty;

/// Holds a [`Link`] as JSON.
pub const VAR: &str = "SMELT_BENCH_LINK";
/// What `ssh` puts into one packet at most.
const PACKET: usize = 32 * 1024;
/// Bytes on their way before the sender has to wait, as in OpenSSH.
const WINDOW: usize = 2 * 1024 * 1024;
/// What `ssh` adds to a packet, and TCP/IP to each segment.
const PACKET_OVERHEAD: usize = 36;
const SEGMENT: usize = 1448;
const SEGMENT_OVERHEAD: usize = 52;

#[derive(Clone, Copy, Debug)]
pub struct Speed {
    pub name: &'static str,
    pub round_trip_ms: u64,
    /// `None` is as fast as this machine.
    pub megabits: Option<f64>,
}

pub const SPEEDS: &[Speed] = &[
    Speed {
        name: "none",
        round_trip_ms: 0,
        megabits: None,
    },
    Speed {
        name: "lan",
        round_trip_ms: 1,
        megabits: Some(1000.0),
    },
    Speed {
        name: "wan",
        round_trip_ms: 40,
        megabits: Some(50.0),
    },
    Speed {
        name: "far",
        round_trip_ms: 150,
        megabits: Some(10.0),
    },
    Speed {
        name: "poor",
        round_trip_ms: 300,
        megabits: Some(1.0),
    },
];

#[derive(Clone, Serialize, Deserialize)]
pub struct Link {
    pub one_way: Duration,
    pub bytes_per_second: Option<f64>,
    /// Who the command runs as.
    pub home: PathBuf,
    /// Comes first in its `PATH`.
    pub bin: PathBuf,
    /// Where the log and the bytes of each direction go.
    pub log: PathBuf,
}

/// Which way something travels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    Up,
    Down,
}

impl Way {
    pub const BOTH: [Self; 2] = [Self::Up, Self::Down];

    pub fn name(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Down => "down",
        }
    }
}

/// What passed the link at once.
#[derive(Clone, Copy, Debug)]
pub struct Chunk {
    /// When it arrived, on the clock of [`now`].
    pub arrived: Duration,
    /// Bytes before `ssh` had them.
    pub bytes: usize,
    /// Bytes on the network.
    pub wire: usize,
    /// The same if `ssh` compresses them.
    pub zipped: usize,
    /// Lines that ended in it, each of which is a message of the protocol.
    pub lines: usize,
}

/// A clock that every process on this machine shares.
pub fn now() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: it only writes to `time`.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// Every chunk that went `way` so far.
pub fn read_log(log: &Path, way: Way) -> Vec<Chunk> {
    let text = std::fs::read_to_string(log.join(way.name())).unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split(' ').map(str::parse::<u64>);
            let mut next = || fields.next()?.ok();
            Some(Chunk {
                arrived: Duration::from_nanos(next()?),
                bytes: next()? as usize,
                wire: next()? as usize,
                zipped: next()? as usize,
                lines: next()? as usize,
            })
        })
        .collect()
}

/// `bench ssh`: what the script named `ssh` runs with its arguments.
pub fn run(args: &[String]) -> ! {
    // It asks for the config of the host, which has none.
    if args.iter().any(|arg| arg == "-G") {
        std::process::exit(1);
    }
    let link = std::env::var(VAR).expect(VAR);
    let link: Link = serde_json::from_str(&link).expect(VAR);
    let line = args.last().expect("a command");
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", line])
        .current_dir(link.home.join("workspace"));
    pty::environment(&mut command, &link.home);
    let path = std::env::var("PATH").unwrap_or_default();
    command
        .env("PATH", format!("{}:{path}", link.bin.display()))
        .env("SHELL", link.bin.join("shell"));
    let compress = args.iter().any(|arg| arg == "Compression=yes");
    let terminal = args.iter().any(|arg| arg == "-t");
    let code = if terminal {
        in_terminal(command, &link, compress)
    } else {
        with_pipes(command, &link, compress)
    };
    std::process::exit(code);
}

fn with_pipes(mut command: Command, link: &Link, compress: bool) -> i32 {
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = command.spawn().expect("run the command");
    let input = child.stdin.take().expect("piped");
    let output = child.stdout.take().expect("piped");
    let up = link.clone();
    std::thread::spawn(move || up.carry(Way::Up, std::io::stdin(), input, compress));
    link.carry(Way::Down, output, std::io::stdout(), compress);
    child.wait().map_or(1, |status| status.code().unwrap_or(1))
}

fn in_terminal(mut command: Command, link: &Link, compress: bool) -> i32 {
    raw_mode();
    let (master, slave) = pty::open_pty().expect("open a terminal");
    command
        .stdin(slave.try_clone().expect("terminal"))
        .stdout(slave.try_clone().expect("terminal"))
        .stderr(slave);
    // SAFETY: only async-signal-safe calls run between fork and exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().expect("run the command");
    // It holds the other end of the terminal, which has to close with the child.
    drop(command);
    let input = master.try_clone().expect("terminal");
    let up = link.clone();
    std::thread::spawn(move || up.carry(Way::Up, std::io::stdin(), input, compress));
    link.carry(Way::Down, master, std::io::stdout(), compress);
    child.wait().map_or(1, |status| status.code().unwrap_or(1))
}

/// The terminal at the end of the link handles the keys, not the one here.
fn raw_mode() {
    let input = std::io::stdin().as_raw_fd();
    // SAFETY: both calls only access `mode`.
    unsafe {
        let mut mode: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(input, &mut mode) == 0 {
            libc::cfmakeraw(&mut mode);
            libc::tcsetattr(input, libc::TCSANOW, &mode);
        }
    }
}

/// What is on its way in one direction.
#[derive(Default)]
struct Flight {
    chunks: VecDeque<(Instant, Vec<u8>)>,
    bytes: usize,
    ended: bool,
}

impl Link {
    /// Pass on everything from `input` to `output` until it ends.
    fn carry(&self, way: Way, mut input: impl Read, mut output: impl Write + Send, compress: bool) {
        let append = |name: &str| {
            let mut options = File::options();
            let file = options.create(true).append(true);
            file.open(self.log.join(name)).expect("open the log")
        };
        let mut log = append(way.name());
        let mut copy = append(&format!("{}.bytes", way.name()));
        let mut zlib = Compress::new(Compression::default(), true);
        let flight = Arc::new((Mutex::new(Flight::default()), Condvar::new()));
        std::thread::scope(|scope| {
            let arrivals = Arc::clone(&flight);
            scope.spawn(move || deliver(&arrivals, &mut output));
            let mut buffer = vec![0; PACKET];
            let mut free = Instant::now();
            // A terminal whose program ended fails to read.
            while let Ok(read @ 1..) = input.read(&mut buffer) {
                let bytes = &buffer[..read];
                let zipped = on_the_wire(compressed(&mut zlib, bytes));
                let wire = if compress { zipped } else { on_the_wire(read) };
                let time = self
                    .bytes_per_second
                    .map_or(0.0, |speed| wire as f64 / speed);
                free = free.max(Instant::now()) + Duration::from_secs_f64(time);
                let arrives = free + self.one_way;
                let arrived = now() + arrives.saturating_duration_since(Instant::now());
                let lines = bytes.iter().filter(|byte| **byte == b'\n').count();
                copy.write_all(bytes).expect("write the log");
                let entry = format!("{} {read} {wire} {zipped} {lines}\n", arrived.as_nanos());
                log.write_all(entry.as_bytes()).expect("write the log");
                let (state, changed) = &*flight;
                let mut state = state.lock().unwrap();
                while state.bytes >= WINDOW && !state.ended {
                    state = changed.wait(state).unwrap();
                }
                state.bytes += read;
                state.chunks.push_back((arrives, bytes.to_vec()));
                changed.notify_all();
            }
            flight.0.lock().unwrap().ended = true;
            flight.1.notify_all();
        });
    }
}

/// Write each chunk to `output` when it arrives.
fn deliver((state, changed): &(Mutex<Flight>, Condvar), output: &mut impl Write) {
    loop {
        let (arrives, bytes) = {
            let mut state = state.lock().unwrap();
            loop {
                if let Some(chunk) = state.chunks.pop_front() {
                    break chunk;
                }
                if state.ended {
                    return;
                }
                state = changed.wait(state).unwrap();
            }
        };
        std::thread::sleep(arrives.saturating_duration_since(Instant::now()));
        let written = output.write_all(&bytes).and_then(|()| output.flush());
        let mut state = state.lock().unwrap();
        state.bytes -= bytes.len();
        state.ended |= written.is_err();
        changed.notify_all();
    }
}

/// The size of `bytes` as the next packet of a compressed connection.
fn compressed(zlib: &mut Compress, bytes: &[u8]) -> usize {
    let (read, before) = (zlib.total_in(), zlib.total_out());
    let mut out = vec![0; PACKET];
    loop {
        let from = (zlib.total_in() - read) as usize;
        let filled = zlib.total_out();
        zlib.compress(&bytes[from..], &mut out, FlushCompress::Partial)
            .expect("compress");
        // Room was left, so nothing waits inside.
        if zlib.total_out() - filled < out.len() as u64 {
            return (zlib.total_out() - before) as usize;
        }
    }
}

fn on_the_wire(bytes: usize) -> usize {
    let packet = bytes + PACKET_OVERHEAD;
    packet + packet.div_ceil(SEGMENT) * SEGMENT_OVERHEAD
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_arrive_whole_after_the_delay_and_at_the_speed_of_the_link() {
        let log = tempfile::tempdir().unwrap();
        let link = Link {
            one_way: Duration::from_millis(50),
            bytes_per_second: Some(1_000_000.0),
            home: PathBuf::new(),
            bin: PathBuf::new(),
            log: log.path().into(),
        };
        let sent: Vec<u8> = (0..200_000u32).map(|n| (n % 251) as u8).collect();
        let mut arrived = Vec::new();
        let started = Instant::now();
        link.carry(Way::Down, sent.as_slice(), &mut arrived, false);
        assert!(started.elapsed() >= Duration::from_millis(250));
        assert_eq!(arrived, sent);
        let chunks = read_log(log.path(), Way::Down);
        assert_eq!(
            chunks.iter().map(|chunk| chunk.bytes).sum::<usize>(),
            sent.len()
        );
        assert!(chunks.iter().map(|chunk| chunk.wire).sum::<usize>() > sent.len());
    }
}
