//! `cargo xtask bench live`: the smelt binary as people run it, in a real
//! terminal against a local model.
//!
//! In-process suites time the work inside a frame. This one measures what the
//! whole process costs and how it feels: CPU while idle, waiting and
//! streaming, how evenly text appears, and how soon a key shows. It runs any
//! binary, so it also compares releases.

mod editor;
mod headless;
pub mod link;
mod model;
mod processes;
mod program;
mod pty;
pub mod remote;
mod screen;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use model::{Model, Reply};
use pty::Session;
use screen::ms;
use smelt_test_support::bench::record;

const SUITE: &str = "live";
const TIMEOUT: Duration = Duration::from_secs(20);
/// Startup background work ends within this time.
const SETTLE: Duration = Duration::from_millis(1500);
/// Shown in the status line once smelt is ready.
const READY: &str = "bench-model";
/// Typed one key at a time. No prefix repeats, so each key is found alone.
const TYPED: &str = "qzjxkvbwpyfgmcuqxzvjkwbpfygcmuxqjzkvwbpyfgmc";

const KEY_GAP: Duration = Duration::from_millis(110);
const WHEEL_UP: &[u8] = b"\x1b[<64;40;10M";
const WHEEL_DOWN: &[u8] = b"\x1b[<65;40;10M";

struct Scenario {
    name: &'static str,
    about: &'static str,
    run: fn(&Lab) -> Result<(), String>,
}

const SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "startup",
        about: "launch to first frame and first key, then quit",
        run: |lab| startup(lab, "startup", Duration::ZERO),
    },
    Scenario {
        name: "startup-remote",
        about: "the same in a terminal 50 ms away, as over ssh",
        run: |lab| startup(lab, "startup-remote", Duration::from_millis(50)),
    },
    Scenario {
        name: "idle",
        about: "an open, untouched prompt",
        run: idle,
    },
    Scenario {
        name: "waiting",
        about: "a turn whose model has not answered yet",
        run: waiting,
    },
    Scenario {
        name: "stream-30",
        about: "a reply at 30 words per second",
        run: |lab| stream(lab, "stream-30", 30.0, 0),
    },
    Scenario {
        name: "stream-60",
        about: "a reply at 60 words per second",
        run: |lab| stream(lab, "stream-60", 60.0, 0),
    },
    Scenario {
        name: "stream-300",
        about: "a reply at 300 words per second",
        run: |lab| stream(lab, "stream-300", 300.0, 0),
    },
    Scenario {
        name: "stream-long",
        about: "a reply at 60 words per second below a long transcript",
        run: |lab| stream(lab, "stream-long", 60.0, 60_000),
    },
    Scenario {
        name: "typing",
        about: "typing at an idle prompt",
        run: |lab| typing(lab, "typing", None),
    },
    Scenario {
        name: "typing-stream",
        about: "typing while a reply streams",
        run: |lab| typing(lab, "typing-stream", Some(60.0)),
    },
    Scenario {
        name: "scroll",
        about: "wheel scrolling through a long transcript",
        run: scroll,
    },
    Scenario {
        name: "editor-open",
        about: "opening source files, to the first colored frame",
        run: editor::open,
    },
    Scenario {
        name: "editor-idle",
        about: "an open, untouched 2 MiB file",
        run: editor::idle,
    },
    Scenario {
        name: "editor-typing",
        about: "typing into a small file",
        run: |lab| editor::typing(lab, "editor-typing", editor::SMALL),
    },
    Scenario {
        name: "editor-typing-large",
        about: "typing into a 2 MiB file",
        run: |lab| editor::typing(lab, "editor-typing-large", editor::LARGE),
    },
    Scenario {
        name: "editor-scroll",
        about: "wheel scrolling through a 2 MiB file being edited",
        run: |lab| editor::scroll(lab, "editor-scroll", "edit"),
    },
    Scenario {
        name: "viewer-scroll",
        about: "wheel scrolling through a 2 MiB file being viewed",
        run: |lab| editor::scroll(lab, "viewer-scroll", "open"),
    },
    Scenario {
        name: "flood",
        about: "a shell command that prints 200,000 lines",
        run: flood,
    },
    Scenario {
        name: "program-plain",
        about: "a program that prints 64 MiB of short lines on its own page",
        run: |lab| program::flood(lab, "program-plain", program::plain),
    },
    Scenario {
        name: "program-color",
        about: "a program that prints 64 MiB with a color for every word",
        run: |lab| program::flood(lab, "program-color", program::color),
    },
    Scenario {
        name: "program-unicode",
        about: "a program that prints 32 MiB of wide and joined characters",
        run: |lab| program::flood(lab, "program-unicode", program::unicode),
    },
    Scenario {
        name: "program-one-line",
        about: "a program that prints 32 MiB without a line break",
        run: |lab| program::flood(lab, "program-one-line", program::one_line),
    },
    Scenario {
        name: "program-bells",
        about: "a program that rings the bell for every line",
        run: |lab| program::flood(lab, "program-bells", program::bells),
    },
    Scenario {
        name: "program-titles",
        about: "a program that sets a title for every line",
        run: |lab| program::flood(lab, "program-titles", program::titles),
    },
    Scenario {
        name: "program-endless",
        about: "a program that never stops printing, and leaving it",
        run: program::endless,
    },
    Scenario {
        name: "program-browse",
        about: "browsing the colored output of a program and going back to it",
        run: program::browse_color,
    },
    Scenario {
        name: "turns",
        about: "memory across 40 turns in one session",
        run: turns,
    },
    Scenario {
        name: "headless-startup",
        about: "a one-shot run with a short reply",
        run: headless::startup,
    },
    Scenario {
        name: "headless-stream",
        about: "a one-shot run with a long reply",
        run: headless::stream,
    },
    Scenario {
        name: "headless-tools",
        about: "a one-shot run with 24 shell calls",
        run: headless::tools,
    },
    Scenario {
        name: "headless-sandbox",
        about: "a one-shot run with 8 sandboxed shell calls in a large project",
        run: headless::sandbox,
    },
];

