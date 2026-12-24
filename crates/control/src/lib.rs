//! Control an opted-in local smelt session without loading the engine, Lua or storage.
//! A [`Client`] names one session, and finds it again after its process restarts.
//!
//! ```no_run
//! # async fn review(session: &str) -> Result<(), smelt_control::SessionError> {
//! let client = smelt_control::Client::connect(session)?;
//! let job = client.submit("Review the parser").await?;
//! let answer = job.wait().await?;
//! println!("turn {}: {:?}", answer.turn, answer.text);
//! # Ok(()) }
//! ```
//!
//! [`Receipt::cancel`] targets one submission, even while queued. Dropping a
//! waiter never cancels work. The session keeps the results of its latest turns
//! with its history. Use [`Client::submit_keyed`] to retry without sending twice.

pub mod approval;
mod client;
pub mod door;
mod inspection;
pub mod public_status;
#[cfg_attr(not(unix), path = "socket_unsupported.rs")]
mod socket;
mod start;
pub mod terminal_command;
#[cfg(unix)]
pub mod window;
#[doc(hidden)]
pub mod wire;

pub use approval::{public_key, sign};
#[cfg(unix)]
pub use client::attach;
pub use client::{
    attachable, list, reachable, running, stdio, watch, Client, CommandInfo, Decision, EventStream,
    Receipt, Request, Saved, Submission, Watch,
};
pub use door::Door;
pub use inspection::*;
pub use protocol::managed_usage::{CachedUsage, ManagedUsageReport, PricingSource, Rates};
pub use protocol::session::{
    ControlError, DirectoryAccess, Outcome, Page, Role, Row, SessionChange, SessionError,
    SubmissionId, SubmissionInfo, SubmissionState, TurnAnswer, TurnPage, TurnPause, TurnRecord,
    TurnSummary, View,
};
pub use protocol::{Access, AgentMode, ReasoningEffort};
pub use start::{detach, Launcher, Start, Started};
use wire::Operation;
