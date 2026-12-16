use crate::{Command, ErrorKind, Flag, Matches, Operand};

fn tool() -> Command {
    Command::new("tool")
        .about("Does things")
        .version("1.2.3", "Print the version")
        .exclusive_commands()
        .flag(
            Flag::new("config")
                .value("PATH")
                .path()
                .global()
                .help("Config file"),
        )
        .flag(
            Flag::new("model")
                .short('m')
                .value("MODEL")
                .help("Model to use"),
        )
        .flag(Flag::new("git").short('g').help("Git files only"))
        .flag(Flag::new("regex").short('e'))
        .flag(Flag::new("worktree").short('w').optional_value("NAME", ""))
        .flag(Flag::new("top-k").value("VALUE").parsed::<u32>())
        .flag(
            Flag::new("format")
                .value("FORMAT")
                .choices(&["text", "json"])
                .default_value("text"),
        )
        .flag(Flag::new("set").value("KEY=VALUE").multiple())
        .flag(Flag::new("headless"))
        .flag(Flag::new("prompt-file").value("PATH"))
        .flag(Flag::new("worker").hidden())
        .operand(Operand::new("message", "MESSAGE").help("First message"))
        .conflict("prompt-file", "message")
        .command(
            Command::new("status")
                .about("Print status")
                .flag(Flag::new("pid").value("PID").parsed::<u32>())
                .flag(Flag::new("file"))
                .requires("file", "pid"),
        )
        .command(Command::new("export").command_required().command(
            Command::new("history").operand(Operand::new("session", "SESSION").required()),
        ))
}

fn parse(args: &[&str]) -> Matches {
    tool()
        .parse(args)
        .unwrap_or_else(|error| panic!("{args:?}: {error}"))
}

fn error(args: &[&str]) -> String {
    let error = tool().parse(args).expect_err("an invalid command line");
    assert_eq!(error.kind(), ErrorKind::Invalid, "{args:?}");
    error.message().to_string()
}

#[test]
fn values_read_in_every_spelling() {
    for args in [
        &["--model", "m1"][..],
        &["--model=m1"],
        &["-m", "m1"],
        &["-mm1"],
        &["-m=m1"],
    ] {
        assert_eq!(parse(args).value("model"), Some("m1"), "{args:?}");
    }
    let matches = parse(&["-ge", "hello", "--top-k", "5", "--set", "a=1", "--set=b=2"]);
    assert!(matches.flag("git") && matches.flag("regex") && !matches.flag("headless"));
    assert_eq!(matches.value("message"), Some("hello"));
    assert_eq!(matches.get::<u32>("top-k"), Some(5));
    assert_eq!(matches.values("set"), ["a=1", "b=2"]);
    assert_eq!(matches.value("format"), Some("text"));
    assert_eq!(parse(&["--model", "-"]).value("model"), Some("-"));
}

#[test]
fn explicit_flags_distinguish_switches_empty_values_and_defaults() {
    assert!(parse(&["--", "--git"])
        .into_explicit_flags(&tool())
        .is_empty());
    let flags = parse(&["-g", "-w", "--format=text", "--set=a=1", "--set=a=2"]);
    assert_eq!(
        flags.into_explicit_flags(&tool()),
        [
            ("git".into(), None),
            ("worktree".into(), Some("".into())),
            ("format".into(), Some("text".into())),
            ("set".into(), Some("a=1".into())),
            ("set".into(), Some("a=2".into())),
        ]
    );
}

#[test]
fn optional_values_take_the_next_word_unless_it_is_a_flag() {
    assert_eq!(parse(&["-w"]).value("worktree"), Some(""));
    assert_eq!(parse(&["-w", "--git"]).value("worktree"), Some(""));
    let matches = parse(&["--worktree", "feature"]);
    assert_eq!(matches.value("worktree"), Some("feature"));
    assert_eq!(matches.value("message"), None);
    assert_eq!(parse(&["-wfeature"]).value("worktree"), Some("feature"));
}

#[test]
fn dashes_end_the_flags() {
    assert_eq!(parse(&["--", "--git"]).value("message"), Some("--git"));
    assert_eq!(parse(&["--", "status"]).value("message"), Some("status"));
}

#[test]
fn subcommands_come_first_and_read_global_flags() {
    let matches = parse(&["status", "--pid", "7", "--config", "x"]);
    let (name, status) = matches.command().unwrap();
    assert_eq!(name, "status");
    assert_eq!(status.get::<u32>("pid"), Some(7));
    assert_eq!(matches.path("config"), Some("x".into()));
    assert!(status.value("config").is_none());

    let matches = parse(&["--headless", "status"]);
    assert_eq!(matches.command(), None);
    assert_eq!(matches.value("message"), Some("status"));
    assert_eq!(
        error(&["status", "--headless"]),
        "unexpected argument '--headless' found"
    );
}

#[cfg(unix)]
#[test]
fn paths_keep_bytes_that_are_not_utf8() {
    use std::os::unix::ffi::OsStrExt;

    let path = std::ffi::OsStr::from_bytes(b"prompt-\xff.txt");
    let mut attached = std::ffi::OsString::from("--config=");
    attached.push(path);
    for args in [vec!["--config".into(), path.to_owned()], vec![attached]] {
        let matches = tool().parse(args).unwrap();
        assert_eq!(matches.path("config").unwrap().as_os_str(), path);
    }
    let invalid = tool().parse([std::ffi::OsString::from("--model"), path.to_owned()]);
    assert_eq!(
        invalid.unwrap_err().message(),
        "invalid UTF-8 was detected in '--model <MODEL>'"
    );
}

