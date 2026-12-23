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
mod inspection;
pub mod public_status;
#[cfg_attr(not(unix), path = "socket_unsupported.rs")]
mod socket;
#[doc(hidden)]
pub mod wire;

pub use approval::{public_key, sign};
pub use client::{
    list, reachable, stdio, watch, Client, CommandInfo, Decision, EventStream, Receipt, Request,
    Submission, Watch,
};
pub use inspection::*;
pub use protocol::managed_usage::{CachedUsage, ManagedUsageReport, PricingSource, Rates};
pub use protocol::session::{
    ControlError, DirectoryAccess, Outcome, Page, Role, Row, SessionChange, SessionError,
    SubmissionId, SubmissionState, TurnAnswer, TurnPage, TurnPause, TurnRecord, TurnSummary,
};
pub use protocol::{Access, AgentMode, ReasoningEffort};
use wire::{Envelope, Operation};