struct Lab {
    binary: PathBuf,
    label: String,
    seconds: f64,
    cpus: Vec<usize>,
    /// Print where smelt spent its time, from its own spans.
    spans: bool,
}

struct Running {
    session: Session,
    model: Model,
    home: tempfile::TempDir,
    spans: bool,
}

impl Running {
    fn write_file(&self, name: &str, text: &str) -> Result<(), String> {
        std::fs::write(self.home.path().join("workspace").join(name), text)
            .map_err(|error| error.to_string())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.spans {
            match self.session.closing_output("── bench ") {
                Some(table) => println!("{table}"),
                None => eprintln!("smelt printed no spans"),
            }
        }
    }
}

pub fn run(args: Vec<String>) {
    let mut lab = Lab {
        binary: PathBuf::new(),
        label: String::new(),
        seconds: 6.0,
        cpus: Vec::new(),
        spans: false,
    };
    let mut only: Vec<String> = Vec::new();
    let mut jobs = 1;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .unwrap_or_else(|| usage(&format!("{arg} requires a value")))
        };
        match arg.as_str() {
            "--binary" => lab.binary = value().into(),
            "--label" => lab.label = format!("{}:", value()),
            "--seconds" => match value().parse::<f64>() {
                Ok(seconds) if seconds >= 1.0 => lab.seconds = seconds,
                _ => usage("--seconds must be at least 1"),
            },
            "--jobs" => match value().parse() {
                Ok(count @ 1..) => jobs = count,
                _ => usage("--jobs must be a positive integer"),
            },
            "--spans" => lab.spans = true,
            "-h" | "--help" => usage(""),
            name if SCENARIOS.iter().any(|scenario| scenario.name == name) => only.push(arg),
            other => usage(&format!("unknown argument `{other}`")),
        }
    }
    if !lab.binary.is_file() {
        usage("--binary must name a smelt executable");
    }
    lab.binary = lab.binary.canonicalize().expect("resolve --binary");
    let selected: Vec<&Scenario> = SCENARIOS
        .iter()
        .filter(|scenario| only.is_empty() || only.iter().any(|name| name == scenario.name))
        .collect();

    let next = std::sync::atomic::AtomicUsize::new(0);
    let failed = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        for job in 0..jobs {
            let (lab, selected, next, failed) = (&lab, &selected, &next, &failed);
            scope.spawn(move || {
                // Each job owns two cores. The first two run the harness.
                let lab = Lab {
                    binary: lab.binary.clone(),
                    label: lab.label.clone(),
                    seconds: lab.seconds,
                    cpus: if jobs > 1 {
                        vec![2 + job * 2, 3 + job * 2]
                    } else {
                        Vec::new()
                    },
                    spans: lab.spans,
                };
                while let Some(scenario) =
                    selected.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                {
                    if let Err(error) = (scenario.run)(&lab) {
                        eprintln!("live/{}: {error}", scenario.name);
                        failed.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            });
        }
    });
    if failed.into_inner() {
        std::process::exit(1);
    }
}

