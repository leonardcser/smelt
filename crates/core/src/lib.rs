// Self-alias so `#[derive(LuaOpts)]` / `#[derive(LuaAlias)]` emit
// `::smelt_core::...` paths that resolve both inside this crate and
// from downstream consumers.
extern crate self as smelt_core;

#[cfg(test)]
#[global_allocator]
static GLOBAL_ALLOCATOR: allocator::Allocator = allocator::ALLOCATOR;

pub mod acp_agent;
pub mod actions;
pub mod agents;
pub mod allocator;
pub mod commands;
pub mod config;
pub mod confirms;
pub mod context_estimate;
pub mod context_notes;
pub mod credentials;
pub mod custom_commands;
pub mod engine_client;
pub mod file_ref;
pub mod frontmatter;
pub mod fs;
pub mod fs_watch;
pub mod fuzzy;
pub mod git;
pub mod grep;
pub mod headless;
pub mod headless_app;
pub mod history;
pub mod host;
pub mod html;
pub mod http;
pub mod instructions;
pub mod keymap;
pub mod lsp;
pub mod lua;
pub mod managed_models;
pub mod mcp;
pub mod messages;
pub mod modes;
pub mod native_policy;
pub mod notebook;
pub mod output_limit;
pub mod path_display;
pub mod permissions;
pub mod process;
pub mod processes;
pub mod prompt_inputs;
pub mod public_status;
pub mod runner;
pub mod runtime;
pub mod runtime_state;
pub mod session;
pub mod session_control;
pub mod session_host;
pub mod session_id;
pub mod session_runtime;
pub mod session_store;
pub mod signals;
pub mod state;
pub mod timers;
pub mod tools;
pub mod trust;
pub mod utils;
pub mod working;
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
pub use headless::{ColorMode, HeadlessSink, OutputFormat};
pub use headless_app::{HeadlessApp, HeadlessClient, HeadlessExit};
pub use managed_models::{ManagedModels, ManagedModelsStatus, ManagedProviderModels, RefreshToken};
pub use runtime::{Core, FrontendKind};
pub use runtime_state::{
    managed_model_selection_is_pending, resolve_runtime, ActiveModel, ModelAvailability,
    ModelSelectionSource, ModelSelectionState, ModelUnavailableReason, ResolveError, RuntimeInputs,
    RuntimeSelections, RuntimeState, StartupOverrides,
};
pub use session::{ContextCheckpoint, Session};
pub use signals::Signals;
pub use timers::Timers;

pub use smelt_transcript::transcript_model::{
    Block, BlockId, BlockOrigin, ConfirmChoice, ConfirmRequest, KeptHistoryItem, ToolOutput,
    ToolState, ToolStatus, TranscriptBlockRecord, TranscriptBlockRecordWithId, ViewState,
};
