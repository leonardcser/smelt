//! What a user types, on its way from a UI to the session and back.
//!
//! In a UI and in the session it is [`AttachedText`]. On the way it is a
//! [`Prompt`], whose images say where their labels are.

use protocol::history::ImagePlacement;
use protocol::Content;
use smelt_buffer::attached::AttachedText;
use smelt_buffer::attachment::{display_label, Attachment, ATTACHMENT_MARKER};
use smelt_control::{Image, Prompt};
use std::collections::HashMap;
use tokio::sync::oneshot;

/// Takes the input of one request that comes back to its user.
pub struct Sender(oneshot::Sender<Prompt>);

impl Sender {
    pub fn new() -> (Self, oneshot::Receiver<Prompt>) {
        let (returned, receiver) = oneshot::channel();
        (Self(returned), receiver)
    }

    pub(crate) fn give_back(self, text: &AttachedText) {
        let _ = self.0.send(prompt(text, true));
    }
}

/// `text` as another process reads it.
pub fn prompt(text: &AttachedText, pasted: bool) -> Prompt {
    let mut labelled = String::with_capacity(text.text().len());
    let mut images = Vec::new();
    let mut attachments = text.attachments().iter();
    for ch in text.text().chars() {
        let image = (ch == ATTACHMENT_MARKER)
            .then(|| attachments.next())
            .flatten();
        let Some(image) = image else {
            labelled.push(ch);
            continue;
        };
        images.push(Image {
            label: image.label().to_owned(),
            url: image.data_url().to_owned(),
            at: Some(labelled.len()),
        });
        labelled.push_str(&image.display_label());
    }
    Prompt {
        text: labelled,
        images,
        pasted,
    }
}

pub fn attached(prompt: Prompt) -> AttachedText {
    placed(&prompt).unwrap_or_else(|| {
        let images = prompt.images.into_iter();
        attach_labelled(
            &prompt.text,
            images.map(|image| Attachment::image(image.label, image.url)),
        )
    })
}

/// `prompt` with each image where it says its label is, if they all do.
fn placed(prompt: &Prompt) -> Option<AttachedText> {
    let mut rest = prompt.text.as_str();
    let mut text = String::with_capacity(rest.len());
    let mut attachments = Vec::with_capacity(prompt.images.len());
    for image in &prompt.images {
        let start = prompt.text.len() - rest.len();
        let (before, label) = rest.split_at_checked(image.at?.checked_sub(start)?)?;
        rest = label.strip_prefix(&display_label(&image.label))?;
        text.push_str(&before.replace(ATTACHMENT_MARKER, ""));
        text.push(ATTACHMENT_MARKER);
        // An image repeated under its label is one attachment.
        let known = attachments
            .iter()
            .find(|known: &&Attachment| {
                known.label() == image.label && known.data_url() == image.url
            })
            .cloned();
        attachments.push(
            known.unwrap_or_else(|| Attachment::image(image.label.clone(), image.url.clone())),
        );
    }
    text.push_str(&rest.replace(ATTACHMENT_MARKER, ""));
    Some(AttachedText::new(text, attachments))
}

/// Text with its visible image labels turned back into markers.
/// Images whose label is gone go at the end.
fn attach_labelled(text: &str, images: impl IntoIterator<Item = Attachment>) -> AttachedText {
    let images: Vec<_> = images.into_iter().collect();
    let (bound, unbound) = AttachedText::from_labelled(text, &images);
    let (mut text, mut attachments) = bound.into_parts();
    for attachment in unbound {
        if !text.is_empty() && !text.chars().last().is_some_and(char::is_whitespace) {
            text.push(' ');
        }
        text.push(ATTACHMENT_MARKER);
        attachments.push(attachment);
    }
    AttachedText::new(text, attachments)
}

/// Input as the model reads it, with what brings back the text it was typed as.
#[derive(Clone, Debug, PartialEq)]
pub struct Submission {
    pub content: Content,
    /// The text that the user sees for it.
    pub display: String,
    /// Where the images were, if there are any.
    pub placement: Option<ImagePlacement>,
}

impl Submission {
    pub fn plain(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            content: Content::text(text.clone()),
            display: text,
            placement: None,
        }
    }

    /// The text and images as they were typed.
    pub fn typed(&self) -> AttachedText {
        typed(&self.display, &self.content, self.placement.as_ref())
    }
}

