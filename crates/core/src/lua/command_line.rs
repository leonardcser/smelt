//! Command lines of Lua-declared commands. One [`CommandSpec`] describes a
//! command's arguments, and one parser reads them both for `smelt <name>`
//! and for `/name`, so the two accept the same input and report the same
//! errors.

use smelt_cli::{Command, Flag, Matches};
use std::collections::BTreeMap;

/// A Lua-declared flag of smelt or of one command.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct FlagSpec {
    pub name: String,
    pub kind: FlagKind,
    // Defaults may contain private values from the owner's config.
    #[serde(skip)]
    pub default: FlagValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short: Option<char>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long: Option<String>,
    /// String/Integer flags only. When true, the flag may appear without a
    /// value (`smelt -r` valid alongside `smelt -r abc`); the absent-value
    /// form yields `""` for String and `0` for Integer. Ignored for Boolean.
    pub value_optional: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FlagKind {
    Boolean,
    String,
    Integer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlagValue {
    Boolean(bool),
    String(String),
    Integer(i64),
    None,
}

impl FlagSpec {
    /// The long name, `--long`.
    pub fn long(&self) -> &str {
        self.long.as_deref().unwrap_or(&self.name)
    }

    /// The parser flag of this spec.
    pub fn flag(&self) -> Flag {
        let mut flag = Flag::new(self.name.clone()).long(self.long());
        if let Some(short) = self.short {
            flag = flag.short(short);
        }
        if let Some(desc) = &self.description {
            flag = flag.help(desc.clone());
        }
        let missing = match self.kind {
            FlagKind::Boolean => return flag,
            FlagKind::String => "",
            FlagKind::Integer => "0",
        };
        let name = self.name.to_uppercase();
        let flag = if self.value_optional {
            flag.optional_value(name, missing)
        } else {
            flag.value(name)
        };
        match self.kind {
            FlagKind::Integer => flag.parsed::<i64>(),
            _ => flag,
        }
    }

    /// The parsed value of this flag, or its default when absent.
    pub fn value(&self, matches: &Matches) -> FlagValue {
        let key = self.name.as_str();
        let value = match self.kind {
            FlagKind::Boolean => return FlagValue::Boolean(matches.flag(key)),
            FlagKind::String => matches
                .value(key)
                .map(|value| FlagValue::String(value.to_string())),
            FlagKind::Integer => matches.get::<i64>(key).map(FlagValue::Integer),
        };
        value.unwrap_or_else(|| self.default.clone())
    }

    /// Whether the parser reads `next` as the value of this flag, given as
    /// a whole word without `=value`.
    fn takes(&self, next: Option<&str>) -> bool {
        match self.kind {
            FlagKind::Boolean => false,
            _ if self.value_optional => next.is_some_and(|next| !smelt_cli::is_flag(next)),
            _ => true,
        }
    }

    /// Its usage in a command hint, such as `[--base <BASE>]`.
    fn usage(&self) -> String {
        let long = self.long();
        match self.kind {
            FlagKind::Boolean => format!("[--{long}]"),
            _ if self.value_optional => format!("[--{long}[=<{}>]]", self.name.to_uppercase()),
            _ => format!("[--{long} <{}>]", self.name.to_uppercase()),
        }
    }
}

/// A free argument or the `--` section of a command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Operand {
    /// Its name in usage and help, such as `QUERY`.
    pub name: String,
    pub description: Option<String>,
}

/// The arguments a Lua-declared command reads, such as those of `smelt diff`
/// and `/diff`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandSpec {
    pub name: String,
    pub description: Option<String>,
    /// Its free arguments, such as `QUERY`. Without it the command takes none.
    pub args: Option<Operand>,
    /// Whether the free arguments are one text. A slash command keeps it as
    /// typed, quotes and spacing included, so its flags go first; on the
    /// command line the shell has split it, so the words are joined with
    /// spaces.
    pub raw: bool,
    /// The arguments after `--`, such as `PATH`, kept apart from the free
    /// ones. Without it, arguments after `--` are free ones too.
    pub rest: Option<Operand>,
    pub flags: Vec<FlagSpec>,
}

/// A command's arguments as its spec reads them: the free ones, the value
/// of each flag, absent ones at their defaults, and those after `--`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandArgs {
    pub name: String,
    pub args: Vec<String>,
    pub flags: BTreeMap<String, FlagValue>,
    pub rest: Vec<String>,
}

/// The operand being typed, before the cursor in a slash command.
#[derive(Debug)]
pub(crate) struct Completion {
    pub rest: bool,
    pub start: usize,
    pub query: String,
    pub args: Vec<String>,
}

