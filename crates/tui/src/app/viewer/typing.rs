//! Types in the text that the entries of the transcript gain while they stream.
use crate::app::stream_reveal::Baseline;
use crate::app::TuiApp;
use protocol::feed::{EntryChange, TranscriptUpdate};
use smelt_transcript::transcript_model::{Block, BlockHistory, BlockId, Status};
use smelt_view::transcript_buf::FoldAction;
use smelt_view::transcript_scene::RenderNodeId;

/// Whether what entry `id` gains is text that someone writes just now.
fn is_written(history: &BlockHistory, id: BlockId) -> bool {
    let written = match history.block(id) {
        Some(Block::Text { .. } | Block::Thinking { .. } | Block::CompactionPreview { .. }) => true,
        Some(Block::ToolDraft(draft)) => !draft.finished,
        _ => false,
    };
    written && history.status(id) == Some(Status::Streaming)
}

impl TuiApp {
    /// Shows what `update` added to the entries that were known before it.
    pub(super) fn show_growth(&mut self, update: &TranscriptUpdate) {
        let now = self.core.clock.instant_now();
        let mut previews = Vec::new();
        let history = self.transcript.history();
        for change in &update.changes {
            let (id, baseline) = match change {
                EntryChange::Insert { entry, .. } => {
                    let id = BlockId::new(entry.id);
                    let baseline = match history.block(id) {
                        // The header shows at once, and the text types in below it.
                        Some(Block::ToolDraft(_)) => Baseline::Header,
                        Some(Block::CompactionPreview { .. }) => {
                            previews.push(id);
                            Baseline::Header
                        }
                        _ => Baseline::Empty,
                    };
                    (id, baseline)
                }
                EntryChange::Put { entry } => (BlockId::new(entry.id), Baseline::Current),
                EntryChange::Append { id, .. } => (BlockId::new(*id), Baseline::Current),
                EntryChange::Remove { .. } | EntryChange::Streaming { .. } => continue,
            };
            if is_written(history, id) {
                self.reveal.track(id, id.get(), baseline);
                self.reveal.arrive(&id, now);
            }
        }
        self.reveal.finish_where(|id| !is_written(history, *id));
        let width = self.transcript_width() as u16;
        for id in previews {
            let node = RenderNodeId::Block(id);
            let transcript = &mut self.transcript;
            transcript.fold_node(&self.lua, width, node, FoldAction::Peek);
        }
    }
}
