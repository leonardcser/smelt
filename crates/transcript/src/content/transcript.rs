//! `Transcript` owns the block history. Streaming parsing lives in `StreamParser`; display projection in `tui`.

use crate::transcript_model::{Block, BlockHistory, BlockId, BlockOrigin, ToolState};

pub struct Transcript {
    pub history: BlockHistory,
}

impl Default for Transcript {
    fn default() -> Self {
        Self::new()
    }
}

impl Transcript {
    pub fn new() -> Self {
        Self {
            history: BlockHistory::new(),
        }
    }

    pub fn from_block_history(history: BlockHistory) -> Self {
        Self { history }
    }

    pub fn from_block_records(
        records: Vec<crate::transcript_model::TranscriptBlockRecord>,
    ) -> Self {
        Self {
            history: BlockHistory::from_block_records(records),
        }
    }

    pub fn from_block_records_with_ids(
        records: Vec<crate::transcript_model::TranscriptBlockRecordWithId>,
    ) -> Self {
        Self {
            history: BlockHistory::from_block_records_with_ids(records),
        }
    }

    // ── Accessors ─────────────────────────────────────────────────────

    pub fn block(&self, id: BlockId) -> Option<&Block> {
        self.history.block(id)
    }

    pub fn drain_finished_blocks(&mut self) -> Vec<BlockId> {
        self.history.drain_finished_blocks()
    }

    // ── Mutations ─────────────────────────────────────────────────────

    fn normalize_block(block: Block) -> Option<Block> {
        Some(match block {
            Block::Text { content } => {
                let content = content.into_trimmed();
                if content.is_empty() {
                    return None;
                }
                Block::Text { content }
            }
            Block::Thinking {
                title,
                summary_titles,
                content,
                kind,
            } => {
                let summary_titles: Vec<_> = summary_titles
                    .into_iter()
                    .map(|title| smelt_buffer::text::trim_whitespace(&title).to_string())
                    .filter(|title| !title.is_empty())
                    .collect();
                let title = summary_titles
                    .last()
                    .cloned()
                    .or_else(|| {
                        title.map(|title| smelt_buffer::text::trim_whitespace(&title).to_string())
                    })
                    .filter(|title| !title.is_empty());
                let content = content.into_trimmed();
                if title.is_none() && content.is_empty() {
                    return None;
                }
                Block::Thinking {
                    title,
                    summary_titles,
                    content,
                    kind,
                }
            }
            Block::Compacted { summary, kept } => {
                let t = smelt_buffer::text::trim_whitespace(&summary);
                if t.is_empty() {
                    return None;
                }
                Block::Compacted {
                    summary: t.to_string(),
                    kept,
                }
            }
            Block::CompactionPreview { summary } => Block::CompactionPreview {
                summary: smelt_buffer::text::trim_whitespace(&summary).to_string(),
            },
            other => other,
        })
    }

    /// Appends `block` at the end of the transcript. Returns its id, or
    /// `None` when the block normalizes to nothing.
    pub fn push(&mut self, block: Block) -> Option<BlockId> {
        Some(self.history.push(Self::normalize_block(block)?))
    }

    pub fn insert_before(&mut self, before: BlockId, block: Block) -> Option<BlockId> {
        self.history
            .insert_before(before, Self::normalize_block(block)?)
    }

    pub fn push_compaction_preview(&mut self, summary: String) -> Option<BlockId> {
        let block = Self::normalize_block(Block::CompactionPreview { summary })?;
        Some(self.history.push(block))
    }

    pub fn rewrite_compaction_preview(&mut self, id: BlockId, summary: String) -> bool {
        let Some(block) = Self::normalize_block(Block::CompactionPreview { summary }) else {
            return false;
        };
        self.history.rewrite(id, block);
        true
    }

    pub fn remove_compaction_preview(&mut self, id: BlockId) {
        self.history.remove_block(id);
    }

    /// Makes `blocks` the blocks that wait to join history. They end the
    /// transcript: blocks pushed later go before them.
    pub fn set_pending(&mut self, blocks: impl IntoIterator<Item = Block>) {
        self.history
            .set_pending(blocks.into_iter().filter_map(Self::normalize_block));
    }

    pub fn push_with_origin(&mut self, block: Block, origin: BlockOrigin) -> Option<BlockId> {
        Some(
            self.history
                .push_with_origin(Self::normalize_block(block)?, origin),
        )
    }

    pub fn insert_checkpoint_marker(&mut self, history_index: usize, block: Block) {
        let Some(block) = Self::normalize_block(block) else {
            return;
        };
        self.history.insert_checkpoint_marker(history_index, block);
    }

    /// Inserts a checkpoint marker as record `record`, resident or not.
    pub fn insert_checkpoint_marker_at_record(
        &mut self,
        record: usize,
        history_index: usize,
        block: Block,
    ) {
        let Some(block) = Self::normalize_block(block) else {
            return;
        };
        self.history
            .insert_checkpoint_marker_at_record(record, history_index, block);
    }

    /// Removes the resident block `id` and its record. Returns whether it was resident.
    pub fn remove_block(&mut self, id: BlockId) -> bool {
        if self.history.block(id).is_none() {
            return false;
        }
        self.history.remove_block(id);
        true
    }

    pub fn push_tool_call(&mut self, block: Block, state: ToolState) {
        debug_assert!(matches!(block, Block::ToolCall { .. }));
        self.history.push_with_state(block, state);
    }

    pub fn push_tool_call_with_origin(
        &mut self,
        block: Block,
        state: ToolState,
        origin: BlockOrigin,
    ) {
        debug_assert!(matches!(block, Block::ToolCall { .. }));
        self.history
            .push_with_state_and_origin(block, state, origin);
    }

