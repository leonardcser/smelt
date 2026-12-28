//! `cargo xtask bench remote`: a session on another machine, seen from here.
//!
//! There are two ways to use one. The UI can run here and get data (`ui`), or
//! run there and send what it draws through `ssh` (`terminal`). Both do the
//! same things over the same link, so their numbers compare: how soon the
//! screen shows a result, and what the network carried for it. `local` does
//! them on that machine itself, without a link.

mod fixtures;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::link::{self, Chunk, Link, Speed, Way, SPEEDS};
use super::model::{self, Model, Reply};
use super::processes::Processes;
use super::pty::{self, Session};
use super::screen::{self, ms};
use super::{write_home, KEY_GAP, READY, TYPED};
use fixtures::Size;
use smelt_test_support::bench::{record_fields, Field};

const SUITE: &str = "remote";
/// Over the pane on the right, if there are two.
const WHEEL_UP: &[u8] = b"\x1b[<64;90;10M";
const WHEEL_DOWN: &[u8] = b"\x1b[<65;90;10M";
/// The slowest links take long for the largest diffs.
const TIMEOUT: Duration = Duration::from_secs(60);
/// Nothing arrives for this long, and a round trip, once an action is done.
const QUIET: Duration = Duration::from_millis(700);
/// Some views never rest. What they send after this time is not counted.
const LONGEST: Duration = Duration::from_secs(20);
/// How long the actions that go on for a while take.
const STREAMED: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Ui,
    Terminal,
    Local,
}

impl View {
    fn name(self) -> &'static str {
        match self {
            Self::Ui => "ui",
            Self::Terminal => "terminal",
            Self::Local => "local",
        }
    }
}

struct Options {
    binary: PathBuf,
    runs: usize,
    speeds: Vec<Speed>,
    views: Vec<View>,
    /// Scenarios to run, or all.
    only: Vec<String>,
    /// Where to leave what each action sent, and the screen after it.
    dump: Option<PathBuf>,
    /// Where to leave CPU profiles of both sides.
    trace: Option<PathBuf>,
}

type Run = fn(&mut Stage) -> Result<(), String>;

struct Scenario {
    name: &'static str,
    about: &'static str,
    /// The directory of the session.
    place: &'static str,
    run: Run,
}

const SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "prompt",
        about: "connect, rest, and type at the prompt",
        place: "work",
        run: prompt,
    },
    Scenario {
        name: "files",
        about: "complete a file name among 20,000, and search their text",
        place: "work",
        run: files,
    },
    Scenario {
        name: "resume",
        about: "the picker of 1,000 sessions: open, move, filter, load a long one",
        place: "work",
        run: resume,
    },
    Scenario {
        name: "diff-small",
        about: "a diff of 200 lines in 5 files",
        place: "small",
        run: |stage| diff(stage, Size::Small),
    },
    Scenario {
        name: "diff-large",
        about: "a diff of 20,000 lines in 200 files",
        place: "large",
        run: |stage| diff(stage, Size::Large),
    },
    Scenario {
        name: "diff-huge",
        about: "a diff of 400,000 lines in 1,000 files",
        place: "huge",
        run: |stage| diff(stage, Size::Huge),
    },
    Scenario {
        name: "open",
        about: "view and scroll a source file of 2 MiB",
        place: "work",
        run: open,
    },
    Scenario {
        name: "stream",
        about: "replies of 60 and 300 words per second",
        place: "work",
        run: stream,
    },
    Scenario {
        name: "flood",
        about: "a command that prints 200,000 lines",
        place: "work",
        run: flood,
    },
];

/// What one action took.
#[derive(Clone, Copy, Default)]
struct Sample {
    shown: f64,
    /// Until the link had nothing more to carry.
    settled: f64,
    down: usize,
    up: usize,
    wire_down: usize,
    wire_up: usize,
    zipped_down: usize,
    /// Messages of the protocol that went to the session.
    messages: usize,
    heap_here: f64,
    heap_there: f64,
    cpu_here: f64,
    cpu_there: f64,
    drawn: usize,
}

