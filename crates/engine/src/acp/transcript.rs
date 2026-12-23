//! An ACP agent's session updates as smelt's transcript events and history.
//!
//! The agent streams one answer per prompt: message text, thoughts and tool
//! calls, interleaved. smelt records it as steps: the text and thoughts
//! before a run of tool calls, then the calls. A step joins the history once
//! its calls have their results, so the history never holds a call without one.

use super::schema as acp;
use super::tools::Call;
use crate::EngineEventSender;
use protocol::TurnEvent;
use protocol::{
    displayed_tool_name, AssistantStep, Content, EngineEvent, HistoryItem, InvocationId,
    ReasoningKind, ToolInvocation, ToolOutcome,
};
use serde_json::json;
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Default)]
struct Step {
    text: String,
    reasoning: String,
    tools: Vec<ToolInvocation>,
    remaining: HashSet<String>,
}

impl Step {
    fn is_empty(&self) -> bool {
        self.text.is_empty() && self.reasoning.is_empty() && self.tools.is_empty()
    }
}

/// A tool call of the agent, by its ID.
struct Tracked {
    invocation: InvocationId,
    call: Call,
    started_at: u64,
    /// The call has its result; later updates of it change nothing.
    finished: bool,
}

pub(super) struct Transcript {
    /// The items recorded since the host last took them.
    pub(super) committed: Vec<HistoryItem>,
    /// The step the agent streams.
    current: Step,
    /// Steps whose calls still run.
    pending: VecDeque<Step>,
    calls: HashMap<String, Tracked>,
    /// The thought streaming now, by its reasoning part ID.
    thought: Option<(String, String)>,
    next_thought: u64,
    tx: EngineEventSender,
    provider: String,
    turn_id: u64,
    next_index: usize,
}

impl Transcript {
    pub(super) fn new(tx: EngineEventSender, provider: String, turn_id: u64) -> Self {
        Self {
            committed: Vec::new(),
            current: Step::default(),
            pending: VecDeque::new(),
            calls: HashMap::new(),
            thought: None,
            next_thought: 0,
            tx,
            provider,
            turn_id,
            next_index: 0,
        }
    }

    pub(super) fn route(&mut self, tx: EngineEventSender) {
        self.tx = tx;
    }

    /// Continues on another turn, numbering history from `next_index`.
    pub(super) fn retarget(&mut self, tx: EngineEventSender, turn_id: u64, next_index: usize) {
        self.tx = tx;
        self.turn_id = turn_id;
        self.next_index = next_index;
        self.calls.retain(|_, tracked| !tracked.finished);
    }

    fn emit(&self, event: EngineEvent) {
        let _ = self.tx.send(event);
    }

    /// Records `item`, which the agent has now seen.
    pub(super) fn append(&mut self, item: HistoryItem) {
        self.emit(EngineEvent::Turn(TurnEvent::HistoryAppended {
            turn_id: self.turn_id,
            delta: protocol::HistoryDelta::new(self.next_index, vec![item.clone()]),
        }));
        self.next_index += 1;
        self.committed.push(item);
    }

    /// Records steers the agent now has.
    pub(super) fn steered(&mut self, ids: Vec<protocol::SteerId>, items: Vec<HistoryItem>) {
        self.emit(EngineEvent::Turn(TurnEvent::Steered {
            turn_id: self.turn_id,
            ids,
            delta: protocol::HistoryDelta::new(self.next_index, items.clone()),
        }));
        self.next_index += items.len();
        self.committed.extend(items);
    }

    /// The invocation of call `id`, tracking it if smelt has not seen it yet.
    pub(super) fn invocation(
        &mut self,
        id: &str,
        call: impl FnOnce() -> Call,
        now_ms: u64,
    ) -> InvocationId {
        self.calls
            .entry(id.to_owned())
            .or_insert_with(|| Tracked {
                invocation: protocol::InvocationId::next(),
                call: call(),
                started_at: now_ms,
                finished: false,
            })
            .invocation
    }

    /// The call `id` as smelt knows it.
    pub(super) fn call(&self, id: &str) -> Option<&Call> {
        self.calls.get(id).map(|tracked| &tracked.call)
    }

    pub(super) fn update(&mut self, update: acp::SessionUpdate, now_ms: u64) {
        match update {
            acp::SessionUpdate::AgentMessageChunk(chunk) => {
                if let Some(text) = text_of(&chunk.content) {
                    self.text(&text);
                }
            }
            acp::SessionUpdate::AgentThoughtChunk(chunk) => {
                if let Some(text) = text_of(&chunk.content) {
                    self.thought(&text);
                }
            }
            acp::SessionUpdate::ToolCall(call) => self.tool_call(&call, now_ms),
            acp::SessionUpdate::ToolCallUpdate(update) => self.tool_update(update, now_ms),
            acp::SessionUpdate::UsageUpdate(usage) => {
                self.emit(EngineEvent::ContextTokens {
                    tokens: usage.used.min(u64::from(u32::MAX)) as u32,
                });
            }
            _ => {}
        }
    }

