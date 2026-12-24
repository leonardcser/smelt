/// Route the tui test binary through the counting global allocator so the
/// per-event allocation snapshots in tests see real numbers. Production
/// builds install the allocator in `src/main.rs`.
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: smelt_core::allocator::Allocator = smelt_core::allocator::ALLOCATOR;

pub mod app;
pub mod auto_reload;
#[cfg(any(test, feature = "transcript-fixture"))]
pub mod benchmark_config;
pub(crate) mod commands;
pub(crate) mod content;
pub(crate) mod format;
#[cfg(all(test, feature = "harness"))]
mod prompt_benchmarks;
#[cfg(all(test, feature = "transcript-bench"))]
mod transcript_benchmarks;
#[cfg(all(test, feature = "transcript-bench"))]
mod transcript_layout_bench;
pub use smelt_core::fuzzy;
pub(crate) mod keymap;
pub mod lua;
pub use lua::{
    is_release_build, BUILD_SHA, BUILD_TAG, BUILD_TARGET, DISPLAY, SOURCE_BUILD_VERSION,
};
pub const BUILD_REVISION: &str = env!("SMELT_BUILD_REVISION");
pub use smelt_mcp;
pub mod program_resume;
pub mod releases;
pub mod signals;
pub(crate) mod sleep_inhibit;
pub use smelt_core::state;
pub use smelt_transcript::content::highlight::warm_up_syntect;
pub(crate) mod input;
pub(crate) mod term_input;
#[cfg(all(unix, feature = "harness"))]
pub use term_input::InputDecoder;
#[cfg(any(test, feature = "harness"))]
pub(crate) mod session_fixtures;
pub(crate) mod term_setup;
pub(crate) mod terminal_colors;
pub(crate) mod terminal_command;
pub(crate) mod text_edit;
pub mod theme;
pub mod window;
pub use ::smelt_edit;

pub use smelt_core::attachment;
pub use smelt_core::lua::{CommandArgs, CommandSpec, FlagKind, FlagSpec, FlagValue, Operand};

/// Render a complete session through the production transcript builder for dev fixtures.
#[cfg(feature = "transcript-fixture")]
pub fn project_session_transcript_records(
    session: &smelt_session::Session,
) -> Result<Vec<smelt_store::StoredTranscriptBlock>, smelt_store::StoreError> {
    app::transcript_rebuild::project_session_transcript_records(session)
}
