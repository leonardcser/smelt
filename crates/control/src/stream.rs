//! What a session keeps sending, from this machine or another one.
use crate::remote::{Arrived, Subscription};
use crate::socket::Connection;
use crate::wire::{Answer, Part, Reply, Say};
use crate::SessionError;
use serde_json::Value;
use smelt_jsonrpc::ndjson::Frame;

pub(crate) enum Stream {
    Socket(Connection),
    Remote(Subscription),
}

pub(crate) enum Next {
    Value(Value),
    /// The answer to what the follower asked as `id`.
    Answer {
        id: u64,
        reply: Reply,
    },
    /// What the request `id` brought before its answer.
    Part {
        id: u64,
        part: Value,
    },
    /// The connection is lost, and the session may be too.
    Lost,
    /// The other machine lost the session and stopped looking for it.
    Gone,
}

impl Stream {
    /// Cancel safe.
    pub(crate) async fn next(&mut self) -> Result<Next, SessionError> {
        match self {
            Self::Socket(connection) => match connection.read().await {
                Ok(Some(Frame::Json(value))) if value.get("answer").is_some() => {
                    let Answer { answer, reply } = serde_json::from_value(value)
                        .map_err(|error| format!("invalid session response: {error}"))?;
                    Ok(Next::Answer { id: answer, reply })
                }
                Ok(Some(Frame::Json(value))) if value.get("part_of").is_some() => {
                    let Part { part_of, part } = serde_json::from_value(value)
                        .map_err(|error| format!("invalid session response: {error}"))?;
                    Ok(Next::Part { id: part_of, part })
                }
                Ok(Some(Frame::Json(value))) => Ok(Next::Value(value)),
                Ok(Some(Frame::Malformed)) => Err("the session sent no valid JSON".into()),
                Ok(None) | Err(_) => Ok(Next::Lost),
            },
            Self::Remote(subscription) => match subscription.next().await {
                Some(Arrived::Answer { id, reply }) => Ok(Next::Answer { id, reply }),
                Some(Arrived::Part { id, part }) => Ok(Next::Part { id, part }),
                Some(Arrived::Notification { method, params }) if method == "sessions/closed" => {
                    match params["error"].as_str() {
                        Some(error) => Err(error.into()),
                        None => Ok(Next::Gone),
                    }
                }
                Some(Arrived::Notification { params, .. }) => Ok(Next::Value(params)),
                None => Ok(Next::Lost),
            },
        }
    }

    /// Says something to the session, unless the connection is lost.
    pub(crate) fn say(&mut self, say: Say) {
        match self {
            Self::Socket(connection) => connection.say(serde_json::json!(say)),
            Self::Remote(subscription) => subscription.say(say),
        }
    }
}