    fn text(&mut self, text: &str) {
        self.end_thought();
        if !self.current.tools.is_empty() {
            self.close_step();
        }
        self.current.text.push_str(text);
        self.emit(EngineEvent::Turn(TurnEvent::TextDelta {
            delta: text.to_owned(),
        }));
    }

    fn thought(&mut self, text: &str) {
        if !self.current.tools.is_empty() {
            self.close_step();
        }
        let (id, content) = self.thought.get_or_insert_with(|| {
            self.next_thought += 1;
            let id = format!("acp-thought:{}:{}", self.turn_id, self.next_thought);
            let _ = self
                .tx
                .send(EngineEvent::Turn(TurnEvent::ReasoningPartStarted {
                    id: id.clone(),
                    kind: ReasoningKind::Raw,
                }));
            (id, String::new())
        });
        content.push_str(text);
        let id = id.clone();
        self.current.reasoning.push_str(text);
        self.emit(EngineEvent::Turn(TurnEvent::ReasoningPartDelta {
            id,
            kind: ReasoningKind::Raw,
            delta: text.to_owned(),
            title: None,
        }));
    }

    fn end_thought(&mut self) {
        if let Some((id, content)) = self.thought.take() {
            self.emit(EngineEvent::Turn(TurnEvent::ReasoningPartFinished {
                id,
                kind: ReasoningKind::Raw,
                title: None,
                content,
            }));
        }
    }

    fn tool_call(&mut self, call: &acp::ToolCall, now_ms: u64) {
        let id = call.tool_call_id.clone();
        let invocation = self.invocation(&id, || Call::new(call), now_ms);
        if let Some(tracked) = self.calls.get_mut(&id) {
            tracked.call = Call::new(call);
        }
        self.start(&id, invocation, now_ms);
        self.settle(
            &id,
            Some(call.status),
            Some(&call.content[..]),
            call.raw_output.as_ref(),
            now_ms,
        );
    }

    fn tool_update(&mut self, update: acp::ToolCallUpdate, now_ms: u64) {
        let id = update.tool_call_id.clone();
        let invocation = self.invocation(&id, || Call::from_update(&update), now_ms);
        if let Some(tracked) = self.calls.get_mut(&id) {
            tracked.call.update(&update);
        }
        self.start(&id, invocation, now_ms);
        self.settle(
            &id,
            update.status,
            update.content.as_deref(),
            update.raw_output.as_ref(),
            now_ms,
        );
    }

    /// Shows call `id` once, as part of the current step.
    fn start(&mut self, id: &str, invocation_id: InvocationId, now_ms: u64) {
        let shown = self.current.tools.iter().any(|tool| tool.call_id == id)
            || self
                .pending
                .iter()
                .any(|step| step.tools.iter().any(|tool| tool.call_id == id));
        let Some(call) = self
            .calls
            .get(id)
            .filter(|tracked| !shown && !tracked.finished)
            .map(|tracked| tracked.call.clone())
        else {
            return;
        };
        self.end_thought();
        let args = call.args();
        let name = displayed_tool_name(Some(&self.provider), call.name());
        self.emit(EngineEvent::Turn(TurnEvent::ToolStarted {
            invocation_id,
            call_id: id.into(),
            tool_name: name,
            args: args.clone(),
            called_at_ms: now_ms,
        }));
        self.current.remaining.insert(id.to_owned());
        self.current.tools.push(ToolInvocation {
            call_id: id.into(),
            name: call.name().into(),
            arguments: serde_json::to_string(&args).unwrap_or_default(),
            result: ToolOutcome::new("The agent did not return a tool result".into(), true, None),
            elapsed_ms: None,
            called_at_ms: Some(now_ms),
            provider: Some(self.provider.clone()),
        });
    }

    /// Records call `id`'s result once its status says it finished.
    fn settle(
        &mut self,
        id: &str,
        status: Option<acp::ToolCallStatus>,
        content: Option<&[acp::ToolCallContent]>,
        raw_output: Option<&serde_json::Value>,
        now_ms: u64,
    ) {
        let failed = match status {
            Some(acp::ToolCallStatus::Completed) => false,
            Some(acp::ToolCallStatus::Failed) => true,
            _ => return,
        };
        let result = outcome(content.unwrap_or_default(), raw_output, failed);
        self.finish_call(id, result, now_ms);
    }