const ARGS: &str = "args";
const REST: &str = "rest";

impl CommandSpec {
    /// Static argument metadata in the shape of `smelt.cmd.register`'s `spec`.
    pub fn discovery(&self) -> serde_json::Value {
        let mut spec = serde_json::json!({ "raw": self.raw, "flags": self.flags });
        if let Some(description) = &self.description {
            spec["description"] = description.as_str().into();
        }
        for (key, operand) in [("args", &self.args), ("rest", &self.rest)] {
            if let Some(operand) = operand {
                spec[key] = operand.name.as_str().into();
                if let Some(description) = &operand.description {
                    spec[format!("{key}_description")] = description.as_str().into();
                }
            }
        }
        spec
    }

    /// The parser command of this spec, such as the `smelt diff` subcommand.
    pub fn command(&self) -> Command {
        let mut command = Command::new(self.name.clone());
        if let Some(desc) = &self.description {
            command = command.about(desc.clone());
        }
        for flag in &self.flags {
            command = command.flag(flag.flag());
        }
        let operand = |id: &str, operand: &Operand| {
            let arg = smelt_cli::Operand::new(id, operand.name.clone()).multiple();
            match &operand.description {
                Some(help) => arg.help(help.clone()),
                None => arg,
            }
        };
        if let Some(args) = &self.args {
            command = command.operand(operand(ARGS, args));
        }
        if let Some(rest) = &self.rest {
            command = command.operand(operand(REST, rest).last());
        }
        command
    }

    /// Read the matches of [`Self::command`].
    pub fn read(&self, matches: &Matches) -> CommandArgs {
        let mut args = matches.values(ARGS);
        if self.raw && !args.is_empty() {
            args = vec![args.join(" ")];
        }
        CommandArgs {
            name: self.name.clone(),
            args,
            flags: self
                .flags
                .iter()
                .map(|flag| (flag.name.clone(), flag.value(matches)))
                .collect(),
            rest: matches.values(REST),
        }
    }

    /// Read the text a slash command was run with. Words split as a shell
    /// splits them, without expanding anything; quotes and backslashes
    /// escape spaces. A raw spec reads its flags only before the free text.
    pub fn parse(&self, text: &str) -> Result<CommandArgs, String> {
        let (words, raw_start) = if self.raw {
            self.leading_flags(text)?
        } else {
            (split(text)?, None)
        };
        let mut command = self.parse_words(words)?;
        if self.raw {
            command.args = raw_start
                .map(|start| {
                    smelt_text::slice(text, start..text.len())
                        .trim_end()
                        .to_owned()
                })
                .into_iter()
                .collect();
        }
        Ok(command)
    }

    /// Resolve the active operand using the same lexer and flag parser as
    /// submission. Only the unfinished word may have an open quote.
    pub(crate) fn completion(&self, text: &str) -> Option<Completion> {
        if self.raw {
            let (flags, start) = self.leading_flags(text).ok()?;
            self.parse_words(flags).ok()?;
            if start.is_none() && !text.is_empty() && !text.ends_with(char::is_whitespace) {
                return None;
            }
            let start = start.unwrap_or(text.len());
            return Some(Completion {
                rest: false,
                start,
                query: smelt_text::slice(text, start..text.len()).into(),
                args: Vec::new(),
            });
        }

        let mut words = Vec::new();
        let mut start = text.len();
        let mut query = String::new();
        for word in tokens(text) {
            if word.end == text.len() {
                start = word.start;
                query = word.value;
                break;
            }
            words.push(word.value);
        }
        words.push(query.clone());
        let command = self.command().no_help_flag();
        let (id, previous) = command.operand_at_cursor(words)?;
        Some(Completion {
            rest: id == REST,
            start,
            query,
            args: previous.values(ARGS),
        })
    }

    /// Read words split already, as the shell splits `smelt <name> ...`.
    /// Errors are one line, without usage.
    pub fn parse_words(&self, words: Vec<String>) -> Result<CommandArgs, String> {
        let matches = self
            .command()
            .no_help_flag()
            .parse(words)
            .map_err(|error| error.message().to_string())?;
        Ok(self.read(&matches))
    }

