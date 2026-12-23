//! Programs running in a terminal that smelt draws.
//!
//! [`Terminal`] runs one program on a pseudo terminal, feeds what it writes
//! to an emulated screen, and answers its queries. The host paints the screen
//! with [`Terminal::paint`] and passes user input on with [`Terminal::key`],
//! [`Terminal::mouse`] and [`Terminal::paste`]. What the program does is
//! reported as an [`Event`].

mod keys;
mod mouse;
#[cfg_attr(not(unix), path = "process_unsupported.rs")]
mod process;
// Only the Unix driver feeds the screen output.
#[cfg_attr(not(unix), expect(dead_code))]
mod screen;

pub use screen::{Line, Snapshot};

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use alacritty_terminal::term::TermMode;
use crossterm::event::{KeyEvent, MouseEvent, MouseEventKind};
use smelt_style::style::Style;
use smelt_term::grid::GridSlice;
use tokio::sync::mpsc;

/// How many arrow keys one wheel step sends to a full-screen program that
/// does not read the mouse.
const WHEEL_ROWS: usize = 3;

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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Size {
    columns: u16,
    rows: u16,
}

enum Input {
    Write(Vec<u8>),
    Resize(Size),
    Stop,
}

struct Shared {
    screen: Mutex<screen::Screen>,
    /// The host knows the screen changed and has not painted it yet.
    changed: AtomicBool,
    exit: Mutex<Option<Exit>>,
    size: Mutex<Option<Size>>,
    focused: AtomicBool,
    events: Box<dyn Fn(Event) + Send + Sync>,
}

impl Shared {
    fn screen(&self) -> MutexGuard<'_, screen::Screen> {
        lock(&self.screen)
    }

    fn mark_changed(&self) {
        if !self.changed.swap(true, Ordering::AcqRel) {
            (self.events)(Event::Changed);
        }
    }

    fn finish(&self, exit: Exit) {
        *lock(&self.exit) = Some(exit);
        self.mark_changed();
        (self.events)(Event::Exited);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A program and the terminal it runs in. Dropping it hangs up the terminal,
/// and kills the program if it does not end by itself.
pub struct Terminal {
    shared: Arc<Shared>,
    input: mpsc::UnboundedSender<Input>,
}

impl Terminal {
    /// Run `command` once the terminal has a size, from the first
    /// [`Self::paint`] or [`Self::resize`]. Input sent before that waits.
    /// Must be called inside a tokio runtime.
    pub fn spawn(command: Command, events: impl Fn(Event) + Send + Sync + 'static) -> Self {
        let (input, inputs) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            screen: Mutex::new(screen::Screen::new()),
            changed: AtomicBool::new(false),
            exit: Mutex::new(None),
            size: Mutex::new(None),
            focused: AtomicBool::new(false),
            events: Box::new(events),
        });
        tokio::spawn(run(command, Arc::clone(&shared), inputs));
        Self { shared, input }
    }

    /// How the program ended, or `None` while it runs.
    pub fn exit(&self) -> Option<Exit> {
        lock(&self.shared.exit).clone()
    }

    pub fn is_running(&self) -> bool {
        lock(&self.shared.exit).is_none()
    }

    /// The title the program set, or an empty string.
    pub fn title(&self) -> String {
        self.shared.screen().title().to_owned()
    }

    /// Hang up the terminal, and kill the program if it keeps running.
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

    pub fn key(&self, key: KeyEvent) {
        self.write(keys::encode(key, self.mode()));
    }

    pub fn paste(&self, text: &str) {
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

    /// Tell the program whether its terminal has the focus.
    pub fn focus(&self, focused: bool) {
        if self.shared.focused.swap(focused, Ordering::AcqRel) != focused
            && self.mode().contains(TermMode::FOCUS_IN_OUT)
        {
            self.write(if focused { *b"\x1b[I" } else { *b"\x1b[O" });
        }
    }

    pub fn resize(&self, columns: u16, rows: u16) {
        if columns == 0 || rows == 0 {
            return;
        }
        let size = Size { columns, rows };
        if lock(&self.shared.size).replace(size) != Some(size) && self.is_running() {
            self.shared.screen().resize(size);
            self.send(Input::Resize(size));
        }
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

impl Drop for Terminal {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn run(command: Command, shared: Arc<Shared>, mut inputs: mpsc::UnboundedReceiver<Input>) {
    let mut typed = Vec::new();
    let size = loop {
        match inputs.recv().await {
            Some(Input::Write(bytes)) => typed.extend(bytes),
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
