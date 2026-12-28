//! Shell syntax: one reader of command lines, for policies that need plain
//! commands and for checks of what the bash tool runs.

use std::iter::Peekable;
use std::str::Chars;

const INTERACTIVE_BINS: &[&str] = &[
    "vim", "nvim", "vi", "nano", "emacs", "pico", "less", "more", "top", "htop", "btop", "nmon",
    "irb", "ghci",
];

const GIT_INTERACTIVE_SUBCMDS: &[&str] = &["rebase", "add", "checkout", "clean", "stash"];

/// Words that start shell syntax instead of naming a program.
const RESERVED_WORDS: &[&str] = &[
    "!", "case", "coproc", "do", "done", "elif", "else", "esac", "fi", "for", "function", "if",
    "in", "select", "then", "time", "until", "while",
];

/// A here-document announced on the current line; its body starts after the
/// next newline.
struct HereDoc {
    delimiter: String,
    strip_tabs: bool,
}

impl HereDoc {
    /// Reads the delimiter word after `<<` into `text` too. `None` without one.
    fn read(chars: &mut Peekable<Chars>, text: &mut String) -> Option<Self> {
        let strip_tabs = chars.next_if_eq(&'-').is_some();
        while chars.next_if(|ch| matches!(ch, ' ' | '\t')).is_some() {}
        let mut delimiter = String::new();
        let mut quote: Option<char> = None;
        while let Some(ch) = chars.next_if(|ch| {
            quote.is_some() || !(ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | '<' | '>'))
        }) {
            match (quote, ch) {
                (Some(open), _) if ch == open => quote = None,
                (None, '\'' | '"') => quote = Some(ch),
                (None, '\\') => {}
                _ => delimiter.push(ch),
            }
        }
        text.push_str(&delimiter);
        (!delimiter.is_empty()).then_some(Self {
            delimiter,
            strip_tabs,
        })
    }

    /// Consumes the body through its closing delimiter line. The body is data
    /// for the command, not shell syntax.
    fn skip_body(&self, chars: &mut Peekable<Chars>) {
        let mut line = String::new();
        while chars.peek().is_some() {
            line.clear();
            line.extend(chars.by_ref().take_while(|ch| *ch != '\n'));
            let text = if self.strip_tabs {
                line.trim_start_matches('\t')
            } else {
                &line
            };
            if text == self.delimiter {
                break;
            }
        }
    }
}

/// A word being read. `quoted` is set once any part is quoted or escaped.
#[derive(Default)]
struct Word {
    text: String,
    quoted: bool,
}

/// What a shell line runs.
///
/// Unless it is `literal`, `commands` is a guess: it splits at operators outside
/// quotes, comments and here-document bodies, and keeps all other syntax as
/// text of the words.
struct Line {
    commands: Vec<Vec<String>>,
    /// Whether a command ends with the `&` background operator.
    background: bool,
    /// Whether the line is only literal words joined by `|`, `&&`, `||`, `;`
    /// and newlines, which every common shell reads the same way.
    literal: bool,
    argv: Vec<String>,
    word: Option<Word>,
}

impl Line {
    fn read(line: &str) -> Self {
        let mut read = Self {
            commands: Vec::new(),
            background: false,
            literal: true,
            argv: Vec::new(),
            word: None,
        };
        read.scan(line);
        read
    }

    fn word(&mut self) -> &mut Word {
        self.word.get_or_insert_default()
    }

    fn end_word(&mut self) {
        if let Some(word) = self.word.take() {
            if self.argv.is_empty() && !word.quoted && RESERVED_WORDS.contains(&word.text.as_str())
            {
                self.literal = false;
            }
            self.argv.push(word.text);
        }
    }

    /// Ends the current command. Returns whether there was one.
    fn end_command(&mut self) -> bool {
        self.end_word();
        if self.argv.is_empty() {
            return false;
        }
        self.commands.push(std::mem::take(&mut self.argv));
        true
    }

    /// Whether `=` here would make the current word a variable assignment.
    fn at_assignment(&self) -> bool {
        self.argv.is_empty()
            && self.word.as_ref().is_some_and(|word| {
                let name = word.text.strip_suffix('+').unwrap_or(&word.text);
                !word.quoted
                    && !name.starts_with(|ch: char| ch.is_ascii_digit())
                    && name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            })
    }

