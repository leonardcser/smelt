//! Local control clients run before any user or project Lua is evaluated.
use crate::startup::{prepare_launch, Launch};
use smelt_cli::{Command, Flag, Matches, Operand};
use smelt_control::SessionError;
use smelt_control::{self as control, Client, Decision, GuestName, Host, Role, Start};
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::time::Duration;

const LIVE: &[(&str, &str)] = &[
    (
        "start",
        "Start a session in the background and print its ID, or its answer with --wait",
    ),
    ("list", "List running sessions"),
    ("watch", "Stream inventory or live events as JSON lines"),
    ("get", "Inspect a session or one of its resources"),
    ("last", "Read the latest assistant text"),
    ("restart", "Restart an idle saved session"),
    ("stop", "Stop a saved session, if it is idle"),
    ("run", "Run an exposed command with argument words"),
    ("send", "Queue a literal user prompt"),
    ("wait", "Wait for a submission's result"),
    (
        "withdraw",
        "Withdraw a queued submission or cancel its own turn",
    ),
    (
        "ask",
        "Ask a private side question without advancing the session",
    ),
    ("steer", "Steer the active turn"),
    ("cancel", "Cancel the active turn"),
    (
        "approve",
        "Allow one request; read the signing seed from stdin",
    ),
    ("deny", "Deny one request; read the signing seed from stdin"),
];

/// What `session get` reads.
const RESOURCES: &[&str] = &[
    "models",
    "providers",
    "usage",
    "modes",
    "commands",
    "permissions",
    "requests",
    "submissions",
    "turns",
    "messages",
];

pub fn session_commands(mut parent: Command) -> Command {
    for &(name, about) in LIVE {
        let mut cmd = Command::new(name)
            .about(about)
            .flag(Flag::new("json").help("Print JSON"));
        if !matches!(name, "start" | "list" | "watch") {
            cmd =
                cmd.operand(Operand::new("session", "SESSION").required().help(
                    "Session ID, or 8 or more characters of it, as HOST/ID on another machine",
                ));
        } else {
            cmd = cmd.flag(
                Flag::new("host")
                    .value("DESTINATION")
                    .help("Use another machine, reached with ssh"),
            );
        }
        if matches!(name, "send" | "ask" | "steer") {
            cmd = cmd.operand(
                Operand::new("text", "TEXT")
                    .required()
                    .help("Literal text, or - for stdin"),
            );
        }
        cmd = match name {
            "start" => cmd
                .operand(Operand::new("task", "TASK").help("Its first prompt, or - for stdin"))
                .flag(Flag::new("wait").help(
                    "Print the answer to TASK instead; the session ends soon after, unless --idle-exit says when",
                ))
                .flag(
                    Flag::new("key")
                        .value("KEY")
                        .help("Retry key: starting again with it continues the same session, and sends TASK once"),
                )
                .conflict("key", "resume")
                .flag(
                    Flag::new("resume")
                        .value("SESSION")
                        .help("Continue this session in its directory, unless it already runs"),
                )
                .flag(Flag::new("model").value("MODEL").help("Model key from `smelt models`"))
                .flag(Flag::new("mode").value("MODE").help("Agent mode"))
                .flag(
                    Flag::new("reasoning-effort")
                        .value("EFFORT")
                        .help("Reasoning effort (see `smelt models --json`)"),
                )
                .flag(
                    Flag::new("idle-exit")
                        .value("SECONDS")
                        .parsed::<std::num::NonZeroU64>()
                        .help("Exit after this long without work and without a window"),
                )
                .flag(
                    Flag::new("approver")
                        .value("KEY")
                        .help("Public key that signs approvals"),
                )
                .flag(Flag::new("unattended").help(
                    "Deny calls that need approval instead of waiting for someone to answer",
                )),
            "run" => cmd.operand(
                Operand::new("command", "COMMAND")
                    .required()
                    .trailing()
                    .help("Command name followed by arguments, e.g. reasoning high"),
            ),
            "watch" => cmd
                .operand(Operand::new("session", "SESSION").help("Watch one session"))
                .flag(Flag::new("events").help("Stream live turn events for SESSION")),
            "send" => cmd
                .flag(Flag::new("wait").help("Wait for this turn's answer"))
                .flag(
                    Flag::new("key")
                        .value("KEY")
                        .help("Retry key: the same key and text are sent once"),
                ),
            "stop" => cmd.flag(
                Flag::new("now").help("End what it still runs, and drop unsent text"),
            ),
            "steer" | "cancel" => cmd.flag(
                Flag::new("turn")
                    .value("ID")
                    .parsed::<u64>()
                    .help("Only act on this turn"),
            ),
            "wait" | "withdraw" => cmd.operand(Operand::new("submission", "SUBMISSION").required()),
            "get" => cmd
                .operand(Operand::new("resource", "RESOURCE").help(RESOURCES.join(", ")))
                .operand(Operand::new("id", "ID").help("One submission or turn ID"))
                .flag(
                    Flag::new("after")
                        .value("TURN")
                        .parsed::<u64>()
                        .help("List turns finished after this turn ID"),
                )
                .flag(
                    Flag::new("limit")
                        .value("N")
                        .parsed::<usize>()
                        .help("Limit the number of finished turns"),
                )
                .flag(
                    Flag::new("refresh")
                        .value("PROVIDER")
                        .help("Refresh managed usage from this provider"),
                )
                .flag(
                    Flag::new("before")
                        .value("CURSOR")
                        .help("Page back from a messages cursor"),
                )
                .flag(
                    Flag::new("view")
                        .value("VIEW")
                        .choices(&["display", "content", "full"])
                        .help("How much of each message to return"),
                )
                .flag(Flag::new("last").value("N").parsed::<usize>().help(format!(
                    "Return up to N recent messages (1-200, default {})",
                    control::default_message_limit()
                ))),
            "approve" | "deny" => cmd.operand(
                Operand::new("request", "REQUEST")
                    .required()
                    .help("Pending request ID"),
            ),
            _ => cmd,
        };
        parent = parent.command(cmd);
    }
    parent
}

