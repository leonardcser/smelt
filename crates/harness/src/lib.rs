//! The agent harness: everything smelt does for a conversation except drawing
//! it. A [`session::Session`] runs the turns of one session with Lua, tools,
//! permissions and persistence, and UIs in other processes follow it.

pub mod context_notes;
pub mod control;
pub mod releases;
pub mod session;
#[cfg(any(test, feature = "harness"))]
pub mod testing;
pub mod transcript;
