//! `gantt` charts: one bar per task on a shared time axis, grouped by
//! section.

use std::collections::HashMap;

use crate::text::{self, label_text, width};
use crate::{keyword, syntax, Document, Error};

const MAX_TASKS: usize = 300;
const IGNORED: &[&str] = &[
    "axisFormat",
    "tickInterval",
    "todayMarker",
    "excludes",
    "includes",
    "weekday",
    "weekend",
    "inclusiveEndDates",
    "topAxis",
    "displayMode",
    "click",
    "accTitle",
    "accDescr",
];

const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Planned,
    Active,
    Done,
}

struct Task {
    label: String,
    section: Option<usize>,
    /// Seconds since the Unix epoch.
    start: i64,
    end: i64,
    status: Status,
    crit: bool,
    milestone: bool,
}

pub(crate) fn render(doc: &Document, max_width: usize) -> Result<String, Error> {
    let (title, sections, tasks) = parse(doc)?;
    draw(title, &sections, &tasks, max_width)
}

type Parsed = (Option<String>, Vec<String>, Vec<Task>);

fn parse(doc: &Document) -> Result<Parsed, Error> {
    let mut title = doc.title.clone();
    let mut format = "YYYY-MM-DD".to_string();
    let mut sections: Vec<String> = Vec::new();
    let mut tasks: Vec<Task> = Vec::new();
    let mut ids: HashMap<String, usize> = HashMap::new();
    for line in &doc.lines {
        let line = line.trim_end_matches(';').trim();
        if line.is_empty()
            || IGNORED.iter().any(|k| keyword(line, k).is_some())
            || line.starts_with("accDescr")
        {
            continue;
        }
        if let Some(t) = keyword(line, "title") {
            title = Some(label_text(t));
            continue;
        }
        if let Some(f) = keyword(line, "dateFormat") {
            format = f.trim().to_string();
            continue;
        }
        if let Some(s) = keyword(line, "section") {
            sections.push(label_text(s));
            continue;
        }
        let (label, meta) = line.split_once(':').ok_or_else(|| syntax(line))?;
        if tasks.len() >= MAX_TASKS {
            return Err(Error::TooLarge);
        }
        let section = sections.len().checked_sub(1);
        let task = task(label, meta, &format, section, &tasks, &mut ids);
        tasks.push(task.ok_or_else(|| syntax(line))?);
    }
    if tasks.is_empty() {
        return Err(Error::Syntax("gantt chart has no tasks".into()));
    }
    Ok((title, sections, tasks))
}

/// Parses `Label : tags, id, start, end`. The start may be a date,
/// `after id ...`, or left out to follow the previous task. The end may be
/// a date, a duration such as `3d`, or `until id`. Records the task's id,
/// if any, as the next task.
fn task(
    label: &str,
    meta: &str,
    format: &str,
    section: Option<usize>,
    tasks: &[Task],
    ids: &mut HashMap<String, usize>,
) -> Option<Task> {
    let mut status = Status::Planned;
    let (mut crit, mut milestone) = (false, false);
    let mut items: Vec<&str> = meta.split(',').map(str::trim).collect();
    while let Some(&tag) = items.first() {
        match tag {
            "done" => status = Status::Done,
            "active" => status = Status::Active,
            "crit" => crit = true,
            "milestone" => milestone = true,
            _ => break,
        }
        items.remove(0);
    }
    let (id, start, end) = match items.as_slice() {
        [end] => (None, None, *end),
        [start, end] => (None, Some(*start), *end),
        [id, start, end] => (Some(id.to_string()), Some(*start), *end),
        _ => return None,
    };
    let lookup = |id: &str| ids.get(id).map(|&i| &tasks[i]);
    let start = match start {
        Some(s) => match keyword(s, "after") {
            Some(list) => list
                .split_whitespace()
                .map(|id| lookup(id).map(|t| t.end))
                .collect::<Option<Vec<i64>>>()?
                .into_iter()
                .max()?,
            None => parse_date(s, format)?,
        },
        None => tasks.last()?.end,
    };
    let end = match keyword(end, "until") {
        Some(id) => lookup(id.trim())?.start,
        None => match duration(end) {
            Some(d) => start.checked_add(d)?,
            None => parse_date(end, format)?,
        },
    };
    let task = Task {
        label: label_text(label),
        section,
        start,
        end: end.max(start),
        status,
        crit,
        milestone,
    };
    if let Some(id) = id.filter(|id| !id.is_empty()) {
        ids.insert(id, tasks.len());
    }
    Some(task)
}

