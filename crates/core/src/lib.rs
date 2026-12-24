// Self-alias so `#[derive(LuaOpts)]` / `#[derive(LuaAlias)]` emit
// `::smelt_core::...` paths that resolve both inside this crate and
// from downstream consumers.
extern crate self as smelt_core;

#[cfg(test)]
#[global_allocator]
static GLOBAL_ALLOCATOR: allocator::Allocator = allocator::ALLOCATOR;

pub mod actions;
pub mod agents;
pub mod allocator;
pub mod child_process;
pub mod commands;
pub mod config;
pub mod confirms;
pub mod credentials;
#[cfg(unix)]
mod door;
pub mod engine_client;
pub mod env;
pub mod file_ref;
pub mod frontmatter;
pub mod fs_watch;
pub mod fuzzy;
pub mod git;
pub mod host;
pub mod instructions;
mod json_store;
pub mod keymap;
pub mod lsp;
pub mod lua;
pub mod managed_models;
pub mod messages;
pub mod modes;
pub mod native_policy;
pub mod opener;
pub mod permissions;
pub mod processes;
pub mod projects;
pub mod prompt_inputs;
pub mod questions;
mod rpc_frame;
pub mod runtime;
pub mod runtime_state;
pub mod session_control;
pub mod sessions;
pub mod signals;
pub mod skills;
mod starter;
pub mod state;
pub mod timers;
pub mod trust;
pub mod utils;
pub mod word_model;
pub mod workspace_files;

#[cfg(test)]
mod test_util;

// Re-exported from `smelt-buffer` so call sites (`smelt_core::buffer::Buffer`, etc.) keep resolving.
pub use smelt_buffer::{attachment, buffer, clipboard, kill_ring, undo};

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

pub use clipboard::{Clipboard, NullSink, Sink};
pub(crate) use clipboard::{Osc52Sink, SystemSink};
pub use engine_client::EngineClient;
pub use managed_models::{ManagedModels, ManagedModelsStatus, ManagedProviderModels, RefreshToken};
pub use runtime::{Core, CoreOptions, FrontendKind};
pub use runtime_state::{
    managed_model_selection_is_pending, resolve_runtime, ActiveModel, ModelAvailability,
    ModelSelectionSource, ModelSelectionState, ModelUnavailableReason, ResolveError, RuntimeInputs,
    RuntimeSelections, RuntimeState, StartupOverrides,
};
pub use signals::Signals;
pub use timers::Timers;

pub use smelt_transcript::transcript_model::{
    Block, BlockId, BlockOrigin, ConfirmChoice, ConfirmRequest, KeptHistoryItem, ToolOutput,
    ToolState, ToolStatus, TranscriptBlockRecord, TranscriptBlockRecordWithId, ViewState,
};
