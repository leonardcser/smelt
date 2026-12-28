//! smelt's private terminal notices.
//!
//! A terminal that changes size cannot tell from the output alone when the
//! program has drawn for the new size: answers to other events and animations
//! can still arrive for the old one. Every full repaint therefore ends with
//! `OSC 7635 ; frame ; <columns> ; <rows> BEL`, inside its synchronized update.
//! The number is private to smelt. Terminals ignore an OSC they do not know,
//! so it is always sent.

use std::fmt;

const PREFIX: &str = "\x1b]7635;";

/// A message to the terminal hosting smelt.
pub enum Notice<'a> {
    /// Columns and rows of the last full repaint.
    Frame(u16, u16),
    /// The address of the session now on screen.
    Session(&'a str),
}

impl<'a> Notice<'a> {
    pub fn read(sequence: &'a [u8]) -> Option<Self> {
        let bytes = sequence
            .strip_prefix(PREFIX.as_bytes())?
            .strip_suffix(b"\x07")?;
        let (kind, value) = std::str::from_utf8(bytes).ok()?.split_once(';')?;
        match kind {
            "frame" => {
                let (columns, rows) = value.split_once(';')?;
                Some(Self::Frame(columns.parse().ok()?, rows.parse().ok()?))
            }
            "session" => Some(Self::Session(value)),
            _ => None,
        }
    }
}

impl fmt::Display for Notice<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Frame(columns, rows) => write!(f, "{PREFIX}frame;{columns};{rows}\x07"),
            Self::Session(address) => write!(f, "{PREFIX}session;{address}\x07"),
        }
    }
}
