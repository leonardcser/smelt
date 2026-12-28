//! Real programs, watched and typed into by processes that do not show them.
#![cfg(unix)]

use std::future::Future;
use std::io::{self, ErrorKind};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use smelt_pty::remote::{self, Lagged};
use smelt_pty::{Command, Event, Exit, Terminal};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// Run a shell script on a screen of 20 columns and 5 rows. Returns once it
/// wrote "ready".
async fn sh(script: &str) -> Arc<Terminal> {
    let command = Command {
        program: "sh".into(),
        args: vec!["-c".into(), script.into()],
        ..Command::default()
    };
    let changed = Arc::new(Notify::new());
    let notify = Arc::clone(&changed);
    let terminal = Terminal::spawn(command, move |event| {
        if event == Event::Changed {
            notify.notify_one();
        }
    });
    terminal.resize(20, 5);
    soon(async {
        while !terminal.snapshot().text().contains("ready") {
            changed.notified().await;
            // Painting asks for the next event.
            let mut grid = smelt_term::grid::Grid::new(20, 5);
            terminal.paint(&mut grid.as_mut_slice(), Default::default(), None);
        }
    })
    .await;
    Arc::new(terminal)
}

fn connect(terminal: &Arc<Terminal>) -> DuplexStream {
    let (here, there) = tokio::io::duplex(4096);
    let terminal = Arc::clone(terminal);
    tokio::spawn(async move { terminal.serve(there).await });
    here
}

async fn soon<T>(future: impl Future<Output = T>) -> T {
    timeout(smelt_test_support::wait::WATCHDOG, future)
        .await
        .expect("it happens")
}

/// Tells when it is flushed.
struct Output {
    writer: DuplexStream,
    flushed: Arc<Notify>,
}

impl AsyncWrite for Output {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.writer).poll_write(cx, bytes)
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.flushed.notify_one();
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}

/// Returns once it follows. The reader gets the output, of which `room` bytes
/// wait for it.
async fn follow(
    terminal: &Arc<Terminal>,
    room: usize,
) -> (JoinHandle<io::Result<Exit>>, DuplexStream) {
    let (writer, reader) = tokio::io::duplex(room);
    let flushed = Arc::new(Notify::new());
    let output = Output {
        writer,
        flushed: Arc::clone(&flushed),
    };
    let follow = tokio::spawn(remote::follow(connect(terminal), output));
    soon(flushed.notified()).await;
    (follow, reader)
}

#[tokio::test]
async fn snapshot_shows_the_screen_and_changes_nothing() {
    let terminal = sh("printf 'old\\nready\\033[1;1Hx'; read a").await;
    let snapshot = soon(remote::snapshot(connect(&terminal))).await.unwrap();
    assert_eq!(snapshot, terminal.snapshot());
    assert_eq!(snapshot.lines.len(), 5);
    assert_eq!(snapshot.lines[0].text, "xld");
}

#[tokio::test]
async fn waiting_tells_how_a_program_ends_or_ended() {
    let terminal = sh("stty -echo; printf ready; read a; exit 3").await;
    let wait = tokio::spawn(remote::wait(connect(&terminal)));
    soon(remote::send(connect(&terminal), b"\r")).await.unwrap();
    assert_eq!(soon(wait).await.unwrap().unwrap(), Exit::Code(3));
    let late = soon(remote::wait(connect(&terminal))).await.unwrap();
    assert_eq!(late, Exit::Code(3));
    let sink = tokio::io::sink();
    let late = soon(remote::follow(connect(&terminal), sink)).await;
    assert_eq!(late.unwrap(), Exit::Code(3));
    let error = soon(remote::send(connect(&terminal), b"x")).await;
    assert_eq!(error.unwrap_err().kind(), ErrorKind::BrokenPipe);
}

