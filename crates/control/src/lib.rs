//! Find, start, follow and drive smelt sessions, without loading the engine, Lua
//! or storage. A [`Host`] is where sessions live: this machine or another one.
//! Everything works the same on each. A [`Client`] is one session, and finds it
//! again after its process restarts.
//!
//! ```no_run
//! use smelt_control::Host;
//! # async fn review(session: &str) -> Result<(), smelt_control::SessionError> {
//! // An address such as `dev-vm/<id>` names a session of another machine.
//! let client = Host::here().find(session).await?;
//! let job = client.submit("Review the parser").await?;
//! let answer = job.wait().await?;
//! println!("turn {}: {:?}", answer.turn, answer.text);
//! # Ok(()) }
//! ```
//!
//! [`Receipt::cancel`] targets one submission, even while queued. Dropping a
//! waiter never cancels work. The session keeps the results of its latest turns
//! with its history. Use [`Client::submit_keyed`] to retry without sending twice.
//!
//! A UI follows a session and applies each update to a mirror of it. What its
//! user does is an [`Action`].
//!
//! ```no_run
//! use smelt_control::{feed::Mirror, Action, Followed, Host};
//! # async fn show(session: &str) -> Result<(), smelt_control::SessionError> {
//! let client = Host::ssh("dev-vm").session(session);
//! let mut follow = client.follow(None).await?;
//! let prompt = "Review the parser".into();
//! // The session gets it while the loop below runs.
//! let sent = follow.handle().act(Action::Submit { prompt, steer: false });
//! let mut mirror = Mirror::default();
//! while let Some(next) = follow.next().await? {
//!     let Followed::Update(update) = next else { continue };
//!     if mirror.apply(*update).is_err() {
//!         follow.handle().start_over();
//!     }
//!     println!("{} entries", mirror.entries().len());
//! }
//! # Ok(()) }
//! ```

mod action;
pub mod approval;
mod bridge;
mod client;
pub mod door;
mod follow;
mod guest;
mod host;
mod inspection;
mod local;
mod outbox;
mod program;
pub mod public_status;
#[cfg_attr(not(unix), path = "reception_unsupported.rs")]
mod reception;
mod remote;
#[cfg_attr(not(unix), path = "shared_unsupported.rs")]
mod shared;
mod socket;
mod start;
mod store;
mod stream;
#[doc(hidden)]
pub mod transport;
mod viewer;
mod watch;
#[doc(hidden)]
pub mod wire;

pub use action::{Acted, Action, Afterwards, Image, Prompt};
pub use approval::{public_key, sign};
pub use bridge::serve;
pub use client::{Client, CommandInfo, Decision, EventStream, Receipt, Request, Submission};
use door::Door;
pub use follow::{Answered, Calling, Delivery, Follow, FollowHandle, Followed};
#[doc(hidden)]
pub use follow::{Answers, Order, Orders};
pub use guest::{accept, share, GuestName};
pub use host::{Host, HOST_IDLE_EXIT};
pub use inspection::*;
pub use local::Here;
pub use program::Program;
pub use protocol::ask::{Approval, Ask, ConfirmChoice, ToolRequest};
pub use protocol::feed;
pub use protocol::managed_usage::{CachedUsage, ManagedUsageReport, PricingSource, Rates};
pub use protocol::session::{
    Actor, ControlError, DirectoryAccess, EndedHow, Ending, Outcome, Page, Role, Row,
    SessionChange, SessionError, SubmissionId, SubmissionInfo, SubmissionState, TurnAnswer,
    TurnPage, TurnPause, TurnRecord, TurnSummary, View,
};
pub use protocol::{Access, AgentMode, ReasoningEffort, UsageTotal};
pub use start::{detach, Launcher, Start, Started};
pub use store::{Match, SavedProject, SavedSession, Store, UsageBy, UsageGroup, UsageQuery};
pub use viewer::Viewer;
pub use watch::Watch;
use wire::Operation;
