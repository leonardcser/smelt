//! The agent harness: everything smelt does for a conversation except drawing
//! it. A [`session::Session`] runs one session's turns with Lua, tools,
//! permissions and persistence; clients reach it through a
//! [`session::SessionHandle`]. [`headless`] prints a run to stdout; [`acp`]
//! serves a session to an editor over ACP. [`startup`] resolves an agent's
//! configuration and starts its services. The TUI embeds the synchronous
//! [`session_host`] driver to preserve frame and Lua callback ordering.

pub mod acp;
pub mod context_notes;
pub mod control;
pub mod headless;
pub mod session;
pub mod session_host;
pub mod startup;
