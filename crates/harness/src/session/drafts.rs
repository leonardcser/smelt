use super::Session;
use smelt_core::part::Part;
use smelt_transcript::content::stream_parser::ToolStart;
use smelt_transcript::transcript_model::{Block, BlockId};
use std::collections::HashMap;

impl Session {
    pub(crate) fn handle_tool_draft_started(
        &mut self,
        stream_id: String,
        call_id: Option<String>,
        tool_name: Option<String>,
        native: bool,
    ) {
        let block_id = self
            .conversation
            .start_tool_draft(stream_id, call_id, tool_name, native);
        self.describe_tool_draft(block_id);
    }

    pub(crate) fn handle_tool_draft_delta(
        &mut self,
        stream_id: String,
        call_id: Option<String>,
        tool_name: Option<String>,
        delta: String,
    ) {
        let bytes = delta.len();
        self.core.signals.emit_dyn(
            "stream_delta",
            std::rc::Rc::new(smelt_core::signals::StreamDelta {
                kind: "tool_args".to_string(),
                bytes,
                text: delta.clone(),
                call_id: call_id.clone(),
                tool_name: tool_name.clone(),
            }),
        );
        self.conversation
            .append_tool_draft(stream_id, call_id, tool_name, delta);
    }

    pub(crate) fn handle_tool_draft_finished(
        &mut self,
        stream_id: String,
        call_id: String,
        tool_name: String,
        arguments: String,
    ) {
        let block_id = self
            .conversation
            .finish_tool_draft(stream_id, call_id, tool_name, arguments);
        self.describe_tool_draft(block_id);
    }

    pub fn promote_tool_draft(
        &mut self,
        invocation_id: protocol::InvocationId,
        call_id: String,
        tool_name: String,
        summary: protocol::StyledLines,
        args: HashMap<String, serde_json::Value>,
        called_at_ms: u64,
    ) -> bool {
        let (stream_id, finished) = self.conversation.tool_draft_state(&call_id);
        let preview_output = if finished {
            self.with_lua(|lua| lua.tool_preview_output(&tool_name, &args, Some(invocation_id)))
        } else {
            None
        };
        self.conversation.promote_tool_draft(
            stream_id.clone(),
            ToolStart {
                invocation_id,
                call_id,
                name: tool_name,
                summary,
                args,
                preview_output,
                called_at_ms,
            },
            self.core.clock.instant_now(),
        )
    }

    /// Describes the drafts whose arguments outgrew what is said of them.
    pub(super) fn describe_outgrown_drafts(&mut self) {
        for block_id in self.conversation.take_outgrown_drafts() {
            self.describe_tool_draft(block_id);
        }
    }

    fn describe_tool_draft(&mut self, id: BlockId) {
        let Some(Block::ToolDraft(draft)) = self.conversation.records().history().block(id) else {
            return;
        };
        let (name, finished) = (draft.name.clone(), draft.finished);
        let args = draft.arguments.preview().clone();
        let complete = (!draft.native).then(|| draft.arguments.complete());
        let (summary, error) = self.with_lua(|lua| {
            let summary = lua.tool_summary_with_context(&name, &args, finished);
            let error = complete.and_then(|args| lua.tool_draft_error(&name, &args));
            (summary, error)
        });
        self.conversation.describe_tool_draft(id, summary, error);
    }
}
