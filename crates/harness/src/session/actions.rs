//! What users do in the UIs that show this session.
//!
//! Every such request has the authority of the user in front of the UI.

use super::sender::{Asker, Sender};
use super::Session;
use futures_util::future::{FutureExt, Shared};
use protocol::ask::{Approval, Ask};
use serde_json::{json, Value};
use smelt_control::wire::Reply;
use smelt_control::Actor;
use smelt_control::{Acted, Action, Prompt};
use smelt_core::lua::ApiCaller;
use smelt_core::part::Part;
use smelt_core::RequestId;
use smelt_kernel::queue::QueueStage;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use tokio::sync::oneshot::{self, error::TryRecvError};

/// How many requests keep their answers. A UI that was away repeats what it did
/// not hear back from, after others may have done a lot.
const KEPT_ANSWERS: usize = 1024;

/// The answer to a request, or to each time that it came.
pub(crate) type Answer = Shared<Pin<Box<dyn Future<Output = Reply> + Send>>>;

fn share(answer: impl Future<Output = Reply> + Send + 'static) -> Answer {
    let answer: Pin<Box<dyn Future<Output = Reply> + Send>> = Box::pin(answer);
    answer.shared()
}

/// The answers to the latest requests, by their keys. A connection may be lost
/// before it brought one, and then the same request comes again.
#[derive(Default)]
pub(crate) struct Answers(VecDeque<(String, Answer)>);

impl Answers {
    pub(crate) fn get(&self, key: &str) -> Option<Answer> {
        let mut answers = self.0.iter();
        let (_, answer) = answers.find(|(known, _)| known == key)?;
        Some(answer.clone())
    }

    pub(crate) fn keep(
        &mut self,
        key: String,
        answer: impl Future<Output = Reply> + Send + 'static,
    ) -> Answer {
        let answer = share(answer);
        self.0.truncate(KEPT_ANSWERS - 1);
        self.0.push_front((key, answer.clone()));
        answer
    }

    /// The answers for the process that goes on with the session.
    pub(super) fn hand_over(&self) -> Vec<(String, Reply)> {
        let answers = self.0.iter().map(|(key, answer)| {
            let reply = tokio::task::unconstrained(answer.clone()).now_or_never();
            // What waits here was done, and gives nothing back any more.
            (
                key.clone(),
                reply.unwrap_or_else(|| Ok(json!(Acted::default()))),
            )
        });
        answers.collect()
    }

    pub(super) fn taken_over(replies: Vec<(String, Reply)>) -> Self {
        let answers = replies.into_iter();
        Self(
            answers
                .map(|(key, reply)| (key, share(std::future::ready(reply))))
                .collect(),
        )
    }
}

pub(crate) enum Done {
    Now(Acted),
    Later(Pin<Box<dyn Future<Output = Result<Acted, String>> + Send>>),
}

impl Done {
    fn nothing_returned() -> Self {
        Self::Now(Acted::default())
    }
}

/// The input that an action gives back to its user.
fn returned(prompt: Option<Prompt>) -> Acted {
    Acted {
        prompt,
        value: Value::Null,
    }
}

pub(crate) const SETTLED: &str = "the request is no longer pending";

impl Session {
    /// Does `action`, for `asker` if it names that.
    pub(crate) fn act(
        &mut self,
        action: Action,
        asker: Option<Asker>,
        caller: ApiCaller,
    ) -> Result<Done, String> {
        match action {
            Action::Submit { prompt, steer } => {
                let stage = if steer {
                    QueueStage::Request
                } else {
                    QueueStage::Turn
                };
                self.act_for_user(asker, |session| {
                    session.submit(prompt, stage);
                    Ok(())
                })
            }
            Action::Continue => self.act_for_user(asker, |session| {
                session.go_on();
                Ok(())
            }),
            Action::Cancel => self.act_for_user(asker, |session| {
                session.cancel();
                Ok(())
            }),
            Action::Unqueue => self.act_for_user(asker, |session| {
                session.return_queue();
                Ok(())
            }),
            Action::Rewind { history_index } => self.act_for_user(asker, |session| {
                session.rewind_to_history_index(history_index, Actor::User);
                Ok(())
            }),
            Action::Answer { request, answer } => {
                self.act_for_user(asker, |session| session.answer_request(&request, answer))
            }
            Action::Restart { now } => {
                self.request_restart(now)?;
                Ok(Done::nothing_returned())
            }
            Action::WithdrawRestart => {
                self.withdraw_restart();
                Ok(Done::nothing_returned())
            }
            Action::Reload { now } => {
                self.request_reload(now);
                Ok(Done::nothing_returned())
            }
            Action::Present { viewer } => {
                self.last_input = self.core.clock.instant_now();
                self.clients.viewers.update(viewer);
                Ok(Done::nothing_returned())
            }
            Action::Leave { viewer, then } => {
                self.clients.viewers.leave(&viewer);
                self.user_left(then);
                Ok(Done::Now(Acted {
                    value: self.quit_is_pending().into(),
                    ..Acted::default()
                }))
            }
            Action::Operation { .. } => Err("an operation answers for itself".into()),
            Action::Call { function, args } => {
                let (reply, answer) = oneshot::channel();
                self.with_lua(|lua| {
                    lua.call_api(&function, args, caller, move |result| {
                        let _ = reply.send(result);
                    })
                })?;
                Ok(Done::Later(Box::pin(async move {
                    let value = answer.await.map_err(|_| "the session stopped the call")??;
                    Ok(Acted {
                        prompt: None,
                        value,
                    })
                })))
            }
        }
    }

