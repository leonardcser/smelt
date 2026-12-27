use smelt_control::Prompt;

/// Parsed shape of a raw command line typed into the prompt or cmdline.
#[derive(Debug, PartialEq, Eq)]
pub enum ParsedCommand<'a> {
    Empty,
    Shell {
        script: &'a str,
    },
    Slash {
        name: &'a str,
        arg: Option<&'a str>,
    },
    Ex {
        name: &'a str,
        bang: bool,
        arg: Option<&'a str>,
    },
    Bare {
        text: &'a str,
    },
}

fn split_name_arg(body: &str) -> (&str, Option<&str>) {
    let Some((start, separator)) = smelt_buffer::cell_width::grapheme_indices(body)
        .find(|(_, grapheme)| grapheme.chars().all(char::is_whitespace))
    else {
        return (body, None);
    };
    let arg = smelt_buffer::text::trim_whitespace(&body[start + separator.len()..]);
    (&body[..start], (!arg.is_empty()).then_some(arg))
}

/// The command line that a session runs for `prompt`, if it is one. `knows` tells
/// whether the session has a command. A `!` that was pasted is just text, and so
/// is anything with images, which no command takes.
pub fn session_command_line(prompt: &Prompt, knows: impl FnOnce(&str) -> bool) -> Option<&str> {
    let line = smelt_buffer::text::trim_whitespace(&prompt.text);
    let runs = match parse_command_line(line) {
        ParsedCommand::Slash { name, .. } => !name.is_empty() && knows(name),
        ParsedCommand::Shell { .. } => !prompt.pasted,
        _ => false,
    };
    (runs && prompt.images.is_empty()).then_some(line)
}

/// Classify a raw command line without dispatching it. Prompt `/name` runs the
/// prompt-local command surface, `:name` runs the statusline command surface,
/// and `!script` puts the output of a shell script in the transcript. As in
/// Vim, `!` is itself the name of a `:` command, with the script right after it.
/// Statusline `/` and `?` search inputs are handled by the cmdline UI before
/// command parsing.
pub fn parse_command_line(line: &str) -> ParsedCommand<'_> {
    let line = smelt_buffer::text::trim_whitespace(line);
    if line.is_empty() {
        return ParsedCommand::Empty;
    }
    if let Some(rest) = line.strip_prefix('!') {
        return ParsedCommand::Shell {
            script: smelt_buffer::text::trim_start_whitespace(rest),
        };
    }
    if let Some(body) = line.strip_prefix(':') {
        if let Some(rest) = body.strip_prefix('!') {
            let script = smelt_buffer::text::trim_start_whitespace(rest);
            return ParsedCommand::Ex {
                name: "!",
                bang: false,
                arg: (!script.is_empty()).then_some(script),
            };
        }
        let (name, arg) = split_name_arg(body);
        let bang = name.ends_with('!');
        let name = if bang { &name[..name.len() - 1] } else { name };
        return ParsedCommand::Ex { name, bang, arg };
    }
    if let Some(body) = line.strip_prefix('/') {
        let (name, arg) = split_name_arg(body);
        return ParsedCommand::Slash { name, arg };
    }
    ParsedCommand::Bare { text: line }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slash<'a>(name: &'a str, arg: Option<&'a str>) -> ParsedCommand<'a> {
        ParsedCommand::Slash { name, arg }
    }

    fn ex<'a>(name: &'a str, bang: bool, arg: Option<&'a str>) -> ParsedCommand<'a> {
        ParsedCommand::Ex { name, bang, arg }
    }

    fn shell(script: &str) -> ParsedCommand<'_> {
        ParsedCommand::Shell { script }
    }

    #[test]
    fn empty_or_whitespace_lines_parse_as_empty() {
        assert_eq!(parse_command_line(""), ParsedCommand::Empty);
        assert_eq!(parse_command_line("   "), ParsedCommand::Empty);
        assert_eq!(parse_command_line("\n\t  \n"), ParsedCommand::Empty);
    }

    #[test]
    fn shell_escape_parses_script_after_bang() {
        let cases = [
            ("!echo hi", "echo hi"),
            ("!   echo hi", "echo hi"),
            ("  !echo hi  ", "echo hi"),
            ("!", ""),
            // The leading char wins: `!/foo` is a shell escape for `/foo`.
            ("!/foo bar", "/foo bar"),
        ];
        for (line, script) in cases {
            assert_eq!(parse_command_line(line), shell(script), "{line:?}");
        }
    }

    #[test]
    fn slash_splits_name_from_argument() {
        let cases = [
            ("/quit", "quit", None),
            ("/foo   ", "foo", None),
            ("/model claude-haiku", "model", Some("claude-haiku")),
            ("   /foo bar   ", "foo", Some("bar")),
            (
                "/btw first line\nsecond line",
                "btw",
                Some("first line\nsecond line"),
            ),
            // Interior whitespace is preserved; only the name/arg boundary
            // and trailing whitespace are trimmed.
            ("/cmd   a    b  ", "cmd", Some("a    b")),
        ];
        for (line, name, arg) in cases {
            assert_eq!(parse_command_line(line), slash(name, arg), "{line:?}");
        }
    }

    #[test]
    fn command_parser_never_splits_whitespace_graphemes() {
        assert_eq!(
            parse_command_line("/name\u{600}  arg"),
            slash("name\u{600} ", Some("arg"))
        );
        assert_eq!(
            parse_command_line("/name  \u{301}arg"),
            slash("name", Some(" \u{301}arg"))
        );
        assert_eq!(
            parse_command_line(" \u{301}!echo"),
            ParsedCommand::Bare {
                text: " \u{301}!echo"
            }
        );
    }

    #[test]
    fn colon_parses_as_ex_command() {
        assert_eq!(parse_command_line(":quit"), ex("quit", false, None));
        assert_eq!(parse_command_line(":q!"), ex("q", true, None));
        assert_eq!(
            parse_command_line(":model x"),
            ex("model", false, Some("x"))
        );
    }

    #[test]
    fn bare_name_without_a_sigil_parses_as_bare_text() {
        // Without a leading `/` or `:`, the line is plain text headed for
        // the agent - even if its first word matches a registered command.
        assert_eq!(
            parse_command_line("foo bar"),
            ParsedCommand::Bare { text: "foo bar" }
        );
        assert_eq!(
            parse_command_line("foo"),
            ParsedCommand::Bare { text: "foo" }
        );
        assert_eq!(
            parse_command_line("  btw what's up  "),
            ParsedCommand::Bare {
                text: "btw what's up"
            }
        );
    }

    #[test]
    fn ex_bang_takes_the_rest_of_the_line() {
        assert_eq!(
            parse_command_line(":! ls  -a | wc"),
            ex("!", false, Some("ls  -a | wc"))
        );
        assert_eq!(parse_command_line(":!"), ex("!", false, None));
    }
}
