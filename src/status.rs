//! `smelt status`: read the public status of running smelt processes.

use serde_json::Value;
use smelt_cli::{Command, Flag, Matches};
use smelt_control::public_status;

pub(crate) struct StatusArgs {
    pid: Option<u32>,
    all: bool,
    file: bool,
    dir: bool,
    json: bool,
}

impl StatusArgs {
    pub(crate) fn read(matches: &Matches) -> Self {
        Self {
            pid: matches.get("pid"),
            all: matches.flag("all"),
            file: matches.flag("file"),
            dir: matches.flag("dir"),
            json: matches.flag("json"),
        }
    }
}

/// The `smelt status` subcommand.
pub(crate) fn command() -> Command {
    Command::new("status")
        .about("Print public runtime status for running smelt processes")
        .flag(
            Flag::new("pid")
                .value("PID")
                .parsed::<u32>()
                .help("Running smelt process id to inspect"),
        )
        .flag(Flag::new("all").help("Print every live smelt status file"))
        .flag(Flag::new("file").help("Print the status file path for --pid instead of reading it"))
        .flag(Flag::new("dir").help("Print the status directory path instead of reading statuses"))
        .flag(Flag::new("json").help("Print machine-readable JSON"))
        .conflict("pid", "all")
        .conflict("all", "file")
        .requires("file", "pid")
        .conflict("file", "json")
        .conflict("dir", "pid")
        .conflict("dir", "all")
        .conflict("dir", "file")
        .conflict("dir", "json")
}

/// The columns `smelt status --all` lists, as JSON pointers into a record.
const COLUMNS: [(&str, &str); 6] = [
    ("PID", "/pid"),
    ("STATE", "/state"),
    ("REASON", "/reason"),
    ("SLUG", "/session/slug"),
    ("PROJECT", "/workspace/project"),
    ("CWD", "/workspace/cwd"),
];

/// Runs `smelt status` before anything else starts, so polling it stays cheap.
/// False when the command line is not `smelt status`.
pub(crate) fn maybe_run_fast_status_command() -> bool {
    if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new("status")) {
        return false;
    }
    let argv = crate::startup::cli_args(std::env::args_os().skip(1));
    let matches = crate::cli::command()
        .parse(argv)
        .unwrap_or_else(|error| error.exit());
    let (_, status) = matches.command().expect("argv names `status`");
    run_status_command(StatusArgs::read(status));
    true
}

pub(crate) fn run_status_command(args: StatusArgs) {
    if args.dir {
        println!("{}", public_status::status_dir().display());
        return;
    }
    let result = if args.all {
        public_status::read_all_statuses().map(|inventory| {
            warn(&inventory.incompatible);
            print(&inventory.sessions, args.json, table)
        })
    } else {
        let Some(pid) = args.pid else {
            eprintln!("error: status requires --pid <PID> or --all");
            std::process::exit(2);
        };
        if args.file {
            println!("{}", public_status::status_path_for_pid(pid).display());
            return;
        }
        public_status::read_status_for_pid(pid).map(|status| print(&status, args.json, fields))
    };
    if let Err(err) = result {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

/// Names the running processes a listing on stdout leaves out.
pub(crate) fn warn(incompatible: &[public_status::Incompatible]) {
    for process in incompatible {
        eprintln!("warning: {process}");
    }
}

/// Prints `value` as JSON, or as the text `format` makes of its JSON.
fn print(value: &impl serde::Serialize, json: bool, format: fn(&Value) -> String) {
    let value = serde_json::to_value(value).expect("status serializes");
    if json {
        println!("{value}");
    } else {
        print!("{}", format(&value));
    }
}

/// One `key: value` line per field of a record, nested keys joined by dots.
pub(crate) fn fields(record: &Value) -> String {
    fn push(out: &mut String, key: &str, value: &Value) {
        match value {
            Value::Object(map) => {
                for (name, value) in map {
                    let key = if key.is_empty() {
                        name.clone()
                    } else {
                        format!("{key}.{name}")
                    };
                    push(out, &key, value);
                }
            }
            value => out.push_str(&format!("{key}: {}\n", text(Some(value)))),
        }
    }
    let mut out = String::new();
    push(&mut out, "", record);
    out
}

/// A table of the records' main fields, one row per record.
fn table(records: &Value) -> String {
    format_table(records, COLUMNS)
}

pub(crate) fn format_table<const N: usize>(records: &Value, columns: [(&str, &str); N]) -> String {
    let records = records.as_array().map(Vec::as_slice).unwrap_or_default();
    if records.is_empty() {
        return "no running smelt processes found\n".into();
    }
    let header = columns.map(|(name, _)| name.to_string());
    let rows: Vec<[String; N]> = std::iter::once(header)
        .chain(records.iter().map(|record| {
            columns.map(|(_, pointer)| text(record.pointer(pointer)).replace(char::is_control, " "))
        }))
        .collect();
    let widths: Vec<usize> = (0..N)
        .map(|column| {
            rows.iter()
                .map(|row| row[column].chars().count())
                .max()
                .unwrap_or_default()
        })
        .collect();
    let mut out = String::new();
    for row in rows {
        let line = row
            .iter()
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect::<Vec<_>>()
            .join("  ");
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "-".into(),
        Some(Value::String(text)) => text.clone(),
        Some(value) => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(pid: u32, slug: Option<&str>) -> Value {
        let mut record = serde_json::json!({
            "pid": pid,
            "state": "busy",
            "workspace": { "cwd": "/repo", "project": "repo" },
            "session": { "id": "ab" },
        });
        if let Some(slug) = slug {
            record["session"]["slug"] = slug.into();
        }
        record
    }

    #[test]
    fn fields_name_nested_values_by_path() {
        assert_eq!(
            fields(&record(7, Some("fix-login"))),
            "pid: 7\nstate: busy\nworkspace.cwd: /repo\nworkspace.project: repo\n\
             session.id: ab\nsession.slug: fix-login\n"
        );
    }

    #[test]
    fn table_aligns_columns_and_marks_missing_values() {
        let records = Value::Array(vec![record(7, Some("fix-login")), record(12345, None)]);
        assert_eq!(
            table(&records),
            "PID    STATE  REASON  SLUG       PROJECT  CWD\n\
             7      busy   -       fix-login  repo     /repo\n\
             12345  busy   -       -          repo     /repo\n"
        );
    }
}
