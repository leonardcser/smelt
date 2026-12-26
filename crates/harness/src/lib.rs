//! The agent harness: everything smelt does for a conversation except drawing
//! it. A [`session::Session`] runs the turns of one session with Lua, tools,
//! permissions and persistence, and UIs in other processes follow it.
//! [`startup`] resolves what a process starts with, and [`lifecycle`] is what
//! a session and a UI have in common.

pub mod context_notes;
pub mod control;
pub mod latest_work;
pub mod lifecycle;
pub mod managed_models;
pub mod releases;
pub mod session;
pub mod startup;
#[cfg(any(test, feature = "harness"))]
pub mod testing;
pub mod transcript;
