//! Reading a command line into [`Matches`].

use crate::error::Error;
use crate::help::{self, flag_label, operand_label};
use crate::{Command, Flag, Kind, Operand, Value};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::iter::Peekable;
use std::path::PathBuf;
use std::str::FromStr;

/// What a command line gave a command: the values of its flags and
/// operands, defaults included, and the subcommand it named.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Matches {
    values: BTreeMap<String, Vec<OsString>>,
    seen: Vec<String>,
    command: Option<(String, Box<Matches>)>,
}

impl Matches {
    /// Whether the flag or operand `id` was given or has a default.
    pub fn flag(&self, id: &str) -> bool {
        self.values.contains_key(id)
    }

    /// The last value of `id`, or its default. `None` when absent or, for a
    /// [`crate::Flag::path`], not UTF-8.
    pub fn value(&self, id: &str) -> Option<&str> {
        self.values.get(id)?.last()?.to_str()
    }

    /// Every value of `id`, in order.
    pub fn values(&self, id: &str) -> Vec<String> {
        self.values
            .get(id)
            .into_iter()
            .flatten()
            .map(|value| value.to_string_lossy().into_owned())
            .collect()
    }

    /// The last value of `id` as a path.
    pub fn path(&self, id: &str) -> Option<PathBuf> {
        self.values.get(id)?.last().map(PathBuf::from)
    }

    /// The last value of `id` as `T`. Its spec must have checked it with
    /// `parsed::<T>()` or choices `T` parses.
    pub fn get<T: FromStr>(&self, id: &str) -> Option<T> {
        let value = self.value(id)?;
        let parsed = value.parse().ok();
        Some(parsed.unwrap_or_else(|| panic!("`{id}` value `{value}` was not checked")))
    }

    /// Explicit flags of this command, by long name, without operands or
    /// defaults. Repeated values stay in order. Switches have no value.
    pub fn into_explicit_flags(mut self, command: &Command) -> Vec<(String, Option<OsString>)> {
        let mut flags = Vec::new();
        for id in self.seen {
            let Some(flag) = command.flags.iter().find(|flag| flag.id == id) else {
                continue;
            };
            for value in self.values.remove(&id).unwrap_or_default() {
                flags.push((flag.long.clone(), flag.value.is_some().then_some(value)));
            }
        }
        flags
    }

    /// The subcommand given and its matches.
    pub fn command(&self) -> Option<(&str, &Matches)> {
        self.command
            .as_ref()
            .map(|(name, matches)| (name.as_str(), matches.as_ref()))
    }
}

/// Whether the parser reads `word` as a flag rather than as the value of
/// the flag before it: it starts with `-` and is not `-` alone.
pub fn is_flag(word: &str) -> bool {
    is_flag_os(OsStr::new(word))
}

fn is_flag_os(arg: &OsStr) -> bool {
    let bytes = arg.as_encoded_bytes();
    bytes.len() > 1 && bytes[0] == b'-'
}

impl Command {
    /// Read `args`, the command line after the program name.
    pub fn parse<I>(&self, args: I) -> Result<Matches, Error>
    where
        I: IntoIterator,
        I::Item: Into<OsString>,
    {
        let mut parser = Parser::new(self);
        let mut args = argv(args);
        while let Some(arg) = args.next() {
            parser.read(arg, &mut args)?;
        }
        for depth in 0..parser.levels.len() {
            parser.validate(depth)?;
        }
        Ok(parser.matches())
    }

    /// For completion, identify the operand at the last (unfinished) word
    /// and return the matches before it. A flag can consume that word as its
    /// value. Don't validate required arguments the user hasn't typed yet.
    pub fn operand_at_cursor<I>(&self, args: I) -> Option<(&str, Matches)>
    where
        I: IntoIterator,
        I::Item: Into<OsString>,
    {
        let mut parser = Parser::new(self);
        let mut args = argv(args);
        while let Some(arg) = args.next() {
            if args.len() == 0 {
                if !parser.escaped && !parser.trailing && arg.as_encoded_bytes().starts_with(b"-") {
                    return None;
                }
                let operand = parser.top().next_operand(parser.escaped)?;
                return Some((&operand.id, parser.matches()));
            }
            parser.read(arg, &mut args).ok()?;
        }
        None
    }
}

