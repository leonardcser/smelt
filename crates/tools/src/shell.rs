//! Shell syntax: a strict parser for plain commands, and checks for the
//! commands the bash tool runs.

use std::iter::Peekable;
use std::str::Chars;

const INTERACTIVE_BINS: &[&str] = &[
    "vim", "nvim", "vi", "nano", "emacs", "pico", "less", "more", "top", "htop", "btop", "nmon",
    "irb", "ghci",
];

const GIT_INTERACTIVE_SUBCMDS: &[&str] = &["rebase", "add", "checkout", "clean", "stash"];

/// One command of a shell line and the operator that ends it.
#[derive(Debug, PartialEq, Eq)]
struct Segment {
    command: String,
    op: Option<&'static str>,
}

/// A here-document announced on the current line; its body starts after the
/// next newline.
struct HereDoc {
    delimiter: String,
    strip_tabs: bool,
}

impl HereDoc {
    /// Reads the delimiter word after `<<`, or `None` for a here-string
    /// (`<<<`) and for a shift inside `$(( ))`.
    fn read(chars: &mut Peekable<Chars>, current: &mut String) -> Option<Self> {
        if let Some(ch) = chars.next_if_eq(&'<') {
            current.push(ch);
            return None;
        }
        if current.matches("((").count() > current.matches("))").count() {
            return None;
        }
        let strip_tabs = chars.next_if_eq(&'-').is_some();
        if strip_tabs {
            current.push('-');
        }
        while let Some(ch) = chars.next_if(|ch| matches!(ch, ' ' | '\t')) {
            current.push(ch);
        }
        let mut delimiter = String::new();
        let mut quote: Option<char> = None;
        while let Some(ch) = chars.next_if(|ch| {
            quote.is_some() || !(ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | '<' | '>'))
        }) {
            current.push(ch);
            match (quote, ch) {
                (Some(open), _) if ch == open => quote = None,
                (None, '\'' | '"') => quote = Some(ch),
                (None, '\\') => {}
                _ => delimiter.push(ch),
            }
        }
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

/// Split a shell line at `;`, `&`, `&&`, `||`, `|`, `|&` and newlines,
/// outside quotes, comments and here-document bodies. Redirections such as
/// `2>&1` and `&>` stay in the command. This is a guard against commands that would
/// hang, not a parser.
fn split(line: &str) -> Vec<Segment> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut here_docs: Vec<HereDoc> = Vec::new();
    let mut chars = line.chars().peekable();
    let mut push = |current: &mut String, op: Option<&'static str>| {
        let command = current.trim();
        if !command.is_empty() || op.is_some() {
            segments.push(Segment {
                command: command.to_string(),
                op,
            });
        }
        current.clear();
    };
    while let Some(ch) = chars.next() {
        if let Some(open) = quote {
            current.push(ch);
            if ch == open {
                quote = None;
            } else if ch == '\\' && open == '"' {
                current.extend(chars.next());
            }
            continue;
        }
        let op = match ch {
            '\'' | '"' => {
                quote = Some(ch);
                None
            }
            '\\' => {
                current.push(ch);
                current.extend(chars.next());
                continue;
            }
            '#' if current.is_empty() || current.ends_with(char::is_whitespace) => {
                while chars.next_if(|ch| *ch != '\n').is_some() {}
                continue;
            }
            '<' if chars.next_if_eq(&'<').is_some() => {
                current.push_str("<<");
                here_docs.extend(HereDoc::read(&mut chars, &mut current));
                continue;
            }
            '\n' => {
                for here_doc in here_docs.drain(..) {
                    here_doc.skip_body(&mut chars);
                }
                Some(";")
            }
            ';' => Some(";"),
            '|' if chars.next_if_eq(&'|').is_some() => Some("||"),
            '|' if chars.next_if_eq(&'&').is_some() => Some("|&"),
            '|' => Some("|"),
            '&' if chars.next_if_eq(&'&').is_some() => Some("&&"),
            '&' if current.ends_with(['>', '<']) || chars.peek() == Some(&'>') => None,
            '&' => Some("&"),
            _ => None,
        };
        match op {
            Some(op) => push(&mut current, Some(op)),
            None => current.push(ch),
        }
    }
    push(&mut current, None);
    segments
}

fn commands(line: &str) -> Vec<String> {
    split(line)
        .into_iter()
        .map(|segment| segment.command)
        .filter(|command| !command.is_empty())
        .collect()
}

/// Words that start shell syntax instead of naming a program.
const RESERVED_WORDS: &[&str] = &[
    "!", "case", "coproc", "do", "done", "elif", "else", "esac", "fi", "for", "function", "if",
    "in", "select", "then", "time", "until", "while",
];

/// A word being read. `quoted` is set once any part is quoted or escaped.
#[derive(Default)]
struct Word {
    text: String,
    quoted: bool,
}

/// The commands read so far by [`parse`].
#[derive(Default)]
struct Commands {
    done: Vec<Vec<String>>,
    argv: Vec<String>,
    word: Option<Word>,
}

impl Commands {
    fn word(&mut self) -> &mut Word {
        self.word.get_or_insert_default()
    }

    /// Ends the current word. `None` when it is a reserved word.
    fn end_word(&mut self) -> Option<()> {
        if let Some(word) = self.word.take() {
            if self.argv.is_empty() && !word.quoted && RESERVED_WORDS.contains(&word.text.as_str())
            {
                return None;
            }
            self.argv.push(word.text);
        }
        Some(())
    }