pub fn command() -> Command {
    Command::new("control")
        .about("Control live sessions over JSON-RPC")
        .flag(Flag::new("stdio").help("Serve newline-delimited JSON-RPC on stdin and stdout"))
        .flag(
            Flag::new("public-key")
                .help("Derive the public approval key from a hex Ed25519 seed on stdin"),
        )
        .flag(
            Flag::new("share")
                .value("DESTINATION")
                .help("Let agents on another machine, reached with ssh, message the sessions here"),
        )
        .flag(
            Flag::new("as")
                .value("NAME")
                .parsed::<GuestName>()
                .help("What that machine calls this one"),
        )
        .flag(
            Flag::new("accept")
                .value("NAME")
                .parsed::<GuestName>()
                .help("Serve the machine on stdin and stdout, which shares its sessions, as NAME")
                .hidden(),
        )
        .requires("share", "as")
        .requires("as", "share")
        .conflict("stdio", "public-key")
        .conflict("stdio", "share")
        .conflict("stdio", "accept")
        .conflict("public-key", "share")
        .conflict("public-key", "accept")
        .conflict("share", "accept")
}

pub fn try_run(runtime: &tokio::runtime::Runtime, exe: Option<&Path>) -> bool {
    // Only the command parser knows where forwarded arguments begin.
    let mut argv = std::env::args_os().skip(1);
    let Some(name) = crate::startup::next_cli_arg(&mut argv) else {
        return false;
    };
    if name != "control" && name != "session" {
        return false;
    }
    let Ok(matches) = crate::cli::command().parse(std::iter::once(name).chain(argv)) else {
        // The full parser also knows user-defined commands and flags.
        return false;
    };
    let (name, args) = match matches.command() {
        Some(("session", args)) => match args.command() {
            Some((name, args)) if LIVE.iter().any(|(verb, _)| name == *verb) => (name, args),
            _ => return false,
        },
        Some(command @ ("control", _)) => command,
        _ => return false,
    };
    if let Err(error) = runtime.block_on(run(name, args, exe)) {
        if args.flag("json") {
            eprintln!(
                "{}",
                serde_json::json!({"message":error.to_string(), "data":error.details()})
            );
        } else {
            eprintln!("error: {error}");
        }
        std::process::exit(1);
    }
    true
}