fn usage(error: &str) -> ! {
    if !error.is_empty() {
        eprintln!("bench live: {error}");
    }
    eprintln!("usage: cargo xtask bench live --binary PATH [--label NAME] [--seconds N] [--jobs N] [--spans] [SCENARIO...]");
    eprintln!("--jobs runs scenarios at once, each pinned to two cores of its own from core 2 up.");
    eprintln!("--spans also prints smelt's own timing spans. They add a little time of their own.");
    for scenario in SCENARIOS {
        eprintln!("  {:<19} {}", scenario.name, scenario.about);
    }
    std::process::exit(if error.is_empty() { 0 } else { 2 });
}

impl Lab {
    fn launch(&self, replies: impl IntoIterator<Item = Reply>) -> Result<Running, String> {
        let home = tempfile::tempdir().map_err(|error| error.to_string())?;
        let model = Model::start(replies).map_err(|error| error.to_string())?;
        write_home(home.path(), model.port).map_err(|error| error.to_string())?;
        let args: &[&str] = if self.spans { &["--bench"] } else { &[] };
        let mut session =
            Session::launch(&self.binary, args, home.path(), &self.cpus, Duration::ZERO)
                .map_err(|error| error.to_string())?;
        session.wait_for(READY, TIMEOUT)?;
        Ok(Running {
            session,
            model,
            home,
            spans: self.spans,
        })
    }

    fn settled(&self, replies: impl IntoIterator<Item = Reply>) -> Result<Running, String> {
        let running = self.launch(replies)?;
        std::thread::sleep(SETTLE);
        Ok(running)
    }

    fn record(&self, case: &str, metric: &str, unit: &str, samples: &[f64]) {
        if !samples.is_empty() {
            record(
                SUITE,
                &format!("{}{case}", self.label),
                metric,
                unit,
                samples,
            );
        }
    }

    /// Report what the process used and drew between `from` and now.
    fn cost(
        &self,
        case: &str,
        running: &Running,
        from: processes::Usage,
        chunk: usize,
    ) -> Vec<screen::Frame> {
        let until = running.session.usage();
        let output = running.session.output();
        let seconds = (until.at - from.at).as_secs_f64();
        self.record(case, "cpu", "ms/s", &[ms(until.cpu - from.cpu) / seconds]);
        self.record(
            case,
            "wakeups",
            "1/s",
            &[(until.wakeups - from.wakeups) as f64 / seconds],
        );
        let bytes: usize = output[chunk..].iter().map(|chunk| chunk.bytes.len()).sum();
        self.record(case, "terminal_bytes", "bytes/s", &[bytes as f64 / seconds]);
        // Replay from the start, so the emulator knows the whole screen.
        let mut frames = screen::frames(&output);
        frames.retain(|frame| frame.at >= from.at && frame.at <= until.at);
        self.record(case, "frames", "1/s", &[frames.len() as f64 / seconds]);
        let (heap, file) = running.session.memory();
        self.record(case, "memory_heap", "MiB", &[heap as f64 / 1048576.0]);
        self.record(case, "memory_file", "MiB", &[file as f64 / 1048576.0]);
        frames
    }
}

