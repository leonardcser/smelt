/// Route the tui test binary through the counting global allocator so the
/// per-event allocation snapshots in tests see real numbers. Production
/// builds install the allocator in `src/main.rs`.
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: smelt_core::allocator::Allocator = smelt_core::allocator::ALLOCATOR;

pub mod app;
#[cfg(any(test, feature = "transcript-fixture"))]
pub mod benchmark_config;
mod commands;
mod content;
mod format;
mod input;
mod keymap;
pub mod lua;
pub mod program_resume;
#[cfg(all(test, feature = "harness"))]
mod prompt_benchmarks;
#[cfg(any(test, feature = "harness"))]
mod session_fixtures;
pub mod signals;
mod term_input;
mod term_setup;
mod terminal_colors;
mod terminal_command;
mod text_edit;
pub mod theme;
#[cfg(all(test, feature = "transcript-bench"))]
mod transcript_benchmarks;
#[cfg(all(test, feature = "transcript-bench"))]
mod transcript_layout_bench;
pub mod window;

pub use smelt_transcript::content::highlight::warm_up_syntect;
#[cfg(all(unix, feature = "harness"))]
pub use term_input::InputDecoder;
