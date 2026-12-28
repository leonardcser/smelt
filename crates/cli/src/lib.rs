//! A small command-line parser. A [`Command`] describes the flags, operands
//! and subcommands a program reads; [`Command::parse`] reads argv into
//! [`Matches`] or an [`Error`] that prints help, the version or a usage error.
//!
//! It reads what users expect from a Unix tool: `--flag value`,
//! `--flag=value`, `-s value`, `-svalue`, bundled switches such as `-ge`,
//! flags before or after operands, and `--` to end the flags.

mod error;
mod help;
mod parse;
#[cfg(test)]
mod tests;

pub use error::{Error, ErrorKind};
pub use parse::{is_flag, Matches};

use std::fmt::Display;
use std::str::FromStr;

/// A program or one of its subcommands.
#[derive(Clone, Debug)]
pub struct Command {
    name: String,
    about: Option<String>,
    version: Option<(String, String)>,
    flags: Vec<Flag>,
    operands: Vec<Operand>,
    commands: Vec<Command>,
    command_required: bool,
    exclusive_commands: bool,
    conflicts: Vec<(String, String)>,
    requires: Vec<(String, String)>,
    help_flag: bool,
}

impl Command {
    /// A command named as users type it. The root's name starts every usage
    /// line, so it may hold several words, such as `cargo xtask fuzz`.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            about: None,
            version: None,
            flags: Vec::new(),
            operands: Vec::new(),
            commands: Vec::new(),
            command_required: false,
            exclusive_commands: false,
            conflicts: Vec::new(),
            requires: Vec::new(),
            help_flag: true,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// One line on what the command does, for help.
    pub fn about(mut self, about: impl Into<String>) -> Self {
        self.about = Some(about.into());
        self
    }

    /// Print `<name> <version>` for `-v`/`--version`, described by `help`.
    pub fn version(mut self, version: impl Into<String>, help: impl Into<String>) -> Self {
        self.version = Some((version.into(), help.into()));
        self
    }

    pub fn flag(mut self, flag: Flag) -> Self {
        self.flags.push(flag);
        self
    }

    /// An operand, filled in the order they are added.
    pub fn operand(mut self, operand: Operand) -> Self {
        self.operands.push(operand);
        self
    }

    pub fn command(mut self, command: Command) -> Self {
        self.commands.push(command);
        self
    }

    /// Reject the command line unless it names a subcommand.
    pub fn command_required(mut self) -> Self {
        self.command_required = true;
        self
    }

    /// Read a word as a subcommand only before any other argument, so after
    /// a flag or an operand the same word is an operand.
    pub fn exclusive_commands(mut self) -> Self {
        self.exclusive_commands = true;
        self
    }

    /// Reject the flags or operands `a` and `b` together.
    pub fn conflict(mut self, a: impl Into<String>, b: impl Into<String>) -> Self {
        self.conflicts.push((a.into(), b.into()));
        self
    }

    /// Reject the flag or operand `a` together with any of `others`.
    pub fn conflicts_with(mut self, a: &str, others: &[&str]) -> Self {
        let pairs = others.iter().map(|b| (a.to_owned(), (*b).to_owned()));
        self.conflicts.extend(pairs);
        self
    }

    /// Reject the flag or operand `a` without `b`.
    pub fn requires(mut self, a: impl Into<String>, b: impl Into<String>) -> Self {
        self.requires.push((a.into(), b.into()));
        self
    }

    /// Read `-h` and `--help` as any other argument.
    pub fn no_help_flag(mut self) -> Self {
        self.help_flag = false;
        self
    }

    /// The subcommand `name`.
    pub fn find_command(&self, name: &str) -> Option<&Command> {
        self.commands.iter().find(|command| command.name == name)
    }

    /// The help of this command, as `--help` prints it.
    pub fn help(&self) -> String {
        help::help(&[self])
    }
}

/// A flag such as `--model <MODEL>` or the switch `--fast`.
#[derive(Clone, Debug)]
pub struct Flag {
    id: String,
    long: String,
    short: Option<char>,
    help: Option<String>,
    value: Option<Value>,
    /// The value of the flag given without one, which makes its value optional.
    missing: Option<String>,
    multiple: bool,
    global: bool,
    hidden: bool,
}

impl Flag {
    /// A switch `--<id>`, read with [`Matches::flag`]. Its value, once it
    /// reads one, is read by `id` too.
    pub fn new(id: impl Into<String>) -> Self {
        let id = id.into();
        Self {
            long: id.clone(),
            id,
            short: None,
            help: None,
            value: None,
            missing: None,
            multiple: false,
            global: false,
            hidden: false,
        }
    }

    /// Spell it `--<long>` instead of `--<id>`.
    pub fn long(mut self, long: impl Into<String>) -> Self {
        self.long = long.into();
        self
    }

