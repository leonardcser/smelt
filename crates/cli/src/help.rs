//! Help and usage text.

use crate::{Command, Flag, Kind, Operand, Value};

const HELP_COMMAND: &str = "Print this message or the help of the given subcommand(s)";

/// The help of the last command of `chain`, the root and the subcommands
/// that lead to it.
pub(crate) fn help(chain: &[&Command]) -> String {
    let command = last(chain);
    let mut out = String::new();
    if let Some(about) = &command.about {
        out.push_str(about);
        out.push_str("\n\n");
    }
    out.push_str(&usage(chain));
    if !command.commands.is_empty() {
        let mut rows: Vec<_> = command
            .commands
            .iter()
            .map(|sub| (sub.name.clone(), sub.about.clone().unwrap_or_default()))
            .collect();
        rows.push(("help".into(), HELP_COMMAND.into()));
        section(&mut out, "Commands", rows);
    }
    let rows = command
        .operands
        .iter()
        .map(|operand| {
            let help = describe(operand.help.as_deref(), &operand.value);
            (operand_label(operand), help)
        })
        .collect();
    section(&mut out, "Arguments", rows);
    let mut rows = Vec::new();
    if let Some((_, help)) = &command.version {
        rows.push(("-v, --version".to_string(), help.clone()));
    }
    for flag in options(chain) {
        let help = match &flag.value {
            Some(value) => describe(flag.help.as_deref(), value),
            None => flag.help.clone().unwrap_or_default(),
        };
        let short = flag
            .short
            .map_or("    ".to_string(), |short| format!("-{short}, "));
        rows.push((format!("{short}{}", flag_label(flag)), help));
    }
    if command.help_flag {
        rows.push(("-h, --help".to_string(), "Print help".to_string()));
    }
    section(&mut out, "Options", rows);
    out
}

/// The usage lines of the last command of `chain`.
pub(crate) fn usage(chain: &[&Command]) -> String {
    let command = last(chain);
    let path: Vec<&str> = chain.iter().map(|command| command.name.as_str()).collect();
    let path = path.join(" ");
    let mut line = path.clone();
    if command.help_flag || command.version.is_some() || options(chain).next().is_some() {
        line.push_str(" [OPTIONS]");
    }
    for operand in command.operands.iter().filter(|operand| !operand.last) {
        line.push(' ');
        line.push_str(&operand_label(operand));
    }
    for operand in command.operands.iter().filter(|operand| operand.last) {
        line.push_str(&format!(" [-- {}]", operand_label(operand)));
    }
    if command.commands.is_empty() {
        return format!("Usage: {line}\n");
    }
    if command.exclusive_commands {
        return format!("Usage: {line}\n       {path} <COMMAND>\n");
    }
    let label = if command.command_required {
        "<COMMAND>"
    } else {
        "[COMMAND]"
    };
    format!("Usage: {line} {label}\n")
}

/// The flag as errors name it, such as `--model <MODEL>`.
pub(crate) fn flag_label(flag: &Flag) -> String {
    match (&flag.value, &flag.missing) {
        (None, _) => format!("--{}", flag.long),
        (Some(value), None) => format!("--{} <{}>", flag.long, value.name),
        (Some(value), Some(_)) => format!("--{} [<{}>]", flag.long, value.name),
    }
}

/// The operand as usage names it, such as `[MESSAGE]` or `<SESSION>`.
pub(crate) fn operand_label(operand: &Operand) -> String {
    let name = &operand.value.name;
    let label = if operand.required {
        format!("<{name}>")
    } else {
        format!("[{name}]")
    };
    if operand.multiple {
        format!("{label}...")
    } else {
        label
    }
}

/// The visible flags of the last command of `chain`, then the global ones
/// of the commands above it.
fn options<'a>(chain: &'a [&'a Command]) -> impl Iterator<Item = &'a Flag> {
    let depth = chain.len() - 1;
    chain
        .iter()
        .enumerate()
        .rev()
        .flat_map(move |(at, command)| {
            command
                .flags
                .iter()
                .filter(move |flag| at == depth || flag.global)
        })
        .filter(|flag| !flag.hidden)
}

fn describe(help: Option<&str>, value: &Value) -> String {
    let mut parts: Vec<String> = help.into_iter().map(str::to_string).collect();
    if let Some(default) = &value.default {
        parts.push(format!("[default: {default}]"));
    }
    if let Kind::Choices(choices) = &value.kind {
        parts.push(format!("[possible values: {}]", choices.join(", ")));
    }
    parts.join(" ")
}

fn section(out: &mut String, title: &str, rows: Vec<(String, String)>) {
    let Some(width) = rows.iter().map(|(label, _)| label.chars().count()).max() else {
        return;
    };
    out.push_str(&format!("\n{title}:\n"));
    for (label, help) in rows {
        let row = format!("  {label:<width$}  {help}");
        out.push_str(row.trim_end());
        out.push('\n');
    }
}

fn last<'a>(chain: &[&'a Command]) -> &'a Command {
    chain.last().expect("a chain holds the root")
}