type Args = Peekable<std::vec::IntoIter<OsString>>;

fn argv(args: impl IntoIterator<Item = impl Into<OsString>>) -> Args {
    args.into_iter()
        .map(Into::into)
        .collect::<Vec<_>>()
        .into_iter()
        .peekable()
}

/// One command of the command line: the root or a subcommand it named.
struct Level<'a> {
    command: &'a Command,
    values: BTreeMap<String, Vec<OsString>>,
    /// Ids in the order the command line first gave them.
    seen: Vec<String>,
    /// Whether an argument was read since this command was named.
    read: bool,
}

impl<'a> Level<'a> {
    fn new(command: &'a Command) -> Self {
        Self {
            command,
            values: BTreeMap::new(),
            seen: Vec::new(),
            read: false,
        }
    }

    fn has(&self, id: &str) -> bool {
        self.values.contains_key(id)
    }

    fn push(&mut self, id: &str, value: OsString) {
        if !self.has(id) {
            self.seen.push(id.to_string());
        }
        self.values.entry(id.to_string()).or_default().push(value);
    }

    /// The operand the next word fills.
    fn next_operand(&self, escaped: bool) -> Option<&'a Operand> {
        let operands = &self.command.operands;
        if escaped {
            if let Some(last) = operands.iter().find(|operand| operand.last) {
                return Some(last);
            }
        }
        operands
            .iter()
            .find(|operand| !operand.last && (operand.multiple || !self.has(&operand.id)))
    }

    /// How errors and help name `id`.
    fn label(&self, id: &str) -> String {
        let command = self.command;
        if let Some(flag) = command.flags.iter().find(|flag| flag.id == id) {
            return flag_label(flag);
        }
        match command.operands.iter().find(|operand| operand.id == id) {
            Some(operand) => operand_label(operand),
            None => id.to_string(),
        }
    }
}

struct Parser<'a> {
    /// The root, then each subcommand named.
    levels: Vec<Level<'a>>,
    /// After `--`, every argument is an operand.
    escaped: bool,
    /// Once a trailing operand starts, every argument is its word.
    trailing: bool,
}

impl<'a> Parser<'a> {
    fn new(command: &'a Command) -> Self {
        Self {
            levels: vec![Level::new(command)],
            escaped: false,
            trailing: false,
        }
    }

    fn read(&mut self, arg: OsString, args: &mut Args) -> Result<(), Error> {
        let bytes = arg.as_encoded_bytes();
        if self.escaped || self.trailing {
            self.operand(arg)
        } else if bytes == b"--" {
            self.escaped = true;
            Ok(())
        } else if bytes.starts_with(b"--") {
            self.long(arg, args)
        } else if is_flag_os(&arg) {
            self.short(arg, args)
        } else {
            self.word(arg, args)
        }
    }

    /// `--name` or `--name=value`.
    fn long(&mut self, arg: OsString, args: &mut Args) -> Result<(), Error> {
        let body = &arg.as_encoded_bytes()[2..];
        let (name, attached) = match body.iter().position(|&byte| byte == b'=') {
            Some(at) => (&body[..at], Some(os(&body[at + 1..]))),
            None => (body, None),
        };
        let name = std::str::from_utf8(name).ok();
        let Some((depth, flag)) = name.and_then(|name| self.find(|flag| flag.long == name)) else {
            if let Some(builtin) = self.builtin(name == Some("help"), name == Some("version")) {
                return Err(builtin);
            }
            if self.trailing_next() {
                return self.operand(arg);
            }
            let name = name.map_or_else(|| arg.to_string_lossy()[2..].to_string(), str::to_string);
            let similar = smelt_text::closest(&name, self.longs()).map(|long| format!("--{long}"));
            return Err(self.unknown(format!("--{name}"), similar));
        };
        let value = match (&flag.value, attached) {
            (None, Some(value)) => return Err(self.unexpected_value(flag, &value)),
            (None, None) => None,
            (Some(_), Some(value)) => Some(value),
            (Some(_), None) => Some(self.next_value(flag, args)?),
        };
        self.record(depth, flag, value)
    }