fn prompt(text: String) -> Result<String, String> {
    if text == "-" {
        stdin()
    } else {
        Ok(text)
    }
}

/// How long a session without a caller that knows its ID stays, in case the
/// machine is too busy to give it its task at once.
const IDLE_AFTER_ANSWER: u64 = 60;

fn seed() -> Result<String, String> {
    if std::io::stdin().is_terminal() {
        return Err("pipe the signing seed on stdin, not via a terminal".into());
    }
    stdin()
}

fn stdin() -> Result<String, String> {
    use std::io::Read;
    let mut contents = String::new();
    std::io::stdin()
        .take(65537)
        .read_to_string(&mut contents)
        .map_err(|e| e.to_string())?;
    Ok(contents)
}

fn output(text: &str) -> Result<(), SessionError> {
    match std::io::stdout().lock().write_all(text.as_bytes()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => std::process::exit(0),
        Err(error) => Err(error.to_string().into()),
    }
}

fn line(text: &str) -> Result<(), SessionError> {
    if std::io::stdout().is_terminal() {
        output(&text.replace(|c: char| c.is_control() && !matches!(c, '\n' | '\t'), "�"))?;
    } else {
        output(text)?;
    }
    if !text.ends_with('\n') {
        output("\n")?;
    }
    Ok(())
}

fn json_line(value: &impl serde::Serialize) -> Result<(), SessionError> {
    line(&serde_json::to_string(value).map_err(|e| e.to_string())?)
}

/// Applies `-C` and reads which config sessions should load.
fn launch() -> Launch {
    prepare_launch(std::env::args_os(), smelt_paths::process_cwd())
}

/// How long to wait before connecting again to a machine that sessions are
/// shared with.
const SHARE_AGAIN: Duration = Duration::from_secs(5);

/// Lets agents on the machine `with` message the sessions here, until killed.
async fn share(with: &str, name: &GuestName) -> Result<(), SessionError> {
    let here = Host::here();
    let machine = here.host(with);
    eprintln!("agents on {with} can message the sessions here, as {name}/<id>");
    let mut told = String::new();
    loop {
        let ended = control::share(here.clone(), &machine, name).await;
        let ended = ended.map_or_else(
            |error| error.to_string(),
            |()| "the connection ended".into(),
        );
        if ended != told {
            eprintln!("{with}: {ended}; trying again");
            told = ended;
        }
        tokio::time::sleep(SHARE_AGAIN).await;
    }
}

/// Prints the sessions of `host` each time one changes, or the events of one.
async fn watch(host: Host, args: &Matches) -> Result<(), SessionError> {
    let client = match args.value("session") {
        Some(session) => Some(host.find(session).await?),
        None => None,
    };
    if args.flag("events") {
        let mut events = client
            .ok_or("--events requires a session")?
            .events()
            .await?;
        while let Some(event) = events.next().await? {
            json_line(&event)?;
        }
        return Ok(());
    }
    let host = client.as_ref().map_or(&host, Client::host).clone();
    let mut inventory = client.as_ref().map_or_else(|| host.watch(), Client::watch);
    loop {
        let mut current = inventory.changed().await?.clone();
        for status in &mut current.sessions {
            status.report.session.id = host.address(&status.report.session.id);
        }
        json_line(&current)?;
        if client.is_some() && current.sessions.is_empty() {
            return Ok(());
        }
    }
}

