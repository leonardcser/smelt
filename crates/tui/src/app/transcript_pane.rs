//! What the main window shows: the UI's copy of the session's transcript, laid
//! out, and the previews of other sessions.

use std::ops::{Deref, DerefMut};

use smelt_core::BlockOrigin;
use smelt_edit::JumpList;
use smelt_transcript::content::highlight::InlineOptions;
use smelt_transcript::transcript_model::{Block, BlockId};
use smelt_view::picture::Image;

use super::session_preview::SessionPreviews;
use super::transcript::{
    TranscriptDisplayDocument, TranscriptDocument, TranscriptImage, TranscriptPosition,
    TranscriptRowsCache,
};
use super::transcript_seek::SeekState;
use super::{CommittedTranscriptView, TranscriptViewState};

#[derive(Default)]
pub(crate) struct TranscriptPane {
    document: TranscriptDocument,
    pub(super) rows: TranscriptRowsCache,
    pub(super) previews: SessionPreviews,
    pub(super) seek: SeekState,
    /// The jump list and marks of the main window. Rows change while entries come
    /// and go, so they are kept by content.
    pub(super) jumps: JumpList<TranscriptPosition>,
    committed: Option<CommittedTranscriptView>,
}

impl Deref for TranscriptPane {
    type Target = TranscriptDocument;

    fn deref(&self) -> &TranscriptDocument {
        &self.document
    }
}

impl DerefMut for TranscriptPane {
    fn deref_mut(&mut self) -> &mut TranscriptDocument {
        &mut self.document
    }
}

impl TranscriptPane {
    /// Forgets the transcript, and with it what sought something in it.
    pub(crate) fn clear(&mut self) {
        self.document.clear();
        self.jumps = JumpList::default();
        self.seek.give_up_in(super::TRANSCRIPT_WIN);
    }

    /// The image tool block `id` shows or read, at its best resolution and
    /// named after its file.
    pub(crate) fn tool_image(&self, id: BlockId) -> Option<Image> {
        let history = self.history();
        let output = history.tool_state(id)?.output.as_deref()?;
        let content = output
            .content_field("original")
            .or_else(|| output.content_field("image"))?
            .clone();
        let args = match history.block(id)? {
            Block::ToolCall { args, .. } => args.get("file_path"),
            _ => None,
        };
        let path = output
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("path"))
            .or(args)
            .and_then(|path| path.as_str())
            .unwrap_or_default();
        Some(Image::snapshot(
            protocol::image::image_label_from_path(path),
            content,
        ))
    }

    /// The image behind label `label` of user message block `id`.
    pub(crate) fn message_image(&self, id: BlockId, label: usize) -> Option<TranscriptImage> {
        let history = self.history();
        let (name, image) = history.block(id)?.labelled_image(label)?;
        let Some(BlockOrigin::History(history_index)) = history.block_origin(id) else {
            return None;
        };
        Some(TranscriptImage::Sent {
            label: name.to_owned(),
            history_index,
            image,
        })
    }

    pub(crate) fn with_display_document<R>(
        &mut self,
        lua: &crate::lua::LuaRuntime,
        width: u16,
        theme: &smelt_edit::Theme,
        f: impl FnOnce(&mut dyn smelt_edit::DisplayDocument) -> R,
    ) -> R {
        let mut document = TranscriptDisplayDocument::new(&mut self.document, lua, width, theme);
        f(&mut document)
    }

    pub(crate) fn invalidate_theme(&mut self) {
        self.document.invalidate_theme();
        self.previews.invalidate_theme();
    }

    pub(crate) fn set_inline_options(&mut self, options: InlineOptions) {
        self.previews.set_inline_options(&options);
        self.document.set_inline_options(options);
    }

    pub(crate) fn invalidate_renderer(&mut self, generation: u64, render_env_key: u64) {
        self.document
            .invalidate_renderer_if_changed(generation, render_env_key);
        self.previews
            .invalidate_renderer(generation, render_env_key);
    }

    pub(crate) fn commit_view(&mut self, state: TranscriptViewState) {
        let committed = self.committed.as_ref();
        if committed.is_none_or(|view| view.state != state) {
            let revision = committed.map_or(1, |view| view.revision.wrapping_add(1));
            self.committed = Some(CommittedTranscriptView { revision, state });
        }
    }

    pub(crate) fn committed_view(&self) -> Option<&CommittedTranscriptView> {
        self.committed.as_ref()
    }
}