impl From<&AttachedText> for Submission {
    fn from(typed: &AttachedText) -> Self {
        let mut text = String::new();
        let mut images = Vec::new();
        let mut image_indices = Vec::new();
        // One image per distinct content: base64 payloads are large.
        let mut seen = HashMap::new();
        let mut attachments = typed.attachments().iter();
        for ch in typed.text().chars() {
            if ch != ATTACHMENT_MARKER {
                text.push(ch);
            } else if let Some(image) = attachments.next() {
                let index = *seen.entry(image.content_key()).or_insert_with(|| {
                    images.push((image.label().to_owned(), image.data_url().to_owned()));
                    images.len() - 1
                });
                image_indices.push(index);
            }
        }
        let labels = typed.attachments().iter();
        Self {
            content: Content::with_images(text, images),
            display: typed.labelled().into_owned(),
            placement: (!image_indices.is_empty()).then(|| ImagePlacement {
                source: typed.text().to_owned(),
                image_indices,
                labels: labels.map(|image| image.label().to_owned()).collect(),
            }),
        }
    }
}

/// The text that became `content`, which shows as `display`.
pub fn typed(display: &str, content: &Content, placement: Option<&ImagePlacement>) -> AttachedText {
    // An image repeated under its label is one attachment.
    let images: Vec<_> = content
        .images()
        .map(|(label, url)| Attachment::image(label.to_owned(), url.to_owned()))
        .collect();
    let exact = placement.and_then(|placement| {
        let markers = placement.source.matches(ATTACHMENT_MARKER).count();
        if markers != placement.image_indices.len() {
            return None;
        }
        let attachments = placement.image_indices.iter().enumerate();
        let attachments: Option<Vec<_>> = attachments
            .map(|(marker, &index)| {
                let image = images.get(index)?;
                let label = placement.label(marker, image.label());
                Some(if label == image.label() {
                    image.clone()
                } else {
                    Attachment::image(label.to_owned(), image.data_url().to_owned())
                })
            })
            .collect();
        Some(AttachedText::new(placement.source.clone(), attachments?))
    });
    exact.unwrap_or_else(|| attach_labelled(display, images))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(label: &str, bytes: &str) -> Attachment {
        Attachment::image(label.into(), format!("data:image/png;base64,{bytes}"))
    }

    #[test]
    fn labels_become_the_images_they_name() {
        let (a, b) = (image("a.png", "AAA"), image("b.png", "BBB"));
        let text = attach_labelled("[b.png] then [a.png]", [a.clone(), b.clone()]);
        assert_eq!(
            text.text(),
            format!("{ATTACHMENT_MARKER} then {ATTACHMENT_MARKER}")
        );
        assert_eq!(text.attachments(), [b, a]);
    }

    #[test]
    fn labels_match_as_the_text_shows_them() {
        for (text, label) in [
            ("[shot.png]\u{301}", "shot.png"),
            ("\u{600}[shot.png]", "shot.png"),
            ("[bad\u{fffd}label]", "bad\nlabel"),
        ] {
            let text = attach_labelled(text, [image(label, "AAA")]);
            assert_eq!(text.text(), ATTACHMENT_MARKER.to_string());
        }
    }

    /// Compares what the images are, where `==` tells copies apart.
    fn assert_same(text: &AttachedText, expected: &AttachedText) {
        let images = |text: &AttachedText| -> Vec<_> {
            text.attachments()
                .iter()
                .map(|image| (image.label().to_owned(), image.data_url().to_owned()))
                .collect()
        };
        assert_eq!(text.text(), expected.text());
        assert_eq!(images(text), images(expected));
    }

    #[test]
    fn an_image_without_a_label_in_the_text_goes_at_its_end() {
        let text = attach_labelled("look", [image("shot.png", "AAA")]);
        assert_eq!(text.text(), format!("look {ATTACHMENT_MARKER}"));
        assert_eq!(text.attachments().len(), 1);
    }

    #[test]
    fn a_submission_sends_a_repeated_image_once_and_returns_it_everywhere() {
        let (a, b) = (image("a.png", "AAA"), image("b.png", "BBB"));
        let typed = AttachedText::new(
            format!("{ATTACHMENT_MARKER}x{ATTACHMENT_MARKER}y{ATTACHMENT_MARKER}"),
            vec![a.clone(), b, a],
        );
        let submission = Submission::from(&typed);
        assert_eq!(submission.content.image_count(), 2);
        assert_eq!(submission.content.text_content(), "xy");
        assert_eq!(submission.display, "[a.png]x[b.png]y[a.png]");
        assert_same(&submission.typed(), &typed);
    }

    #[test]
    fn a_prompt_returns_as_it_was_typed() {
        let typed = AttachedText::new(
            format!("[a.png] is {ATTACHMENT_MARKER}"),
            vec![image("a.png", "AAA")],
        );
        assert_same(&attached(prompt(&typed, false)), &typed);
    }
}
