//! Real programs in a [`Terminal`].
#![cfg(unix)]

use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use smelt_pty::{Command, Event, Exit, Terminal, Unit};
use smelt_style::style::{Color, Style};
use smelt_term::grid::Grid;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::task::JoinHandle;

type Reporter = Box<dyn Fn(Event) + Send + Sync>;

struct Session {
    terminal: Terminal,
    events: UnboundedReceiver<Event>,
    /// Columns and rows.
    size: (u16, u16),
}

impl Session {
    fn spawn(command: Command) -> Self {
        Self::new((80, 5), |events| Terminal::spawn(command, events))
    }

    /// Show the terminal of `other`, which serves it over the task returned.
    fn attach(other: &Arc<Session>) -> (Self, JoinHandle<std::io::Result<()>>) {
        let (here, there) = tokio::io::duplex(4096);
        let served = Arc::clone(other);
        let serve = tokio::spawn(async move { served.terminal.serve(there).await });
        let attached = Self::new(other.size, |events| Terminal::attach(here, events));
        attached.paint();
        (attached, serve)
    }

    fn new(size: (u16, u16), start: impl FnOnce(Reporter) -> Terminal) -> Self {
        let (sender, events) = unbounded_channel();
        let terminal = start(Box::new(move |event| {
            let _ = sender.send(event);
        }));
        Self {
            terminal,
            events,
            size,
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
        tokio::time::timeout(smelt_test_support::wait::WATCHDOG, self.events.recv())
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
async fn program_hears_of_the_focus_each_time_it_asks() {
    let mut session = Session::sh(
        "stty raw -echo; for n in 1 2; do printf \"$n?\"; head -c 1 >/dev/null; \
         printf '\\033[?1004h'; head -c 3 | tail -c 1; printf '\\033[?1004l'; done; printf .",
    );
    session.terminal.focus(true);
    session.shows("1?").await;
    session.terminal.write("x");
    session.shows("1?I2?").await;
    session.terminal.write("x");
    session.shows("1?I2?I.").await;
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

#[tokio::test]
async fn scrolled_rows_stay_until_a_key_is_typed() {
    let mut session =
        Session::sh("for i in 1 2 3 4 5 6 7 8; do echo line $i; done; read a; echo $a; read a");
    session.shows("line 8").await;
    session.terminal.scroll(3);
    let top = |session: &Session| session.paint().row(0)[5].symbol;
    assert_eq!(top(&session), "2");
    session.terminal.write("more\r");
    session.shows("more\nmore").await;
    assert_eq!(top(&session), "2");
    session.terminal.key(KeyCode::Char('x').into());
    assert_eq!(session.terminal.scrolled(), 0);
}

#[tokio::test]
async fn selection_is_drawn_and_follows_the_scrollback() {
    let mut session = Session::sh("printf 'one two\\nthree four'; read a");
    session.shows("four").await;
    session.terminal.select_from(4, 0, Unit::Cell);
    session.terminal.select_to(4, 1);
    assert_eq!(session.terminal.selected().as_deref(), Some("two\nthree"));
    assert!(session.paint().cell(4, 0).style().reverse);
    assert!(!session.paint().cell(3, 0).style().reverse);
    session.terminal.select_from(7, 1, Unit::Word);
    assert_eq!(session.terminal.selected().as_deref(), Some("four"));
    session.terminal.unselect();
    assert_eq!(session.terminal.selected(), None);
}

#[tokio::test]
async fn attached_terminal_is_used_like_the_one_that_is_served() {
    let mut session =
        Session::sh("printf '\\033]2;name\\007'; echo early; read a; echo got $a; read a; exit 3");
    session.shows("early").await;
    let session = Arc::new(session);
    let (mut attached, serve) = Session::attach(&session);
    attached.shows("early").await;
    assert_eq!(attached.terminal.title(), "name");

    attached.terminal.write("hi\r");
    attached.shows("got hi").await;
    drop(attached);
    serve.await.unwrap().unwrap();
    assert!(session.terminal.is_running());

    let (mut attached, _serve) = Session::attach(&session);
    attached.shows("got hi").await;
    attached.terminal.write("\r");
    assert_eq!(attached.exit().await, Exit::Code(3));
    let (mut late, _serve) = Session::attach(&session);
    assert_eq!(late.exit().await, Exit::Code(3));
    assert_eq!(late.text(), attached.text());
}

#[tokio::test]
async fn terminal_has_the_size_of_the_client_used_last() {
    let mut session = Session::sh("echo ready; while read a; do stty size; done");
    session.shows("ready").await;
    let session = Arc::new(session);
    let (mut small, _small) = Session::attach(&session);
    let (mut large, _large) = Session::attach(&session);
    small.shows("ready").await;
    large.shows("ready").await;
    large.size = (40, 9);
    large.paint();
    large.terminal.write("\r");
    large.shows("9 40").await;
    small.shows("9 40").await;
    small.terminal.write("\r");
    small.shows("5 20").await;
    large.shows("5 20").await;
}

#[tokio::test]
async fn new_size_awaits_what_the_program_draws_for_it() {
    // It draws for the new size once a line is typed.
    let mut session = Session::sh("trap '' WINCH; echo ready; while read a; do stty size; done");
    session.shows("ready").await;
    let session = Arc::new(session);
    let (mut attached, _serve) = Session::attach(&session);
    attached.shows("ready").await;
    assert!(!attached.terminal.awaits_redraw());

    attached.size = (40, 9);
    attached.paint();
    assert!(attached.terminal.awaits_redraw());
    while attached.next().await != Event::Changed {}
    assert!(attached.terminal.awaits_redraw() && session.terminal.awaits_redraw());
    attached.terminal.write("\r");
    attached.shows("9 40").await;
    assert!(!attached.terminal.awaits_redraw() && !session.terminal.awaits_redraw());
}

#[tokio::test]
async fn a_program_that_tells_its_frame_size_is_awaited_until_it_draws_for_the_new_one() {
    let frame = |mark: &str| format!("printf '\\033[?2026h\\033[H{mark}\\033[?2026l'; read a; ");
    let told = |text: &str, size: &str| frame(&format!("{text}\\033]7635;frame;{size}\\007"));
    let script = [
        "trap '' WINCH; printf '\\033[?1049h'; ",
        &told("first", "20;5"),
        // An animation, and a frame for a size in between.
        &frame("moves"),
        &told("wider", "30;5"),
        &told("fits!", "40;9"),
        "printf '\\033[?1049lshell'; read a; echo more; read a",
    ];
    let mut session = Session::sh(&script.concat());
    session.shows("first").await;
    let session = Arc::new(session);
    let (mut attached, _serve) = Session::attach(&session);
    attached.shows("first").await;
    attached.size = (40, 9);
    attached.paint();
    let awaits = |attached: &Session| {
        let both = [&attached.terminal, &session.terminal];
        both.map(Terminal::awaits_redraw)
    };
    for (text, awaited) in [("moves", true), ("wider", true), ("fits!", false)] {
        attached.terminal.write("\r");
        attached.shows(text).await;
        assert_eq!(awaits(&attached), [awaited; 2], "{text}");
    }

    // The shell after it says nothing about its frames.
    attached.terminal.write("\r");
    attached.shows("shell").await;
    attached.size = (30, 9);
    attached.paint();
    attached.terminal.write("\r");
    attached.shows("more").await;
    assert_eq!(awaits(&attached), [false; 2]);
}

#[tokio::test]
async fn slow_client_gets_the_last_screen() {
    let session = Session::sh("read a; seq 200000; echo done; read a");
    session.paint();
    let session = Arc::new(session);
    let (here, there) = tokio::io::duplex(64);
    let served = Arc::clone(&session);
    tokio::spawn(async move { served.terminal.serve(there).await });
    session.terminal.write("\r");
    let (mut fast, _fast) = Session::attach(&session);
    fast.shows("done").await;
    let mut slow = Session::new((20, 5), |events| Terminal::attach(here, events));
    slow.paint();
    slow.shows("done").await;
    assert_eq!(slow.text(), session.text());
}

#[tokio::test]
async fn terminal_whose_connection_ends_is_lost() {
    let (here, there) = tokio::io::duplex(64);
    drop(there);
    let mut session = Session::new((20, 5), |events| Terminal::attach(here, events));
    assert_eq!(session.exit().await, Exit::Lost);
}

#[tokio::test]
async fn a_client_that_joins_during_a_resize_awaits_the_frame_too() {
    let script = "trap '' WINCH; printf '\\033[?1049h\\033[Hfirst\\033]7635;frame;20;5\\007'; \
                  read a; printf '\\033[Hfits!\\033]7635;frame;40;9\\007'; read a";
    let mut session = Session::sh(script);
    session.shows("first").await;
    session.size = (40, 9);
    session.paint();
    let session = Arc::new(session);
    let (mut attached, _serve) = Session::attach(&session);
    attached.shows("first").await;
    assert!(attached.terminal.awaits_redraw() && session.terminal.awaits_redraw());
    attached.terminal.write("\r");
    attached.shows("fits!").await;
    assert!(!attached.terminal.awaits_redraw() && !session.terminal.awaits_redraw());
}
