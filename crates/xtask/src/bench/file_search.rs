use super::runner::{self, Workload};

pub const WORKLOAD: Workload =
    Workload::new("smelt-core", "workspace_file_search_benchmark_suite", &[]);

pub fn run(args: Vec<String>) {
    let mut runs = String::from("10");
    let mut entries = String::from("500000");
    let mut queries: Option<String> = None;
    let mut include_dirs = true;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--runs" => {
                runs = value(&mut iter, "--runs");
                positive_usize("--runs", &runs);
            }
            "--entries" => {
                entries = value(&mut iter, "--entries");
                positive_usize("--entries", &entries);
            }
            "--queries" => {
                queries = Some(value(&mut iter, "--queries"));
            }
            "--files-only" => include_dirs = false,
            "-h" | "--help" => {
                print_usage();
                return;
            }
            other => {
                eprintln!("bench file-search: unknown argument `{other}`");
                print_usage();
                std::process::exit(2);
            }
        }
    }

    let mut env = vec![
        ("SMELT_FILE_SEARCH_BENCH_RUNS".to_string(), runs.clone()),
        (
            "SMELT_FILE_SEARCH_BENCH_ENTRIES".to_string(),
            entries.clone(),
        ),
        (
            "SMELT_FILE_SEARCH_BENCH_INCLUDE_DIRS".to_string(),
            if include_dirs { "1" } else { "0" }.to_string(),
        ),
    ];
    if let Some(queries) = queries {
        env.push(("SMELT_FILE_SEARCH_BENCH_QUERIES".to_string(), queries));
    }

    if let Err(error) = runner::run(&WORKLOAD, &env, &[]) {
        eprintln!("bench file-search: {error}");
        std::process::exit(1);
    }
}

fn value(iter: &mut impl Iterator<Item = String>, flag: &str) -> String {
    iter.next().unwrap_or_else(|| {
        eprintln!("bench file-search: {flag} requires a value");
        std::process::exit(2);
    })
}

fn positive_usize(flag: &str, value: &str) {
    if value.parse::<usize>().ok().filter(|n| *n > 0).is_none() {
        eprintln!("bench file-search: {flag} must be a positive integer");
        std::process::exit(2);
    }
}

fn print_usage() {
    eprintln!("usage: cargo xtask bench file-search [--runs N] [--entries N] [--queries CSV] [--files-only]");
    eprintln!();
    eprintln!("Runs the ignored in-memory workspace file fuzzy-search benchmark.");
    eprintln!("Defaults: 10 runs, 500000 entries.");
    eprintln!(
        "No filesystem tree is created; the benchmark generates synthetic indexed paths in memory."
    );
    eprintln!("Default queries: main, widget, config, controller, bench, zzz_nomatch.");
}