fn write_home(home: &Path, port: u16) -> std::io::Result<()> {
    std::fs::create_dir_all(home.join("workspace"))?;
    let config = home.join(".config/smelt");
    std::fs::create_dir_all(&config)?;
    std::fs::write(
        config.join("init.lua"),
        format!(
            r#"smelt.provider.register("bench", {{ type = "openai-compatible", api_base = "http://127.0.0.1:{port}/v1", api_key_env = "BENCH_KEY", models = {{ {{ name = "{READY}", context_window = 1000000, max_tokens = 100000 }} }} }})
smelt.settings.defaults = {{ model = "bench/{READY}", mode = "yolo" }}
smelt.settings.autoupgrade = "off"
"#
        ),
    )
}

fn submit(running: &mut Running) -> Result<Instant, String> {
    let send = |session: &mut Session, bytes: &[u8]| {
        session.send(bytes).map_err(|error| error.to_string())
    };
    send(&mut running.session, b"go")?;
    std::thread::sleep(Duration::from_millis(100));
    send(&mut running.session, b"\r")
}

/// Only the answers to the terminal queries travel `round_trip`: keys and frames
/// do too, but smelt cannot change that.
fn startup(lab: &Lab, case: &str, round_trip: Duration) -> Result<(), String> {
    const LAUNCHES: usize = 15;
    let (mut frame, mut key, mut cpu, mut quit, mut heap) =
        (vec![], vec![], vec![], vec![], vec![]);
    // The first launch fills the caches smelt keeps on disk.
    let home = tempfile::tempdir().map_err(|error| error.to_string())?;
    let model = Model::start([]).map_err(|error| error.to_string())?;
    write_home(home.path(), model.port).map_err(|error| error.to_string())?;
    for launch in 0..=LAUNCHES {
        let mut session = Session::launch(&lab.binary, &[], home.path(), &lab.cpus, round_trip)
            .map_err(|error| error.to_string())?;
        let shown = session.wait_for(READY, TIMEOUT)? - session.started;
        session
            .send(b"\xce\xa9")
            .map_err(|error| error.to_string())?;
        let echoed = session.wait_for("Ω", TIMEOUT)? - session.started;
        let used = session.usage().cpu;
        std::thread::sleep(Duration::from_millis(300));
        let memory = session.memory().0;
        session.send(b"\x7f").map_err(|error| error.to_string())?;
        std::thread::sleep(Duration::from_millis(50));
        let exit = session.quit()?;
        if launch > 0 {
            frame.push(ms(shown));
            key.push(ms(echoed));
            cpu.push(ms(used));
            quit.push(ms(exit));
            heap.push(memory as f64 / 1048576.0);
        }
    }
    lab.record(case, "first_frame", "ms", &frame);
    lab.record(case, "first_key", "ms", &key);
    lab.record(case, "cpu", "ms", &cpu);
    lab.record(case, "quit", "ms", &quit);
    lab.record(case, "memory_heap", "MiB", &heap);
    Ok(())
}

fn idle(lab: &Lab) -> Result<(), String> {
    let running = lab.settled([])?;
    let (from, chunk) = (running.session.usage(), running.session.chunks());
    std::thread::sleep(Duration::from_secs_f64(lab.seconds));
    lab.cost("idle", &running, from, chunk);
    Ok(())
}

fn waiting(lab: &Lab) -> Result<(), String> {
    let mut running = lab.settled([Reply::Silent])?;
    submit(&mut running)?;
    std::thread::sleep(Duration::from_millis(500));
    let (from, chunk) = (running.session.usage(), running.session.chunks());
    std::thread::sleep(Duration::from_secs_f64(lab.seconds));
    let frames = lab.cost("waiting", &running, from, chunk);
    lab.record(
        "waiting",
        "frame_interval",
        "ms",
        &screen::intervals(&frames),
    );
    Ok(())
}