    fn finish_call(&mut self, id: &str, result: ToolOutcome, now_ms: u64) {
        let Some(tracked) = self.calls.get_mut(id).filter(|tracked| !tracked.finished) else {
            return;
        };
        tracked.finished = true;
        let invocation_id = tracked.invocation;
        let elapsed_ms = Some(now_ms.saturating_sub(tracked.started_at));
        let steps = self
            .pending
            .iter_mut()
            .chain(std::iter::once(&mut self.current));
        for step in steps {
            if !step.remaining.remove(id) {
                continue;
            }
            let Some(tool) = step.tools.iter_mut().find(|tool| tool.call_id == id) else {
                continue;
            };
            tool.result = result.clone();
            tool.elapsed_ms = elapsed_ms;
            let tool_name = tool.displayed_name();
            self.emit(EngineEvent::Turn(TurnEvent::ToolFinished {
                tool_name,
                invocation_id,
                call_id: id.into(),
                result,
                elapsed_ms,
            }));
            break;
        }
        self.flush();
    }

    /// Ends the step the agent streams; it joins the history once its calls
    /// have their results.
    fn close_step(&mut self) {
        let step = std::mem::take(&mut self.current);
        if !step.is_empty() {
            self.emit(EngineEvent::Turn(TurnEvent::ResponseDraftAccepted));
            self.pending.push_back(step);
        }
        self.flush();
    }

    fn flush(&mut self) {
        while self
            .pending
            .front()
            .is_some_and(|step| step.remaining.is_empty())
        {
            let step = self.pending.pop_front().expect("checked front");
            self.append(HistoryItem::Assistant(AssistantStep::with_invocations(
                (!step.text.is_empty()).then(|| Content::text(step.text)),
                (!step.reasoning.is_empty()).then_some(step.reasoning),
                Vec::new(),
                step.tools,
            )));
        }
    }

    /// Ends the agent's answer: its last step joins the history, and calls
    /// still running end with `unfinished` as their result.
    pub(super) fn finish(&mut self, unfinished: &str, now_ms: u64) {
        self.end_thought();
        let running: Vec<String> = self
            .pending
            .iter()
            .chain(std::iter::once(&self.current))
            .flat_map(|step| step.remaining.iter().cloned())
            .collect();
        for id in running {
            self.finish_call(&id, ToolOutcome::new(unfinished.into(), true, None), now_ms);
        }
        self.close_step();
    }

    /// Forgets what the answer had not finished, without recording it.
    pub(super) fn abandon(&mut self) {
        self.end_thought();
        self.current = Step::default();
        self.pending.clear();
        self.calls.clear();
    }
}

/// The text of a content block, if it has any.
fn text_of(content: &acp::ContentBlock) -> Option<String> {
    match content {
        acp::ContentBlock::Text(text) => Some(text.text.clone()),
        acp::ContentBlock::ResourceLink(link) => Some(format!("[{}]({})", link.name, link.uri)),
        _ => None,
    }
}

/// A call's result from what the agent reported: its text, and a file edit
/// in the shape of smelt's `edit_file` so the transcript shows the diff.
fn outcome(
    content: &[acp::ToolCallContent],
    raw_output: Option<&serde_json::Value>,
    failed: bool,
) -> ToolOutcome {
    let mut text = Vec::new();
    let mut edit = None;
    let mut images = Vec::new();
    for item in content {
        match item {
            acp::ToolCallContent::Content {
                content: acp::ContentBlock::Image(content),
            } => images.push((content.data.as_str(), content.mime_type.as_str())),
            acp::ToolCallContent::Content { content } => {
                if let Some(chunk) = text_of(content) {
                    text.push(chunk);
                }
            }
            acp::ToolCallContent::Diff(diff) if edit.is_none() => edit = Some(diff),
            _ => {}
        }
    }
    let mut text = text.join("\n");
    if text.is_empty() && images.is_empty() {
        if let Some(output) = raw_output.filter(|output| !output.is_null()) {
            text = output
                .as_str()
                .map_or_else(|| output.to_string(), str::to_owned);
        }
    }
    let edited = edit.filter(|_| !failed).and_then(|diff| {
        ToolOutcome::try_from_parts(
            text.clone(),
            false,
            Some(json!({"path": diff.path})),
            vec![
                protocol::ToolDisplayContent::new(
                    "old_content",
                    diff.old_text.clone().unwrap_or_default(),
                ),
                protocol::ToolDisplayContent::new("new_content", diff.new_text.clone()),
            ],
            Vec::new(),
        )
        .ok()
    });
    let mut outcome = edited.unwrap_or_else(|| ToolOutcome::new(text, failed, None));
    crate::external::attach_images(&mut outcome, images);
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_keeps_its_images_with_and_without_text() {
        let image = json!({"type":"content", "content":{"type":"image", "mimeType":"image/png", "data":"iVBORw0KGgo="}});
        let text = json!({"type":"content", "content":{"type":"text", "text":"a chart"}});
        for (content, shown) in [
            (json!([image]), "[image: image/png]"),
            (json!([text, image]), "a chart"),
        ] {
            let content: Vec<acp::ToolCallContent> = serde_json::from_value(content).unwrap();
            let result = outcome(&content, None, false);
            assert_eq!(result.content, shown);
            let url = "data:image/png;base64,iVBORw0KGgo=";
            assert_eq!(result.attachments[0].data_url(), url);
        }
    }
}