#[tokio::test]
async fn followed_output_is_raw_and_complete_without_history() {
    let terminal = sh("stty -echo -opost; printf ready; read a; \
         printf '\\033[31mred\\033[0m'; seq 5000")
    .await;
    let (follow, mut reader) = follow(&terminal, 1024 * 1024).await;
    terminal.write("\r");
    let mut followed = Vec::new();
    soon(reader.read_to_end(&mut followed)).await.unwrap();
    assert_eq!(soon(follow).await.unwrap().unwrap(), Exit::Code(0));
    let numbers: String = (1..=5000).map(|line| format!("{line}\n")).collect();
    assert!(followed == format!("\x1b[31mred\x1b[0m{numbers}").as_bytes());
}

#[tokio::test]
async fn follower_that_falls_behind_fails_after_the_output_before_the_gap() {
    let terminal = sh("stty -echo -opost; printf ready; read a; seq 2000000").await;
    let (follow, mut reader) = follow(&terminal, 64).await;
    terminal.write("\r");
    // Nothing reads the output until the program is done.
    let ended = soon(remote::wait(connect(&terminal))).await.unwrap();
    assert_eq!(ended, Exit::Code(0));
    let mut followed = Vec::new();
    soon(reader.read_to_end(&mut followed)).await.unwrap();
    let error = soon(follow).await.unwrap().unwrap_err();
    assert!(error.get_ref().is_some_and(|error| error.is::<Lagged>()));
    let numbers: String = (1..=2_000_000).map(|line| format!("{line}\n")).collect();
    assert!(!followed.is_empty() && followed.len() < numbers.len());
    assert!(numbers.as_bytes().starts_with(&followed));
}

/// Sends 1 MiB, more than a terminal holds, to a program that writes "got" once
/// it read the first byte. Returns then.
async fn send_too_much(terminal: &Arc<Terminal>) -> JoinHandle<io::Result<()>> {
    let (_follow, mut reader) = follow(terminal, 1024).await;
    let stream = connect(terminal);
    let send = tokio::spawn(async move { remote::send(stream, &vec![b'x'; 1024 * 1024]).await });
    let mut got = [0; 3];
    soon(reader.read_exact(&mut got)).await.unwrap();
    assert_eq!(&got, b"got");
    send
}

#[tokio::test]
async fn input_is_confirmed_only_once_the_terminal_took_all_of_it() {
    // Reads the rest only once the screen gets another size.
    let terminal = sh(
        "stty raw -echo; trap 'head -c 1048575 | wc -c; exit' WINCH; \
         printf ready; head -c 1 >/dev/null; printf got; while :; do sleep 0.01; done",
    )
    .await;
    let send = send_too_much(&terminal).await;
    assert!(!send.is_finished());
    terminal.resize(30, 5);
    soon(send).await.unwrap().unwrap();
    soon(remote::wait(connect(&terminal))).await.unwrap();
    assert!(terminal.snapshot().text().contains("1048575"));
}

#[tokio::test]
async fn unconfirmed_input_fails_when_the_program_ends() {
    let terminal = sh(
        "stty raw -echo; printf ready; head -c 1 >/dev/null; printf got; \
         sleep 1000",
    )
    .await;
    let send = send_too_much(&terminal).await;
    terminal.stop();
    let error = soon(send).await.unwrap().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::BrokenPipe);
}

#[tokio::test]
async fn another_version_is_told_apart_and_gets_no_input() {
    let (here, mut there) = tokio::io::duplex(4096);
    there.write_all(&[1]).await.unwrap();
    let error = soon(remote::send(here, b"rm")).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    let mut sent = Vec::new();
    there.read_to_end(&mut sent).await.unwrap();
    assert_eq!(sent.len(), 1, "only its own version");
}

#[tokio::test]
async fn waiting_fails_when_the_connection_ends_first() {
    let (here, mut there) = tokio::io::duplex(4096);
    let wait = tokio::spawn(remote::wait(here));
    // Its version is that of the client. The request is an empty message.
    let version = soon(there.read_u8()).await.unwrap();
    there.write_u8(version).await.unwrap();
    soon(there.read_exact(&mut [0; 5])).await.unwrap();
    drop(there);
    let error = soon(wait).await.unwrap().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
}