    /// Removes the records from `len` on, and the blocks never saved after
    /// the last one kept.
    pub fn truncate_records(&mut self, len: usize) {
        self.history.truncate_records(len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript_model::ToolStatus;

    fn tool_state() -> ToolState {
        ToolState {
            status: ToolStatus::Pending,
            elapsed: None,
            called_at_ms: None,
            elapsed_active: false,
            output: None,
            user_message: None,
            preview_output: None,
            in_background: false,
            background_outcome: None,
        }
    }

    fn block_at(history: &BlockHistory, index: usize) -> &Block {
        history.block_at(index).expect("materialized test block")
    }

    #[test]
    fn insert_before_normalizes_text_and_rejects_missing_anchors() {
        let mut t = Transcript::new();
        t.push(Block::Text {
            content: "later".into(),
        });
        let later = t.history.window().last().copied().unwrap();
        t.history.clear_record_changes();
        let earlier = t
            .insert_before(
                later,
                Block::Text {
                    content: "  earlier  ".into(),
                },
            )
            .unwrap();
        assert_eq!(t.history.window(), [earlier, later]);
        let changes = t.history.capture_records(None);
        assert!(matches!(
            changes.shifts.as_slice(),
            [crate::transcript_model::RecordShift::Insert { idx: 0, .. }]
        ));
        assert!(matches!(t.block(earlier), Some(Block::Text { content }) if content == "earlier"));
        let generation = t.history.record_change_generation();
        for (anchor, text) in [(later, "   "), (BlockId::new(u64::MAX), "missing")] {
            assert!(t
                .insert_before(
                    anchor,
                    Block::Text {
                        content: text.into()
                    }
                )
                .is_none());
        }
        assert_eq!(t.history.record_change_generation(), generation);
        assert_eq!(t.history.window(), [earlier, later]);
    }

    #[test]
    fn push_trims_text_content() {
        let mut t = Transcript::new();
        t.push(Block::Text {
            content: "  hello  ".into(),
        });
        match block_at(&t.history, 0) {
            Block::Text { content } => assert_eq!(content, "hello"),
            _ => panic!("expected Text"),
        }
    }

    #[test]
    fn push_trims_only_complete_whitespace_graphemes() {
        let mut t = Transcript::new();
        t.push(Block::Text {
            content: " \u{301}hello\u{600} ".into(),
        });
        match block_at(&t.history, 0) {
            Block::Text { content } => assert_eq!(content, " \u{301}hello\u{600} "),
            _ => panic!("expected Text"),
        }
    }

    #[test]
    fn push_drops_blank_text_thinking_and_compacted_blocks() {
        let mut t = Transcript::new();
        t.push(Block::Text {
            content: "   ".into(),
        });
        t.push(Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            kind: protocol::ReasoningKind::Raw,
            content: "\n\n".into(),
        });
        t.push(Block::Compacted {
            summary: "".into(),
            kept: Vec::new(),
        });
        assert!(t.history.window().is_empty());
    }

    #[test]
    fn push_keeps_title_only_thinking_block() {
        let mut t = Transcript::new();
        t.push(Block::Thinking {
            title: Some("Checking files".into()),
            summary_titles: vec!["Checking files".into()],
            kind: protocol::ReasoningKind::Summary,
            content: String::new().into(),
        });
        assert_eq!(
            block_at(&t.history, 0),
            &Block::Thinking {
                title: Some("Checking files".into()),
                summary_titles: vec!["Checking files".into()],
                kind: protocol::ReasoningKind::Summary,
                content: String::new().into(),
            }
        );
    }

    #[test]
    fn push_keeps_blank_compaction_preview() {
        let mut t = Transcript::new();
        t.push(Block::CompactionPreview { summary: "".into() });
        assert_eq!(
            block_at(&t.history, 0),
            &Block::CompactionPreview { summary: "".into() }
        );
    }

    #[test]
    fn push_user_block_keeps_raw_text_untrimmed() {
        // Transcript normalization intentionally preserves user-authored spacing.
        let mut t = Transcript::new();
        t.push(Block::User {
            text: "  question  ".into(),
            image_labels: vec![],
            command: false,
            sent_at_ms: None,
        });
        match block_at(&t.history, 0) {
            Block::User { text, .. } => assert_eq!(text, "  question  "),
            _ => panic!("expected User"),
        }
    }

    #[test]
    fn push_tool_call_registers_state_and_block() {
        let mut t = Transcript::new();
        t.push_tool_call(
            Block::ToolCall {
                call_id: "id-1".into(),
                name: "exec".into(),
                summary: "ls".into(),
                args: Default::default(),
            },
            tool_state(),
        );
        assert_eq!(t.history.window().len(), 1);
        assert!(t.history.tool_state(t.history.window()[0]).is_some());
    }

    #[test]
    fn block_returns_some_for_known_id_and_none_otherwise() {
        let mut t = Transcript::new();
        t.push(Block::Text {
            content: "x".into(),
        });
        let id = t.history.window()[0];
        assert!(t.block(id).is_some());
        let missing = crate::transcript_model::BlockId::new(9999);
        assert!(t.block(missing).is_none());
    }

    #[test]
    fn truncate_to_drops_trailing_blocks() {
        let mut t = Transcript::new();
        t.push(Block::Text {
            content: "a".into(),
        });
        t.push(Block::Text {
            content: "b".into(),
        });
        t.push(Block::Text {
            content: "c".into(),
        });
        t.truncate_records(1);
        assert_eq!(t.history.window().len(), 1);
    }

    #[test]
    fn drain_finished_blocks_returns_empty_when_none_streaming() {
        let mut t = Transcript::new();
        t.push(Block::Text {
            content: "x".into(),
        });
        let drained = t.drain_finished_blocks();
        assert!(drained.is_empty());
    }
}