    /// Whether the current command has an open `((`, where `<<` is a shift.
    fn in_arithmetic(&self) -> bool {
        let word = self.word.as_ref().map(|word| &word.text);
        let count = |pattern: &str| {
            let words = self.argv.iter().chain(word);
            words
                .map(|word| word.matches(pattern).count())
                .sum::<usize>()
        };
        count("((") > count("))")
    }

    fn single_quoted(&mut self, chars: &mut Peekable<Chars>) {
        self.word().quoted = true;
        loop {
            match chars.next() {
                Some('\'') => return,
                Some(ch) => {
                    self.literal &= ch != '\0';
                    self.word().text.push(ch);
                }
                None => return self.literal = false,
            }
        }
    }

    fn double_quoted(&mut self, chars: &mut Peekable<Chars>) {
        self.word().quoted = true;
        loop {
            match chars.next() {
                Some('"') => return,
                Some('\\') => match chars.next() {
                    Some('\n') => {}
                    Some(ch @ ('$' | '`' | '"' | '\\')) => self.word().text.push(ch),
                    Some(ch) => {
                        self.literal &= ch != '\0';
                        self.word().text.extend(['\\', ch]);
                    }
                    None => return self.literal = false,
                },
                Some(ch) => {
                    self.literal &= !matches!(ch, '$' | '`' | '\0');
                    self.word().text.push(ch);
                }
                None => return self.literal = false,
            }
        }
    }

    fn scan(&mut self, line: &str) {
        let mut chars = line.chars().peekable();
        let mut here_docs: Vec<HereDoc> = Vec::new();
        // An operator that needs a command after it came last.
        let mut dangling = false;
        // The last character, unless quoted or part of a here-document.
        let mut last = ' ';
        while let Some(ch) = chars.next() {
            let before = std::mem::replace(&mut last, ch);
            match ch {
                ' ' | '\t' => self.end_word(),
                '\n' => {
                    for here_doc in here_docs.drain(..) {
                        here_doc.skip_body(&mut chars);
                    }
                    dangling &= !self.end_command();
                }
                ';' => {
                    self.literal &= self.end_command();
                    dangling = false;
                }
                '|' => {
                    if chars.next_if_eq(&'|').is_none() && chars.next_if_eq(&'&').is_some() {
                        self.literal = false;
                    }
                    self.literal &= self.end_command();
                    dangling = true;
                }
                '&' if chars.next_if_eq(&'&').is_some() => {
                    self.literal &= self.end_command();
                    dangling = true;
                }
                // Part of a redirection, such as `2>&1` or `&>`.
                '&' if matches!(before, '<' | '>') || chars.peek() == Some(&'>') => {
                    self.literal = false;
                    self.word().text.push(ch);
                }
                '&' => {
                    self.literal = false;
                    self.background = true;
                    self.end_command();
                }
                '\'' => self.single_quoted(&mut chars),
                '"' => self.double_quoted(&mut chars),
                '\\' => match chars.next() {
                    Some('\n') => {}
                    Some(ch) => {
                        self.literal &= ch != '\0';
                        let word = self.word();
                        word.quoted = true;
                        word.text.push(ch);
                    }
                    None => self.literal = false,
                },
                '#' if self.word.is_none() => {
                    self.literal = false;
                    while chars.next_if(|ch| *ch != '\n').is_some() {}
                }
                '<' if chars.next_if_eq(&'<').is_some() => {
                    self.literal = false;
                    let shift = self.in_arithmetic();
                    let word = self.word();
                    word.text.push_str("<<");
                    // `<<<` takes a string instead of a document.
                    if chars.next_if_eq(&'<').is_some() {
                        word.text.push('<');
                    } else if !shift {
                        here_docs.extend(HereDoc::read(&mut chars, &mut word.text));
                        last = ' ';
                    }
                }
                '>' if self.ends_stderr_to_stdout(&mut chars) => self.word = None,
                _ => {
                    let special =
                        match ch {
                            '$' | '`' | '*' | '?' | '[' | ']' | '{' | '}' | '(' | ')' | '<'
                            | '>' => true,
                            // An assignment, or an expansion of `=command` in zsh.
                            '=' => self.word.is_none() || self.at_assignment(),
                            '~' => (self.word.as_ref())
                                .is_none_or(|word| word.text.ends_with(['=', ':'])),
                            ch => ch.is_control(),
                        };
                    self.literal &= !special;
                    self.word().text.push(ch);
                }
            }
        }
        dangling &= !self.end_command();
        self.literal &= !dangling && !self.commands.is_empty();
    }