    /// `-s`, `-svalue`, `-s=value`, or switches bundled as `-abc`.
    fn short(&mut self, arg: OsString, args: &mut Args) -> Result<(), Error> {
        let cluster = &arg.as_encoded_bytes()[1..];
        let text = match std::str::from_utf8(cluster) {
            Ok(text) => text,
            Err(error) => std::str::from_utf8(&cluster[..error.valid_up_to()])
                .expect("bytes up to the first invalid one are UTF-8"),
        };
        for (at, short) in text.char_indices() {
            let Some((depth, flag)) = self.find(|flag| flag.short == Some(short)) else {
                if let Some(builtin) = self.builtin(short == 'h', short == 'v') {
                    return Err(builtin);
                }
                if at == 0 && self.trailing_next() {
                    return self.operand(arg.clone());
                }
                return Err(self.unknown(format!("-{short}"), None));
            };
            let rest = &cluster[at + short.len_utf8()..];
            if flag.value.is_none() {
                if let [b'=', value @ ..] = rest {
                    return Err(self.unexpected_value(flag, &os(value)));
                }
                self.record(depth, flag, None)?;
                continue;
            }
            let value = match rest {
                [] => self.next_value(flag, args)?,
                [b'=', value @ ..] => os(value),
                value => os(value),
            };
            return self.record(depth, flag, Some(value));
        }
        if text.len() < cluster.len() {
            return Err(self.unknown(arg.to_string_lossy().into_owned(), None));
        }
        Ok(())
    }

    /// A word that is not a flag: a subcommand, `help`, or an operand.
    fn word(&mut self, arg: OsString, args: &mut Args) -> Result<(), Error> {
        let level = self.top();
        let command = level.command;
        let operand_read = command
            .operands
            .iter()
            .any(|operand| level.has(&operand.id));
        let after_arguments = operand_read || (command.exclusive_commands && level.read);
        let names_command = !command.commands.is_empty() && !after_arguments;
        if let Some(name) = arg.to_str().filter(|_| names_command) {
            if let Some(sub) = command.find_command(name) {
                self.top_mut().read = true;
                self.levels.push(Level::new(sub));
                return Ok(());
            }
            if name == "help" {
                return Err(self.help_command(args));
            }
        }
        self.operand(arg)
    }

    fn operand(&mut self, arg: OsString) -> Result<(), Error> {
        let level = self.top();
        let Some(operand) = level.next_operand(self.escaped) else {
            let word = arg.to_string_lossy();
            let command = level.command;
            if command.operands.is_empty() && !command.commands.is_empty() {
                let names = command.commands.iter().map(|sub| sub.name.as_str());
                let tip = smelt_text::closest(&word, names)
                    .map(|name| format!("a similar subcommand exists: '{name}'"));
                return Err(self.invalid(format!("unrecognized subcommand '{word}'"), tip));
            }
            return Err(self.invalid(format!("unexpected argument '{word}' found"), None));
        };
        check(&operand.value, &arg, &operand_label(operand))
            .map_err(|message| self.invalid(message, None))?;
        self.trailing |= operand.trailing;
        let level = self.top_mut();
        level.push(&operand.id, arg);
        level.read = true;
        Ok(())
    }

    /// The value of `flag` given without `=`: the next argument unless it
    /// is a flag.
    fn next_value(&self, flag: &Flag, args: &mut Args) -> Result<OsString, Error> {
        if let Some(value) = args.next_if(|next| !is_flag_os(next)) {
            return Ok(value);
        }
        match &flag.missing {
            Some(missing) => Ok(missing.into()),
            None => Err(self.invalid(
                format!(
                    "a value is required for '{}' but none was supplied",
                    flag_label(flag)
                ),
                None,
            )),
        }
    }

