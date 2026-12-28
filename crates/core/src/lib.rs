// Self-alias so `#[derive(LuaOpts)]` / `#[derive(LuaAlias)]` emit
// `::smelt_core::...` paths that resolve both inside this crate and
// from downstream consumers.
extern crate self as smelt_core;

#[cfg(test)]
smelt_core::install_allocator!(ALLOCATOR<true>);

pub mod actions;
pub mod agents;
pub mod allocator;
pub mod build_info;
pub mod busy;
mod child_process;
pub mod commands;
pub mod config;
pub mod confirms;
pub mod credentials;
#[cfg(unix)]
mod door;
pub mod env;
mod frontmatter;
pub mod fs_watch;
pub mod fuzzy;
mod git;
pub mod history_blocks;
pub mod host;
pub mod instructions;
mod json_store;
pub mod lsp;
pub mod lua;
pub mod managed_models;
pub mod messages;
pub mod modes;
pub mod opener;
pub mod part;
mod peers;
pub mod permissions;
mod processes;
pub mod projects;
pub mod prompt_inputs;
mod questions;
mod request_id;
pub use request_id::RequestId;
mod rpc_frame;
mod runtime;
mod runtime_state;
pub mod session_control;
mod session_core;
pub mod sessions;
pub mod signals;
pub mod skills;
mod starter;
pub mod state;
mod timers;
pub mod trust;
pub mod typed;
mod utils;
pub mod word_model;
mod workspace_files;

#[cfg(test)]
mod test_util;

// Re-exported from `smelt-buffer` so call sites (`smelt_core::buffer::Buffer`, etc.) keep resolving.
pub use smelt_buffer::{attachment, buffer};

/// The terminal's palette, re-exported from `smelt-buffer`.
pub mod palette {
    pub use smelt_buffer::palette::*;
}

/// Style primitives re-exported from `smelt-buffer`.
pub mod style {
    pub use smelt_buffer::style::*;
}

/// Theme registry re-export. Highlight groups follow nvim's PascalCase
/// convention (`Comment`, `SmeltAccent`, …); call `intern(name)` to get a
/// stable `HlGroup` id, then `theme.resolve(id)` for the current style.
pub mod theme {
    pub use smelt_buffer::theme::*;
}

pub use runtime::{Core, CoreOptions, FrontendKind};
pub use runtime_state::{
    managed_model_selection_is_pending, resolve_runtime, ActiveModel, ModelAvailability,
    ModelSelectionSource, ModelSelectionState, ModelUnavailableReason, ResolveError, RuntimeInputs,
    RuntimeSelections, RuntimeState, StartupError, StartupOverrides,
};
pub use session_core::SessionCore;
pub use signals::Signals;
pub use timers::Timers;

pub use smelt_transcript::transcript_model::{
    Block, BlockId, BlockOrigin, ConfirmChoice, ConfirmRequest, KeptHistoryItem, ToolOutput,
    ToolState, ToolStatus, TranscriptBlockRecord, TranscriptBlockRecordWithId, ViewState,
};
