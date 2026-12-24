//! The terminal's colors at launch.
//!
//! The first frame needs them, but a terminal reached over ssh takes a round
//! trip to report them. smelt remembers the last answer, so later launches
//! draw with it and correct it when another one arrives.

use crate::term_input::{TerminalReplies, TerminalReply};
use serde::{Deserialize, Serialize};
use smelt_core::palette::Rgb;
use smelt_term::{colors, TerminalColors};
use smelt_view::terminal_memory;
use std::path::PathBuf;
use std::time::Duration;

const TOPIC: &str = "terminal_colors";
/// How long launch waits for a terminal whose colors it does not know.
const LONGEST_WAIT: Duration = Duration::from_millis(200);
/// How long after a query its answer may arrive. tmux always answers, but holds
/// all answers behind colors that its own terminal does not report. It gives
/// up on those after 3 seconds, and looks every half second.
pub(crate) fn longest_answer() -> Duration {
    let term = std::env::var("TERM").unwrap_or_default();
    let in_tmux = std::env::var_os("TMUX").is_some()
        // Reached over ssh from a tmux elsewhere.
        || term.starts_with("tmux") || term.starts_with("screen");
    if in_tmux {
        Duration::from_secs(4)
    } else {
        LONGEST_WAIT
    }
}

/// How long launch waits for a terminal whose colors it remembers. A local
/// terminal answers sooner.
const PATIENCE: Duration = Duration::from_millis(5);

#[derive(Serialize, Deserialize)]
#[serde(remote = "TerminalColors")]
struct Colors {
    fg: Option<Rgb>,
    bg: Option<Rgb>,
    ansi: [Option<Rgb>; 16],
    light: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Answer(#[serde(with = "Colors")] TerminalColors);

/// The question for the terminal's colors, and the best answer so far.
pub(crate) struct ColorProbe {
    state_root: PathBuf,
    answer: Answer,
    pending: bool,
}

impl ColorProbe {
    /// Asks the terminal and waits briefly. `write` sends a control sequence
    /// and reports whether it reached a terminal.
    pub(crate) async fn start(
        state_root: PathBuf,
        replies: &mut TerminalReplies,
        mut write: impl FnMut(&[u8]) -> bool,
    ) -> Self {
        let remembered: Option<Answer> = terminal_memory::recall(&state_root, TOPIC);
        let mut probe = Self {
            state_root,
            answer: remembered.unwrap_or_else(|| Answer(TerminalColors::from_replies([]))),
            pending: colors::request().is_some_and(|request| write(&request)),
        };
        if probe.pending {
            let wait = remembered.map_or(LONGEST_WAIT, |_| PATIENCE);
            let answer = async {
                loop {
                    if let TerminalReply::Colors(colors) = replies.recv(false).await {
                        break colors;
                    }
                }
            };
            if let Ok(colors) = tokio::time::timeout(wait, answer).await {
                probe.answer = Answer(*colors);
                probe.pending = false;
            }
            if remembered != Some(probe.answer) {
                probe.remember();
            }
        }
        probe
    }

    pub(crate) fn colors(&self) -> &TerminalColors {
        &self.answer.0
    }

    /// Whether an answer is still awaited.
    pub(crate) fn pending(&self) -> bool {
        self.pending
    }

    /// Takes an answer that came after launch. Returns whether the colors
    /// changed. Any status report reads as an answer, such as one meant for
    /// an editor that quit, so it counts only while smelt waits for its own.
    #[cfg(unix)]
    pub(crate) fn answered(&mut self, colors: TerminalColors) -> bool {
        if !std::mem::take(&mut self.pending) || self.answer.0 == colors {
            return false;
        }
        self.answer = Answer(colors);
        self.remember();
        true
    }

    fn remember(&self) {
        let _ = terminal_memory::remember(&self.state_root, TOPIC, self.answer);
    }
}

#[cfg(all(unix, test))]
mod tests {
    use super::*;
    use std::path::Path;

    const DARK: &[u8] = b"11;rgb:00/00/00";
    const LIGHT: &[u8] = b"11;rgb:ff/ff/ff";

    fn colors(reply: &[u8]) -> TerminalColors {
        TerminalColors::from_replies([reply])
    }

    /// Launches on a terminal that answers at once with `reply`, or not in
    /// time.
    fn launch(state_root: &Path, reply: Option<&[u8]>) -> ColorProbe {
        let (terminal, mut replies) = TerminalReplies::for_test();
        let ask = |_: &[u8]| {
            if let Some(reply) = reply {
                let _ = terminal.send(TerminalReply::Colors(Box::new(colors(reply))));
            }
            true
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(ColorProbe::start(state_root.into(), &mut replies, ask))
    }

    #[test]
    fn a_slow_terminal_starts_with_its_last_colors() {
        let state = tempfile::tempdir().unwrap();
        assert_eq!(
            launch(state.path(), Some(LIGHT)).colors(),
            &colors(LIGHT),
            "a prompt answer is used"
        );
        assert_eq!(launch(state.path(), None).colors(), &colors(LIGHT));
        assert_eq!(launch(state.path(), Some(DARK)).colors(), &colors(DARK));
        assert_eq!(launch(state.path(), None).colors(), &colors(DARK));
    }

    #[test]
    fn a_late_answer_corrects_the_colors_once() {
        let state = tempfile::tempdir().unwrap();
        launch(state.path(), Some(LIGHT));

        let mut same = launch(state.path(), None);
        assert!(!same.answered(colors(LIGHT)));

        let mut changed = launch(state.path(), None);
        assert!(changed.answered(colors(DARK)));
        assert_eq!(changed.colors(), &colors(DARK));
        assert!(!changed.answered(TerminalColors::default()));
        assert_eq!(changed.colors(), &colors(DARK));
        assert_eq!(launch(state.path(), None).colors(), &colors(DARK));
    }

    #[test]
    fn an_answer_nobody_asked_for_is_ignored() {
        let state = tempfile::tempdir().unwrap();
        let mut probe = launch(state.path(), Some(LIGHT));
        assert!(!probe.answered(colors(DARK)));
        assert_eq!(probe.colors(), &colors(LIGHT));
    }
}
