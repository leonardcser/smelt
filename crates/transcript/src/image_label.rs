//! Which image each label in a user message stands for.

use crate::transcript_model::Block;
use protocol::{history::ImagePlacement, Content};
use smelt_buffer::attached::claim_labels;
use smelt_buffer::attachment::{display_label, ATTACHMENT_MARKER};
use std::ops::Range;

/// The label of an image in the text of a user message.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ImageLabel {
    /// Byte range of the label in the text.
    pub range: Range<usize>,
    /// Index into the message's images.
    pub image: usize,
}

impl Block {
    /// The block of a message the user sent. Without `display`, shows the
    /// text of `content` followed by its image labels.
    pub fn user_message(
        content: &Content,
        display: Option<&str>,
        placement: Option<&ImagePlacement>,
        command: bool,
        sent_at_ms: Option<u64>,
    ) -> Self {
        let text = display.map_or_else(
            || {
                let mut parts = vec![content.text_content().into_owned()];
                parts.extend(content.image_labels());
                parts.retain(|part| !part.is_empty());
                parts.join(" ")
            },
            str::to_owned,
        );
        let image_labels = placement
            .and_then(|placement| placed(&text, content, placement))
            .unwrap_or_else(|| claimed(&text, content.images().map(|(label, _)| label)));
        Self::User {
            text,
            image_labels,
            command,
            sent_at_ms,
        }
    }

    /// The name label `index` of a user message shows, and the image it stands
    /// for as an index into the message's images.
    pub fn labelled_image(&self, index: usize) -> Option<(&str, usize)> {
        let Self::User {
            text, image_labels, ..
        } = self
        else {
            return None;
        };
        let label = image_labels.get(index)?;
        let shown = smelt_buffer::text::slice(text, label.range.clone());
        Some((unbracketed(shown), label.image))
    }
}

/// `label` without the brackets the text shows around it.
fn unbracketed(label: &str) -> &str {
    let label = label.strip_prefix('[').unwrap_or(label);
    label.strip_suffix(']').unwrap_or(label)
}

/// The labels where the prompt had its image markers. `None` when `text` is
/// not what that prompt shows.
fn placed(text: &str, content: &Content, placement: &ImagePlacement) -> Option<Vec<ImageLabel>> {
    let labels: Vec<_> = content.images().map(|(label, _)| label).collect();
    let mut images = placement.image_indices.iter();
    let mut shown = String::with_capacity(text.len());
    let mut out = Vec::with_capacity(placement.image_indices.len());
    for ch in placement.source.chars() {
        if ch != ATTACHMENT_MARKER {
            shown.push(ch);
            continue;
        }
        let image = *images.next()?;
        let label = placement.label(out.len(), labels.get(image)?);
        let start = shown.len();
        shown.push_str(&display_label(label));
        out.push(ImageLabel {
            range: start..shown.len(),
            image,
        });
    }
    (shown == text).then_some(out)
}

/// The first free place in `text` of the label of each image.
fn claimed<'a>(text: &str, labels: impl IntoIterator<Item = &'a str>) -> Vec<ImageLabel> {
    let mut out: Vec<_> = claim_labels(text, labels)
        .into_iter()
        .enumerate()
        .filter_map(|(image, range)| {
            Some(ImageLabel {
                range: range?,
                image,
            })
        })
        .collect();
    out.sort_by_key(|label| label.range.start);
    out
}

/// The fields of [`Block::User`] in order.
type UserFields = (String, Vec<ImageLabel>, bool, Option<u64>);

/// COMPAT(image-label-text): read a [`Block::User`] whose image labels may
/// have been saved as text without their place.
pub(crate) fn deserialize_user<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<UserFields, D::Error> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Labels {
        Placed(Vec<ImageLabel>),
        Text(Vec<String>),
    }
    #[derive(serde::Deserialize)]
    struct User {
        text: String,
        image_labels: Labels,
        #[serde(default)]
        command: bool,
        #[serde(default)]
        sent_at_ms: Option<u64>,
    }
    let user = <User as serde::Deserialize>::deserialize(deserializer)?;
    let image_labels = match user.image_labels {
        Labels::Placed(labels) => labels,
        Labels::Text(labels) => claimed(&user.text, labels.iter().map(|label| unbracketed(label))),
    };
    Ok((user.text, image_labels, user.command, user.sent_at_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(block: &Block) -> Vec<(usize, &str, usize)> {
        let Block::User {
            text, image_labels, ..
        } = block
        else {
            panic!("{block:?}")
        };
        image_labels
            .iter()
            .map(|label| (label.range.start, &text[label.range.clone()], label.image))
            .collect()
    }

    #[test]
    fn labels_follow_the_prompt_past_typed_and_repeated_ones() {
        let image = |url: &str| ("a.png".to_string(), url.to_string());
        let content = Content::with_images("see".into(), vec![image("data:1"), image("data:2")]);
        let m = ATTACHMENT_MARKER;
        let placement = ImagePlacement {
            source: format!("[a.png] {m} {m} {m}"),
            image_indices: vec![1, 0, 1],
            labels: Vec::new(),
        };
        let text = "[a.png] [a.png] [a.png] [a.png]";
        let block = Block::user_message(&content, Some(text), Some(&placement), false, None);
        assert_eq!(
            shown(&block),
            [(8, "[a.png]", 1), (16, "[a.png]", 0), (24, "[a.png]", 1)]
        );
        let unplaced = Block::user_message(&content, None, None, false, None);
        assert_eq!(shown(&unplaced), [(4, "[a.png]", 0), (12, "[a.png]", 1)]);
    }

    #[test]
    fn labels_that_share_an_image_keep_their_names() {
        let image = ("a.png".to_string(), "data:1".to_string());
        let content = Content::with_images("".into(), vec![image]);
        let m = ATTACHMENT_MARKER;
        let placement = ImagePlacement {
            source: format!("{m} {m}"),
            image_indices: vec![0, 0],
            labels: vec!["a.png".into(), "b.png".into()],
        };
        let text = "[a.png] [b.png]";
        let block = Block::user_message(&content, Some(text), Some(&placement), false, None);
        assert_eq!(block.labelled_image(0), Some(("a.png", 0)));
        assert_eq!(block.labelled_image(1), Some(("b.png", 0)));
    }

    #[test]
    fn saved_blocks_round_trip_and_labels_saved_as_text_find_their_place() {
        let saved = r#"{"User":{"text":"see [b.png] and [a.png]","image_labels":["[a.png]","[b.png]"],"sent_at_ms":7}}"#;
        let block: Block = serde_json::from_str(saved).unwrap();
        assert_eq!(shown(&block), [(4, "[b.png]", 1), (16, "[a.png]", 0)]);
        let again = serde_json::from_str(&serde_json::to_string(&block).unwrap()).unwrap();
        assert_eq!(block, again);
    }
}
