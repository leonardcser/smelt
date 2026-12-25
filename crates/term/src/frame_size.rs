//! The escape sequence that tells which size a frame was drawn for.
//!
//! A terminal that changes size cannot tell from the output alone when the
//! program has drawn for the new size: answers to other events and animations
//! can still arrive for the old one. Every full repaint therefore ends with
//! `OSC 7635 ; frame ; <columns> ; <rows> BEL`, inside its synchronized update.
//! The number is private to smelt. Terminals ignore an OSC they do not know,
//! so it is always sent.

use std::io::{self, Write};

pub(crate) fn write(w: &mut impl Write, columns: u16, rows: u16) -> io::Result<()> {
    write!(w, "\x1b]7635;frame;{columns};{rows}\x07")
}
