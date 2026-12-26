//! The transcript that a session keeps, shows its clients and saves.

mod edit;
mod records;

pub(crate) use edit::{commit_request_item, edit};
pub use records::ForkPoint;

use protocol::ReasoningKind;
use smelt_session::SessionStoreAddress;
use smelt_text::trim_whitespace;
use smelt_transcript::content::transcript::Transcript;
use smelt_transcript::transcript_model::{Block, BlockHistory, BlockId};

/// How much of the transcript stays in memory, apart from what may still change.
/// The store has the rest.
pub(crate) const RESIDENT_BYTES: usize = 1024 * 1024;

type Document = smelt_session::SessionDocument<SessionTranscript>;

#[derive(Default)]
pub struct SessionTranscript {
    pub(crate) transcript: Transcript,
    /// Bumped whenever the history is replaced. Record captures of an older
    /// history do not apply to the current one.
    epoch: u64,
    /// Where the records that left memory are.
    store: Option<SessionStoreAddress>,
    compaction_preview: Option<BlockId>,
}

/// A summary of the model's reasoning, as a block shows it.
pub(crate) struct ReasoningSummary {
    pub id: BlockId,
    title: Option<String>,
    summary_titles: Vec<String>,
    content: String,
}

/// The block for `body`, which goes on from `previous`.
pub(crate) fn reasoning_summary_block(
    previous: Option<&ReasoningSummary>,
    title: Option<String>,
    body: &str,
) -> Block {
    let title = title
        .map(|title| trim_whitespace(&title).to_string())
        .filter(|title| !title.is_empty());
    let body = trim_whitespace(body);
    let mut content = previous
        .map(|previous| previous.content.clone())
        .unwrap_or_default();
    let mut summary_titles = previous
        .map(|previous| previous.summary_titles.clone())
        .unwrap_or_default();
    if let Some(title) = &title {
        if summary_titles.last() != Some(title) {
            summary_titles.push(title.clone());
        }
    }
    if !body.is_empty() {
        if !content.is_empty() {
            content.push('\n');
        }
        content.push_str(body);
    }
    Block::Thinking {
        title: title.or_else(|| previous.and_then(|previous| previous.title.clone())),
        summary_titles,
        content: content.into(),
        kind: ReasoningKind::Summary,
    }
}

impl SessionTranscript {
    pub fn history(&self) -> &BlockHistory {
        &self.transcript.history
    }

    pub fn history_mut(&mut self) -> &mut BlockHistory {
        &mut self.transcript.history
    }

    fn replace(&mut self, transcript: Transcript) {
        self.transcript = transcript;
        self.epoch = self.epoch.wrapping_add(1);
        self.compaction_preview = None;
    }

    /// Goes on from `transcript`, rebuilt from the history. The next save writes
    /// all of it.
    pub(crate) fn rebuild(&mut self, transcript: Transcript) {
        self.replace(transcript);
        self.history_mut().require_full_record_rewrite();
    }

    /// Goes on from `history`, read from the store.
    pub fn open(&mut self, history: BlockHistory) {
        self.replace(Transcript::from_block_history(history));
    }

    /// Goes on from `prefix`, the stored records before a rewind point. The
    /// store holds more records, which the next save drops.
    pub fn rewind_to(&mut self, prefix: BlockHistory) {
        let stored = self.history().captured_record_count();
        self.open(prefix);
        self.history_mut().truncate_stored_records(stored);
    }

    /// Drops every block. The changes of the records stay to be saved.
    pub(crate) fn clear(&mut self) {
        self.transcript.history.clear();
        self.compaction_preview = None;
    }

    /// Lets the durable blocks that no longer change leave memory, except the
    /// latest.
    fn shed(&mut self) {
        let history = &mut self.transcript.history;
        if self.store.is_some() {
            history.keep_latest(RESIDENT_BYTES);
        }
    }

    pub(crate) fn show_compaction_preview(&mut self, summary: String) {
        let summary = trim_whitespace(&summary).to_owned();
        let known = self.compaction_preview.take();
        let known = known.filter(|id| self.transcript.block(*id).is_some());
        self.compaction_preview = match known {
            Some(id) => {
                self.transcript.rewrite_compaction_preview(id, summary);
                Some(id)
            }
            None => self
                .transcript
                .push_compaction_preview(summary)
                .inspect(|id| self.transcript.history.set_streaming(*id, true)),
        };
    }

    pub(crate) fn clear_compaction_preview(&mut self) {
        if let Some(id) = self.compaction_preview.take() {
            self.transcript.remove_compaction_preview(id);
        }
    }

    /// How many blocks stopped streaming since the last call.
    pub fn take_finished_blocks(&mut self) -> usize {
        self.transcript.take_finished_blocks()
    }

    /// The summary that ends the transcript, if one does.
    pub(crate) fn last_reasoning_summary(&self) -> Option<ReasoningSummary> {
        let id = self.history().last_transcript_block_id()?;
        match self.history().block(id) {
            Some(Block::Thinking {
                title,
                summary_titles,
                content,
                kind: ReasoningKind::Summary,
            }) => Some(ReasoningSummary {
                id,
                title: title.clone(),
                summary_titles: summary_titles.clone(),
                content: content.snapshot(),
            }),
            _ => None,
        }
    }
}