/// Returns once the program that reads standard output is gone. A command
/// that rarely prints would otherwise outlive it.
#[cfg(unix)]
async fn reader_gone() {
    loop {
        let mut output = libc::pollfd {
            fd: libc::STDOUT_FILENO,
            events: 0,
            revents: 0,
        };
        // SAFETY: `output` is one valid `pollfd`, and the call never waits.
        if unsafe { libc::poll(&mut output, 1, 0) } > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(not(unix))]
async fn reader_gone() {
    std::future::pending().await
}

async fn run(name: &str, args: &Matches, exe: Option<&Path>) -> Result<(), SessionError> {
    let json = args.flag("json");
    // Only starting needs the launch flags. Others may be arguments of `run`.
    let here = || smelt_core::sessions::here(&smelt_paths::state_dir(), None, Vec::new());
    match name {
        "control" if args.flag("stdio") => {
            let (input, output) = (tokio::io::stdin(), tokio::io::stdout());
            return Ok(control::serve(input, output, launch().host(exe)).await?);
        }
        "control" if args.flag("public-key") => {
            return line(&control::public_key(&seed()?)?);
        }
        "control" if args.flag("accept") => {
            let name = args.get("accept").expect("it has a value");
            control::accept(&name, tokio::io::stdin(), tokio::io::stdout()).await?;
            // The runtime would wait for a read of standard input that never ends.
            std::process::exit(0);
        }
        "control" if args.flag("share") => {
            let with = args.value("share").expect("it has a value");
            return share(with, &args.get("as").expect("required flag")).await;
        }
        "control" => return Err("specify --stdio, --share or --public-key".into()),
        "start" => {
            let wait = args.flag("wait");
            let task = args.value("task").map(str::to_owned).map(prompt);
            if wait && task.is_none() {
                return Err("--wait needs a TASK".into());
            }
            let launch = launch();
            let host = args.value("host").map(str::to_owned);
            let resume = args.value("resume");
            let away = host.is_some() || resume.is_some_and(|session| session.contains('/'));
            let start = Start {
                task: task.transpose()?,
                host,
                key: args.value("key").map(str::to_owned),
                started_by: std::env::var(protocol::event::CONTROL_SESSION_ENV).ok(),
                resume: resume.map(str::to_owned),
                model: args.value("model").map(str::to_owned),
                mode: args.value("mode").map(str::to_owned),
                reasoning: args.value("reasoning-effort").map(str::to_owned),
                unattended: args.flag("unattended"),
                approver: args.value("approver").map(str::to_owned),
                idle_exit: args.get("idle-exit").or(wait.then_some(IDLE_AFTER_ANSWER)),
                // Here the global `-C` and `--lua` already apply.
                cwd: launch.host_cwd.clone().filter(|_| away),
                lua: Some(launch.lua.join("\n")).filter(|lua| away && !lua.is_empty()),
            };
            let host = Host::door().unwrap_or_else(|| launch.host(exe));
            let started = host.start(start).await?;
            let address = started.session.address();
            if !wait {
                return if json {
                    json_line(&control::wire::Started::from(started))
                } else {
                    line(&address)
                };
            }
            let task = started.task.ok_or("the session took no task")?;
            let answer = task.wait().await?;
            if !json {
                return print_answer(answer);
            }
            let mut fields = serde_json::json!(answer);
            fields["session"] = address.into();
            return json_line(&fields);
        }
        "list" => {
            let host = machine(here(), args);
            let mut inventory = host.list().await?;
            for status in &mut inventory.sessions {
                status.report.session.id = host.address(&status.report.session.id);
            }
            if json {
                return json_line(&inventory);
            }
            crate::status::warn(&inventory.incompatible);
            if inventory.sessions.is_empty() {
                if std::io::stdout().is_terminal() {
                    line("no running sessions found")?;
                }
            } else {
                let mut rows = serde_json::json!(inventory.sessions);
                for (row, status) in rows
                    .as_array_mut()
                    .into_iter()
                    .flatten()
                    .zip(&inventory.sessions)
                {
                    let on = status.report.control.is_some();
                    row["control"] = if on { "on" } else { "off" }.into();
                }
                output(&crate::status::format_table(
                    &rows,
                    [
                        ("SESSION", "/session/id"),
                        ("STATE", "/state"),
                        ("CONTROL", "/control"),
                        ("CWD", "/workspace/cwd"),
                        ("TITLE", "/session/title"),
                    ],
                ))?;
            }
            return Ok(());
        }
        "watch" => {
            return tokio::select! {
                watched = watch(machine(here(), args), args) => watched,
                () = reader_gone() => Ok(()),
            };
        }
        _ => {}
    }

    let required = |key| args.value(key).expect("required operand");
    let host = Host::door().unwrap_or_else(here);
    let mut client = host.find(required("session")).await?;
    if let Ok(caller) = std::env::var(protocol::event::CONTROL_SESSION_ENV) {
        client = client.from_session(caller);
    }
    if name == "get" {
        return get(client, args).await;
    }
    let turn = || async {
        if let Some(turn) = args.get::<u64>("turn") {
            return Ok::<_, SessionError>(turn);
        }
        client
            .status()
            .await?
            .report
            .activity
            .turn
            .ok_or_else(|| smelt_control::SessionError::from("no active turn"))
    };
    let text = || prompt(required("text").to_owned());
    match name {
        "last" => {
            let answer = client.last().await?;
            if json {
                json_line(&answer)?;
            } else if let Some(text) = answer {
                line(&text)?;
            }
        }
        "ask" => {
            let answer = client.ask(text()?).await?;
            if json {
                json_line(&answer)?;
            } else {
                line(&answer)?;
            }
        }
        "send" if !args.flag("wait") => {
            let key = args.value("key");
            let receipt = match key {
                Some(key) => client.submit_keyed(text()?, key).await?,
                None => client.submit(text()?).await?,
            };
            let ack = receipt.acknowledgement();
            if json {
                json_line(ack)?;
            } else {
                line(ack.submission.as_str())?;
            }
        }
        "send" | "wait" => {
            let answer = match args.value("key") {
                Some(key) => client.submit_keyed(text()?, key).await?.wait().await?,
                None if name == "send" => client.send(text()?).await?,
                None => client.wait(required("submission")).await?,
            };
            if json {
                json_line(&answer)?;
            } else {
                print_answer(answer)?;
            }
        }
        _ => {
            let decision = match name {
                "run" => {
                    let mut words = args.values("command").into_iter();
                    client
                        .run(words.next().expect("required command"), words.collect())
                        .await?
                }
                "stop" if args.flag("now") => client.stop_now().await?,
                "stop" => client.stop().await?,
                "restart" => client.restart().await?,
                "withdraw" => client.withdraw(required("submission")).await?,
                "steer" => client.steer(turn().await?, text()?).await?,
                "cancel" => client.cancel(turn().await?).await?,
                "approve" | "deny" => {
                    let seed = seed()?;
                    let requests = client.requests().await?;
                    let request = requests
                        .iter()
                        .find(|request| request.id() == required("request"))
                        .ok_or("request is no longer pending")?;
                    let allow = name == "approve";
                    let signature = control::sign(&seed, client.session(), request, allow)?;
                    client.answer(request.id(), allow, signature).await?
                }
                _ => unreachable!("registered local command"),
            };
            if !json && matches!(decision, Decision::Accepted { accepted: true }) {
                line("accepted")?;
            } else {
                json_line(&decision)?;
            }
        }
    }
    Ok(())
}

/// The machine that `--host` names, or this one.
fn machine(here: Host, args: &Matches) -> Host {
    args.value("host")
        .map_or(here.clone(), |name| here.host(name))
}

fn print_answer(answer: control::TurnAnswer) -> Result<(), SessionError> {
    if answer.text_omitted {
        let turn = answer.turn;
        return line(&format!(
            "Turn {turn} completed; a rewind removed its answer"
        ));
    }
    answer.text.map_or(Ok(()), |text| line(&text))
}

async fn get(client: Client, args: &Matches) -> Result<(), SessionError> {
    let json = args.flag("json");
    let resource = args.value("resource").unwrap_or("");
    if !resource.is_empty() && !RESOURCES.contains(&resource) {
        return Err(format!("unknown resource '{resource}'; see smelt session get --help").into());
    }
    if resource != "messages"
        && ["last", "before", "view"]
            .iter()
            .any(|flag| args.flag(flag))
    {
        return Err("--last, --before and --view require messages".into());
    }
    if resource != "usage" && args.flag("refresh") {
        return Err("--refresh requires usage".into());
    }
    let id = args.value("id");
    if !matches!(resource, "submissions" | "turns") && id.is_some() {
        return Err("only submissions and turns take an ID".into());
    }
    if (args.flag("after") || args.flag("limit")) && (resource != "turns" || id.is_some()) {
        return Err("--after and --limit require turns without an ID".into());
    }
    let record = |value: serde_json::Value| {
        if json {
            json_line(&value)
        } else {
            line(&crate::status::fields(&value))
        }
    };
    use serde_json::json;
    match resource {
        "" => return record(json!(client.status().await?)),
        "permissions" => return record(json!(client.permissions().await?)),
        "usage" => {
            return record(json!(
                client
                    .usage(args.value("refresh").map(str::to_owned))
                    .await?
            ))
        }
        "models" => {
            return table(
                json,
                &client.models().await?,
                [
                    ("MODEL", "/key"),
                    ("CONTEXT", "/capabilities/context_window"),
                    ("INPUT $/M", "/pricing/input"),
                    ("OUTPUT $/M", "/pricing/output"),
                ],
            )
        }
        "providers" => {
            return table(
                json,
                &client.providers().await?,
                [
                    ("PROVIDER", "/name"),
                    ("TYPE", "/provider_type"),
                    ("AUTH", "/authenticated"),
                    ("PLAN", "/plan"),
                ],
            )
        }
        "modes" => {
            return table(
                json,
                &client.modes().await?,
                [
                    ("MODE", "/name"),
                    ("ACCESS", "/access"),
                    ("ABOVE", "/above"),
                ],
            )
        }
        "requests" => return json_line(&client.requests().await?),
        "turns" => {
            if let Some(id) = id {
                let turn = id
                    .parse::<u64>()
                    .map_err(|_| "expected a numeric turn ID")?;
                return record(json!(client.turn(turn).await?));
            }
            let after = args.get::<u64>("after").unwrap_or_default();
            let limit = args
                .get::<usize>("limit")
                .unwrap_or_else(control::default_turn_limit);
            let page = client.turns(after, limit).await?;
            if json {
                return json_line(&page);
            }
            if let Some(expired) = page.expired_through.filter(|id| *id > after) {
                line(&format!("Earlier turns expired through {expired}"))?;
            }
            table(
                false,
                &page.turns,
                [
                    ("TURN", "/turn"),
                    ("OUTCOME", "/outcome"),
                    ("FINISHED (MS)", "/finished_at_ms"),
                ],
            )?;
            if page.more {
                if let Some(last) = page.turns.last() {
                    line(&format!("More turns: --after {}", last.turn))?;
                }
            }
            return Ok(());
        }
        "submissions" => {
            if let Some(id) = id {
                return record(json!(client.submission(id).await?));
            } else {
                return table(
                    json,
                    &client.submissions().await?,
                    [
                        ("SUBMISSION", "/submission"),
                        ("KEY", "/key"),
                        ("STATE", "/state"),
                        ("TURN", "/turn"),
                        ("FROM", "/from"),
                    ],
                );
            }
        }
        "commands" => {
            let rows = client.commands().await?;
            if json {
                return json_line(&rows);
            }
            for row in rows {
                let mut usage = row.name;
                for hint in row.args {
                    usage.push(' ');
                    usage.push_str(&hint);
                }
                if let Some(desc) = row.desc {
                    usage.push_str("  ");
                    usage.push_str(&desc);
                }
                line(&usage)?;
            }
        }
        "messages" => {
            let page = client
                .messages(
                    args.get("view").unwrap_or_default(),
                    args.get("last")
                        .unwrap_or_else(control::default_message_limit),
                    args.value("before").map(str::to_owned),
                )
                .await?;
            if json {
                return json_line(&page);
            }
            for row in page.rows {
                output(match row.role {
                    Role::User => "user: ",
                    Role::Assistant => "assistant: ",
                    Role::Tool => "tool: ",
                })?;
                line(&row.text)?;
            }
            if page.skipped {
                eprintln!("skipped oversized history item");
            }
        }
        _ => unreachable!("missing renderer for {resource}"),
    }
    Ok(())
}

fn table<const N: usize>(
    json: bool,
    rows: &[impl serde::Serialize],
    columns: [(&str, &str); N],
) -> Result<(), SessionError> {
    if json {
        return json_line(&rows);
    }
    if rows.is_empty() {
        return Ok(());
    }
    output(&crate::status::format_table(
        &serde_json::json!(rows),
        columns,
    ))
}