    /// Ends the current command. `None` when there is none.
    fn end_command(&mut self) -> Option<()> {
        self.end_word()?;
        if self.argv.is_empty() {
            return None;
        }
        self.done.push(std::mem::take(&mut self.argv));
        Some(())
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
}

/// The arguments of every command in `line`, in order, or `None` unless the
/// line is only literal words joined by `|`, `&&`, `||`, `;` and newlines.
///
/// Callers decide from the result whether a command may run, so this accepts
/// only what every common shell reads the same way. Expansions, globs,
/// assignments, redirections other than `2>&1`, background jobs, comments,
/// compound commands and malformed lines are all `None`.
pub fn parse(line: &str) -> Option<Vec<Vec<String>>> {
    let mut commands = Commands::default();
    // An operator that needs a command after it came last.
    let mut dangling = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            ' ' | '\t' => commands.end_word()?,
            '\n' => {
                commands.end_word()?;
                if !commands.argv.is_empty() {
                    commands.end_command()?;
                }
                continue;
            }
            ';' => commands.end_command()?,
            '|' => {
                chars.next_if_eq(&'|');
                commands.end_command()?;
                dangling = true;
                continue;
            }
            '&' => {
                chars.next_if_eq(&'&')?;
                commands.end_command()?;
                dangling = true;
                continue;
            }
            '\'' => {
                let word = commands.word();
                word.quoted = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        '\0' => return None,
                        ch => word.text.push(ch),
                    }
                }
            }
            '"' => {
                let word = commands.word();
                word.quoted = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '$' | '`' | '\0' => return None,
                        '\\' => match chars.next()? {
                            '\n' => {}
                            ch @ ('$' | '`' | '"' | '\\') => word.text.push(ch),
                            '\0' => return None,
                            ch => word.text.extend(['\\', ch]),
                        },
                        ch => word.text.push(ch),
                    }
                }
            }
            '\\' => match chars.next()? {
                '\n' => continue,
                '\0' => return None,
                ch => {
                    let word = commands.word();
                    word.quoted = true;
                    word.text.push(ch);
                }
            },
            '>' if commands
                .word
                .as_ref()
                .is_some_and(|word| !word.quoted && word.text == "2") =>
            {
                chars.next_if_eq(&'&')?;
                chars.next_if_eq(&'1')?;
                if !matches!(chars.peek(), None | Some(' ' | '\t' | '\n' | ';' | '|')) {
                    return None;
                }
                commands.word = None;
            }
            '$' | '`' | '*' | '?' | '[' | ']' | '{' | '}' | '(' | ')' | '<' | '>' => return None,
            // A comment, or an expansion of `=command` in zsh.
            '#' | '=' if commands.word.is_none() => return None,
            '=' if commands.at_assignment() => return None,
            '~' if commands
                .word
                .as_ref()
                .is_none_or(|word| word.text.ends_with(['=', ':'])) =>
            {
                return None
            }
            ch if ch.is_control() => return None,
            ch => commands.word().text.push(ch),
        }
        if commands.word.is_some() {
            dangling = false;
        }
    }
    commands.end_word()?;
    if !commands.argv.is_empty() {
        commands.end_command()?;
    }
    (!dangling && !commands.done.is_empty()).then_some(commands.done)
}

/// A user-facing error when `command` would start an interactive program:
/// an editor, REPL, pager or `git -i`.
pub fn check_interactive(command: &str) -> Option<&'static str> {
    for subcmd in commands(command) {
        let parts: Vec<&str> = subcmd.split_whitespace().collect();
        let bin = match parts.first() {
            Some(b) => *b,
            None => continue,
        };
        let base = bin.rsplit('/').next().unwrap_or(bin);
        if INTERACTIVE_BINS.contains(&base) {
            return Some("interactive commands (editors, REPLs, pagers) cannot run here because they require a terminal; if there is no non-interactive alternative, ask the user to run them");
        }
        if base == "git" {
            let has_interactive_flag = parts.iter().any(|p| *p == "-i" || *p == "--interactive");
            if has_interactive_flag {
                let has_interactive_subcmd =
                    parts.iter().any(|p| GIT_INTERACTIVE_SUBCMDS.contains(p));
                if has_interactive_subcmd {
                    return Some("interactive git commands (rebase -i, add -i, etc.) cannot run here because they require a terminal; if there is no non-interactive alternative, ask the user to run them");
                }
            }
        }
    }
    None
}

/// A user-facing error when `command` uses the `&` background operator.
pub fn check_background_operator(command: &str) -> Option<&'static str> {
    let has = split(command).iter().any(|segment| segment.op == Some("&"));
    if has {
        Some(
            "shell backgrounding (`&`) is not supported in `bash` commands here; remove `&`, set `run_mode` to `background` on the tool call, then use `read_file` with the output path or `stop_process` with the job ID",
        )
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn splits_at_operators_outside_quotes() {
        assert_eq!(
            commands("cd a && echo 'x; y' | grep \"a|b\" || ls; pwd"),
            ["cd a", "echo 'x; y'", "grep \"a|b\"", "ls", "pwd"]
        );
    }

    #[test]
    fn background_operator_is_found_but_redirections_are_not() {
        assert!(check_background_operator("sleep 1 & echo").is_some());
        assert!(check_background_operator("make 2>&1 | tail").is_none());
        assert!(check_background_operator("make &> log && echo ok").is_none());
        assert!(check_background_operator("echo '&'").is_none());
    }

    #[test]
    fn here_document_bodies_are_not_shell_syntax() {
        let script = "cat > a.rs <<'EOF' && echo ok\nfn f(x: &mut u8) {}\nvim; top &\nEOF\nls";
        assert!(check_background_operator(script).is_none());
        assert!(check_interactive(script).is_none());
        assert_eq!(commands(script), ["cat > a.rs <<'EOF'", "echo ok", "ls"]);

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
    }
}
