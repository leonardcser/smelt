//! Programs running in a terminal that smelt draws.
//!
//! [`Terminal`] runs one program on a pseudo terminal, feeds what it writes
//! to an emulated screen, and answers its queries. The host paints the screen
//! with [`Terminal::paint`] and passes user input on with [`Terminal::key`],
//! [`Terminal::mouse`] and [`Terminal::paste`]. What the program does is
//! reported as an [`Event`].
//!
//! A terminal can outlive whoever shows it. One process runs the program and
//! [serves](Terminal::serve) the terminal over any stream, such as a socket or
//! the pipes of `ssh`. Any number of others [attach](Terminal::attach) to it
//! and use it like their own. Those that only watch it or type into it, without
//! a screen to show it on, use [`remote`].

mod images;
mod keys;
mod link;
mod mouse;
mod outgoing;
#[cfg_attr(not(unix), path = "process_unsupported.rs")]
mod process;
pub mod remote;
mod restore;
mod screen;

pub use screen::{Line, Snapshot};

use link::Told;
use outgoing::Outgoing;
use screen::News;

use std::future::pending;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use alacritty_terminal::term::TermMode;
use crossterm::event::{KeyEvent, MouseEvent, MouseEventKind};
use smelt_style::palette::{self, Palette};
use smelt_style::style::Style;
use smelt_term::grid::GridSlice;
use smelt_term::kitty;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{sleep_until, Instant};

/// How many arrow keys one wheel step sends to a full-screen program that
/// does not read the mouse.
const WHEEL_ROWS: usize = 3;

/// How long to wait before the next report of what a program did, so one that
/// rings the bell for every line does not keep the host busy.
const REPORT_GAP: Duration = Duration::from_millis(50);

/// The program to run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Command {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Added to the environment smelt runs in.
    pub env: Vec<(String, String)>,
}

/// What a program did. One that repeats itself faster than a person can follow
/// is reported a few times a second, with its latest title and copied text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The screen changed. Not sent again until the screen is painted.
    Changed,
    /// The program changed its [`Terminal::title`].
    Title,
    /// The program copied text to the clipboard.
    Copy(String),
    Bell,
    /// The program ended, as [`Terminal::exit`] tells, and all its output is
    /// on the screen.
    Exited,
}

/// How a program ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
    /// The program did not run at all, and why.
    Failed(String),
    /// The connection to the process that serves the terminal ended. The
    /// program may still run.
    Lost,
}

/// What a selection grows by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Cell,
    Word,
    Line,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Size {
    columns: u16,
    rows: u16,
}

/// What a program can learn about the terminal around its own.
#[derive(Clone, Copy)]
struct Outer {
    palette: Palette,
    /// The size of a cell in pixels, if it shows images.
    cell: Option<(u32, u32)>,
}

impl Outer {
    /// The terminal that this process runs in.
    fn here() -> Self {
        Self {
            palette: palette::terminal(),
            cell: kitty::cell_pixels(),
        }
    }
}

/// Whether the screen shows what the program drew for its size.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Redraw {
    Done,
    /// The process with the program has yet to change the size.
    Asked,
    /// The program knows the size and has yet to draw for it.
    Awaited,
}

enum Input {
    Write(Vec<u8>),
    /// Tells once the terminal of the program took all bytes. The sender is
    /// dropped if it never does.
    Confirmed(Vec<u8>, oneshot::Sender<()>),
    Resize(Size),
    Stop,
}

#[derive(Default)]
struct Focus {
    /// The terminal has it.
    has: bool,
    /// The program knows that.
    told: bool,
}

struct Shared {
    /// Gone once nobody holds the [`Terminal`].
    input: mpsc::WeakUnboundedSender<Input>,
    screen: Mutex<screen::Screen>,
    /// The host knows the screen changed and has not painted it yet.
    changed: AtomicBool,
    exit: watch::Sender<Option<Exit>>,
    size: Mutex<Option<Size>>,
    redraw: Mutex<Redraw>,
    focus: Mutex<Focus>,
    /// The terminal around this one, if this process does not run in it.
    outer: Mutex<Option<Outer>>,
    /// Another process runs the program, and says when the screen gets another
    /// size: output that is still on its way is for the old one.
    attached: bool,
    clients: Mutex<Vec<mpsc::Sender<Told>>>,
    events: Box<dyn Fn(Event) + Send + Sync>,
}

