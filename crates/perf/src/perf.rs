//! Labelled scope guards plus a pretty-printer.
//!
//! Wrap a scope with [`begin`] (RAII guard); on drop it records its duration under a label. When
//! [`crate::alloc::enabled`] is also true, allocs that happened on the same thread between begin
//! and drop are recorded alongside the duration. Use [`record_value`] for non-duration metrics and
//! [`begin_value_ms`] for elapsed-millisecond value samples. [`snapshot`] returns sortable rows;
//! [`print_summary`] emits a colored ANSI table.
//!
//! Counts, totals and maxima cover every sample since the last [`clear`]. Percentiles cover the
//! latest [`RING_CAPACITY`] samples. Durations include nested spans, so totals of nested labels
//! overlap; `self_us` leaves out the time spent in spans nested on the same thread and adds up.

use crate::alloc;
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Latest samples kept per label for percentiles.
pub const RING_CAPACITY: usize = 1024;

thread_local! {
    /// Nanoseconds spent in finished child spans of the innermost open span.
    static CHILD_NS: Cell<u64> = const { Cell::new(0) };
}

fn swap_child_ns(ns: u64) -> u64 {
    CHILD_NS.with(|child| child.replace(ns))
}

/// Lifetime totals of one metric plus its latest samples.
#[derive(Clone, Debug, Default)]
struct Series {
    count: usize,
    total: u64,
    max: u64,
    recent: VecDeque<u64>,
}

impl Series {
    fn push(&mut self, value: u64) {
        self.count += 1;
        self.total = self.total.saturating_add(value);
        self.max = self.max.max(value);
        if self.recent.len() == RING_CAPACITY {
            self.recent.pop_front();
        }
        self.recent.push_back(value);
    }

    fn last(&self) -> u64 {
        self.recent.back().copied().unwrap_or(0)
    }

    /// Nearest-rank percentiles of the latest samples.
    fn percentiles<const N: usize>(&self, ranks: [usize; N]) -> [u64; N] {
        let mut sorted = self.recent.iter().copied().collect::<Vec<_>>();
        sorted.sort_unstable();
        ranks.map(|rank| {
            let position = ((sorted.len() * rank + 99) / 100).max(1);
            sorted.get(position - 1).copied().unwrap_or(0)
        })
    }
}

#[derive(Default)]
struct Span {
    ns: Series,
    self_ns: u64,
    allocs: Series,
    alloc_bytes: Series,
}