    /// Split the flags off the start of `text` from the free text after
    /// them, which `--` may open. The free text is never split into words,
    /// so its quotes need not pair.
    fn leading_flags(&self, text: &str) -> Result<(Vec<String>, Option<usize>), String> {
        let mut flags = Vec::new();
        let mut words = tokens(text).peekable();
        while let Some(token) = words.next() {
            let start = token.start;
            if text.as_bytes()[start] != b'-' {
                return Ok((flags, Some(start)));
            }
            let word = token.finish()?;
            if word == "-" {
                return Ok((flags, Some(start)));
            }
            if word == "--" {
                return Ok((flags, words.next().map(|next| next.start)));
            }
            let next = words
                .peek()
                .map(|v| smelt_text::slice(text, v.start..v.end));
            let takes = self
                .flags
                .iter()
                .find(|flag| match word.strip_prefix("--") {
                    Some(long) => flag.long() == long,
                    None => word.chars().nth(1) == flag.short && word.chars().count() == 2,
                })
                .is_some_and(|flag| flag.takes(next));
            flags.push(word);
            if takes {
                if let Some(value) = words.next() {
                    flags.push(value.finish()?);
                }
            }
        }
        Ok((flags, None))
    }

    /// The hint of a slash command, one label per flag and operand.
    pub fn usage(&self) -> Vec<String> {
        let mut usage: Vec<String> = self.flags.iter().map(FlagSpec::usage).collect();
        if let Some(args) = &self.args {
            usage.push(format!("[{}]", args.name));
        }
        if let Some(rest) = &self.rest {
            usage.push(format!("[-- {}...]", rest.name));
        }
        usage
    }
}

/// Split `text` into words. Single quotes keep everything; double quotes
/// and a backslash outside quotes keep the next character, so a space
/// inside them does not end a word. Nothing else is special.
fn split(text: &str) -> Result<Vec<String>, String> {
    tokens(text).map(Word::finish).collect()
}

fn tokens(text: &str) -> impl Iterator<Item = Word> + '_ {
    let mut at = 0;
    std::iter::from_fn(move || {
        let word = word_at(text, at)?;
        at = word.end;
        Some(word)
    })
}

/// Completion needs the decoded prefix even if a quote is still open.
struct Word {
    start: usize,
    end: usize,
    value: String,
    error: Option<&'static str>,
}

impl Word {
    fn finish(self) -> Result<String, String> {
        match self.error {
            Some(error) => Err(error.into()),
            None => Ok(self.value),
        }
    }
}