    /// Consumes the rest of a plain `2>&1` whose `>` was just read.
    fn ends_stderr_to_stdout(&self, chars: &mut Peekable<Chars>) -> bool {
        let descriptor = self.word.as_ref();
        if descriptor.is_none_or(|word| word.quoted || word.text != "2") {
            return false;
        }
        let mut ahead = chars.clone();
        let found = ahead.next() == Some('&')
            && ahead.next() == Some('1')
            && matches!(ahead.peek(), None | Some(' ' | '\t' | '\n' | ';' | '|'));
        if found {
            *chars = ahead;
        }
        found
    }
}

/// The arguments of every command in `line`, in order, or `None` unless the
/// line is only literal words joined by `|`, `&&`, `||`, `;` and newlines.
///
/// Callers decide from the result whether a command may run, so this accepts
/// only what every common shell reads the same way. Expansions, globs,
/// assignments, redirections other than `2>&1`, background jobs, comments,
/// compound commands and malformed lines are all `None`.
pub fn parse(line: &str) -> Option<Vec<Vec<String>>> {
    let line = Line::read(line);
    line.literal.then_some(line.commands)
}

/// A user-facing error when `command` would start an interactive program:
/// an editor, REPL, pager or `git -i`.
pub fn check_interactive(command: &str) -> Option<&'static str> {
    for argv in Line::read(command).commands {
        let Some(bin) = argv.first() else { continue };
        let base = bin.rsplit('/').next().unwrap_or(bin);
        if INTERACTIVE_BINS.contains(&base) {
            return Some("interactive commands (editors, REPLs, pagers) cannot run here because they require a terminal; if there is no non-interactive alternative, ask the user to run them");
        }
        let has = |names: &[&str]| argv.iter().any(|arg| names.contains(&arg.as_str()));
        if base == "git" && has(&["-i", "--interactive"]) && has(GIT_INTERACTIVE_SUBCMDS) {
            return Some("interactive git commands (rebase -i, add -i, etc.) cannot run here because they require a terminal; if there is no non-interactive alternative, ask the user to run them");
        }
    }
    None
}