/// `1.5d`, `2w`, `3h`, `30m`, `10s` or `500ms`, in seconds.
fn duration(s: &str) -> Option<i64> {
    let split = s.find(|c: char| c.is_ascii_alphabetic())?;
    let (n, unit) = s.split_at(split);
    let n: f64 = n.trim().parse().ok()?;
    let scale = match unit {
        "ms" => 0.001,
        "s" => 1.0,
        "m" => MINUTE as f64,
        "h" => HOUR as f64,
        "d" => DAY as f64,
        "w" => 7.0 * DAY as f64,
        _ => return None,
    };
    let secs = n * scale;
    (secs.is_finite() && secs.abs() < 1e12).then_some(secs.round() as i64)
}

/// Parses `s` with a Day.js style `format` such as `YYYY-MM-DD HH:mm`.
/// Returns seconds since the Unix epoch.
fn parse_date(s: &str, format: &str) -> Option<i64> {
    const TOKENS: &[&str] = &[
        "YYYY", "MM", "DD", "HH", "mm", "ss", "M", "D", "H", "X", "x",
    ];
    let (mut year, mut month, mut day) = (1970i64, 1i64, 1i64);
    let (mut hour, mut minute, mut second) = (0i64, 0i64, 0i64);
    let mut epoch: Option<i64> = None;
    let mut s = s.trim();
    let mut f = format;
    while !f.is_empty() {
        let Some(&token) = TOKENS.iter().find(|t| f.starts_with(**t)) else {
            let c = f.chars().next()?;
            s = s.strip_prefix(c)?;
            f = &f[c.len_utf8()..];
            continue;
        };
        f = &f[token.len()..];
        let max_digits = match token {
            "YYYY" => 4,
            "X" | "x" => 15,
            _ => 2,
        };
        let digits = s
            .chars()
            .take(max_digits)
            .take_while(char::is_ascii_digit)
            .count();
        if digits == 0 {
            return None;
        }
        let n: i64 = s[..digits].parse().ok()?;
        s = &s[digits..];
        match token {
            "YYYY" => year = n,
            "MM" | "M" => month = n,
            "DD" | "D" => day = n,
            "HH" | "H" => hour = n,
            "mm" => minute = n,
            "ss" => second = n,
            "X" => epoch = Some(n),
            _ => epoch = Some(n / 1000),
        }
    }
    if !s.is_empty() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(epoch.unwrap_or(
        days_from_civil(year, month, day) * DAY + hour * HOUR + minute * MINUTE + second,
    ))
}

/// Days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Year, month and day for days since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Axis tick spacings, from short to long.
const STEPS: &[Tick] = &[
    Tick::Time(MINUTE),
    Tick::Time(5 * MINUTE),
    Tick::Time(15 * MINUTE),
    Tick::Time(HOUR),
    Tick::Time(3 * HOUR),
    Tick::Time(6 * HOUR),
    Tick::Day(1),
    Tick::Day(2),
    Tick::Day(7),
    Tick::Day(14),
    Tick::Month(1),
    Tick::Month(3),
    Tick::Month(6),
    Tick::Year(1),
];

/// Spacing between axis ticks, which also sets how they are labelled.
#[derive(Clone, Copy)]
enum Tick {
    /// Seconds, labelled with the time of day.
    Time(i64),
    Day(i64),
    Month(i64),
    Year(i64),
}

