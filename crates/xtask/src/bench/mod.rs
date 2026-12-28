//! `cargo xtask bench`: every performance workload, run and compared the same
//! way. See `docs/benchmarks.md`.

mod compare;
mod file_search;
#[cfg(target_os = "linux")]
mod live;
mod runner;
mod store;
mod transcript;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use runner::Workload;

/// Suites that need no options of their own: a name and its workloads.
const SUITES: &[(&str, &str, &[Workload])] = &[
    (
        "diff",
        "indexed diffs, Git loading and million-line viewer frames",
        &[
            Workload::new("smelt-transcript", "diff_index_benchmark", &[]),
            Workload::new("smelt-tui", "diff_viewer_benchmark", TUI),
            Workload::new("smelt-tui", "diff_loading_benchmark", TUI),
            Workload::new("smelt-tui", "diff_interaction_benchmark", TUI),
        ],
    ),
    (
        "viewer-search",
        "typing a search in a large viewer",
        &[Workload::new("smelt-tui", "viewer_search_benchmark", TUI)],
    ),
    (
        "files",
        "file and code search with previews",
        &[
            Workload::new("smelt-tui", "file_finder_benchmark", TUI),
            Workload::new("smelt-tui", "code_search_benchmark", TUI),
            Workload::new("smelt-tui", "file_editor_benchmark", TUI),
        ],
    ),
    (
        "paste",
        "bracketed paste into the prompt",
        &[Workload::new("smelt-tui", "prompt_paste_benchmark", TUI)],
    ),
    (
        "edit",
        "editing a large text, one key at a time",
        &[
            Workload::new("smelt-edit", "edit_layer_benchmark", &[]),
            Workload::new("smelt-tui", "prompt_edit_benchmark", TUI),
        ],
    ),
    (
        "quit",
        "opening and leaving large sessions",
        &[Workload::integration(
            "startup",
            "interactive_quit_scaling_benchmark",
        )],
    ),
];

/// Features of every `smelt-tui` workload, so they share one test binary.
const TUI: &[&str] = &["harness", "transcript-bench"];

pub fn run(args: Vec<String>) {
    let mut args = args.into_iter();
    let Some(name) = args.next() else {
        usage("");
    };
    let rest: Vec<String> = args.collect();
    match name.as_str() {
        "all" => run_all(rest),
        "bundle" => match rest.as_slice() {
            [dir] => runner::bundle(Path::new(dir), &workloads()),
            _ => usage("bundle takes one directory"),
        },
        "compare" => compare::run(rest),
        #[cfg(target_os = "linux")]
        "live" => live::run(rest),
        #[cfg(target_os = "linux")]
        "remote" => live::remote::run(rest),
        // What the `ssh` of `remote` runs.
        #[cfg(target_os = "linux")]
        "ssh" => live::link::run(&rest),
        "file-search" => file_search::run(rest),
        "store" => store::run(rest),
        "transcript" => transcript::run(rest),
        "-h" | "--help" => usage(""),
        name => match SUITES.iter().find(|(suite, ..)| *suite == name) {
            Some((_, _, workloads)) => {
                let env = suite_env(name, &rest);
                for workload in *workloads {
                    if let Err(error) = runner::run(workload, &env, &[]) {
                        eprintln!("bench {name}: {error}");
                        std::process::exit(1);
                    }
                }
            }
            None => usage(&format!("unknown suite `{name}`")),
        },
    }
}

/// `--sizes CSV`, for the suites that scale with the size of a text.
fn suite_env(suite: &str, args: &[String]) -> Vec<(String, String)> {
    let vars: &[&str] = match suite {
        "paste" => &["SMELT_PASTE_BENCH_SIZES"],
        "edit" => &["SMELT_EDIT_BENCH_SIZES", "SMELT_PROMPT_BENCH_SIZES"],
        _ => &[],
    };
    match args {
        [] => Vec::new(),
        [flag, sizes] if flag == "--sizes" && !vars.is_empty() => vars
            .iter()
            .map(|var| ((*var).to_owned(), sizes.clone()))
            .collect(),
        _ => usage(&format!(
            "unexpected arguments for {suite}: {}",
            args.join(" ")
        )),
    }
}

/// Every workload that runs in a test binary, with its default options.
fn workloads() -> Vec<Workload> {
    SUITES
        .iter()
        .flat_map(|(_, _, workloads)| workloads.iter().copied())
        .chain(transcript::workloads())
        .chain([file_search::WORKLOAD])
        .collect()
}

/// Run every in-process workload and store the results in one file.
fn run_all(args: Vec<String>) {
    let mut out = None;
    let mut jobs = 1;
    let mut only: Vec<String> = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match (arg.as_str(), args.next()) {
            ("--out", Some(path)) => out = Some(PathBuf::from(path)),
            ("--jobs", Some(count)) => match count.parse() {
                Ok(count @ 1..) => jobs = count,
                _ => usage("--jobs must be a positive integer"),
            },
            ("--only", Some(names)) => only = names.split(',').map(str::to_owned).collect(),
            _ => usage(&format!("all does not take `{arg}`, or it lacks a value")),
        }
    }
    let Some(out) = out else {
        usage("all requires --out FILE");
    };
    if out.exists() {
        usage(&format!("{} already exists", out.display()));
    }
    let mut selected = workloads();
    selected.retain(|workload| {
        only.is_empty()
            || only
                .iter()
                .any(|name| workload.test.contains(name.as_str()))
    });
    // Build before anything is timed: a compiler would skew the first runs.
    if let Err(error) = runner::prepare(&selected) {
        eprintln!("bench all: {error}");
        std::process::exit(1);
    }
    runner::write_provenance(&out).unwrap_or_else(|error| {
        eprintln!("bench all: write {}: {error}", out.display());
        std::process::exit(1);
    });
    let env = [(
        smelt_test_support::bench::OUT_VAR.to_owned(),
        std::path::absolute(&out)
            .expect("absolute --out")
            .to_string_lossy()
            .into_owned(),
    )];
    let (next, failed) = (AtomicUsize::new(0), AtomicBool::new(false));
    std::thread::scope(|scope| {
        for job in 0..jobs {
            let (selected, env, next, failed) = (&selected, &env, &next, &failed);
            scope.spawn(move || {
                // Each job owns two cores. The first two are left to the OS.
                let cpus = if jobs > 1 {
                    vec![2 + job * 2, 3 + job * 2]
                } else {
                    Vec::new()
                };
                while let Some(workload) = selected.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if let Err(error) = runner::run(workload, env, &cpus) {
                        eprintln!("bench all: {}: {error}", workload.test);
                        failed.store(true, Ordering::Relaxed);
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
        eprintln!("bench: {error}");
    }
    eprintln!("usage: cargo xtask bench <suite> [options]");
    eprintln!("       cargo xtask bench all --out FILE [--jobs N] [--only NAMES]");
    eprintln!("       cargo xtask bench compare BASE NEW");
    eprintln!("       cargo xtask bench bundle DIR");
    eprintln!();
    for (name, about, _) in SUITES {
        eprintln!("  {name:<16} {about}");
    }
    for (name, about) in [
        ("file-search", "fuzzy ranking over a generated path tree"),
        (
            "live",
            "CPU, memory and smoothness of a smelt binary in a terminal",
        ),
        (
            "remote",
            "a session on another machine, over links of any speed",
        ),
        ("store", "session store scaling"),
        (
            "transcript",
            "transcript layout, streaming, persistence and memory",
        ),
    ] {
        eprintln!("  {name:<16} {about}");
    }
    std::process::exit(if error.is_empty() { 0 } else { 2 });
}
