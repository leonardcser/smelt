//! Statistics and reporting shared by the performance workloads, never
//! production code.
//!
//! Every workload reports through [`record`], so results from any of them can
//! be stored, compared and gated the same way. `cargo xtask bench` sets
//! [`OUT_VAR`] and adds the machine and commit around the records.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

/// Names the file that [`record`] appends JSON lines to.
pub const OUT_VAR: &str = "SMELT_BENCH_OUT";
/// Samples stored per metric. Longer runs are thinned evenly.
const MAX_STORED_SAMPLES: usize = 512;

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub mean: f64,
    pub stddev: f64,
    pub min: f64,
    pub max: f64,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
}

impl Stats {
    pub fn from(values: &[f64]) -> Self {
        assert!(!values.is_empty(), "benchmark statistics require samples");
        assert!(
            values.iter().all(|value| value.is_finite()),
            "benchmark samples must be finite"
        );
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        let variance = if values.len() > 1 {
            values
                .iter()
                .map(|value| (value - mean).powi(2))
                .sum::<f64>()
                / (values.len() - 1) as f64
        } else {
            0.0
        };
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        let percentile = |percent: usize| {
            let rank = sorted.len().saturating_mul(percent).div_ceil(100).max(1);
            sorted[rank - 1]
        };
        Self {
            mean,
            stddev: variance.sqrt(),
            min: sorted[0],
            max: sorted[sorted.len() - 1],
            p50: percentile(50),
            p95: percentile(95),
            p99: percentile(99),
        }
    }

    pub fn display(self) -> String {
        format!("{:.2}±{:.2}", self.mean, self.stddev)
    }
}

/// Report the samples of one metric. Lower is better for every metric; `unit`
/// names what a sample counts, such as `ms`, `bytes` or `count`.
pub fn record(suite: &str, case: &str, metric: &str, unit: &str, samples: &[f64]) {
    let out = std::env::var_os(OUT_VAR);
    record_to(
        out.as_deref().map(Path::new),
        suite,
        case,
        metric,
        unit,
        samples,
    );
}

/// [`record`] to `out` instead of the file that [`OUT_VAR`] names.
pub fn record_to(
    out: Option<&Path>,
    suite: &str,
    case: &str,
    metric: &str,
    unit: &str,
    samples: &[f64],
) {
    let stats = Stats::from(samples);
    println!(
        "{:<44} {:<22} n={:<5} p50={:<12} p95={:<12} p99={:<12} max={:<12} {unit}",
        format!("{suite}/{case}"),
        metric,
        samples.len(),
        compact(stats.p50),
        compact(stats.p95),
        compact(stats.p99),
        compact(stats.max),
    );
    let Some(path) = out else {
        return;
    };
    let line = serde_json::json!({
        "suite": suite,
        "case": case,
        "metric": metric,
        "unit": unit,
        "n": samples.len(),
        "mean": stats.mean,
        "stddev": stats.stddev,
        "min": stats.min,
        "p50": stats.p50,
        "p95": stats.p95,
        "p99": stats.p99,
        "max": stats.max,
        "samples": thinned(samples),
    });
    // One write per line, so workloads that run at once cannot interleave.
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(format!("{line}\n").as_bytes()))
        .unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
}

/// Report durations in milliseconds.
pub fn record_durations(suite: &str, case: &str, metric: &str, samples: &[Duration]) {
    let ms: Vec<f64> = samples
        .iter()
        .map(|sample| sample.as_secs_f64() * 1_000.0)
        .collect();
    record(suite, case, metric, "ms", &ms);
}

/// The name of one metric and how to read it from a sample.
pub type Field<'a, T> = (&'a str, fn(&T) -> f64);

/// Report several metrics that share a unit, one value per sample each.
pub fn record_fields<T>(
    suite: &str,
    case: &str,
    unit: &str,
    samples: &[T],
    fields: &[Field<'_, T>],
) {
    for (metric, read) in fields {
        let values: Vec<f64> = samples.iter().map(read).collect();
        record(suite, case, metric, unit, &values);
    }
}

fn thinned(samples: &[f64]) -> Vec<f64> {
    if samples.len() <= MAX_STORED_SAMPLES {
        return samples.to_vec();
    }
    (0..MAX_STORED_SAMPLES)
        .map(|index| samples[index * samples.len() / MAX_STORED_SAMPLES])
        .collect()
}

fn compact(value: f64) -> String {
    let digits = match value.abs() {
        v if v >= 1000.0 => 0,
        v if v >= 10.0 => 2,
        _ => 4,
    };
    format!("{value:.digits$}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_sample_deviation_and_nearest_rank_percentiles() {
        let stats = Stats::from(&[5.0, 1.0, 3.0, 2.0, 4.0]);
        assert_eq!((stats.mean, stats.min, stats.max), (3.0, 1.0, 5.0));
        assert_eq!(stats.stddev, 2.5_f64.sqrt());
        assert_eq!((stats.p50, stats.p95, stats.p99), (3.0, 5.0, 5.0));
        let single = Stats::from(&[7.0]);
        assert_eq!(single.stddev, 0.0);
        assert_eq!((single.min, single.max, single.p50), (7.0, 7.0, 7.0));
    }

    #[test]
    fn stored_samples_span_a_long_run() {
        let samples: Vec<f64> = (0..10_000).map(f64::from).collect();
        let stored = thinned(&samples);
        assert_eq!(stored.len(), MAX_STORED_SAMPLES);
        assert_eq!(stored[0], 0.0);
        assert!(*stored.last().unwrap() > 9_900.0);
    }
}
