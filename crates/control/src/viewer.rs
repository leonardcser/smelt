//! A UI in front of a user that shows a session.
use crate::client::request_key;
use crate::Client;
use serde::{Deserialize, Serialize};

/// The UI, as the session knows it. The session runs on for its user as long
/// as one follows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewerPresence {
    /// Names it to the session, also after a lost connection.
    pub id: String,
    /// Its process, on the machine of the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// The user looks at it.
    #[serde(default)]
    pub focused: bool,
    /// It shows the session beside others. The session counts on it only while
    /// the user looks at it or left something in it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub preview: bool,
    /// Why ending the session would lose something in it, such as an unsent
    /// prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holds: Option<String>,
}

impl ViewerPresence {
    /// This process, as `client` reaches its session.
    pub fn of(client: &Client) -> Self {
        Self {
            id: request_key(),
            pid: client.host().is_here().then(std::process::id),
            focused: true,
            preview: false,
            holds: None,
        }
    }
}