    fn record(&mut self, depth: usize, flag: &Flag, value: Option<OsString>) -> Result<(), Error> {
        if let (Some(spec), Some(value)) = (&flag.value, &value) {
            check(spec, value, &flag_label(flag)).map_err(|message| self.invalid(message, None))?;
        }
        if !flag.multiple && self.levels[depth].has(&flag.id) {
            return Err(self.invalid(
                format!(
                    "the argument '{}' cannot be used multiple times",
                    flag_label(flag)
                ),
                None,
            ));
        }
        self.levels[depth].push(&flag.id, value.unwrap_or_default());
        self.top_mut().read = true;
        Ok(())
    }

    /// Reject what the command line lacks or combines at `depth`.
    fn validate(&self, depth: usize) -> Result<(), Error> {
        let level = &self.levels[depth];
        let command = level.command;
        let chain = self.chain();
        let chain = &chain[..=depth];
        if command.command_required && depth + 1 == self.levels.len() {
            let path: Vec<&str> = chain.iter().map(|command| command.name()).collect();
            return Err(Error::invalid_with_help(
                format!(
                    "'{}' requires a subcommand but one was not provided",
                    path.join(" ")
                ),
                help::help(chain),
            ));
        }
        let invalid =
            |message: String| Error::invalid(message, None, &help::usage(chain), command.help_flag);
        let mut missing: Vec<String> = command
            .operands
            .iter()
            .filter(|operand| operand.required && !level.has(&operand.id))
            .map(operand_label)
            .collect();
        for (id, required) in &command.requires {
            if level.has(id) && !level.has(required) {
                missing.push(level.label(required));
            }
        }
        if !missing.is_empty() {
            return Err(invalid(format!(
                "the following required arguments were not provided:\n  {}",
                missing.join("\n  ")
            )));
        }
        for (a, b) in &command.conflicts {
            if !(level.has(a) && level.has(b)) {
                continue;
            }
            let position = |id: &String| level.seen.iter().position(|seen| seen == id);
            let (first, second) = if position(a) <= position(b) {
                (a, b)
            } else {
                (b, a)
            };
            return Err(invalid(format!(
                "the argument '{}' cannot be used with '{}'",
                level.label(first),
                level.label(second)
            )));
        }
        Ok(())
    }

    /// The matches of every level, defaults filled in, nested by subcommand.
    fn matches(self) -> Matches {
        let mut matches: Option<(String, Box<Matches>)> = None;
        for level in self.levels.into_iter().rev() {
            let mut values = level.values;
            let flags = level.command.flags.iter().filter_map(|flag| {
                let default = flag.value.as_ref()?.default.as_ref()?;
                Some((&flag.id, default))
            });
            let operands = level.command.operands.iter().filter_map(|operand| {
                let default = operand.value.default.as_ref()?;
                Some((&operand.id, default))
            });
            for (id, default) in flags.chain(operands) {
                values
                    .entry(id.clone())
                    .or_insert_with(|| vec![default.into()]);
            }
            let name = level.command.name.clone();
            matches = Some((
                name,
                Box::new(Matches {
                    values,
                    seen: level.seen,
                    command: matches,
                }),
            ));
        }
        *matches.expect("the root is a level").1
    }

    /// The flag of the current command, or a global one of a command above
    /// it, that `matches` picks, with the depth of its command.
    fn find(&self, matches: impl Fn(&Flag) -> bool) -> Option<(usize, &'a Flag)> {
        let deepest = self.levels.len() - 1;
        self.levels
            .iter()
            .enumerate()
            .rev()
            .find_map(|(depth, level)| {
                let command: &'a Command = level.command;
                command
                    .flags
                    .iter()
                    .find(|flag| (depth == deepest || flag.global) && matches(flag))
                    .map(|flag| (depth, flag))
            })
    }