/// The first word of `text` at or after byte `from`, as [`split`] reads it.
fn word_at(text: &str, from: usize) -> Option<Word> {
    let start =
        from + smelt_text::slice(text, from..text.len()).find(|ch: char| !ch.is_whitespace())?;
    let mut word = Word {
        start,
        end: text.len(),
        value: String::new(),
        error: None,
    };
    let mut quote = None;
    let mut chars = smelt_text::slice(text, start..text.len()).char_indices();
    while let Some((at, ch)) = chars.next() {
        match (quote, ch) {
            (None, ch) if ch.is_whitespace() => {
                word.end = start + at;
                break;
            }
            (Some(open), _) if ch == open => quote = None,
            (Some('"') | None, '\\') => match chars.next() {
                Some((_, next)) => word.value.push(next),
                None => word.error = Some("trailing escape"),
            },
            (None, '\'' | '"') => quote = Some(ch),
            _ => word.value.push(ch),
        }
    }
    if quote.is_some() && word.error.is_none() {
        word.error = Some("unterminated quote");
    }
    Some(word)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flag(name: &str, short: Option<char>, kind: FlagKind) -> FlagSpec {
        FlagSpec {
            name: name.into(),
            kind,
            default: match kind {
                FlagKind::Boolean => FlagValue::Boolean(false),
                _ => FlagValue::None,
            },
            description: None,
            short,
            long: None,
            value_optional: false,
        }
    }

    fn spec(raw: bool, rest: bool) -> CommandSpec {
        CommandSpec {
            name: "probe".into(),
            args: Some(Operand {
                name: "ARGS".into(),
                description: None,
            }),
            raw,
            rest: rest.then(|| Operand {
                name: "PATH".into(),
                description: None,
            }),
            flags: vec![
                flag("git", Some('g'), FlagKind::Boolean),
                flag("base", Some('b'), FlagKind::String),
                FlagSpec {
                    default: FlagValue::Integer(1),
                    ..flag("count", None, FlagKind::Integer)
                },
            ],
            ..Default::default()
        }
    }

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn words_split_on_spaces_outside_quotes() {
        let words = split(r#" alpha  "two words" 'it''s' a\ b "q\"" '' "#).unwrap();
        assert_eq!(words, ["alpha", "two words", "its", "a b", "q\"", ""]);
        assert_eq!(
            split("unterminated \"").err().unwrap(),
            "unterminated quote"
        );
        assert_eq!(split(r"trailing \").err().unwrap(), "trailing escape");
    }

    #[test]
    fn flags_read_anywhere_and_stop_at_dashes() {
        let spec = spec(false, false);
        let parsed = spec
            .parse(r#"one -g "two words" --base=main -- -b"#)
            .unwrap();
        assert_eq!(parsed.args, strings(&["one", "two words", "-b"]));
        assert_eq!(parsed.flags["git"], FlagValue::Boolean(true));
        assert_eq!(parsed.flags["base"], FlagValue::String("main".into()));
        assert_eq!(parsed.flags["count"], FlagValue::Integer(1));
        let parsed = spec.parse("-b dev --count 3").unwrap();
        assert!(parsed.args.is_empty());
        assert_eq!(parsed.flags["git"], FlagValue::Boolean(false));
        assert_eq!(parsed.flags["base"], FlagValue::String("dev".into()));
        assert_eq!(parsed.flags["count"], FlagValue::Integer(3));
    }

    #[test]
    fn bad_flags_report_one_line_errors() {
        let spec = spec(false, false);
        for (text, error) in [
            ("--regx", "unexpected argument '--regx' found"),
            (
                "--base",
                "a value is required for '--base <BASE>' but none was supplied",
            ),
            (
                "--git=yes",
                "unexpected value 'yes' for '--git' found; no more were expected",
            ),
            (
                "--count x",
                "invalid value 'x' for '--count <COUNT>': invalid digit found in string",
            ),
        ] {
            assert_eq!(spec.parse(text).unwrap_err(), error, "{text}");
        }
    }

    #[test]
    fn raw_machine_operand_is_not_shell_text() {
        let parsed = spec(true, false)
            .parse_words(strings(&["--count", "2", "--", "-it's  \"quoted\" ☀"]))
            .unwrap();
        assert_eq!(parsed.args, strings(&["-it's  \"quoted\" ☀"]));
        assert_eq!(parsed.flags["count"], FlagValue::Integer(2));
    }

    #[test]
    fn raw_text_keeps_what_follows_the_leading_flags() {
        let spec = spec(true, false);
        let parsed = spec.parse(r#" -g  it's  "quoted" -b "#).unwrap();
        assert_eq!(parsed.args, strings(&[r#"it's  "quoted" -b"#]));
        assert_eq!(parsed.flags["git"], FlagValue::Boolean(true));
        let parsed = spec.parse("-b main -- -g").unwrap();
        assert_eq!(parsed.args, strings(&["-g"]));
        assert_eq!(parsed.flags["base"], FlagValue::String("main".into()));
        assert_eq!(parsed.flags["git"], FlagValue::Boolean(false));
        assert!(spec.parse("-g").unwrap().args.is_empty());
        assert_eq!(
            spec.parse("--regx it").unwrap_err(),
            "unexpected argument '--regx' found"
        );
    }

    #[test]
    fn rest_holds_the_words_after_dashes() {
        let spec = spec(false, true);
        let parsed = spec.parse("main..dev -g -- src '*.rs'").unwrap();
        assert_eq!(parsed.args, strings(&["main..dev"]));
        assert_eq!(parsed.rest, strings(&["src", "*.rs"]));
        assert_eq!(parsed.flags["git"], FlagValue::Boolean(true));
    }

    #[test]
    fn completion_tracks_flags_quotes_and_repeated_operands() {
        let raw = spec(true, false);
        let spec = spec(false, true);
        assert!(spec.completion("add --base ma").is_none());
        assert!(spec.completion("--gi").is_none());
        let input = "-b 'two words' add -g \"α b";
        let arg = spec.completion(input).unwrap();
        assert!(!arg.rest);
        assert_eq!(arg.args, ["add"]);
        assert_eq!(arg.query, "α b");
        assert_eq!(smelt_text::slice(input, arg.start..input.len()), "\"α b");
        assert!(spec.parse(input).is_err());
        assert_eq!(spec.completion("add here ").unwrap().args, ["add", "here"]);
        let arg = spec.completion("main -- src/ --file").unwrap();
        assert!(arg.rest);
        assert_eq!(arg.query, "--file");
        let arg = raw.completion("-g -- my file ").unwrap();
        assert_eq!((arg.start, arg.query.as_str()), (6, "my file "));
    }

    #[test]
    fn usage_lists_flags_then_operands() {
        assert_eq!(
            spec(false, true).usage(),
            strings(&[
                "[--git]",
                "[--base <BASE>]",
                "[--count <COUNT>]",
                "[ARGS]",
                "[-- PATH...]"
            ])
        );
    }
}
