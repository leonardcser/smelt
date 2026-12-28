//! What a user does in a UI that shows the session.
//!
//! A UI has the authority of the person in front of it, as their terminal
//! does. The session takes an [`Action`] from any process of its user, and
//! asks nobody to approve it.
use crate::{Operation, ViewerPresence};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Prompt text with its images.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prompt {
    /// Names each image where it belongs, as `[label]`.
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
    /// The text was pasted, so a leading `!` runs nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pasted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Image {
    pub label: String,
    /// A `data:` URL with the bytes.
    pub url: String,
    /// Where its `[label]` starts in the text, in bytes. Without it, the image
    /// takes the first one that is free.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<usize>,
}

impl From<String> for Prompt {
    fn from(text: String) -> Self {
        Self {
            text,
            ..Self::default()
        }
    }
}

impl From<&str> for Prompt {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl From<Prompt> for protocol::Content {
    fn from(prompt: Prompt) -> Self {
        let images = prompt.images.into_iter();
        let images = images.map(|image| (image.label, image.url));
        Self::with_images(prompt.text, images.collect())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// Send the prompt. A command of the session or `!shell` runs as if typed
    /// in its own terminal.
    Submit {
        prompt: Prompt,
        /// For the next model request instead of the next turn.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        steer: bool,
    },
    /// Go on without a new prompt: resume a stopped turn, or bring the next
    /// queued input forward.
    Continue,
    /// Cancel what the session works on.
    Cancel,
    /// Take the queued input back.
    Unqueue,
    /// Go back to before the message at `history_index`, which returns to the
    /// prompt.
    Rewind { history_index: usize },
    /// Decide what the session asks, by the ID of the request.
    Answer { request: String, answer: Value },
    /// Go on in a new process of the installed smelt.
    Restart {
        /// End what runs. Otherwise a running turn goes on there, from its
        /// next model request.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        now: bool,
    },
    /// Stay, if a restart still waits for the running turn.
    WithdrawRestart,
    /// Read the config and the agent's instructions again, after the running
    /// turn.
    Reload {
        /// Before the turn's next model request instead.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        now: bool,
    },
    /// The UI `viewer`, which shows the session, is like this now.
    Present { viewer: ViewerPresence },
    /// The UI `viewer` closes. Returns whether the session ends with it.
    Leave { viewer: String, then: Afterwards },
    /// Run an operation without the limits of control.
    Operation { operation: Box<Operation> },
    /// Call a function of the session's Lua, such as `process.list`.
    Call {
        function: String,
        #[serde(default)]
        args: Vec<Value>,
    },
}

impl Action {
    /// Whether it is only for whoever waits for the answer, and ends without
    /// them.
    pub fn is_for_its_answer(&self) -> bool {
        match self {
            Self::Call { .. } => true,
            Self::Operation { operation } => matches!(**operation, Operation::FindEntry(_)),
            _ => false,
        }
    }
}

/// What becomes of a session whose UI closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Afterwards {
    /// It ends now, unless another UI shows it.
    End,
    /// It ends once it has nothing left to do without its user, unless it is
    /// meant to run in the background.
    Finish,
    /// It runs in the background from now on.
    Keep,
}

/// What an [`Action`] leaves the user with.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Acted {
    /// Text that goes back to the prompt, such as a cancelled message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<Prompt>,
    /// What the action returned.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub value: Value,
}