impl Tick {
    /// Rough length in seconds, to compare against the axis scale.
    fn length(self) -> i64 {
        match self {
            Tick::Time(secs) => secs,
            Tick::Day(n) => n * DAY,
            Tick::Month(n) => n * 30 * DAY,
            Tick::Year(n) => n * 365 * DAY,
        }
    }

    /// Widest label, such as `Sep 30`.
    fn width(self) -> usize {
        match self {
            Tick::Time(_) => 5,
            Tick::Day(_) => 6,
            Tick::Month(_) => 8,
            Tick::Year(_) => 4,
        }
    }

    fn label(self, t: i64) -> String {
        let (y, m, d) = civil_from_days(t.div_euclid(DAY));
        let secs = t.rem_euclid(DAY);
        let month = MONTHS[(m - 1) as usize];
        match self {
            Tick::Time(_) => format!("{:02}:{:02}", secs / HOUR, secs % HOUR / MINUTE),
            Tick::Day(_) => format!("{month} {d}"),
            Tick::Month(_) => format!("{month} {y}"),
            Tick::Year(_) => y.to_string(),
        }
    }

    /// First tick at or after `t`: a month or year start, a Monday for
    /// weekly steps, or a multiple of the step otherwise.
    fn first(self, t: i64) -> i64 {
        let (y, m, d) = civil_from_days(t.div_euclid(DAY));
        let midnight = t.rem_euclid(DAY) == 0;
        match self {
            Tick::Month(_) if d == 1 && midnight => t,
            Tick::Month(_) => month_start(y, m + 1),
            Tick::Year(_) if m == 1 && d == 1 && midnight => t,
            Tick::Year(_) => month_start(y + 1, 1),
            _ => {
                let step = self.length();
                // 1970-01-05 was a Monday.
                let offset = if step >= 7 * DAY { 4 * DAY } else { 0 };
                let at = (t - offset).div_euclid(step) * step + offset;
                if at < t {
                    at + step
                } else {
                    at
                }
            }
        }
    }

    /// The tick after `t`. Months and years step by calendar.
    fn next(self, t: i64) -> i64 {
        let (y, m, _) = civil_from_days(t.div_euclid(DAY));
        match self {
            Tick::Month(n) => month_start(y, m + n),
            Tick::Year(n) => month_start(y + n, m),
            _ => t + self.length(),
        }
    }
}

/// Start of month `m` of year `y`, where `m` may run past 12.
fn month_start(y: i64, m: i64) -> i64 {
    let total = y * 12 + m - 1;
    days_from_civil(total.div_euclid(12), total.rem_euclid(12) + 1, 1) * DAY
}

