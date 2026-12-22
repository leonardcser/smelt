//! smelt without its UI, as scripts and CI run it.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use super::model::{Model, Reply};
use super::screen::ms;
use super::Lab;
use crate::bench::runner;

struct Run {
    /// Launch to the first request the model receives.
    first_request: f64,
    /// Launch to exit.
    total: f64,
    cpu: f64,
    peak_rss: f64,
}

fn launch(lab: &Lab, home: &Path, model: &Model, mode: &str) -> Result<Run, String> {
    model.requests.lock().unwrap().clear();
    let mut command = Command::new(&lab.binary);
    command
        .args(["--headless", "--format", "json", "--mode", mode, "go"])
        .current_dir(home.join("workspace"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("BENCH_KEY", "bench")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    runner::pin(&mut command, &lab.cpus);
    let started = Instant::now();
    let child = command.spawn().map_err(|error| error.to_string())?;
    let (success, usage) = runner::wait(child)?;
    let total = started.elapsed();
    let (peak_rss, cpu) = usage.ok_or("no resource usage")?;
    if !success {
        return Err("headless smelt failed".into());
    }
    let first = *model
        .requests
        .lock()
        .unwrap()
        .first()
        .ok_or("the model received no request")?;
    Ok(Run {
        first_request: ms(first - started),
        total: ms(total),
        cpu: cpu * 1000.0,
        peak_rss,
    })
}

fn measure(lab: &Lab, case: &str, runs: usize, replies: &[Reply]) -> Result<(), String> {
    let home = tempfile::tempdir().map_err(|error| error.to_string())?;
    measure_in(lab, case, runs, replies, home.path(), "yolo")
}

fn measure_in(
    lab: &Lab,
    case: &str,
    runs: usize,
    replies: &[Reply],
    home: &Path,
    mode: &str,
) -> Result<(), String> {
    let model = Model::start([]).map_err(|error| error.to_string())?;
    super::write_home(home, model.port).map_err(|error| error.to_string())?;
    // The first launch fills the caches smelt keeps on disk.
    launch(lab, home, &model, mode)?;
    let samples = (0..runs)
        .map(|_| {
            for reply in replies {
                model.push(reply.clone());
            }
            launch(lab, home, &model, mode)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let values = |pick: fn(&Run) -> f64| samples.iter().map(pick).collect::<Vec<_>>();
    lab.record(
        case,
        "first_request",
        "ms",
        &values(|run| run.first_request),
    );
    lab.record(case, "total", "ms", &values(|run| run.total));
    lab.record(case, "cpu", "ms", &values(|run| run.cpu));
    lab.record(case, "peak_rss", "MiB", &values(|run| run.peak_rss));
    Ok(())
}

pub fn startup(lab: &Lab) -> Result<(), String> {
    measure(lab, "headless-startup", 15, &[])
}

/// 3,000 words, about a long answer, at a rate that ends in a second.
pub fn stream(lab: &Lab) -> Result<(), String> {
    let reply = Reply::Text {
        first: 0,
        words: 3_000,
        rate: 3_000.0,
    };
    measure(lab, "headless-stream", 5, &[reply])
}

/// 24 shell calls in one turn, as many as the published coding task makes.
pub fn tools(lab: &Lab) -> Result<(), String> {
    let call = Reply::Shell {
        command: "seq -f 'line %g of the build output' 1 400".into(),
    };
    measure(lab, "headless-tools", 5, &vec![call; 24])
}

/// Eight shell calls in the sandbox of the default mode, in a project of 8,000
/// directories. Each call hides the project's secrets, wherever they are.
pub fn sandbox(lab: &Lab) -> Result<(), String> {
    let home = tempfile::tempdir().map_err(|error| error.to_string())?;
    let workspace = home.path().join("workspace");
    write_project(&workspace).map_err(|error| error.to_string())?;
    let call = Reply::Shell {
        command: "true".into(),
    };
    let replies = vec![call; 8];
    measure_in(lab, "headless-sandbox", 5, &replies, home.path(), "write")
}

fn write_project(root: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(root.join(".git"))?;
    std::fs::write(root.join(".gitignore"), "build\n")?;
    for index in 0..8_000 {
        let part = root.join(format!(
            "package{}/module{}/part{}",
            index / 400,
            index / 20 % 20,
            index % 20
        ));
        std::fs::create_dir_all(&part)?;
        for file in 0..10 {
            std::fs::write(part.join(format!("file{file}.rs")), "")?;
        }
        if index % 1_000 == 0 {
            std::fs::write(part.join(".env"), "KEY=secret\n")?;
        }
    }
    Ok(())
}
