//! A machine that connected to this one by itself, so the agents here can
//! message its sessions. It needs no server that this one could log in to, and
//! decides what may come back over its connection.
//!
//! It runs `smelt control --accept NAME` here and answers over the standard
//! input and output of that. Every smelt here finds it at a socket under `NAME`,
//! and calls it `@NAME`, which no machine that `ssh` knows can be called.
use crate::bridge::{self, Grant};
use crate::host::Place;
use crate::reception::Reception;
use crate::remote::{last_words, Piped, Remote};
use crate::{serve, Host, Program, SessionError};
use std::io;
use std::str::FromStr;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::sleep;

/// How long to wait before connecting again to a machine that sessions are
/// shared with.
const AGAIN: Duration = Duration::from_secs(5);
/// The same where the last login was refused. An SSH server locks out who keeps
/// failing to log in.
const REFUSED: Duration = Duration::from_secs(120);

/// What a machine calls another one that connected to it. It can be part of an
/// address and of a file name.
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

impl GuestName {
    /// The name of the machine in addresses.
    pub fn address(&self) -> String {
        format!("@{}", self.0)
    }

    pub(crate) fn from_address(name: &str) -> Option<Self> {
        name.strip_prefix('@')?.parse().ok()
    }
}

impl std::fmt::Display for GuestName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Does what [`share`] does for ever, and connects again whenever the connection
/// ends. Tells why it did each time the reason changes.
pub async fn keep_sharing(host: Host, with: &Host, name: &GuestName, mut tell: impl FnMut(&str)) {
    let mut told = String::new();
    loop {
        let ended = match share(host.clone(), with, name).await {
            Ok(()) => "the connection ended".to_owned(),
            Err(error) => error.to_string(),
        };
        if ended != told {
            tell(&ended);
        }
        sleep(if is_refused(&ended) { REFUSED } else { AGAIN }).await;
        told = ended;
    }
}

/// Whether `error` is how `ssh` says that the machine lets nobody in, also when
/// it locked them out.
fn is_refused(error: &str) -> bool {
    [
        "Permission denied",
        "Host key verification failed",
        "Too many authentication failures",
        "Connection closed by ",
        "Connection reset by ",
    ]
    .iter()
    .any(|part| error.contains(part))
}

/// Lets agents on `with` message the sessions of `host`, which they know as
/// `@name`, until the connection ends. Returns why it did. They see which
/// sessions run, and can do nothing else.
pub async fn share(host: Host, with: &Host, name: &GuestName) -> Result<(), SessionError> {
    let program = Program {
        argv: ["smelt", "control", "--accept", &name.0]
            .map(str::to_owned)
            .into(),
        ..Program::default()
    };
    let Piped {
        child: _child,
        input,
        output,
        errors,
    } = Piped::spawn(with.command(program)?)?;
    let served = bridge::serve_only(output, input, host, Grant::Messages).await;
    let printed = last_words(errors).await;
    // The other side knows better why it ended. A smelt says more below its error.
    let mut lines = printed.trim().lines();
    let error = lines.clone().find_map(|line| line.strip_prefix("error: "));
    match error.or(lines.next_back()) {
        Some(error) => Err(error.into()),
        None => Ok(served?),
    }
}

/// Lets every smelt of this machine reach the one that answers on `input` as
/// `@name`, until it is gone. Waits for its turn while another one has the name.
pub async fn accept(
    name: &GuestName,
    input: impl AsyncRead + Unpin + Send + 'static,
    output: impl AsyncWrite + Unpin + Send + 'static,
) -> Result<(), SessionError> {
    let machine = Remote::guest(name.address(), input, output).await?;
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
        let host = Host(Place::Remote(machine.clone()), Default::default());
        tokio::spawn(async move {
            let _ = serve(input, output, host).await;
        });
    }
}

#[tokio::test]
async fn a_machine_that_shares_its_sessions_refuses_everything_else() {
    use crate::public_status::{tests::idle, PeerActivity, StatusPublisher};
    use crate::View;
    let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
    let dir = tempfile::tempdir().unwrap();
    environment.set_var("XDG_RUNTIME_DIR", dir.path());
    let mut publisher = StatusPublisher::new().unwrap();
    let mut report = idle();
    report.session.id = "a-session".into();
    report.session.peers.push(PeerActivity {
        id: "private-peer".into(),
        sent: 1,
        ..Default::default()
    });
    publisher.publish(report).unwrap();
    let (there, here) = tokio::io::duplex(64 * 1024);
    let (asked, answers) = tokio::io::split(there);
    tokio::spawn(bridge::serve_only(
        asked,
        answers,
        Host::here(),
        Grant::Messages,
    ));
    let (input, output) = tokio::io::split(here);
    let machine = Remote::guest("@laptop".into(), input, output).await;
    let host = Host(Place::Remote(machine.unwrap()), Default::default());
    let shared = host.list().await.unwrap();
    assert!(shared.sessions[0].report.session.peers.is_empty());
    let local = Host::here().list().await.unwrap();
    assert_eq!(local.sessions[0].report.session.peers[0].id, "private-peer");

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
