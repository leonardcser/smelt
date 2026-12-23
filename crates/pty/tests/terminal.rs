//! Real programs in a [`Terminal`].
#![cfg(unix)]

use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use smelt_pty::{Command, Event, Exit, Terminal};
use smelt_style::style::{Color, Style};
use smelt_term::grid::Grid;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

struct Session {
    terminal: Terminal,
    events: UnboundedReceiver<Event>,
    /// Columns and rows.
    size: (u16, u16),
}

impl Session {
    fn spawn(command: Command) -> Self {
        let (sender, events) = unbounded_channel();
        let terminal = Terminal::spawn(command, move |event| {
            let _ = sender.send(event);
        });
        Self {
            terminal,
            events,
            size: (80, 5),
        }
    }

    /// Run a shell script on a screen of 20 columns and 5 rows.
    fn sh(script: &str) -> Self {
        let mut session = Self::spawn(Command {
            program: "sh".into(),
            args: vec!["-c".into(), script.into()],
            ..Command::default()
        });
        session.size = (20, 5);
        session.paint();
        session
    }

    /// Paint, as a host does for every change.
    fn paint(&self) -> Grid {
        let mut grid = Grid::new(self.size.0, self.size.1);
        self.terminal
            .paint(&mut grid.as_mut_slice(), Style::default(), None);
        grid
    }

    fn text(&self) -> String {
        let lines = self.terminal.snapshot().lines;
        let rows: Vec<_> = lines.iter().map(|line| line.text.as_str()).collect();
        rows.join("\n").trim_end().to_owned()
    }

    async fn next(&mut self) -> Event {
        tokio::time::timeout(Duration::from_secs(20), self.events.recv())
            .await
            .expect("the program reports something")
            .unwrap()
    }

    async fn shows(&mut self, text: &str) {
        loop {
            self.paint();
            if self.text().contains(text) {
                return;
            }
            self.next().await;
        }
    }

    async fn exit(&mut self) -> Exit {
        loop {
            if self.next().await == Event::Exited {
                return self.terminal.exit().unwrap();
            }
        }
    }
}

#[tokio::test]
async fn program_starts_at_the_first_size_and_leaves_its_output() {
    let mut session = Session::sh("stty size; printf '\\033[1;31mred\\033[0m\\tx'; exit 3");
    assert_eq!(session.exit().await, Exit::Code(3));

    let snapshot = session.terminal.snapshot();
    assert_eq!(snapshot.lines.len(), 2);
    assert_eq!(snapshot.lines[0].text, "5 20");
    assert_eq!(snapshot.lines[1].text, "red     x");
    let red = Style {
        fg: Some(Color::DarkRed),
        bold: true,
        ..Style::default()
    };
    assert_eq!(snapshot.lines[1].spans, [(0..3, red)]);
    assert_eq!(session.paint().cell(0, 1).style(), red);
}

#[tokio::test]
async fn keys_and_new_sizes_reach_the_program() {
    let mut session =
        Session::sh("trap 'stty size' WINCH; read a; echo got $a; while :; do read b; done");
    for c in "hi".chars() {
        session.terminal.key(KeyCode::Char(c).into());
    }
    session.terminal.key(KeyCode::Enter.into());
    session.shows("got hi").await;
    session.size = (20, 4);
    session.paint();
    // Some shells run a trap at once, others when they have read a line.
    session.terminal.key(KeyCode::Enter.into());
    session.shows("4 20").await;
    session
        .terminal
        .key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert_ne!(session.exit().await, Exit::Code(0));
}

#[tokio::test]
async fn program_sees_this_terminal_and_not_the_one_around_it() {
    let mut session = Session::spawn(Command {
        program: "sh".into(),
        args: vec![
            "-c".into(),
            "echo $TERM $TERM_PROGRAM $EXTRA; pwd; tty -s && echo tty".into(),
        ],
        cwd: Some("/".into()),
        env: vec![("EXTRA".into(), "more".into())],
    });
    session.paint();
    assert_eq!(session.exit().await, Exit::Code(0));
    assert_eq!(session.text(), "xterm-256color smelt more\n/\ntty");
}

