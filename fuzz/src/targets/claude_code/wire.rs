//! Peer state transitions for frames actually exchanged, including mutations.

use super::{Own, Peer};
use serde_json::Value;

impl Peer {
    pub(super) fn receive_request(&mut self, message: &Value) {
        let id = message["request_id"]
            .as_str()
            .expect("smelt's control requests have IDs");
        let request = &message["request"];
        // Settings, interrupts and context refreshes use a stable ID per
        // operation. Only actions correlate a reply with a unique caller.
        if id.starts_with("smelt-action-") {
            assert!(
                !self.requests.iter().any(|(pending, _)| pending == id),
                "smelt reused pending action ID {id}"
            );
        }
        match request["subtype"].as_str() {
            Some("set_cwd") => self.move_request = Some(id.to_owned()),
            Some("interrupt") => {
                self.interrupted = true;
                if request["cancel_queued"] == true {
                    self.inbox.clear();
                }
            }
            _ => {}
        }
        self.requests.push((id.to_owned(), request.clone()));
    }

    pub(super) fn sent(&mut self, frame: &Value) {
        match frame["type"].as_str() {
            // Mutated frames can start tasks too. Settle every task we announced.
            Some("system") if frame["subtype"] == "task_started" => {
                let Some(id) = frame["task_id"].as_str() else {
                    return;
                };
                if let Some(task) = self.tasks.iter_mut().find(|task| task.id == id) {
                    if frame["run_id"] == format!("run-{:03}", task.run + 1) {
                        task.run += 1;
                        task.live = true;
                        task.tracked = true;
                        task.reported = false;
                        task.patched_terminal = false;
                    }
                    return;
                }
                let launch = frame["tool_use_id"].as_str();
                let root_owned = self
                    .calls
                    .iter()
                    .find(|call| Some(call.id.as_str()) == launch)
                    .is_none_or(|call| call.parent.is_none());
                self.tasks.push(super::Task {
                    id: id.to_owned(),
                    agent: frame["task_type"] == "local_agent",
                    launch: launch.map(str::to_owned),
                    background: frame["is_backgrounded"] == true,
                    live: true,
                    tracked: true,
                    run: 0,
                    patched_terminal: false,
                    reported: false,
                    root_owned,
                });
            }
            Some("control_request") => self.own.push(Own {
                id: frame["request_id"].as_str().unwrap_or_default().to_owned(),
                gate: {
                    let request = &frame["request"];
                    let name = request["tool_name"]
                        .as_str()
                        .or(request["input"]["tool_name"].as_str())
                        .unwrap_or_default();
                    // smelt asks about its own tools when they are called, and
                    // answers these two from its dialogs.
                    !name.starts_with("mcp__smelt__")
                        && !matches!(name, "AskUserQuestion" | "ExitPlanMode")
                },
                answers: 0,
                cancelled: false,
            }),
            // A trust challenge also completes this request. The trusted
            // retry, if any, arrives as a separate request.
            Some("control_response")
                if self
                    .move_request
                    .as_ref()
                    .is_some_and(|id| frame["response"]["request_id"] == *id) =>
            {
                self.move_request = None;
            }
            Some("assistant" | "stream_event") if frame["parent_tool_use_id"].is_null() => {
                self.busy = true;
            }
            // A move emits its own result, not the answer to the prompt.
            Some("result") if self.move_request.is_none() => {
                self.busy = false;
                self.interrupted = false;
                self.stream = None;
            }
            _ => {}
        }
    }
}