    /// Runs `act` for one user, who gets the input that it gives back.
    fn act_for_user(
        &mut self,
        asker: Option<Asker>,
        act: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<Done, String> {
        self.last_input = self.core.clock.instant_now();
        let (sender, mut input) = Sender::new(asker);
        self.sender = Some(sender);
        let done = act(self);
        self.sender = None;
        done?;
        Ok(match input.try_recv() {
            Ok(prompt) => Done::Now(returned(Some(prompt))),
            Err(TryRecvError::Closed) => Done::Now(returned(None)),
            // The session decides first whether it keeps the input. Without
            // an answer it does.
            Err(TryRecvError::Empty) => {
                Done::Later(Box::pin(async move { Ok(returned(input.await.ok())) }))
            }
        })
    }

    fn answer_request(&mut self, request: &str, answer: Value) -> Result<(), String> {
        match RequestId::parse(request) {
            Some(RequestId::Tool(id)) => {
                let approval: Approval =
                    serde_json::from_value(answer).map_err(|error| error.to_string())?;
                self.settle_approval(id, approval, Actor::User)
            }
            Some(RequestId::Question(id)) => {
                let question = self.core.questions.take(id).ok_or(SETTLED)?;
                let sink = self.lua.shared().resume_sink();
                sink.resolve_with(question.task, move |lua| {
                    smelt_core::lua::value::from_json(lua, &answer)
                });
                Ok(())
            }
            // The approver of a change has a key.
            Some(RequestId::Change(_)) | None => Err(SETTLED.into()),
        }
    }

    /// What the session waits for its user to decide.
    pub(super) fn asks(&self) -> Vec<Ask> {
        let tools = self.core.confirms.iter().map(|(handle, entry)| Ask::Tool {
            request: RequestId::Tool(handle).to_string(),
            call: Box::new((*entry.shown).clone()),
        });
        let questions = self.core.questions.pending();
        let questions = questions.map(|(id, question)| Ask::Question {
            request: RequestId::Question(id).to_string(),
            name: question.name.clone(),
            data: question.data.clone(),
        });
        let review = crate::control::review(self);
        tools.chain(questions).chain(review).collect()
    }
}

#[tokio::test]
async fn the_next_process_knows_what_was_done() {
    let mut answers = Answers::default();
    drop(answers.keep("done".into(), async { Ok("text".into()) }));
    drop(answers.keep("refused".into(), async { Err("no".into()) }));
    drop(answers.keep("waits".into(), std::future::pending()));

    let handed = serde_json::to_string(&answers.hand_over()).unwrap();
    let next = Answers::taken_over(serde_json::from_str(&handed).unwrap());
    let answer = |key| next.get(key).expect("the request came before");
    assert_eq!(answer("done").await.unwrap(), "text");
    assert_eq!(answer("refused").await.unwrap_err().to_string(), "no");
    assert_eq!(answer("waits").await.unwrap(), json!({}));
    assert_eq!(next.0[0].0, "waits");
}

#[tokio::test]
async fn a_repeated_request_gets_the_answer_that_a_lost_connection_did_not_bring() {
    let mut answers = Answers::default();
    let (decided, answer) = oneshot::channel::<Value>();
    let answer = async { Ok(answer.await.map_err(|_| "dropped".to_owned())?) };
    drop(answers.keep("key".into(), answer));

    let again = answers.get("key").expect("the request came before");
    decided.send("given back".into()).unwrap();
    assert_eq!(again.await.unwrap(), "given back");
    assert!(answers.get("another").is_none());
}