#[tokio::test]
async fn rows_the_terminal_wrapped_are_marked() {
    let mut session = Session::sh("printf '%s' 'aaaaaaaaaaaaaaaaaaa bbb'; echo; echo end");
    session.exit().await;
    let lines = session.terminal.snapshot().lines;
    let rows: Vec<_> = lines
        .iter()
        .map(|line| (line.text.as_str(), line.continues))
        .collect();
    assert_eq!(
        rows,
        [
            ("aaaaaaaaaaaaaaaaaaa ", false),
            ("bbb", true),
            ("end", false)
        ]
    );
}

#[tokio::test]
async fn emoji_sequences_are_one_glyph_and_keep_the_columns_after_them() {
    let mut session = Session::sh("printf 'a界é 👩‍💻|\\n👍🏽|❤️|'");
    session.exit().await;
    // The terminal moves four columns for each sequence, and one for a heart.
    assert_eq!(session.text(), "a界é 👩‍💻  |\n👍🏽  |❤|");
    let grid = session.paint();
    // The second cell of a wide glyph holds "\0".
    let row = |y| {
        let cells = grid.row(y).iter().map(|cell| cell.symbol.as_str());
        cells.collect::<String>().trim_end().to_owned()
    };
    assert_eq!(row(0), "a界\0é 👩‍💻\0  |");
    assert_eq!(row(1), "👍🏽\0  |❤|");
}

#[tokio::test]
async fn output_past_the_screen_becomes_scrollback() {
    let mut session = Session::sh("for i in 1 2 3 4 5 6 7 8; do echo line $i; done; read a");
    session.shows("line 8").await;
    let snapshot = session.terminal.snapshot();
    assert_eq!(snapshot.lines[0].text, "line 1");
    assert_eq!(snapshot.screen, 4);
    assert_eq!(snapshot.cursor, (8, 0));
}

#[tokio::test]
async fn program_gets_answers_to_its_queries() {
    // Asks for the cursor position in raw mode, then shows the reply.
    let mut session = Session::sh(
        "stty raw -echo; printf '\\033[6n'; dd bs=1 count=6 2>/dev/null | od -An -c; read a",
    );
    session.shows("1").await;
    session.shows("R").await;
}

#[tokio::test]
async fn title_clipboard_and_bell_are_reported() {
    let mut session = Session::sh("printf '\\033]0;name\\007\\033]52;c;Y29weQ==\\007\\007'");
    let mut events = Vec::new();
    loop {
        match session.next().await {
            Event::Changed => {}
            Event::Exited => break,
            event => events.push(event),
        }
    }
    assert_eq!(
        events,
        [Event::Title, Event::Copy("copy".into()), Event::Bell]
    );
    assert_eq!(session.terminal.title(), "name");
}

#[tokio::test]
async fn bells_and_titles_in_a_row_are_reported_together() {
    let mut session = Session::sh(
        "yes \"$(printf '\\033]0;early\\007\\007')\" | head -n 20000; printf '\\033]0;late\\007'",
    );
    let mut reports = 0;
    loop {
        match session.next().await {
            Event::Changed => {}
            Event::Exited => break,
            _ => reports += 1,
        }
    }
    assert!((2..1000).contains(&reports), "{reports} reports");
    assert_eq!(session.terminal.title(), "late");
}

#[tokio::test]
async fn wheel_moves_through_full_screen_programs_only() {
    let wheel = MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    };
    let mut session =
        Session::sh("echo plain; read a; printf '\\033[?1049hfull'; stty -echo; cat -v");
    session.shows("plain").await;
    assert!(!session.terminal.mouse(wheel));
    session.terminal.key(KeyCode::Enter.into());
    session.shows("full").await;
    assert!(session.terminal.mouse(wheel));
}

#[tokio::test]
async fn program_that_cannot_start_reports_why() {
    let mut session = Session::spawn(Command {
        program: "smelt-no-such-program".into(),
        ..Command::default()
    });
    session.paint();
    let Exit::Failed(error) = session.exit().await else {
        panic!("the program ran");
    };
    assert!(error.contains("smelt-no-such-program"), "{error}");
}

#[tokio::test]
async fn stopping_ends_a_program_that_ignores_the_hang_up() {
    let mut session = Session::sh("trap '' HUP; echo ready; while :; do sleep 1; done");
    session.shows("ready").await;
    session.terminal.stop();
    assert_eq!(session.exit().await, Exit::Signal(9));
}
