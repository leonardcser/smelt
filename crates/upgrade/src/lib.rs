//! Replaces a running program with a build that its GitHub repository
//! published.
//!
//! A repository publishes archives with a `SHA256SUMS` file: one release for
//! each version, and the release [`main_build`] for the commits of `main` that
//! passed its tests. [`Program::install`] downloads an archive, verifies it,
//! runs the program in it once and swaps it in. Whatever fails before the swap
//! leaves the installed program as it is.

mod install;
pub mod main_build;

pub use install::{Archive, Identity, Lock, Program, Step};