/// Report how the reply numbered from `first` looked while `frames` drew.
fn smoothness(lab: &Lab, case: &str, running: &Running, first: usize, frames: &[screen::Frame]) {
    lab.record(case, "frame_interval", "ms", &screen::intervals(frames));
    let bytes: Vec<f64> = frames.iter().map(|frame| frame.bytes as f64).collect();
    lab.record(case, "frame_bytes", "bytes", &bytes);
    let (Some(start), Some(end)) = (frames.first(), frames.last()) else {
        return;
    };
    let within = |at: Instant| at >= start.at && at <= end.at;
    let sent = running.model.sent.lock().unwrap().clone();
    // Words shown before the window started count as shown, not as late.
    let all = screen::progress(&screen::frames(&running.session.output()));
    let lag: Vec<f64> = screen::text_lag(&all, first, &sent)
        .into_iter()
        .filter(|(at, _)| within(*at))
        .map(|(_, lag)| lag)
        .collect();
    lab.record(case, "text_lag", "ms", &lag);
    let shown = screen::progress(frames);
    lab.record(case, "text_gap", "ms", &screen::text_gaps(&shown));
    // The same measure of what arrived, which the UI can only improve on.
    let arrived: Vec<_> = sent
        .iter()
        .enumerate()
        .map(|(index, at)| (*at, first + index))
        .filter(|(at, _)| within(*at))
        .collect();
    for (metric, progress) in [("text_unevenness", &shown), ("sent_unevenness", &arrived)] {
        if let Some(unevenness) = screen::unevenness(progress) {
            lab.record(case, metric, "%", &[unevenness]);
        }
    }
    lab.record(
        case,
        "row_flashes",
        "count",
        &[screen::flashes(frames) as f64],
    );
}

fn stream(lab: &Lab, case: &str, rate: f64, history: usize) -> Result<(), String> {
    let words = (rate * (lab.seconds + 2.0)) as usize;
    let mut running = lab.settled([])?;
    if history > 0 {
        fill_transcript(&mut running, history)?;
    }
    running.model.sent.lock().unwrap().clear();
    running.model.push(Reply::Text {
        first: history,
        words,
        rate,
    });
    submit(&mut running)?;
    std::thread::sleep(Duration::from_secs(1));
    let (from, chunk) = (running.session.usage(), running.session.chunks());
    std::thread::sleep(Duration::from_secs_f64(lab.seconds));
    let frames = lab.cost(case, &running, from, chunk);
    smoothness(lab, case, &running, history, &frames);
    Ok(())
}

/// Stream `words` as fast as the client reads them and wait for the end.
fn fill_transcript(running: &mut Running, words: usize) -> Result<(), String> {
    running.model.push(Reply::Text {
        first: 0,
        words,
        rate: 200_000.0,
    });
    submit(running)?;
    let last = format!("{:06}", words - 1);
    running.session.wait_for(&last, TIMEOUT)?;
    std::thread::sleep(SETTLE);
    Ok(())
}

fn typing(lab: &Lab, case: &str, rate: Option<f64>) -> Result<(), String> {
    let mut running = lab.settled([])?;
    if let Some(rate) = rate {
        let words = (rate * (KEY_GAP.as_secs_f64() * TYPED.len() as f64 + 2.0)) as usize;
        running.model.push(Reply::Text {
            first: 0,
            words,
            rate,
        });
        submit(&mut running)?;
        std::thread::sleep(Duration::from_secs(1));
    }
    type_keys(lab, case, &mut running)
}

/// Type `TYPED` where the cursor is and report how soon each key shows.
fn type_keys(lab: &Lab, case: &str, running: &mut Running) -> Result<(), String> {
    let (from, chunk) = (running.session.usage(), running.session.chunks());
    let started = Instant::now();
    let mut keys = Vec::new();
    for (index, key) in TYPED.bytes().enumerate() {
        // Keys land at different points of the frame grid.
        let due =
            started + KEY_GAP * index as u32 + Duration::from_micros(index as u64 * 1370 % 16_000);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        keys.push(
            running
                .session
                .send(&[key])
                .map_err(|error| error.to_string())?,
        );
    }
    std::thread::sleep(Duration::from_millis(200));
    let frames = lab.cost(case, running, from, chunk);
    let echoes = screen::echoes(&frames, TYPED, &keys);
    let missed = echoes.iter().filter(|echo| echo.is_none()).count();
    if missed > 0 {
        return Err(format!("{missed} of {} keys never showed", echoes.len()));
    }
    lab.record(
        case,
        "key_echo",
        "ms",
        &echoes.into_iter().flatten().collect::<Vec<_>>(),
    );
    lab.record(
        case,
        "row_flashes",
        "count",
        &[screen::flashes(&frames) as f64],
    );
    Ok(())
}