#[test]
fn invalid_command_lines_name_the_problem() {
    for (args, message) in [
        (&["--modle", "x"][..], "unexpected argument '--modle' found"),
        (&["-x"], "unexpected argument '-x' found"),
        (
            &["--model"],
            "a value is required for '--model <MODEL>' but none was supplied",
        ),
        (
            &["--model", "--git"],
            "a value is required for '--model <MODEL>' but none was supplied",
        ),
        (
            &["--git=yes"],
            "unexpected value 'yes' for '--git' found; no more were expected",
        ),
        (
            &["--top-k", "x"],
            "invalid value 'x' for '--top-k <VALUE>': invalid digit found in string",
        ),
        (
            &["--format=xml"],
            "invalid value 'xml' for '--format <FORMAT>'\n  [possible values: text, json]",
        ),
        (
            &["--git", "--git"],
            "the argument '--git' cannot be used multiple times",
        ),
        (&["one", "two"], "unexpected argument 'two' found"),
        (
            &["hi", "--prompt-file", "p"],
            "the argument '[MESSAGE]' cannot be used with '--prompt-file <PATH>'",
        ),
        (
            &["status", "--file"],
            "the following required arguments were not provided:\n  --pid <PID>",
        ),
        (
            &["export", "history"],
            "the following required arguments were not provided:\n  <SESSION>",
        ),
        (&["export", "histry"], "unrecognized subcommand 'histry'"),
        (
            &["export"],
            "'tool export' requires a subcommand but one was not provided",
        ),
    ] {
        assert_eq!(error(args), message, "{args:?}");
    }
}

#[test]
fn errors_print_a_tip_and_the_usage() {
    let error = tool().parse(["--modle", "x"]).unwrap_err();
    assert_eq!(
        error.to_string(),
        "error: unexpected argument '--modle' found\n\n  \
         tip: a similar argument exists: '--model'\n\n\
         Usage: tool [OPTIONS] [MESSAGE]\n       tool <COMMAND>\n\n\
         For more information, try '--help'.\n"
    );
    let error = tool().parse(["export", "histry"]).unwrap_err();
    assert!(error
        .to_string()
        .contains("tip: a similar subcommand exists: 'history'"));
}

#[test]
fn trailing_operands_take_the_rest_and_last_ones_follow_dashes() {
    let run = Command::new("run")
        .flag(Flag::new("fork").value("N"))
        .operand(Operand::new("target", "TARGET").required())
        .operand(Operand::new("extra", "-flag=value").trailing());
    let matches = run
        .parse(["t", "--fork", "2", "-runs=1", "--fork=3"])
        .unwrap();
    assert_eq!(matches.value("fork"), Some("2"));
    assert_eq!(matches.values("extra"), ["-runs=1", "--fork=3"]);
    let matches = run.parse(["t", "--", "-max_len=9"]).unwrap();
    assert_eq!(matches.values("extra"), ["-max_len=9"]);

    let diff = Command::new("diff")
        .flag(Flag::new("git").short('g'))
        .operand(Operand::new("args", "VIEW").multiple())
        .operand(Operand::new("rest", "PATH").last());
    let matches = diff.parse(["a", "-g", "b", "--", "src", "-g"]).unwrap();
    assert_eq!(matches.values("args"), ["a", "b"]);
    assert_eq!(matches.values("rest"), ["src", "-g"]);
    assert!(matches.flag("git"));
}

#[test]
fn help_and_version_stop_at_the_command_they_follow() {
    let version = tool().parse(["-v", "--bogus"]).unwrap_err();
    assert_eq!(version.kind(), ErrorKind::Version);
    assert_eq!(version.to_string(), "tool 1.2.3\n");
    assert_eq!(error(&["status", "-v"]), "unexpected argument '-v' found");

    for args in [
        &["status", "-h"][..],
        &["help", "status"],
        &["status", "--help"],
    ] {
        let help = tool().parse(args).unwrap_err();
        assert_eq!(help.kind(), ErrorKind::Help);
        assert!(help
            .to_string()
            .starts_with("Print status\n\nUsage: tool status"));
    }
    assert_eq!(
        error(&["--model", "--help"]),
        "a value is required for '--model <MODEL>' but none was supplied"
    );
    let no_help = Command::new("slash").no_help_flag();
    assert_eq!(
        no_help.parse(["--help"]).unwrap_err().message(),
        "unexpected argument '--help' found"
    );
}

#[test]
fn help_lists_commands_operands_and_options() {
    assert_eq!(
        tool().help(),
        "\
Does things

Usage: tool [OPTIONS] [MESSAGE]
       tool <COMMAND>

Commands:
  status  Print status
  export
  help    Print this message or the help of the given subcommand(s)

Arguments:
  [MESSAGE]  First message

Options:
  -v, --version             Print the version
      --config <PATH>       Config file
  -m, --model <MODEL>       Model to use
  -g, --git                 Git files only
  -e, --regex
  -w, --worktree [<NAME>]
      --top-k <VALUE>
      --format <FORMAT>     [default: text] [possible values: text, json]
      --set <KEY=VALUE>
      --headless
      --prompt-file <PATH>
  -h, --help                Print help
"
    );
    let help = tool().parse(["export", "history", "-h"]).unwrap_err();
    assert_eq!(
        help.to_string(),
        "\
Usage: tool export history [OPTIONS] <SESSION>

Arguments:
  <SESSION>

Options:
      --config <PATH>  Config file
  -h, --help           Print help
"
    );
}
