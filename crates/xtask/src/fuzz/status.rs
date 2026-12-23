//! `cargo xtask fuzz status` - compact status for local fuzzing state.

use super::build::Project;
use super::{input_files, FuzzData};
use anyhow::Result;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub fn run(project: &Project) -> Result<()> {
    let root = &project.root;
    let data = FuzzData::for_repo(project)?;
    println!("fuzz status");
    println!("repository: {}", root.display());
    println!("data: {}", data.root.display());
    println!();

    print_processes(project)?;
    println!();

    let coverage = Coverage::load(&data.coverage_history())?;
    println!(
        "{:<24} {:>7} {:>8} {:>6} {:>10} {:>16}",
        "target", "corpus", "size", "seeds", "artifacts", "covered lines"
    );
    for target in &project.targets {
        let corpus = input_files(&data.corpus(target))?;
        let seeds = input_files(&root.join("fuzz/seeds").join(target))?.len();
        let artifacts = Artifacts::scan(&data.artifacts(target))?;
        println!(
            "{:<24} {:>7} {:>8} {:>6} {:>10} {:>16}",
            target,
            corpus.len(),
            human_size(&corpus)?,
            seeds,
            artifacts.summary(),
            coverage.cell(target),
        );
    }
    println!();
    match &coverage.latest {
        Some(path) => println!(
            "coverage: {} (change since the previous snapshot in parentheses)",
            path.display()
        ),
        None => println!("coverage: no snapshots"),
    }
    Ok(())
}

/// Failure artifacts and their triage outputs (`<artifact>.json`,
/// `<artifact>.min.json`). An artifact is triaged once it has a minimized seed.
/// libFuzzer also saves slow inputs there, which passed.
struct Artifacts {
    total: usize,
    untriaged: usize,
}

impl Artifacts {
    fn scan(dir: &Path) -> Result<Self> {
        let files = input_files(dir)?;
        let artifacts: Vec<_> = files
            .iter()
            .filter(|path| path.extension().is_none_or(|ext| ext != "json"))
            .filter(|path| {
                path.file_name()
                    .is_none_or(|name| !name.as_encoded_bytes().starts_with(b"slow-unit-"))
            })
            .collect();
        let untriaged = artifacts
            .iter()
            .filter(|path| {
                let mut minimized = path.as_os_str().to_owned();
                minimized.push(".min.json");
                !files.contains(&PathBuf::from(minimized))
            })
            .count();
        Ok(Self {
            total: artifacts.len(),
            untriaged,
        })
    }

    fn summary(&self) -> String {
        match (self.total, self.untriaged) {
            (0, _) => "0".into(),
            (total, 0) => format!("{total}"),
            (total, untriaged) => format!("{total} ({untriaged} new)"),
        }
    }
}

#[derive(Deserialize)]
struct Snapshot {
    targets: Vec<TargetCoverage>,
}

#[derive(Deserialize)]
struct TargetCoverage {
    target: String,
    totals: Option<Totals>,
}

#[derive(Deserialize)]
struct Totals {
    lines: Metric,
}

#[derive(Deserialize)]
struct Metric {
    covered: u64,
}

/// Covered lines per target in the latest snapshot that measured it, and in the
/// snapshot before that. Growth marks targets still finding new behavior.
#[derive(Default)]
struct Coverage {
    latest: Option<PathBuf>,
    /// Covered lines per target, oldest snapshot first.
    lines: BTreeMap<String, Vec<u64>>,
}

impl Coverage {
    fn load(history: &Path) -> Result<Self> {
        let mut snapshots = Vec::new();
        for path in input_files(history)? {
            // Staging directories start with a dot until they are published.
            let staged = path
                .strip_prefix(history)?
                .components()
                .any(|part| part.as_os_str().as_encoded_bytes().starts_with(b"."));
            if path.file_name().is_some_and(|name| name == "metadata.json") && !staged {
                snapshots.push(path);
            }
        }
        // Snapshot directories start with a sortable UTC stamp.
        snapshots.sort();
        let mut coverage = Self {
            latest: snapshots.last().cloned(),
            ..Self::default()
        };
        for path in snapshots {
            let Ok(snapshot) = serde_json::from_slice::<Snapshot>(&std::fs::read(&path)?) else {
                continue;
            };
            for target in snapshot.targets {
                if let Some(totals) = target.totals {
                    coverage
                        .lines
                        .entry(target.target)
                        .or_default()
                        .push(totals.lines.covered);
                }
            }
        }
        Ok(coverage)
    }