fn scroll(lab: &Lab) -> Result<(), String> {
    let mut running = lab.settled([])?;
    fill_transcript(&mut running, 60_000)?;
    turn_wheel(lab, "scroll", &mut running, WHEEL_UP, WHEEL_DOWN)
}

/// Turn the wheel `first` for two thirds of the time, then `back`.
fn turn_wheel(
    lab: &Lab,
    case: &str,
    running: &mut Running,
    first: &[u8],
    back: &[u8],
) -> Result<(), String> {
    let (from, chunk) = (running.session.usage(), running.session.chunks());
    let started = Instant::now();
    let ticks = (lab.seconds * 60.0) as u32;
    let mut sent = Vec::new();
    for tick in 0..ticks {
        let due = started + Duration::from_secs_f64(f64::from(tick) / 60.0);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        let wheel = if tick < ticks * 2 / 3 { first } else { back };
        sent.push(
            running
                .session
                .send(wheel)
                .map_err(|error| error.to_string())?,
        );
    }
    std::thread::sleep(Duration::from_millis(100));
    let frames = lab.cost(case, running, from, chunk);
    lab.record(case, "frame_interval", "ms", &screen::intervals(&frames));
    let latency: Vec<f64> = sent
        .iter()
        .filter_map(|sent| {
            let next = frames.partition_point(|frame| frame.at < *sent);
            frames.get(next).map(|frame| ms(frame.at - *sent))
        })
        .collect();
    lab.record(case, "wheel_to_frame", "ms", &latency);
    lab.record(
        case,
        "row_flashes",
        "count",
        &[screen::flashes(&frames) as f64],
    );
    Ok(())
}

fn flood(lab: &Lab) -> Result<(), String> {
    let command = "seq -f 'line %g of the noisy build output' 1 200000".to_owned();
    let mut running = lab.settled([Reply::Shell { command }])?;
    let from = running.session.usage();
    let started = submit(&mut running)?;
    let done = running.session.wait_for(&model::ending(0), TIMEOUT)?;
    lab.record("flood", "turn", "ms", &[ms(done - started)]);
    let used = running.session.usage().cpu - from.cpu;
    lab.record("flood", "cpu", "ms", &[ms(used)]);
    let mut frames = screen::frames(&running.session.output());
    frames.retain(|frame| frame.at >= started && frame.at <= done);
    lab.record("flood", "frame_interval", "ms", &screen::intervals(&frames));
    let (heap, _) = running.session.memory();
    lab.record("flood", "memory_heap", "MiB", &[heap as f64 / 1048576.0]);
    Ok(())
}

fn turns(lab: &Lab) -> Result<(), String> {
    let mut running = lab.settled([])?;
    let mut heap = Vec::new();
    for turn in 0..40 {
        running.model.push(Reply::Shell {
            command: "seq -f 'line %g of the build output' 1 400".to_owned(),
        });
        submit(&mut running)?;
        running.session.wait_for(&model::ending(turn), TIMEOUT)?;
        std::thread::sleep(Duration::from_millis(200));
        heap.push(running.session.memory().0 as f64 / 1048576.0);
    }
    // Growth from 20 to 40 like that from 1 to 20 is a session that keeps
    // growing, not a cache that filled.
    for turns in [1, 20, 40] {
        let metric = format!("memory_after_{turns}");
        lab.record("turns", &metric, "MiB", &[heap[turns - 1]]);
    }
    Ok(())
}

/// Where `needle` starts in `bytes`.
fn find(bytes: &[u8], needle: &[u8]) -> Option<usize> {
    bytes
        .windows(needle.len())
        .position(|window| window == needle)
}
