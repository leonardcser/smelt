use protocol::{Message, ModelConfig, ToolAttachment, ToolAttachmentModality};
use serde::Serialize;

/// A tool result as one wire API takes it: its text, with a note for each
/// attachment left out, and the attachments that go out.
pub(crate) struct ToolResultMedia {
    pub text: String,
    pub attachments: Vec<ToolAttachment>,
}

/// The attachments of a tool result that go to the model. An attachment goes
/// out when the API takes its MIME type and modality in tool results (`takes`)
/// and the model takes its modality as input. The history keeps every
/// attachment, so a later model that takes them sees them again.
pub(crate) fn tool_result_media(
    message: &Message,
    config: &ModelConfig,
    takes: &[ToolAttachmentModality],
) -> ToolResultMedia {
    let mut text = message
        .content
        .as_ref()
        .map(|content| content.as_text())
        .unwrap_or_default()
        .to_string();
    let mut attachments = Vec::new();
    for attachment in &message.attachments {
        let modality = attachment.modality().as_str();
        let omitted = if !attachment.is_supported_tool_result() {
            Some(format!("unsupported type {}", attachment.mime()))
        } else if !takes.contains(&attachment.modality()) {
            Some(format!("this API does not take {modality} tool results"))
        } else if !model_takes(config, modality) {
            Some(format!("the model does not take {modality} input"))
        } else {
            None
        };
        match omitted {
            Some(reason) => {
                text.push_str(&format!("\n\n[{modality} attachment omitted: {reason}]"))
            }
            None => attachments.push(attachment.clone()),
        }
    }
    ToolResultMedia { text, attachments }
}

fn model_takes(config: &ModelConfig, modality: &str) -> bool {
    config
        .input_modalities
        .iter()
        .flatten()
        .any(|input| input.eq_ignore_ascii_case(modality))
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolDefinition {
    #[serde(rename = "type")]
    def_type: AlwaysFunctionDef,
    pub function: FunctionSchema,
}

#[derive(Debug, Clone, Serialize)]
pub struct FunctionSchema {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

#[derive(Debug, Clone, Copy)]
struct AlwaysFunctionDef;

impl Serialize for AlwaysFunctionDef {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("function")
    }
}

impl ToolDefinition {
    pub fn new(function: FunctionSchema) -> Self {
        Self {
            def_type: AlwaysFunctionDef,
            function,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IMAGES: &[ToolAttachmentModality] = &[ToolAttachmentModality::Image];

    fn image(mime: &str) -> ToolAttachment {
        ToolAttachment::from_base64(ToolAttachmentModality::Image, mime, "AAAA", None)
    }

    fn attached(attachments: Vec<ToolAttachment>) -> Message {
        Message::tool("call-1".into(), "attached", false).with_attachments(attachments)
    }

    fn taking(modalities: &[&str]) -> ModelConfig {
        ModelConfig {
            input_modalities: Some(modalities.iter().map(|m| m.to_string()).collect()),
            ..ModelConfig::default()
        }
    }

    #[test]
    fn supported_attachments_go_out_in_order() {
        let message = attached(vec![image("image/png"), image("image/jpeg")]);

        let media = tool_result_media(&message, &taking(&["text", "image"]), IMAGES);
        let mimes: Vec<_> = media.attachments.iter().map(|a| a.mime()).collect();
        assert_eq!(mimes, ["image/png", "image/jpeg"]);
        assert_eq!(media.text, "attached");
    }

    #[test]
    fn unsupported_image_type_is_left_out_with_a_note() {
        let message = attached(vec![image("image/svg+xml")]);

        let media = tool_result_media(&message, &taking(&["image"]), IMAGES);
        assert!(media.attachments.is_empty());
        assert_eq!(
            media.text,
            "attached\n\n[image attachment omitted: unsupported type image/svg+xml]"
        );
    }

    #[test]
    fn a_model_without_image_input_gets_a_note_instead() {
        let message = attached(vec![image("image/png")]);

        for config in [taking(&["text"]), ModelConfig::default()] {
            let media = tool_result_media(&message, &config, IMAGES);
            assert!(media.attachments.is_empty());
            assert_eq!(
                media.text,
                "attached\n\n[image attachment omitted: the model does not take image input]"
            );
        }
    }

    #[test]
    fn an_api_without_pdf_tool_results_gets_a_note_instead() {
        let pdf = ToolAttachment::from_base64(
            ToolAttachmentModality::Pdf,
            "application/pdf",
            "JVBERi0=",
            None,
        );
        let message = attached(vec![pdf]);

        let media = tool_result_media(&message, &taking(&["pdf"]), IMAGES);
        assert!(media.attachments.is_empty());
        assert_eq!(
            media.text,
            "attached\n\n[pdf attachment omitted: this API does not take pdf tool results]"
        );
    }
}