fn spans() -> &'static Mutex<HashMap<&'static str, Span>> {
    static S: OnceLock<Mutex<HashMap<&'static str, Span>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

fn values() -> &'static Mutex<HashMap<&'static str, Series>> {
    static V: OnceLock<Mutex<HashMap<&'static str, Series>>> = OnceLock::new();
    V.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// Process-local monotonic timestamp for ordering instrumentation events.
pub fn timestamp_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START
        .get_or_init(Instant::now)
        .elapsed()
        .as_micros()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// Record a raw numeric sample (byte count, cache size, etc.) under `label`.
pub fn record_value(label: &'static str, value: u64) {
    if !enabled() {
        return;
    }
    if let Ok(mut values) = values().lock() {
        values.entry(label).or_default().push(value);
    }
}

/// Start a scope guard that records elapsed milliseconds as a value sample.
pub fn begin_value_ms(label: &'static str) -> Option<ValueTimer> {
    enabled().then(|| ValueTimer {
        label,
        start: Instant::now(),
    })
}

pub struct ValueTimer {
    label: &'static str,
    start: Instant,
}

impl Drop for ValueTimer {
    fn drop(&mut self) {
        record_value(
            self.label,
            self.start
                .elapsed()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
        );
    }
}

/// Drop everything recorded so far.
pub fn clear() {
    if let Ok(mut spans) = spans().lock() {
        spans.clear();
    }
    if let Ok(mut values) = values().lock() {
        values.clear();
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DurationRow {
    pub label: &'static str,
    pub count: usize,
    pub last_us: u64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
    pub total_us: u64,
    /// Total without the time spent in spans nested on the same thread.
    pub self_us: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ValueRow {
    pub label: &'static str,
    pub count: usize,
    pub last: u64,
    pub p50: u64,
    pub p95: u64,
    pub p99: u64,
    pub max: u64,
    pub total: u64,
}

#[derive(Debug, Clone)]
pub struct AllocRow {
    pub label: &'static str,
    pub count: usize,
    pub allocs_last: u64,
    pub allocs_total: u64,
    pub bytes_last: u64,
    pub bytes_total: u64,
    pub bytes_p95: u64,
    pub bytes_max: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub durations: Vec<DurationRow>,
    pub values: Vec<ValueRow>,
    pub allocs: Vec<AllocRow>,
}

impl Snapshot {
    /// How long `label` took, all zero if it did not run.
    pub fn duration(&self, label: &str) -> DurationRow {
        let row = self.durations.iter().find(|row| row.label == label);
        row.copied().unwrap_or_default()
    }

    /// What was recorded for `label`, all zero if nothing was.
    pub fn value(&self, label: &str) -> ValueRow {
        let row = self.values.iter().find(|row| row.label == label);
        row.copied().unwrap_or_default()
    }
}

fn duration_row(label: &'static str, span: &Span) -> DurationRow {
    let [p50, p95, p99] = span.ns.percentiles([50, 95, 99]);
    DurationRow {
        label,
        count: span.ns.count,
        last_us: span.ns.last() / 1_000,
        p50_us: p50 / 1_000,
        p95_us: p95 / 1_000,
        p99_us: p99 / 1_000,
        max_us: span.ns.max / 1_000,
        total_us: span.ns.total / 1_000,
        self_us: span.self_ns / 1_000,
    }
}

fn value_row(label: &'static str, series: &Series) -> ValueRow {
    let [p50, p95, p99] = series.percentiles([50, 95, 99]);
    ValueRow {
        label,
        count: series.count,
        last: series.last(),
        p50,
        p95,
        p99,
        max: series.max,
        total: series.total,
    }
}

fn alloc_row(label: &'static str, span: &Span) -> AllocRow {
    let [bytes_p95] = span.alloc_bytes.percentiles([95]);
    AllocRow {
        label,
        count: span.allocs.count,
        allocs_last: span.allocs.last(),
        allocs_total: span.allocs.total,
        bytes_last: span.alloc_bytes.last(),
        bytes_total: span.alloc_bytes.total,
        bytes_p95,
        bytes_max: span.alloc_bytes.max,
    }
}

/// Everything recorded so far. Durations sorted by total descending; values and allocs by label.
pub fn snapshot() -> Snapshot {
    let _perf = begin("perf:snapshot");
    let mut out = Snapshot::default();
    if let Ok(spans) = spans().lock() {
        for (label, span) in spans.iter() {
            out.durations.push(duration_row(label, span));
            if span.allocs.count > 0 {
                out.allocs.push(alloc_row(label, span));
            }
        }
    }
    out.durations
        .sort_by_key(|row| std::cmp::Reverse(row.total_us));
    out.allocs.sort_by_key(|row| row.label);
    if let Ok(values) = values().lock() {
        out.values.extend(
            values
                .iter()
                .map(|(label, series)| value_row(label, series)),
        );
    }
    out.values.sort_by_key(|row| row.label);
    out
}

/// Cheap live-panel snapshot of the top duration rows. Omits value rows and only
/// computes percentiles for labels that will be displayed.
pub fn snapshot_top(limit: usize) -> Snapshot {
    let _perf = begin("perf:snapshot_top");
    let mut out = Snapshot::default();
    if limit == 0 {
        return out;
    }
    if let Ok(spans) = spans().lock() {
        let mut top = spans.iter().collect::<Vec<_>>();
        top.sort_by_key(|(_, span)| std::cmp::Reverse(span.ns.total));
        top.truncate(limit);
        out.durations.extend(
            top.into_iter()
                .map(|(label, span)| duration_row(label, span)),
        );
    }
    out
}

/// RAII guard that records the duration (and allocation delta when enabled) of `label` on drop.
pub fn begin(label: &'static str) -> Option<Guard> {
    if !enabled() {
        return None;
    }
    Some(Guard {
        label,
        outer_child_ns: swap_child_ns(0),
        allocs_start: alloc::thread_snapshot(),
        start: Instant::now(),
    })
}

pub struct Guard {
    label: &'static str,
    /// Child time the enclosing span had gathered when this one opened.
    outer_child_ns: u64,
    allocs_start: (u64, u64),
    start: Instant,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let ns = u64::try_from(self.start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let allocs = alloc::enabled().then(alloc::thread_snapshot);
        let child_ns = swap_child_ns(self.outer_child_ns.saturating_add(ns));
        if let Ok(mut spans) = spans().lock() {
            let span = spans.entry(self.label).or_default();
            span.ns.push(ns);
            span.self_ns += ns.saturating_sub(child_ns);
            if let Some((count, bytes)) = allocs {
                let (count_start, bytes_start) = self.allocs_start;
                span.allocs.push(count.saturating_sub(count_start));
                span.alloc_bytes.push(bytes.saturating_sub(bytes_start));
            }
        }
    }
}

const TABLE_WIDTH: usize = 126;

/// Print a summary table of everything recorded to stdout.
pub fn print_summary() {
    if !enabled() {
        return;
    }
    let mut snapshot = snapshot();
    if snapshot.durations.is_empty() {
        return;
    }
    let bar = "─".repeat(TABLE_WIDTH);
    let title = "── bench ";
    println!(
        "\n{title}{}",
        "─".repeat(TABLE_WIDTH - title.chars().count())
    );
    print_header("function", "self", &bar);
    let max_total = snapshot.durations[0].total_us;
    for row in &snapshot.durations {
        let cells = [
            row.total_us,
            row.self_us,
            row.total_us / row.count as u64,
            row.p50_us,
            row.p95_us,
            row.p99_us,
            row.max_us,
        ];
        let line = format_row(row.label, row.count, cells.map(fmt_us));
        println!(
            "{}",
            colorize_row(
                &line,
                Duration::from_micros(row.total_us),
                Duration::from_micros(max_total)
            )
        );
    }
    println!("{bar}");

    if !snapshot.allocs.is_empty() {
        snapshot
            .allocs
            .sort_by_key(|row| std::cmp::Reverse(row.bytes_total));
        println!(
            "{:<40} {:>8} {:>10} {:>10} {:>10} {:>10} {:>10}",
            "allocs", "count", "allocs", "bytes", "avg", "p95", "max"
        );
        println!("{bar}");
        for row in &snapshot.allocs {
            println!(
                "{:<40} {:>8} {:>10} {:>10} {:>10} {:>10} {:>10}",
                row.label,
                row.count,
                row.allocs_total,
                fmt_bytes(row.bytes_total),
                fmt_bytes(row.bytes_total / row.count as u64),
                fmt_bytes(row.bytes_p95),
                fmt_bytes(row.bytes_max),
            );
        }
        println!("{bar}");
    }

    if !snapshot.values.is_empty() {
        print_header("value", "last", &bar);
        for row in &snapshot.values {
            let cells = [
                row.total,
                row.last,
                row.total / row.count as u64,
                row.p50,
                row.p95,
                row.p99,
                row.max,
            ];
            println!("{}", format_row(row.label, row.count, cells.map(fmt_bytes)));
        }
        println!("{bar}");
    }
}

fn print_header(first: &str, second: &str, bar: &str) {
    println!(
        "{first:<40} {:>8} {:>10} {second:>10} {:>10} {:>10} {:>10} {:>10} {:>10}",
        "count", "total", "avg", "p50", "p95", "p99", "max"
    );
    println!("{bar}");
}

fn format_row(label: &str, count: usize, cells: [String; 7]) -> String {
    let mut row = format!("{label:<40} {count:>8}");
    for cell in cells {
        row.push_str(&format!(" {cell:>10}"));
    }
    row
}

fn colorize_row(row: &str, total: Duration, max_total: Duration) -> String {
    let code = severity_color(total, max_total);
    format!("\x1b[{}m{}\x1b[0m", code, row)
}

/// Map a `(total, max_total)` pair to an ANSI SGR color code using a log scale.
fn severity_color(total: Duration, max_total: Duration) -> &'static str {
    let t = total.as_secs_f64();
    let m = max_total.as_secs_f64().max(1e-9);
    // log(1 + x*1000) avoids -inf at zero and compresses the range.
    let ratio = (1.0 + t * 1000.0).ln() / (1.0 + m * 1000.0).ln();
    let ratio = ratio.clamp(0.0, 1.0);

    match ratio {
        r if r >= 0.85 => "1;91", // bold bright red
        r if r >= 0.65 => "91",   // bright red
        r if r >= 0.45 => "33",   // yellow
        r if r >= 0.25 => "36",   // cyan
        r if r >= 0.10 => "37",   // white
        _ => "2;37",              // dim
    }
}

fn fmt_us(us: u64) -> String {
    if us < 1_000 {
        format!("{us}µs")
    } else if us < 1_000_000 {
        format!("{:.1}ms", us as f64 / 1_000.0)
    } else {
        format!("{:.2}s", us as f64 / 1_000_000.0)
    }
}

fn fmt_bytes(n: u64) -> String {
    if n < 1024 {
        format!("{}B", n)
    } else if n < 1024 * 1024 {
        format!("{:.1}KB", n as f64 / 1024.0)
    } else {
        format!("{:.2}MB", n as f64 / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    #[test]
    fn totals_cover_every_sample_and_percentiles_the_latest() {
        let mut series = Series::default();
        for value in 0..RING_CAPACITY as u64 + 100 {
            series.push(value);
        }

        let count = RING_CAPACITY as u64 + 100;
        assert_eq!(series.count as u64, count);
        assert_eq!(series.total, count * (count - 1) / 2);
        assert_eq!(series.last(), count - 1);
        assert_eq!(series.percentiles([50, 100]), [611, count - 1]);
    }

    #[test]
    fn self_time_leaves_out_nested_spans() {
        let _lock = test_lock();
        set_enabled(true);
        clear();
        {
            let _outer = begin("test:outer");
            for _ in 0..2 {
                let _inner = begin("test:inner");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        let rows = snapshot().durations;
        let row = |label| rows.iter().find(|row| row.label == label).unwrap();
        let (outer, inner) = (row("test:outer"), row("test:inner"));
        assert!(outer.total_us >= inner.total_us);
        assert!(outer.self_us.abs_diff(outer.total_us - inner.total_us) <= 1);
        assert_eq!(inner.self_us, inner.total_us);
    }

    #[test]
    fn value_timer_records_when_its_scope_exits() {
        let _lock = test_lock();
        set_enabled(true);
        clear();
        {
            let _timer = begin_value_ms("test:value_timer_ms");
        }
        let row = snapshot()
            .values
            .into_iter()
            .find(|row| row.label == "test:value_timer_ms")
            .expect("elapsed value sample");
        assert_eq!(row.count, 1);
    }

    #[test]
    fn concurrent_samples_are_all_counted() {
        let _lock = test_lock();
        set_enabled(true);
        clear();
        let threads = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    for value in 0..RING_CAPACITY {
                        record_value("test:concurrent", value as u64);
                    }
                })
            })
            .collect::<Vec<_>>();
        for thread in threads {
            thread.join().expect("recorder thread");
        }

        let row = snapshot()
            .values
            .into_iter()
            .find(|row| row.label == "test:concurrent")
            .expect("concurrent samples");
        assert_eq!(row.count, 8 * RING_CAPACITY);
    }
}
