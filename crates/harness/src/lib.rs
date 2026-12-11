//! The agent harness: everything smelt does for a conversation except drawing
//! it. [`runner::Runner`] runs a session's turns with Lua, tools, permissions
//! and persistence, and reports to a [`runner::Client`]. [`headless`] prints a
//! run to stdout; [`acp`] serves sessions to an editor over ACP. [`startup`]
//! resolves an agent's configuration and starts its services.

pub mod acp;
pub mod context_notes;
pub mod headless;
pub mod runner;
pub mod session_host;
pub mod startup;