    fn cell(&self, target: &str) -> String {
        match self.lines.get(target).map(Vec::as_slice) {
            None | Some([]) => "-".into(),
            Some([covered]) => covered.to_string(),
            Some([.., previous, covered]) => {
                format!("{covered} ({:+})", *covered as i64 - *previous as i64)
            }
        }
    }
}

fn print_processes(project: &Project) -> Result<()> {
    use super::process::{OutputMode, QUERY_TIMEOUT};
    let mut command = std::process::Command::new("ps");
    // Linux truncates `comm` at 15 bytes. Use the full executable name in argv.
    command.args(["-eo", "pid=,etime=,args="]);
    let output = project
        .runner
        .run(command, Some(QUERY_TIMEOUT), OutputMode::Capture)?
        .success("list fuzz processes")?;
    let bytes = output.stdout.complete()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut words = line.split_whitespace();
        let (Some(pid), Some(elapsed), Some(name)) = (words.next(), words.next(), words.next())
        else {
            continue;
        };
        // Show the supervisor even during builds and corpus replay.
        let name = name.rsplit('/').next().unwrap_or(name);
        if name == "xtask" && words.clone().take(2).eq(["fuzz", "session"]) {
            rows.push(format!("  session (pid {pid}, up {elapsed})"));
            continue;
        }
        let name = name.strip_prefix("worker-").unwrap_or(name);
        let Some(workers) = words.find_map(|word| word.strip_prefix("-fork=")) else {
            continue;
        };
        if project.targets.iter().any(|target| target == name) {
            rows.push(format!(
                "  {name} (pid {pid}, {workers} workers, up {elapsed})"
            ));
        }
    }
    if rows.is_empty() {
        println!("sessions: none");
    } else {
        println!("sessions:\n{}", rows.join("\n"));
    }
    Ok(())
}

fn human_size(files: &[PathBuf]) -> Result<String> {
    let mut bytes = 0u64;
    for path in files {
        bytes = bytes.saturating_add(std::fs::metadata(path)?.len());
    }
    let mut size = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB"] {
        if size < 1024.0 || unit == "GiB" {
            return Ok(format!("{size:.0}{unit}"));
        }
        size /= 1024.0;
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifacts_count_triage_outputs_once() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "crash-a",
            "crash-a.json",
            "crash-a.min.json",
            "crash-b",
            "crash-b.json",
            "slow-unit-c",
        ] {
            std::fs::write(dir.path().join(name), "x").unwrap();
        }
        let artifacts = Artifacts::scan(dir.path()).unwrap();
        assert_eq!((artifacts.total, artifacts.untriaged), (2, 1));
        assert_eq!(artifacts.summary(), "2 (1 new)");
    }

    #[test]
    fn coverage_reports_growth_since_the_previous_snapshot() {
        let history = tempfile::tempdir().unwrap();
        let write = |stamp: &str, covered: &[(&str, u64)]| {
            let dir = history.path().join(stamp);
            std::fs::create_dir_all(&dir).unwrap();
            let targets: Vec<_> = covered
                .iter()
                .map(|(name, lines)| {
                    serde_json::json!({"target": name, "totals": {"lines": {"covered": lines}}})
                })
                .collect();
            std::fs::write(
                dir.join("metadata.json"),
                serde_json::json!({ "targets": targets }).to_string(),
            )
            .unwrap();
        };
        write("20260101-000000-a", &[("one", 100), ("two", 50)]);
        write("20260102-000000-b", &[("one", 130)]);
        std::fs::create_dir_all(history.path().join(".staging")).unwrap();
        std::fs::write(history.path().join(".staging/metadata.json"), "{}").unwrap();
        let coverage = Coverage::load(history.path()).unwrap();
        assert_eq!(coverage.cell("one"), "130 (+30)");
        assert_eq!(coverage.cell("two"), "50");
        assert_eq!(coverage.cell("three"), "-");
    }
}
