//! A machine that connected to this one by itself, so the agents here can
//! message its sessions. It needs no server that this one could log in to, and
//! decides what may come back over its connection.
//!
//! It runs `smelt control --accept NAME` here and answers over the standard
//! input and output of that. Every smelt here finds it at a socket under `NAME`.
use crate::bridge::{self, Grant};
use crate::host::Place;
use crate::reception::Reception;
use crate::remote::Remote;
use crate::{serve, Host, Program, SessionError};
use std::io;
use std::process::Stdio;
use std::str::FromStr;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::time::timeout;

/// How long to wait for why a connection ended.
const LAST_WORDS: Duration = Duration::from_secs(1);

/// What a machine calls another one. It can be part of an address and of a file
/// name.
#[derive(Clone, Debug)]
pub struct GuestName(String);

impl FromStr for GuestName {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, String> {
        let is_plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
        if name.starts_with(|first: char| first.is_ascii_alphanumeric())
            && name.chars().all(is_plain)
        {
            return Ok(Self(name.to_owned()));
        }
        Err(format!(
            "{name:?} cannot name a machine; use letters, digits, '-', '_' and '.'"
        ))
    }
}

impl std::fmt::Display for GuestName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Lets agents on `with` message the sessions of `host`, which they know as
/// `name`, until the connection ends. Returns why it did. They see which
/// sessions run, and can do nothing else.
pub async fn share(host: Host, with: &Host, name: &GuestName) -> Result<(), SessionError> {
    let program = Program {
        argv: ["smelt", "control", "--accept", &name.0]
            .map(str::to_owned)
            .into(),
        ..Program::default()
    };
    let mut child = with
        .command(program)?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| error.to_string())?;
    let asked = child.stdout.take().expect("piped");
    let answers = child.stdin.take().expect("piped");
    let mut errors = child.stderr.take().expect("piped").take(64 * 1024);
    let served = bridge::serve_only(asked, answers, host, Grant::Messages).await;
    let mut printed = String::new();
    let _ = timeout(LAST_WORDS, errors.read_to_string(&mut printed)).await;
    // The other side knows better why it ended. A smelt says more below its error.
    let mut lines = printed.trim().lines();
    let error = lines.clone().find_map(|line| line.strip_prefix("error: "));
    match error.or(lines.next_back()) {
        Some(error) => Err(error.into()),
        None => Ok(served?),
    }
}

/// Lets every smelt of this machine reach the one that answers on `input` as
/// `name`, until it is gone. Waits for its turn while another one has the name.
pub async fn accept(
    name: &GuestName,
    input: impl AsyncRead + Unpin + Send + 'static,
    output: impl AsyncWrite + Unpin + Send + 'static,
) -> Result<(), SessionError> {
    let machine = Remote::guest(name.to_string(), input, output).await?;
    tokio::select! {
        result = open_to_all(name, &machine) => result.map_err(|error| error.to_string().into()),
        () = machine.lost() => Ok(()),
    }
}

/// Serves `machine` to every smelt here that connects.
async fn open_to_all(name: &GuestName, machine: &Remote) -> io::Result<()> {
    let reception = Reception::open(name).await?;
    loop {
        let (input, output) = reception.next().await?;
        let host = Host(Place::Remote(machine.clone()));
        tokio::spawn(async move {
            let _ = serve(input, output, host).await;
        });
    }
}

#[tokio::test]
async fn a_machine_that_shares_its_sessions_refuses_everything_else() {
    use crate::View;
    let (there, here) = tokio::io::duplex(64 * 1024);
    let (asked, answers) = tokio::io::split(there);
    tokio::spawn(bridge::serve_only(
        asked,
        answers,
        Host::here(),
        Grant::Messages,
    ));
    let (input, output) = tokio::io::split(here);
    let machine = Remote::guest("laptop".into(), input, output).await;
    let host = Host(Place::Remote(machine.unwrap()));
    host.list().await.unwrap();

    let session = host.session("a-session");
    let refused = [
        host.start(Default::default()).await.err(),
        host.saved(None).await.err(),
        host.usage(&Default::default()).await.err(),
        host.host("box").list().await.err(),
        host.watch().changed().await.err(),
        session.status().await.err(),
        session.messages(View::default(), 1, None).await.err(),
        session.submit("hi").await.err(),
        session.stop().await.err(),
        host.host("box").session("a").message("b", "c").await.err(),
    ];
    for (at, error) in refused.into_iter().enumerate() {
        let error = error.map(|error| error.to_string()).unwrap_or_default();
        assert!(error.contains("only lists"), "{at}: {error}");
    }
}
