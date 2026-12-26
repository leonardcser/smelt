//! What the UI hands to the process that takes over from it after a restart:
//! what the user has not sent yet.

use super::TuiApp;
use serde::{Deserialize, Serialize};
use smelt_buffer::attached::AttachedText;
use smelt_buffer::attachment::{Attachment, ATTACHMENT_MARKER};

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Handoff {
    /// The unsent prompt.
    pub(crate) draft: Option<Draft>,
    pub(crate) stash: Option<Draft>,
}

/// Prompt text with its images.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Draft {
    /// Holds one attachment marker per image.
    text: String,
    images: Vec<Image>,
    pub(crate) cursor: usize,
    pub(crate) from_paste: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Image {
    label: String,
    data_url: String,
}

impl Draft {
    pub(crate) fn new(text: &AttachedText, cursor: usize, from_paste: bool) -> Self {
        Self {
            text: text.text().to_owned(),
            images: text
                .attachments()
                .iter()
                .map(|image| Image {
                    label: image.label().to_owned(),
                    data_url: image.data_url().to_owned(),
                })
                .collect(),
            cursor,
            from_paste,
        }
    }

    pub(crate) fn into_text(self) -> AttachedText {
        if self.text.matches(ATTACHMENT_MARKER).count() != self.images.len() {
            return AttachedText::plain(self.text);
        }
        let images = self
            .images
            .into_iter()
            .map(|image| Attachment::image(image.label, image.data_url))
            .collect();
        AttachedText::new(self.text, images)
    }
}

impl TuiApp {
    pub(super) fn hand_off(&self) -> Handoff {
        Handoff {
            draft: self.prompt.unsent(crate::input::prompt_ctx_ref(&self.ui)),
            stash: self.prompt.stashed(),
        }
    }

    /// Goes on from what the previous process of this UI handed over.
    pub(crate) fn take_over(&mut self, handoff: Handoff) {
        let mut context = crate::input::prompt_ctx_mut(&mut self.ui);
        self.prompt
            .take_over(&mut context, handoff.draft, handoff.stash);
        let _ = self.queue_prompt_text_changed_if_dirty();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_draft_keeps_its_images() {
        let text = AttachedText::new(
            format!("look at {ATTACHMENT_MARKER} é"),
            vec![Attachment::image(
                "shot.png".into(),
                "data:image/png;base64,AA==".into(),
            )],
        );
        let saved = serde_json::to_string(&Draft::new(&text, 4, true)).unwrap();
        let restored = serde_json::from_str::<Draft>(&saved).unwrap().into_text();
        assert_eq!(restored.text(), text.text());
        assert_eq!(restored.attachments()[0].label(), "shot.png");
    }
}
