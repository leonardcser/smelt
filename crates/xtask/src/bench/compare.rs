//! `cargo xtask bench compare`: which metrics really changed between two runs.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;
use smelt_test_support::bench::Stats;

/// Changes smaller than this are not worth reporting, however certain.
const MIN_CHANGE: f64 = 0.03;
const RESAMPLES: usize = 2000;

type Results = BTreeMap<(String, String, String), Metric>;

struct Metric {
    unit: String,
    samples: Vec<f64>,
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Better,
    Worse,
    Same,
    /// Too few samples to tell a change from noise.
    Unclear,
}

pub fn run(args: Vec<String>) {
    let [base, new] = args.as_slice() else {
        eprintln!("usage: cargo xtask bench compare BASE NEW");
        std::process::exit(2);
    };
    let load = |path: &String| {
        read(Path::new(path)).unwrap_or_else(|error| {
            eprintln!("bench compare: {path}: {error}");
            std::process::exit(2);
        })
    };
    let (base, new) = (load(base), load(new));
    println!(
        "{:<44} {:<20} {:>12} {:>12} {:>8}  verdict",
        "case", "metric", "base p50", "new p50", "change"
    );
    for ((suite, case, metric), before) in &base {
        let Some(after) = new.get(&(suite.clone(), case.clone(), metric.clone())) else {
            println!(
                "{:<44} {metric:<20} missing from the new run",
                format!("{suite}/{case}")
            );
            continue;
        };
        let (from, to) = (
            Stats::from(&before.samples).p50,
            Stats::from(&after.samples).p50,
        );
        let verdict = verdict(&before.samples, &after.samples);
        if verdict == Verdict::Same {
            continue;
        }
        println!(
            "{:<44} {metric:<20} {from:>12.3} {to:>12.3} {:>+7.1}%  {verdict:?} ({})",
            format!("{suite}/{case}"),
            (to / from - 1.0) * 100.0,
            before.unit,
        );
    }
}

fn read(path: &Path) -> Result<Results, String> {
    let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    let mut results = Results::new();
    for line in text.lines() {
        let value: Value = serde_json::from_str(line).map_err(|error| error.to_string())?;
        let field = |name: &str| value[name].as_str().map(str::to_owned);
        let (Some(suite), Some(case), Some(metric)) =
            (field("suite"), field("case"), field("metric"))
        else {
            continue;
        };
        let samples = value["samples"]
            .as_array()
            .map(|samples| samples.iter().filter_map(Value::as_f64).collect::<Vec<_>>())
            .unwrap_or_default();
        if samples.is_empty() {
            continue;
        }
        // Repeated runs appended to one file add their samples.
        results
            .entry((suite, case, metric))
            .or_insert_with(|| Metric {
                unit: field("unit").unwrap_or_default(),
                samples: Vec::new(),
            })
            .samples
            .extend(samples);
    }
    Ok(results)
}

/// Whether the medians differ by more than resampling the runs explains.
fn verdict(base: &[f64], new: &[f64]) -> Verdict {
    let median = |samples: &[f64]| Stats::from(samples).p50;
    let (from, to) = (median(base), median(new));
    if from == to || (from != 0.0 && (to / from - 1.0).abs() < MIN_CHANGE) {
        return Verdict::Same;
    }
    if base.len() < 5 || new.len() < 5 {
        return Verdict::Unclear;
    }
    let mut seed = 0x5eed_u64;
    let mut draw = |samples: &[f64]| {
        let picked: Vec<f64> = samples
            .iter()
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                samples[(seed % samples.len() as u64) as usize]
            })
            .collect();
        median(&picked)
    };
    let mut differences: Vec<f64> = (0..RESAMPLES).map(|_| draw(new) - draw(base)).collect();
    differences.sort_by(f64::total_cmp);
    // The middle 99% of the differences must lie on one side of zero.
    let (low, high) = (
        differences[RESAMPLES / 200],
        differences[RESAMPLES - 1 - RESAMPLES / 200],
    );
    if high < 0.0 {
        Verdict::Better
    } else if low > 0.0 {
        Verdict::Worse
    } else {
        Verdict::Same
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noisy(center: f64) -> Vec<f64> {
        (0..60).map(|i| center + f64::from(i % 7) * 0.1).collect()
    }

    #[test]
    fn a_change_must_exceed_noise_and_matter() {
        assert_eq!(verdict(&noisy(10.0), &noisy(8.0)), Verdict::Better);
        assert_eq!(verdict(&noisy(10.0), &noisy(12.0)), Verdict::Worse);
        assert_eq!(verdict(&noisy(10.0), &noisy(10.1)), Verdict::Same);
        let wide: Vec<f64> = (0..60).map(|i| f64::from(i % 20)).collect();
        let shifted: Vec<f64> = wide.iter().map(|value| value + 1.0).collect();
        assert_eq!(verdict(&wide, &shifted), Verdict::Same);
    }

    #[test]
    fn few_samples_never_prove_a_change() {
        assert_eq!(verdict(&[10.0], &[5.0]), Verdict::Unclear);
    }
}