fn draw(
    title: Option<String>,
    sections: &[String],
    tasks: &[Task],
    max_width: usize,
) -> Result<String, Error> {
    let t0 = tasks.iter().map(|t| t.start).min().unwrap_or(0);
    let t1 = tasks.iter().map(|t| t.end).max().unwrap_or(0).max(t0 + 1);
    let indent = if sections.is_empty() { 0 } else { 2 };
    let label_w = tasks
        .iter()
        .map(|t| indent + width(&t.label) + usize::from(t.crit) * 2)
        .chain(sections.iter().map(|s| width(s)))
        .max()
        .unwrap_or(0)
        .min(max_width / 3);
    let bar_w = max_width.saturating_sub(label_w + 1).min(60);
    if bar_w < 12 {
        return Err(Error::TooWide);
    }
    let col = |t: i64| ((t - t0) as f64 / (t1 - t0) as f64 * bar_w as f64) as usize;
    let mut out = Vec::new();
    if let Some(t) = title.filter(|t| !t.is_empty()) {
        out.extend(text::wrap(&t, max_width));
        out.push(String::new());
    }
    out.push(axis(t0, t1, bar_w, label_w, max_width));
    let row = |label: String, bar: String| {
        let label = text::truncate(&label, label_w);
        let pad = " ".repeat(label_w - width(&label));
        format!("{label}{pad} {bar}").trim_end().to_string()
    };
    let mut current = None;
    for task in tasks {
        if task.section != current {
            current = task.section;
            if let Some(s) = current {
                out.push(row(sections[s].clone(), String::new()));
            }
        }
        let (a, b) = (col(task.start), col(task.end).min(bar_w));
        let bar = if task.milestone {
            format!("{}◆", " ".repeat(a.min(bar_w - 1)))
        } else {
            let fill = match task.status {
                Status::Planned => '█',
                Status::Active => '▓',
                Status::Done => '░',
            };
            let len = b.saturating_sub(a).max(1);
            let a = a.min(bar_w - len);
            format!("{}{}", " ".repeat(a), fill.to_string().repeat(len))
        };
        let mark = if task.crit { "! " } else { "" };
        out.push(row(
            format!("{}{mark}{}", " ".repeat(indent), task.label),
            bar,
        ));
    }
    let used = |s: Status| tasks.iter().any(|t| !t.milestone && t.status == s);
    let mut legend: Vec<&str> = Vec::new();
    if used(Status::Done) {
        legend.push("░ done");
    }
    if used(Status::Active) {
        legend.push("▓ active");
    }
    if legend.is_empty() && !tasks.iter().any(|t| t.crit) {
        return Ok(out.join("\n"));
    }
    if used(Status::Planned) {
        legend.push("█ planned");
    }
    if tasks.iter().any(|t| t.milestone) {
        legend.push("◆ milestone");
    }
    if tasks.iter().any(|t| t.crit) {
        legend.push("! critical");
    }
    out.push(String::new());
    let mut line = String::new();
    for entry in legend {
        if !line.is_empty() && width(&line) + 3 + width(entry) > max_width {
            out.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push_str("   ");
        }
        line.push_str(entry);
    }
    out.push(line);
    Ok(out.join("\n"))
}

/// The time axis row: tick labels spaced so that they never touch.
fn axis(t0: i64, t1: i64, bar_w: usize, label_w: usize, max_width: usize) -> String {
    let span = t1 - t0;
    let per_col = span as f64 / bar_w as f64;
    let tick = STEPS
        .iter()
        .copied()
        .find(|tick| tick.length() as f64 / per_col >= (tick.width() + 2) as f64)
        .unwrap_or_else(|| {
            let cols = (Tick::Year(1).width() + 2) as f64;
            Tick::Year((cols * per_col / (365 * DAY) as f64).ceil() as i64)
        });
    let mut row = vec![' '; max_width.min(label_w + 1 + bar_w + 12)];
    let mut t = tick.first(t0);
    let mut free = 0;
    while t <= t1 {
        let c = label_w + 1 + ((t - t0) as f64 / per_col) as usize;
        let label = tick.label(t);
        if c >= free && c + width(&label) <= row.len() {
            for (k, ch) in label.chars().enumerate() {
                row[c + k] = ch;
            }
            free = c + width(&label) + 2;
        }
        t = tick.next(t);
    }
    let row: String = row.into_iter().collect();
    row.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_round_trip() {
        let t = parse_date("2024-02-29", "YYYY-MM-DD").unwrap();
        assert_eq!(civil_from_days(t / DAY), (2024, 2, 29));
        assert_eq!(
            parse_date("2024-01-02 10:30", "YYYY-MM-DD HH:mm").unwrap() - t,
            -58 * DAY + 10 * HOUR + 30 * MINUTE
        );
        assert_eq!(parse_date("1700000000", "X"), Some(1_700_000_000));
        assert_eq!(parse_date("2024-13-01", "YYYY-MM-DD"), None);
        assert_eq!(duration("1.5d"), Some(DAY + 12 * HOUR));
        assert_eq!(duration("3x"), None);
    }
}