impl Shared {
    fn screen(&self) -> MutexGuard<'_, screen::Screen> {
        lock(&self.screen)
    }

    fn exit(&self) -> Option<Exit> {
        self.exit.borrow().clone()
    }

    /// Waits until the program ends.
    async fn ended(&self) -> Exit {
        let mut exit = self.exit.subscribe();
        loop {
            if let Some(exit) = exit.borrow_and_update().clone() {
                return exit;
            }
            if exit.changed().await.is_err() {
                return Exit::Lost;
            }
        }
    }

    fn mark_changed(&self) {
        if !self.changed.swap(true, Ordering::AcqRel) {
            (self.events)(Event::Changed);
        }
    }

    /// Show output of the program. Returns the replies to it.
    fn receive(&self, bytes: &[u8], news: &mut News) -> Vec<u8> {
        let mut screen = self.screen();
        screen.receive(bytes);
        self.tell(&screen, || Told::Output(bytes.into()));
        self.settle(screen, news)
    }

    /// Show output held back by a synchronized update.
    fn flush(&self, news: &mut News) -> Vec<u8> {
        let mut screen = self.screen();
        screen.flush();
        self.settle(screen, news)
    }

    /// Start over with the output that restores a screen of `size`.
    fn replace(&self, size: Size, restored: &[u8], news: &mut News) {
        let mut screen = self.screen();
        *screen = screen::Screen::new();
        // Clients of this process miss what led here, and start over too.
        lock(&self.clients).clear();
        screen.resize(size);
        screen.receive(restored);
        if *lock(&self.size) == Some(size) {
            *lock(&self.redraw) = match screen.fits() {
                true => Redraw::Done,
                false => Redraw::Awaited,
            };
        }
        // The program got the answers to its queries when it asked.
        self.settle(screen, news);
    }

    fn settle(&self, mut screen: MutexGuard<'_, screen::Screen>, news: &mut News) -> Vec<u8> {
        let changed = screen.flush_at().is_none();
        let replies = screen.take_events(news, *lock(&self.outer));
        self.tell_focus(&screen);
        if changed {
            let mut redraw = lock(&self.redraw);
            if *redraw == Redraw::Awaited && screen.fits() {
                *redraw = Redraw::Done;
            }
        }
        drop(screen);
        if changed {
            self.mark_changed();
        }
        replies
    }

    /// Tell the program about the focus, once it wants to know.
    fn tell_focus(&self, screen: &MutexGuard<'_, screen::Screen>) {
        let mut focus = lock(&self.focus);
        if !screen.mode().contains(TermMode::FOCUS_IN_OUT) {
            focus.told = false;
        } else if focus.told != focus.has {
            focus.told = focus.has;
            let report = if focus.has { b"\x1b[I" } else { b"\x1b[O" };
            if let Some(input) = self.input.upgrade() {
                let _ = input.send(Input::Write(report.to_vec()));
            }
        }
    }

    fn report(&self, news: &mut News) {
        news.take().for_each(|event| (self.events)(event));
    }

    fn resize(&self, size: Size, input: &mpsc::UnboundedSender<Input>) {
        // Held to the end, so the screen and the program see the sizes that
        // several clients ask for in the same order.
        let mut screen = self.screen();
        if lock(&self.size).replace(size) == Some(size) || self.exit().is_some() {
            return;
        }
        if !self.attached {
            screen.resize(size);
            *lock(&self.redraw) = Redraw::Awaited;
            self.tell(&screen, || Told::Size(size));
        } else if screen.size() != size {
            *lock(&self.redraw) = Redraw::Asked;
        }
        let _ = input.send(Input::Resize(size));
    }

    fn finish(&self, exit: Exit) {
        let screen = self.screen();
        self.exit.send_replace(Some(exit.clone()));
        self.tell(&screen, || Told::Exited(exit));
        drop(screen);
        self.mark_changed();
        (self.events)(Event::Exited);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A program and the terminal it runs in. Dropping the one it was spawned with
/// hangs up the terminal, and kills the program if it does not end by itself.
/// Dropping one that is attached leaves the program alone.
pub struct Terminal {
    shared: Arc<Shared>,
    input: mpsc::UnboundedSender<Input>,
}

impl Terminal {
    /// Run `command` once the terminal has a size, from the first
    /// [`Self::paint`] or [`Self::resize`]. Input sent before that waits.
    /// Must be called inside a tokio runtime.
    pub fn spawn(command: Command, events: impl Fn(Event) + Send + Sync + 'static) -> Self {
        let (terminal, inputs) = Self::new(events, false);
        tokio::spawn(run(command, Arc::clone(&terminal.shared), inputs));
        terminal
    }

    /// Show the terminal that another process [serves](Self::serve) at the end
    /// of `stream`. The program ends for this one with [`Exit::Lost`] when the
    /// stream does. Must be called inside a tokio runtime.
    pub fn attach(
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        events: impl Fn(Event) + Send + Sync + 'static,
    ) -> Self {
        let (terminal, inputs) = Self::new(events, true);
        let shared = Arc::clone(&terminal.shared);
        tokio::spawn(async move {
            let exit = link::attach(stream, &shared, inputs).await;
            shared.finish(exit);
        });
        terminal
    }

    /// Let whoever is at the end of `stream` [attach](Self::attach) to this
    /// terminal, or use it through [`remote`]. Returns once they leave or have
    /// their answer. The terminal has the size of the one used last.
    pub async fn serve(&self, stream: impl AsyncRead + AsyncWrite + Unpin) -> std::io::Result<()> {
        link::serve(&self.shared, &self.input, stream).await
    }

    fn new(
        events: impl Fn(Event) + Send + Sync + 'static,
        attached: bool,
    ) -> (Self, mpsc::UnboundedReceiver<Input>) {
        let (input, inputs) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            input: input.downgrade(),
            screen: Mutex::new(screen::Screen::new()),
            changed: AtomicBool::new(false),
            exit: watch::Sender::new(None),
            size: Mutex::new(None),
            redraw: Mutex::new(Redraw::Done),
            focus: Mutex::default(),
            outer: Mutex::new(None),
            attached,
            clients: Mutex::new(Vec::new()),
            events: Box::new(events),
        });
        (Self { shared, input }, inputs)
    }

    /// How the program ended, or `None` while it runs.
    pub fn exit(&self) -> Option<Exit> {
        self.shared.exit()
    }

    pub fn is_running(&self) -> bool {
        self.shared.exit().is_none()
    }

    /// The title the program set, or an empty string.
    pub fn title(&self) -> String {
        self.shared.screen().title().to_owned()
    }

    /// The address of the session that a smelt with `--preview` moved to, once
    /// its user had it show another one than it started with.
    pub fn session(&self) -> Option<String> {
        self.shared.screen().session().map(str::to_owned)
    }

    /// Hang up the terminal, and kill the program if it keeps running. Also
    /// ends one that another process serves.
    pub fn stop(&self) {
        self.send(Input::Stop);
    }

    /// Send bytes as if typed.
    pub fn write(&self, bytes: impl Into<Vec<u8>>) {
        let bytes = bytes.into();
        if !bytes.is_empty() {
            self.send(Input::Write(bytes));
        }
    }

    /// Type a key, and show what it does.
    pub fn key(&self, key: KeyEvent) {
        self.scroll_to_end();
        self.write(keys::encode(key, self.mode()));
    }

    pub fn paste(&self, text: &str) {
        self.scroll_to_end();
        self.write(keys::paste(text, self.mode()));
    }

    /// Pass on a mouse event, whose position is relative to the terminal.
    /// False when the program has no use for it.
    pub fn mouse(&self, event: MouseEvent) -> bool {
        let mode = self.mode();
        if mode.intersects(TermMode::MOUSE_MODE) {
            self.write(mouse::encode(event, mode));
            return true;
        }
        let arrow = match event.kind {
            MouseEventKind::ScrollUp => crossterm::event::KeyCode::Up,
            MouseEventKind::ScrollDown => crossterm::event::KeyCode::Down,
            _ => return false,
        };
        if !mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            return false;
        }
        self.write(keys::encode(arrow.into(), mode).repeat(WHEEL_ROWS));
        true
    }

    /// Whether the program wants to know where the pointer is with no button
    /// held.
    pub fn tracks_pointer(&self) -> bool {
        self.mode().contains(TermMode::MOUSE_MOTION)
    }

    /// Whether the terminal has the focus. A program that asks to be told
    /// hears it, also when it asks later.
    pub fn focus(&self, focused: bool) {
        let screen = self.shared.screen();
        lock(&self.shared.focus).has = focused;
        self.shared.tell_focus(&screen);
    }

    pub fn resize(&self, columns: u16, rows: u16) {
        if columns == 0 || rows == 0 {
            return;
        }
        self.shared.resize(Size { columns, rows }, &self.input);
    }

    /// Whether what is on the screen is still for the size before the last
    /// [`Self::resize`]. Stays so for a program that draws nothing then. What a
    /// program draws first counts, unless it says for which size it draws, as
    /// smelt does.
    pub fn awaits_redraw(&self) -> bool {
        self.is_running() && *lock(&self.shared.redraw) != Redraw::Done
    }

    /// Show the rows that are `rows` further up in the scrollback, or down if
    /// negative. [`Self::paint`] shows them until [`Self::scroll_to_end`].
    pub fn scroll(&self, rows: i32) {
        self.shared.screen().scroll(rows);
        self.shared.mark_changed();
    }

    pub fn scroll_to_end(&self) {
        let mut screen = self.shared.screen();
        if screen.scrolled() > 0 {
            screen.scroll_to_end();
            drop(screen);
            self.shared.mark_changed();
        }
    }

    /// How many rows of the scrollback are below the ones shown.
    pub fn scrolled(&self) -> usize {
        self.shared.screen().scrolled()
    }

    /// Start a selection at a cell of the rows shown.
    pub fn select_from(&self, column: u16, row: u16, unit: Unit) {
        self.shared.screen().select_from(column, row, unit);
        self.shared.mark_changed();
    }

    /// Move the end of the selection.
    pub fn select_to(&self, column: u16, row: u16) {
        self.shared.screen().select_to(column, row);
        self.shared.mark_changed();
    }

    pub fn unselect(&self) {
        self.shared.screen().unselect();
        self.shared.mark_changed();
    }

    /// The selected text, if any.
    pub fn selected(&self) -> Option<String> {
        self.shared.screen().selected()
    }

    /// Paint the screen over all of `slice`, which becomes the size of the
    /// terminal. `base` is the default text style and `cursor` the style of
    /// the cursor cell, or `None` to leave the cursor out.
    pub fn paint(&self, slice: &mut GridSlice<'_>, base: Style, cursor: Option<Style>) {
        self.resize(slice.width(), slice.height());
        self.shared.changed.store(false, Ordering::Release);
        self.shared.screen().paint(slice, base, cursor);
    }

    /// The scrollback and the screen as styled text. Blank rows at the end
    /// are left out once the program ended.
    pub fn snapshot(&self) -> Snapshot {
        let mut snapshot = self.shared.screen().snapshot();
        if !self.is_running() {
            snapshot.trim();
        }
        snapshot
    }

    fn mode(&self) -> TermMode {
        self.shared.screen().mode()
    }

    fn send(&self, input: Input) {
        // Fails once the program ended, when input goes nowhere.
        let _ = self.input.send(input);
    }
}

/// Wait until `deadline`, or for ever.
async fn at(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => pending().await,
    }
}

async fn run(command: Command, shared: Arc<Shared>, mut inputs: mpsc::UnboundedReceiver<Input>) {
    let mut typed = Outgoing::default();
    let size = loop {
        match inputs.recv().await {
            Some(Input::Write(bytes)) => typed.push(bytes),
            Some(Input::Confirmed(bytes, written)) => typed.push_confirmed(bytes, written),
            Some(Input::Resize(size)) => break size,
            Some(Input::Stop) | None => {
                shared.finish(Exit::Failed("stopped before it started".into()));
                return;
            }
        }
    };
    let exit = process::run(command, size, typed, &shared, inputs)
        .await
        .unwrap_or_else(Exit::Failed);
    shared.finish(exit);
}
