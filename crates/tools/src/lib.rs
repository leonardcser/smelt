//! The tools a coding agent works with: files, search, shell commands,
//! notebooks and the web.
//!
//! `Toolset::builtin(cwd)` offers the built-in tools to a `smelt_kernel`
//! turn; implement `Tool` to add more.

pub mod builtin;
pub mod fs;
pub mod grep;
pub mod html;
pub mod http;
pub mod notebook;
pub mod output_limit;
pub mod path_display;
pub mod process;
mod shell;
mod tool;

pub use tool::{Args, Confinement, Context, Described, Env, Tool, Toolset};