    /// The long names `find` accepts, for suggestions.
    fn longs(&self) -> Vec<&'a str> {
        let deepest = self.levels.len() - 1;
        let mut longs: Vec<&'a str> = self
            .levels
            .iter()
            .enumerate()
            .flat_map(|(depth, level)| {
                let command: &'a Command = level.command;
                command
                    .flags
                    .iter()
                    .filter(move |flag| (depth == deepest || flag.global) && !flag.hidden)
                    .map(|flag| flag.long.as_str())
            })
            .collect();
        if self.top().command.help_flag {
            longs.push("help");
        }
        longs
    }

    /// Whether the next word fills a trailing operand.
    fn trailing_next(&self) -> bool {
        self.top()
            .next_operand(self.escaped)
            .is_some_and(|operand| operand.trailing)
    }

    /// Help when the flag no command defines asks for it and the current
    /// command has a help flag, or the version when it asks for that and
    /// the current command is the root, which prints one.
    fn builtin(&self, help: bool, version: bool) -> Option<Error> {
        if help && self.top().command.help_flag {
            return Some(Error::help(help::help(&self.chain())));
        }
        let root = self.levels[0].command;
        let (text, _) = root
            .version
            .as_ref()
            .filter(|_| version && self.levels.len() == 1)?;
        Some(Error::version(format!("{} {text}\n", root.name)))
    }

    /// `help`, then the subcommands whose help to print.
    fn help_command(&self, args: &mut Args) -> Error {
        let mut chain = self.chain();
        for name in args {
            let current = chain[chain.len() - 1];
            match name.to_str().and_then(|name| current.find_command(name)) {
                Some(sub) => chain.push(sub),
                None => {
                    return Error::invalid(
                        format!("unrecognized subcommand '{}'", name.to_string_lossy()),
                        None,
                        &help::usage(&chain),
                        current.help_flag,
                    )
                }
            }
        }
        Error::help(help::help(&chain))
    }

    fn unknown(&self, arg: String, similar: Option<String>) -> Error {
        let tip = match similar {
            Some(similar) => Some(format!("a similar argument exists: '{similar}'")),
            None if !self.top().command.operands.is_empty() => {
                Some(format!("to pass '{arg}' as a value, use '-- {arg}'"))
            }
            None => None,
        };
        self.invalid(format!("unexpected argument '{arg}' found"), tip)
    }

    fn unexpected_value(&self, flag: &Flag, value: &OsStr) -> Error {
        self.invalid(
            format!(
                "unexpected value '{}' for '{}' found; no more were expected",
                value.to_string_lossy(),
                flag_label(flag)
            ),
            None,
        )
    }

    fn invalid(&self, message: String, tip: Option<String>) -> Error {
        let chain = self.chain();
        Error::invalid(
            message,
            tip,
            &help::usage(&chain),
            self.top().command.help_flag,
        )
    }

    fn chain(&self) -> Vec<&'a Command> {
        self.levels.iter().map(|level| level.command).collect()
    }

    fn top(&self) -> &Level<'a> {
        self.levels.last().expect("the root is a level")
    }

    fn top_mut(&mut self) -> &mut Level<'a> {
        self.levels.last_mut().expect("the root is a level")
    }
}

/// Check `raw` against what `value` accepts; the error names it `label`.
fn check(value: &Value, raw: &OsStr, label: &str) -> Result<(), String> {
    if matches!(value.kind, Kind::Path) {
        return Ok(());
    }
    let Some(text) = raw.to_str() else {
        return Err(format!("invalid UTF-8 was detected in '{label}'"));
    };
    match &value.kind {
        Kind::Text | Kind::Path => Ok(()),
        Kind::Choices(choices) if choices.iter().any(|choice| choice == text) => Ok(()),
        Kind::Choices(choices) => Err(format!(
            "invalid value '{text}' for '{label}'\n  [possible values: {}]",
            choices.join(", ")
        )),
        Kind::Check(check) => {
            check(text).map_err(|error| format!("invalid value '{text}' for '{label}': {error}"))
        }
    }
}

fn os(bytes: &[u8]) -> OsString {
    // SAFETY: callers split encoded bytes right after ASCII or after a whole
    // UTF-8 character, which `from_encoded_bytes_unchecked` allows.
    unsafe { OsStr::from_encoded_bytes_unchecked(bytes) }.to_os_string()
}
