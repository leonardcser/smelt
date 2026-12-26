//! Stable IDs for the permanent split-tree windows.

use smelt_edit::{BufId, DocumentHandle, WinId};

/// Stable id used for Lua callback/keymap registration.
pub const PROMPT_WIN: WinId = WinId(0);

/// Stable id used for Lua callback/keymap registration.
pub const TRANSCRIPT_WIN: WinId = WinId(1);

/// Stable document handle for the transcript row document.
pub(crate) const TRANSCRIPT_DOCUMENT: DocumentHandle = DocumentHandle(1);

/// The buffer that the user edits the prompt in.
pub(crate) const PROMPT_EDIT_BUF: BufId = BufId(0);
