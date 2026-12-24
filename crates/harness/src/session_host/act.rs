//! What users do in UIs that show this session from elsewhere.
//!
//! Every such request has the authority of the user in front of the UI, as
//! keys typed into the session's own terminal do.
use super::SessionFrontend;
use crate::control::nonce;
use protocol::ask::{Approval, Ask};
use serde_json::Value;
use smelt_control::{Acted, Action, Prompt};
use smelt_core::lua::ApiCaller;
use smelt_core::Core;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use tokio::sync::oneshot;

/// Input a user sent from a UI elsewhere.
pub enum Input {
    Submit { prompt: Prompt, steer: bool },
    Continue,
    Cancel,
    Unqueue,
    Rewind { history_index: usize },
}

/// How many requests stay known, so that a retry does nothing.
const KNOWN_KEYS: usize = 64;

/// The keys of the latest requests.
#[derive(Default)]
pub(crate) struct Keys(VecDeque<String>);

impl Keys {
    /// Whether `key` came before.
    pub(crate) fn repeats(&mut self, key: Option<String>) -> bool {
        let Some(key) = key else {
            return false;
        };
        if self.0.contains(&key) {
            return true;
        }
        self.0.truncate(KNOWN_KEYS - 1);
        self.0.push_front(key);
        false
    }
}

/// What input leaves for the prompt of the user who sent it.
pub enum Returned {
    Now(Option<Prompt>),
    /// The session decides first whether it keeps the input. Without a prompt
    /// it does.
    Later(oneshot::Receiver<Prompt>),
}

pub(crate) enum Done {
    Now(Acted),
    Later(Pin<Box<dyn Future<Output = Result<Acted, String>> + Send>>),
}

impl From<Returned> for Done {
    fn from(returned: Returned) -> Self {
        let acted = |prompt| Acted {
            prompt,
            value: Value::Null,
        };
        match returned {
            Returned::Now(prompt) => Self::Now(acted(prompt)),
            Returned::Later(prompt) => {
                Self::Later(Box::pin(async move { Ok(acted(prompt.await.ok())) }))
            }
        }
    }
}

pub(crate) fn act(
    owner: &mut impl SessionFrontend,
    action: Action,
    caller: Option<ApiCaller>,
) -> Result<Done, String> {
    let input = match action {
        Action::Submit { prompt, steer } => Input::Submit { prompt, steer },
        Action::Continue => Input::Continue,
        Action::Cancel => Input::Cancel,
        Action::Unqueue => Input::Unqueue,
        Action::Rewind { history_index } => Input::Rewind { history_index },
        Action::Answer { request, answer } => {
            let request = request
                .strip_prefix(nonce()?)
                .and_then(|request| request.strip_prefix(':'))
                .ok_or(SETTLED)?;
            let returned = owner.with_empty_prompt(|owner| self::answer(owner, request, answer))?;
            return Ok(returned.into());
        }
        Action::Restart { now } => {
            owner.restart(now)?;
            return Ok(Done::Now(Acted::default()));
        }
        Action::Reload { now } => {
            owner.reload(now)?;
            return Ok(Done::Now(Acted::default()));
        }
        Action::Present { viewer } => {
            owner.runtime_mut().viewers.update(viewer);
            return Ok(Done::Now(Acted::default()));
        }
        Action::Leave { viewer, then } => {
            owner.runtime_mut().viewers.leave(&viewer);
            return Ok(Done::Now(Acted {
                value: owner.viewer_left(then).into(),
                ..Acted::default()
            }));
        }
        Action::Operation { .. } => return Err("an operation answers for itself".into()),
        Action::Call { function, args } => {
            let (reply, answer) = oneshot::channel();
            let lua = owner.lua();
            owner.lend(|| {
                lua.call_api(&function, args, caller, move |result| {
                    let _ = reply.send(result);
                })
            })?;
            return Ok(Done::Later(Box::pin(async move {
                let value = answer.await.map_err(|_| "the session stopped the call")??;
                Ok(Acted {
                    prompt: None,
                    value,
                })
            })));
        }
    };
    let returned = owner.with_empty_prompt(|owner| owner.take_input(input))?;
    Ok(returned.into())
}

const SETTLED: &str = "the request is no longer pending";

/// Settle `request`, which names it within this process.
pub fn answer(
    owner: &mut impl SessionFrontend,
    request: &str,
    answer: Value,
) -> Result<(), String> {
    let (kind, id) = request.split_once(':').ok_or(SETTLED)?;
    let id: u64 = id.parse().map_err(|_| SETTLED)?;
    match kind {
        "tool" => {
            let approval: Approval =
                serde_json::from_value(answer).map_err(|error| error.to_string())?;
            owner.answer_permission(id, approval)
        }
        "question" => {
            let question = owner.core().questions.take(id).ok_or(SETTLED)?;
            let sink = owner.lua().shared().resume_sink();
            sink.resolve_with(question.task, move |lua| {
                smelt_core::lua::value::from_json(lua, &answer)
            });
            Ok(())
        }
        _ => Err(SETTLED.into()),
    }
}

/// What the session waits for its user to decide.
pub(super) fn asks(owner: &mut impl SessionFrontend) -> Result<Vec<Ask>, String> {
    let nonce = nonce()?;
    let tools = |core: &Core| -> Vec<Ask> {
        let handles = core.confirms.handles().into_iter();
        handles
            .filter_map(|handle| {
                Some(Ask::Tool {
                    request: format!("{nonce}:tool:{handle}"),
                    call: Box::new((**core.confirms.get(handle)?.shown.as_ref()?).clone()),
                })
            })
            .collect()
    };
    let core = owner.core();
    let mut asks = tools(core);
    asks.extend(
        core.questions
            .pending()
            .map(|(id, question)| Ask::Question {
                request: format!("{nonce}:question:{id}"),
                name: question.name.clone(),
                data: question.data.clone(),
            }),
    );
    asks.extend(crate::control::review(owner));
    Ok(asks)
}