/// A user-facing error when `command` uses the `&` background operator.
pub fn check_background_operator(command: &str) -> Option<&'static str> {
    Line::read(command).background.then_some(
        "shell backgrounding (`&`) is not supported in `bash` commands here; remove `&`, set `run_mode` to `background` on the tool call, then use `read_file` with the output path or `stop_process` with the job ID",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commands(line: &str) -> Vec<String> {
        let commands = Line::read(line).commands;
        commands.iter().map(|argv| argv.join(" ")).collect()
    }

    #[test]
    fn join_quotes_only_arguments_that_need_it() {
        assert_eq!(
            crate::process::shell_join(&["smelt", "--resume", "a b", "it's"]).as_deref(),
            Some("smelt --resume 'a b' \"it's\"")
        );
        assert_eq!(crate::process::shell_join(&["a\0b"]), None);
    }

    #[test]
    fn parse_returns_the_arguments_of_every_command() {
        let cases: &[(&str, &[&[&str]])] = &[
            (
                "set -o pipefail; git log 2>&1 | grep -E 'a|b' | tail -20",
                &[
                    &["set", "-o", "pipefail"],
                    &["git", "log"],
                    &["grep", "-E", "a|b"],
                    &["tail", "-20"],
                ],
            ),
            ("a &&\n b || c;\n\nd;", &[&["a"], &["b"], &["c"], &["d"]]),
            (r#"a 'x'"y"\ z '' "\$\n""#, &[&["a", "xy z", "", r"$\n"]]),
            ("a \\\n b", &[&["a", "b"]]),
            (
                "git show HEAD~2 --format=%h a#b",
                &[&["git", "show", "HEAD~2", "--format=%h", "a#b"]],
            ),
            (
                "'if' x; echo if A=1",
                &[&["if", "x"], &["echo", "if", "A=1"]],
            ),
        ];
        for (line, expected) in cases {
            assert_eq!(
                parse(line).as_deref(),
                Some(*expected)
                    .map(|argvs| {
                        argvs
                            .iter()
                            .map(|argv| argv.iter().map(|arg| arg.to_string()).collect())
                            .collect::<Vec<Vec<String>>>()
                    })
                    .as_deref(),
                "{line:?}"
            );
        }
    }

    #[test]
    fn parse_rejects_everything_but_literal_commands() {
        for line in [
            // Nothing to run, or malformed.
            "",
            " \n",
            ";",
            "a |",
            "a | 2>&1",
            "a &&\n",
            "a ;; b",
            "| a",
            "a | ; b",
            "a 'b",
            "a \"b",
            "a \\",
            // Expansions and globs.
            "a $b",
            "a $(b)",
            "a `b`",
            "a \"$(b)\"",
            "a \"`b`\"",
            "a $'b'",
            "a ~/b",
            "a --b=~/c",
            "a *",
            "a ?",
            "a [b]",
            "a {b,c}",
            "a =b",
            // Redirections and background jobs.
            "a > b",
            "a 2> b",
            "a < b",
            "a <<E\nE",
            "a &> b",
            "a 2>&1b",
            "a 2>&10",
            "a x2>&1",
            "a 2>&1&",
            "a & b",
            "a |& b",
            "2>&1",
            // Assignments, comments and compound commands.
            "A=1 b",
            "A+=1 b",
            "A='1' b",
            "a; A=1",
            "a # b",
            "# a",
            "(a)",
            "{ a; }",
            "! a",
            "if a; then b; fi",
            "a() { b; }",
            "time a",
            // Characters shells do not agree on.
            "a\0b",
            "a '\0'",
            "a\rb",
        ] {
            assert_eq!(parse(line), None, "{line:?}");
        }
    }

    #[test]
    fn parse_inverts_join() {
        let argv = [
            "a b", "it's", "$x", "", "!", "~", "é\n", "\\", "*", "A=1", "\"^",
        ];
        let line = crate::process::shell_join(&argv).unwrap();
        assert_eq!(parse(&line), Some(vec![argv.map(String::from).to_vec()]));
    }

    #[test]
    fn background_operator_is_found_but_redirections_are_not() {
        assert!(check_background_operator("sleep 1 & echo").is_some());
        assert!(check_background_operator("make 2>&1 & echo").is_some());
        assert!(check_background_operator("echo '>'& ls").is_some());
        assert!(check_background_operator("make 2>&1 | tail").is_none());
        assert!(check_background_operator("make 'a'>&2").is_none());
        assert!(check_background_operator("make &> log && echo ok").is_none());
        assert!(check_background_operator("echo '&'").is_none());
    }

    #[test]
    fn here_document_bodies_are_not_shell_syntax() {
        let script = "cat > a.rs <<'EOF' && echo ok\nfn f(x: &mut u8) {}\nvim; top &\nEOF\nls";
        assert!(check_background_operator(script).is_none());
        assert!(check_interactive(script).is_none());
        assert_eq!(commands(script), ["cat > a.rs <<EOF", "echo ok", "ls"]);

        assert!(check_background_operator("cat <<-END\n\ta & b\n\tEND\nsleep 9 &").is_some());
        assert!(check_background_operator("cat <<< 'a' & echo").is_some());
        assert!(check_background_operator("echo $((1 << 2))\nsleep 9 &").is_some());
    }

    #[test]
    fn comments_are_not_shell_syntax() {
        let script = "# don't stop & wait\nmake # build & test; vim\necho a#b $#";
        assert_eq!(commands(script), ["make", "echo a#b $#"]);
        assert!(check_background_operator("# it's slow\nsleep 9 &").is_some());
    }

    #[test]
    fn interactive_programs_are_found_in_any_command() {
        assert!(check_interactive("git status && vim a.txt").is_some());
        assert!(check_interactive("git rebase -i HEAD~2").is_some());
        assert!(check_interactive("echo vim").is_none());
        assert!(check_interactive("echo 'x; vim' | grep \"a|less\"").is_none());
    }
}