/// A terminal here that shows a session over there.
struct Stage<'a> {
    options: &'a Options,
    view: View,
    speed: Speed,
    session: Session,
    model: Model,
    there: Processes,
    here: Processes,
    log: PathBuf,
    samples: BTreeMap<String, Vec<Sample>>,
    _here: tempfile::TempDir,
}

/// What marks the start of an action.
struct Mark {
    at: Instant,
    clock: Duration,
    chunks: usize,
    used: [super::processes::Usage; 2],
}

impl Stage<'_> {
    fn chunks(&self, way: Way) -> Vec<Chunk> {
        link::read_log(&self.log, way)
    }

    fn mark(&self) -> Mark {
        Mark {
            used: [self.here.usage(), self.there.usage()],
            chunks: self.session.chunks(),
            clock: link::now(),
            at: Instant::now(),
        }
    }

    fn send(&mut self, bytes: &[u8]) -> Result<Instant, String> {
        self.session.send(bytes).map_err(|error| error.to_string())
    }

    /// Wait until neither the link nor the terminal has anything new.
    fn rest(&self, mark: &Mark) {
        let quiet = QUIET + Duration::from_millis(self.speed.round_trip_ms);
        let mut last = (0, 0, Duration::ZERO);
        let mut since = Instant::now();
        while since.elapsed() < quiet && mark.at.elapsed() < LONGEST.max(quiet) {
            let down = self.chunks(Way::Down);
            let arrives = down.last().map_or(Duration::ZERO, |chunk| chunk.arrived);
            let seen = (down.len(), self.session.chunks(), arrives);
            if seen != last || arrives > link::now() {
                last = seen;
                since = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Record what happened from `mark` on as one sample of `action`, which
    /// showed its result at `shown`.
    fn finish(&mut self, action: &str, mark: &Mark, shown: Instant) -> Result<(), String> {
        self.rest(mark);
        let mut sample = Sample {
            shown: ms(shown.saturating_duration_since(mark.at)),
            ..Sample::default()
        };
        for way in Way::BOTH {
            let chunks = self.chunks(way);
            let new = chunks.iter().filter(|chunk| chunk.arrived >= mark.clock);
            let mut offset: usize = chunks.iter().map(|chunk| chunk.bytes).sum();
            let (mut bytes, mut wire, mut zipped, mut lines) = (0, 0, 0, 0);
            for chunk in new {
                bytes += chunk.bytes;
                wire += chunk.wire;
                zipped += chunk.zipped;
                lines += chunk.lines;
                let after = chunk.arrived.saturating_sub(mark.clock);
                sample.settled = sample.settled.max(ms(after));
            }
            offset -= bytes;
            match way {
                Way::Down => {
                    (sample.down, sample.wire_down) = (bytes, wire);
                    sample.zipped_down = zipped;
                }
                Way::Up => {
                    (sample.up, sample.wire_up) = (bytes, wire);
                    // Keys are no messages.
                    if self.view == View::Ui {
                        sample.messages = lines;
                    }
                }
            }
            self.dump(action, way, offset, bytes)?;
        }
        let used = [self.here.usage(), self.there.usage()];
        sample.cpu_here = ms(used[0].cpu.saturating_sub(mark.used[0].cpu));
        sample.cpu_there = ms(used[1].cpu.saturating_sub(mark.used[1].cpu));
        let mib = |processes: &Processes| processes.memory().0 as f64 / 1048576.0;
        (sample.heap_here, sample.heap_there) = (mib(&self.here), mib(&self.there));
        let output = self.session.output();
        sample.drawn = output[mark.chunks..].iter().map(|o| o.bytes.len()).sum();
        if self.options.dump.is_some() {
            println!("── {}\n{}", self.case(action), self.session.contents());
        }
        let samples = self.samples.entry(action.to_owned()).or_default();
        samples.push(sample);
        Ok(())
    }

    fn case(&self, action: &str) -> String {
        format!("{}/{}/{action}", self.speed.name, self.view.name())
    }

    fn dump(&self, action: &str, way: Way, offset: usize, bytes: usize) -> Result<(), String> {
        let Some(dump) = &self.options.dump else {
            return Ok(());
        };
        let all = std::fs::read(self.log.join(format!("{}.bytes", way.name())))
            .map_err(|error| error.to_string())?;
        let name = format!("{}.{}", self.case(action).replace('/', "-"), way.name());
        let end = (offset + bytes).min(all.len());
        std::fs::write(dump.join(name), &all[offset..end]).map_err(|error| error.to_string())
    }

    /// Send `keys` and wait for `marker` on the screen.
    fn act(&mut self, action: &str, keys: &[u8], marker: &str) -> Result<(), String> {
        let mark = self.mark();
        self.send(keys)?;
        let shown = self
            .session
            .wait_for(marker, TIMEOUT)
            .map_err(|error| format!("{action}: {error}"))?;
        self.finish(action, &mark, shown)
    }

    /// Type a slash command, and only measure from Enter on.
    fn command(&mut self, action: &str, line: &str, marker: &str) -> Result<(), String> {
        self.send(line.as_bytes())?;
        std::thread::sleep(self.pause());
        self.act(action, b"\r", marker)
    }

    /// Type `text` key by key until the screen shows `marker`, which is timed
    /// from the first key on.
    fn type_for(&mut self, action: &str, text: &str, marker: &str) -> Result<(), String> {
        let mark = self.mark();
        for key in text.bytes() {
            self.send(&[key])?;
            std::thread::sleep(KEY_GAP);
        }
        let shown = self.session.wait_for(marker, TIMEOUT)?;
        self.finish(action, &mark, shown)
    }

    /// Longer than what was typed takes to show.
    fn pause(&self) -> Duration {
        Duration::from_millis(300 + 2 * self.speed.round_trip_ms)
    }

    fn close(&mut self, keys: &[u8]) -> Result<(), String> {
        self.send(keys)?;
        std::thread::sleep(self.pause());
        self.session.wait_for(READY, TIMEOUT).map(drop)
    }

    /// Turn the wheel for two seconds, 60 times a second. `shown` is the median
    /// time from a turn to the next frame.
    fn wheel(&mut self, action: &str, wheel: &[u8]) -> Result<(), String> {
        const TICKS: u32 = 120;
        let mark = self.mark();
        let mut sent = Vec::new();
        for tick in 0..TICKS {
            let due = mark.at + Duration::from_secs(2) * tick / TICKS;
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            sent.push(self.send(wheel)?);
        }
        std::thread::sleep(self.pause());
        let frames = screen::frames(&self.session.output());
        let mut waits: Vec<Duration> = sent
            .iter()
            .filter_map(|sent| {
                // A frame that was drawn before the turn got there shows an
                // earlier one.
                let trip = match self.view {
                    View::Ui | View::Local => Duration::ZERO,
                    View::Terminal => Duration::from_millis(self.speed.round_trip_ms),
                };
                let next = frames.partition_point(|frame| frame.at < *sent + trip);
                frames.get(next).map(|frame| frame.at - *sent)
            })
            .collect();
        waits.sort();
        let median = waits.get(waits.len() / 2).copied().unwrap_or_default();
        self.finish(action, &mark, mark.at + median)
    }
}

fn prompt(stage: &mut Stage) -> Result<(), String> {
    let mark = stage.mark();
    std::thread::sleep(STREAMED);
    stage.finish("idle", &mark, mark.at)?;
    let mark = stage.mark();
    let mut keys = Vec::new();
    for key in TYPED.bytes() {
        keys.push(stage.send(&[key])?);
        std::thread::sleep(KEY_GAP);
    }
    std::thread::sleep(stage.pause());
    let frames = screen::frames(&stage.session.output()[mark.chunks..]);
    let echoes = screen::echoes(&frames, TYPED, &keys);
    let mut echoes: Vec<f64> = echoes.into_iter().flatten().collect();
    echoes.sort_by(f64::total_cmp);
    let median = echoes.get(echoes.len() / 2).ok_or("no key showed")?;
    let shown = mark.at + Duration::from_secs_f64(median / 1000.0);
    stage.finish("type", &mark, shown)?;
    stage.close(b"\x03")
}

fn files(stage: &mut Stage) -> Result<(), String> {
    stage.act("complete-open", b"@", "module")?;
    let typed = &fixtures::NEEDLE_FILE[..10];
    stage.type_for("complete-type", typed, fixtures::NEEDLE_FILE)?;
    stage.send(b"\x1b")?;
    std::thread::sleep(stage.pause());
    stage.close(b"\x03")?;
    stage.command("search-open", "/search", "type to search")?;
    stage.type_for("search-type", fixtures::NEEDLE_TEXT, fixtures::NEEDLE_FILE)?;
    stage.close(b"\x1b")
}

fn resume(stage: &mut Stage) -> Result<(), String> {
    let marker = fixtures::title(fixtures::SESSIONS - 1);
    stage.command("resume-open", "/resume", &marker)?;
    // Held for half a second, as somebody who looks for a session.
    let mark = stage.mark();
    for _ in 0..15 {
        stage.send(b"\x1b[A")?;
        std::thread::sleep(Duration::from_millis(33));
    }
    let shown = Instant::now();
    stage.finish("resume-move", &mark, shown)?;
    // The preview comes after the row.
    stage.type_for("resume-filter", "zeppelin", fixtures::LONG_END)?;
    let mark = stage.mark();
    stage.send(b"\r")?;
    stage.session.wait_for(READY, TIMEOUT)?;
    let shown = stage.session.wait_for(fixtures::LONG_END, TIMEOUT)?;
    stage.finish("resume-load", &mark, shown)?;
    stage.wheel("transcript-scroll", WHEEL_UP)
}

fn diff(stage: &mut Stage, size: Size) -> Result<(), String> {
    let name = |action: &str| format!("diff-{}-{action}", size.name());
    stage.command(&name("open"), "/diff", &fixtures::changed(0, 0))?;
    // Into the patch.
    stage.send(b"\x1bw")?;
    std::thread::sleep(stage.pause());
    stage.wheel(&name("scroll"), WHEEL_DOWN)?;
    let (file, line, row) = size.middle();
    let jump = format!("{row}G");
    stage.act(
        &name("jump"),
        jump.as_bytes(),
        &fixtures::changed(file, line),
    )?;
    let (file, line) = size.last();
    stage.act(&name("end"), b"G", &fixtures::changed(file, line))?;
    stage.close(b"q")
}

fn open(stage: &mut Stage) -> Result<(), String> {
    let line = fixtures::SOURCE_LINES / 2;
    let command = format!("/open {}:{line}", fixtures::SOURCE);
    stage.command("open-2mib", &command, &fixtures::source_line(line))?;
    stage.wheel("open-2mib-scroll", WHEEL_DOWN)?;
    stage.close(b"q")
}

fn stream(stage: &mut Stage) -> Result<(), String> {
    for rate in [60.0, 300.0] {
        let words = (rate * STREAMED.as_secs_f64()) as usize;
        stage.model.sent.lock().unwrap().clear();
        stage.model.push(Reply::Text {
            first: 0,
            words,
            rate,
        });
        stage.send(b"go")?;
        std::thread::sleep(stage.pause());
        let mark = stage.mark();
        stage.send(b"\r")?;
        stage
            .session
            .wait_for(&format!("{:06}", words - 1), TIMEOUT)?;
        let frames = screen::frames(&stage.session.output());
        let shown = screen::progress(&frames[frames.partition_point(|f| f.at < mark.at)..]);
        let sent = stage.model.sent.lock().unwrap().clone();
        let mut lags: Vec<f64> = screen::text_lag(&shown, 0, &sent)
            .into_iter()
            .map(|(_, lag)| lag)
            .collect();
        lags.sort_by(f64::total_cmp);
        let median = lags.get(lags.len() / 2).ok_or("no word showed")?;
        let shown = mark.at + Duration::from_secs_f64(median / 1000.0);
        stage.finish(&format!("stream-{rate}"), &mark, shown)?;
        // The numbers of the next reply have to be new on the screen.
        stage.send(b"/clear\r")?;
        std::thread::sleep(stage.pause() * 3);
    }
    Ok(())
}

fn flood(stage: &mut Stage) -> Result<(), String> {
    stage.model.push(Reply::Shell {
        command: "seq -f 'line %g of the noisy build output' 1 200000".into(),
    });
    stage.command("flood", "go", &model::ending(0))
}

/// What both ways to use a session need, on the machine `there`.
struct Machines {
    here: tempfile::TempDir,
    there: PathBuf,
    log: PathBuf,
}

impl Machines {
    fn new(options: &Options, there: &Path, speed: Speed) -> std::io::Result<Self> {
        let here = tempfile::tempdir()?;
        let bin = here.path().join("bin");
        let log = here.path().join("log");
        for dir in [&bin, &log, &here.path().join("workspace")] {
            std::fs::create_dir_all(dir)?;
        }
        let config = here.path().join(".config/smelt");
        std::fs::create_dir_all(&config)?;
        std::fs::write(
            config.join("init.lua"),
            "smelt.settings.autoupgrade = 'off'\n",
        )?;
        let link = Link {
            one_way: Duration::from_millis(speed.round_trip_ms) / 2,
            bytes_per_second: speed.megabits.map(|megabits| megabits * 125_000.0),
            home: there.into(),
            bin: there.join("bin"),
            log: log.clone(),
        };
        let script = format!(
            "#!/bin/sh\n{}='{}' exec '{}' bench ssh \"$@\"\n",
            link::VAR,
            serde_json::to_string(&link)?,
            std::env::current_exe()?.display(),
        );
        fixtures::executable(&bin.join("ssh"), &script)?;
        let there_bin = there.join("bin");
        std::fs::create_dir_all(&there_bin)?;
        // A login shell could bring back the real `PATH`.
        fixtures::executable(
            &there_bin.join("shell"),
            "#!/bin/sh\nexec /bin/sh -c \"$2\"\n",
        )?;
        let smelt = there_bin.join("smelt");
        if !smelt.exists() {
            std::os::unix::fs::symlink(&options.binary, smelt)?;
        }
        Ok(Self {
            here,
            there: there.into(),
            log,
        })
    }

    fn command(&self, options: &Options, view: View, place: &str) -> Command {
        let place = self.there.join("workspace").join(place);
        let ssh = self.here.path().join("bin/ssh");
        let mut command = match view {
            View::Ui => {
                let mut command = Command::new(&options.binary);
                command.args(["--host", "box", "-C"]).arg(place);
                command
            }
            View::Terminal => {
                let mut command = Command::new(&ssh);
                let line = format!("cd '{}' && exec smelt", place.display());
                command.args(["-t", "--", "box", &line]);
                command
            }
            View::Local => {
                let mut command = Command::new(&options.binary);
                command.current_dir(place);
                pty::environment(&mut command, &self.there);
                return command;
            }
        };
        command.current_dir(self.here.path().join("workspace"));
        pty::environment(&mut command, self.here.path());
        let path = std::env::var("PATH").unwrap_or_default();
        let bin = self.here.path().join("bin");
        command.env("PATH", format!("{}:{path}", bin.display()));
        command
    }
}

/// A `perf` that samples what processes do. `None` if there are none.
struct Profile(Option<Child>);

impl Profile {
    fn start(processes: &Processes, file: &Path) -> Result<Self, String> {
        let pids: Vec<String> = processes.pids().iter().map(u32::to_string).collect();
        if pids.is_empty() {
            return Ok(Self(None));
        }
        let mut perf = Command::new("perf");
        perf.args(["record", "-q", "-F", "499", "--call-graph", "dwarf,16384"])
            .args(["-p", &pids.join(","), "-o"])
            .arg(file)
            .stdin(Stdio::null());
        let perf = perf.spawn().map_err(|error| format!("perf: {error}"))?;
        // It has to open its counters first.
        std::thread::sleep(Duration::from_millis(500));
        Ok(Self(Some(perf)))
    }

    fn stop(self) -> Result<(), String> {
        let Some(mut perf) = self.0 else {
            return Ok(());
        };
        if let Ok(Some(status)) = perf.try_wait() {
            return Err(format!("perf ended early with {status}"));
        }
        // SAFETY: only signals the `perf` that this benchmark started, which
        // ends its file on it.
        unsafe { libc::kill(perf.id() as i32, libc::SIGINT) };
        perf.wait().map(drop).map_err(|error| error.to_string())
    }
}

fn play(
    options: &Options,
    there: &Path,
    scenario: &Scenario,
    speed: Speed,
    view: View,
) -> Result<BTreeMap<String, Vec<Sample>>, String> {
    let text = |error: std::io::Error| error.to_string();
    let mut all: BTreeMap<String, Vec<Sample>> = BTreeMap::new();
    // The first run fills caches, such as the index of the files.
    for run in 0..=options.runs {
        let model = Model::start([]).map_err(text)?;
        write_home(there, model.port).map_err(text)?;
        let machines = Machines::new(options, there, speed).map_err(text)?;
        let here = Processes::of(&options.binary, machines.here.path());
        let there = Processes::of(&options.binary, there);
        there.kill();
        let command = machines.command(options, view, scenario.place);
        let session = Session::start(
            command,
            Processes::of(&options.binary, machines.here.path()),
            &[],
            Duration::ZERO,
        )
        .map_err(text)?;
        let mut stage = Stage {
            options,
            view,
            speed,
            session,
            model,
            there,
            here,
            log: machines.log.clone(),
            samples: BTreeMap::new(),
            _here: machines.here,
        };
        let started = Mark {
            at: stage.session.started,
            clock: Duration::ZERO,
            chunks: 0,
            used: [super::processes::Usage {
                at: stage.session.started,
                cpu: Duration::ZERO,
                wakeups: 0,
            }; 2],
        };
        let clock = link::now().saturating_sub(stage.session.started.elapsed());
        let shown = stage.session.wait_for(READY, TIMEOUT);
        let played = shown.and_then(|shown| {
            let started = Mark { clock, ..started };
            if scenario.name == "prompt" {
                stage.finish("connect", &started, shown)?;
            } else {
                stage.rest(&started);
            }
            let trace = (run > 0).then_some(options.trace.as_ref()).flatten();
            let name = format!("{}-{}-{}", speed.name, view.name(), scenario.name);
            let profiles = trace.map(|dir| {
                let sides = [("here", &stage.here), ("there", &stage.there)];
                sides.map(|(side, processes)| {
                    Profile::start(processes, &dir.join(format!("{name}-{side}.data")))
                })
            });
            let played = (scenario.run)(&mut stage);
            for profile in profiles.into_iter().flatten() {
                profile?.stop()?;
            }
            played
        });
        stage.there.kill();
        played?;
        if run > 0 {
            for (action, samples) in std::mem::take(&mut stage.samples) {
                all.entry(action).or_default().extend(samples);
            }
        }
    }
    Ok(all)
}

fn report(speed: Speed, view: View, action: &str, samples: &[Sample]) {
    let case = format!("{}/{}/{action}", speed.name, view.name());
    let fields: [(&str, Field<Sample>); 13] = [
        ("ms", ("shown", |s| s.shown)),
        ("ms", ("settled", |s| s.settled)),
        ("bytes", ("bytes_down", |s| s.down as f64)),
        ("bytes", ("bytes_up", |s| s.up as f64)),
        ("bytes", ("wire_down", |s| s.wire_down as f64)),
        ("bytes", ("wire_up", |s| s.wire_up as f64)),
        ("bytes", ("zipped_down", |s| s.zipped_down as f64)),
        ("count", ("messages", |s| s.messages as f64)),
        ("MiB", ("heap_here", |s| s.heap_here)),
        ("MiB", ("heap_there", |s| s.heap_there)),
        ("ms", ("cpu_here", |s| s.cpu_here)),
        ("ms", ("cpu_there", |s| s.cpu_there)),
        ("bytes", ("drawn", |s| s.drawn as f64)),
    ];
    for (unit, field) in fields {
        record_fields(SUITE, &case, unit, samples, &[field]);
    }
}

pub fn run(args: Vec<String>) {
    let mut options = Options {
        binary: PathBuf::new(),
        runs: 5,
        speeds: Vec::new(),
        views: vec![View::Ui, View::Terminal],
        only: Vec::new(),
        dump: None,
        trace: None,
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .unwrap_or_else(|| usage(&format!("{arg} requires a value")))
        };
        match arg.as_str() {
            "--binary" => options.binary = value().into(),
            "--runs" => match value().parse() {
                Ok(runs @ 1..) => options.runs = runs,
                _ => usage("--runs must be a positive integer"),
            },
            "--link" => {
                let name = value();
                match SPEEDS.iter().find(|speed| speed.name == name) {
                    Some(speed) => options.speeds.push(*speed),
                    None => usage(&format!("unknown link `{name}`")),
                }
            }
            "--view" => {
                options.views = match value().as_str() {
                    "ui" => vec![View::Ui],
                    "terminal" => vec![View::Terminal],
                    "local" => vec![View::Local],
                    _ => usage("--view is ui, terminal or local"),
                }
            }
            "--dump" => options.dump = Some(value().into()),
            "--trace" => options.trace = Some(value().into()),
            "-h" | "--help" => usage(""),
            name if SCENARIOS.iter().any(|scenario| scenario.name == name) => {
                options.only.push(arg);
            }
            other => usage(&format!("unknown argument `{other}`")),
        }
    }
    if !options.binary.is_file() {
        usage("--binary must name a smelt executable");
    }
    options.binary = options.binary.canonicalize().expect("resolve --binary");
    if options.speeds.is_empty() {
        options.speeds = SPEEDS
            .iter()
            .filter(|speed| speed.name == "wan")
            .copied()
            .collect();
    }
    for dir in [&options.dump, &options.trace].into_iter().flatten() {
        std::fs::create_dir_all(dir).expect("create the directory");
    }
    let mut failed = false;
    let selected: Vec<&Scenario> = SCENARIOS
        .iter()
        .filter(|scenario| {
            options.only.is_empty() || options.only.iter().any(|name| name == scenario.name)
        })
        .collect();
    let there = tempfile::tempdir().expect("create a home");
    fixtures::write(
        there.path(),
        &selected.iter().map(|s| s.place).collect::<Vec<_>>(),
    )
    .expect("write the fixtures");
    for speed in &options.speeds {
        for scenario in &selected {
            for view in &options.views {
                match play(&options, there.path(), scenario, *speed, *view) {
                    Ok(actions) => {
                        for (action, samples) in actions {
                            report(*speed, *view, &action, &samples);
                        }
                    }
                    Err(error) => {
                        let view = view.name();
                        eprintln!("remote/{}/{view}/{}: {error}", speed.name, scenario.name);
                        failed = true;
                    }
                }
            }
        }
    }
    if failed {
        std::process::exit(1);
    }
}

fn usage(error: &str) -> ! {
    if !error.is_empty() {
        eprintln!("bench remote: {error}");
    }
    eprintln!("usage: cargo xtask bench remote --binary PATH [--link NAME]... [--view ui|terminal|local] [--runs N] [--dump DIR] [--trace DIR] [SCENARIO...]");
    eprintln!("--dump leaves what each action sent in DIR and prints the screen after it.");
    eprintln!(
        "--trace leaves a `perf` profile of each side in DIR, which slows them down. Build the"
    );
    eprintln!("binary with the bench-cpu profile, so it has symbols.");
    eprintln!("links (default wan):");
    for speed in SPEEDS {
        let megabits = speed
            .megabits
            .map_or("no limit".into(), |megabits| format!("{megabits} Mbit/s"));
        eprintln!(
            "  {:<12} {} ms, {megabits}",
            speed.name, speed.round_trip_ms
        );
    }
    eprintln!("scenarios:");
    for scenario in SCENARIOS {
        eprintln!("  {:<12} {}", scenario.name, scenario.about);
    }
    std::process::exit(if error.is_empty() { 0 } else { 2 });
}