    pub fn short(mut self, short: char) -> Self {
        self.short = Some(short);
        self
    }

    pub fn help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }

    /// Read a value, named `name` in help, such as `--model <MODEL>`.
    pub fn value(mut self, name: impl Into<String>) -> Self {
        self.value = Some(Value::new(name));
        self
    }

    /// Read a value when the next argument is not a flag, else `missing`,
    /// such as `--worktree [<NAME>]`. A value may always follow `=`.
    pub fn optional_value(mut self, name: impl Into<String>, missing: impl Into<String>) -> Self {
        self.missing = Some(missing.into());
        self.value(name)
    }

    /// The value when the flag is absent, shown in help.
    pub fn default_value(mut self, value: impl Into<String>) -> Self {
        self.value_mut().default = Some(value.into());
        self
    }

    /// Accept only these values, listed in help.
    pub fn choices(mut self, choices: &[&str]) -> Self {
        self.value_mut().kind = Kind::choices(choices);
        self
    }

    /// Accept only values that parse as `T`, read back with [`Matches::get`].
    pub fn parsed<T: FromStr>(mut self) -> Self
    where
        T::Err: Display,
    {
        self.value_mut().kind = Kind::Check(parses::<T>);
        self
    }

    /// Accept only values `check` accepts; its error explains a rejection.
    pub fn check(mut self, check: fn(&str) -> Result<(), String>) -> Self {
        self.value_mut().kind = Kind::Check(check);
        self
    }

    /// Accept any bytes, such as a path that is not UTF-8, read back with
    /// [`Matches::path`].
    pub fn path(mut self) -> Self {
        self.value_mut().kind = Kind::Path;
        self
    }

    /// Accept the flag more than once. [`Matches::value`] reads the last
    /// value and [`Matches::values`] all of them.
    pub fn multiple(mut self) -> Self {
        self.multiple = true;
        self
    }

    /// Accept the flag after any subcommand too.
    pub fn global(mut self) -> Self {
        self.global = true;
        self
    }

    /// Leave the flag out of help.
    pub fn hidden(mut self) -> Self {
        self.hidden = true;
        self
    }

    fn value_mut(&mut self) -> &mut Value {
        self.value
            .as_mut()
            .expect("a flag reads a value before it describes one")
    }
}

/// A word that is not a flag, such as the `[MESSAGE]` of `smelt`.
#[derive(Clone, Debug)]
pub struct Operand {
    id: String,
    help: Option<String>,
    value: Value,
    required: bool,
    multiple: bool,
    last: bool,
    trailing: bool,
}

impl Operand {
    /// An optional operand read by `id`, named `name` in help.
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            help: None,
            value: Value::new(name),
            required: false,
            multiple: false,
            last: false,
            trailing: false,
        }
    }

    pub fn help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }

    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// Take any number of words.
    pub fn multiple(mut self) -> Self {
        self.multiple = true;
        self
    }

    /// Take only the words after `--`, kept apart from the other operands.
    pub fn last(mut self) -> Self {
        self.last = true;
        self.multiple()
    }

    /// From its first word on, take every argument left, flags included.
    /// That first word may start with `-` when no flag has its name.
    pub fn trailing(mut self) -> Self {
        self.trailing = true;
        self.multiple()
    }

    /// Accept only words that parse as `T`, read back with [`Matches::get`].
    pub fn parsed<T: FromStr>(mut self) -> Self
    where
        T::Err: Display,
    {
        self.value.kind = Kind::Check(parses::<T>);
        self
    }

    /// Accept only words `check` accepts; its error explains a rejection.
    pub fn check(mut self, check: fn(&str) -> Result<(), String>) -> Self {
        self.value.kind = Kind::Check(check);
        self
    }

    /// Accept any bytes, such as a path that is not UTF-8, read back with
    /// [`Matches::path`].
    pub fn path(mut self) -> Self {
        self.value.kind = Kind::Path;
        self
    }
}

/// The value a flag or an operand reads.
#[derive(Clone, Debug)]
struct Value {
    name: String,
    kind: Kind,
    default: Option<String>,
}

impl Value {
    fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            kind: Kind::Text,
            default: None,
        }
    }
}

/// What a value may be.
#[derive(Clone, Debug)]
enum Kind {
    /// Any UTF-8 text.
    Text,
    /// Any bytes.
    Path,
    /// One of these words.
    Choices(Vec<String>),
    /// Text this function accepts.
    Check(fn(&str) -> Result<(), String>),
}

impl Kind {
    fn choices(choices: &[&str]) -> Self {
        Self::Choices(choices.iter().map(|choice| choice.to_string()).collect())
    }
}

fn parses<T: FromStr>(value: &str) -> Result<(), String>
where
    T::Err: Display,
{
    value
        .parse::<T>()
        .map(drop)
        .map_err(|error| error.to_string())
}
