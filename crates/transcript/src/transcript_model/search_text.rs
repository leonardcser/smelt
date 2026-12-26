//! The text that a block may show, so that a search lays out only the blocks
//! that may hold a match.

use super::{Block, ToolOutput, ToolState};
use crate::content::tool_draft::ToolArguments;
use crate::transcript_content::TranscriptContent;

/// The text that `block` may show, all of it, or `None` when only rendering
/// tells, because its markdown has math or entities that show as other
/// characters.
pub fn transcript_search_text(block: &Block, tool_state: Option<&ToolState>) -> Option<String> {
    let mut text = block.raw_text().unwrap_or_default();
    match block {
        Block::Thinking { title, content, .. } => push_thinking_summary(&mut text, title, content),
        Block::Compacted { .. } => push_line(&mut text, "compacted\n─"),
        Block::ToolDraft(draft) => {
            push_line(&mut text, &draft.name);
            push_line(&mut text, &draft.summary.as_plain_text());
            push_arguments(&mut text, &draft.name, &draft.arguments);
        }
        Block::ToolCall {
            name,
            summary,
            args,
            ..
        } => {
            push_line(&mut text, name);
            push_line(&mut text, &summary.as_plain_text());
            push_arguments(&mut text, name, args);
        }
        _ => {}
    }
    if let Some(state) = tool_state {
        push_tool_state(&mut text, state);
    }
    let markdown = matches!(
        block,
        Block::Text { .. }
            | Block::Thinking { .. }
            | Block::Delivery { .. }
            | Block::Compacted { .. }
            | Block::CompactionPreview { .. }
    );
    let marks = ["$", "\\(", "\\[", "&"];
    let rendered = markdown && marks.iter().any(|mark| text.contains(mark));
    (!rendered).then_some(text)
}

/// Whether the rows of a block with [`transcript_search_text`] `text` may hold
/// `needle`. Markup can split it in the source, so only a missing run of three
/// bytes rules a block out.
pub fn search_text_may_show(text: &str, needle: &str) -> bool {
    needle
        .as_bytes()
        .windows(needle.len().clamp(1, 3))
        .all(|run| memchr::memmem::find(text.as_bytes(), run).is_some())
}

fn push_line(text: &mut String, line: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(line);
}

fn push_content(text: &mut String, content: &TranscriptContent) {
    push_line(text, "");
    for chunk in content.read().chunks() {
        text.push_str(chunk);
    }
}

fn push_thinking_summary(text: &mut String, title: &Option<String>, content: &TranscriptContent) {
    let (heading, lines) = thinking_heading(content);
    let collapsed = match (title, &heading) {
        (None, Some(_)) => lines.saturating_sub(1),
        _ => lines,
    };
    let label = title.as_deref().or(heading.as_deref());
    push_line(text, label.unwrap_or("thinking"));
    let unit = if collapsed == 1 { "line" } else { "lines" };
    push_line(text, &format!("… {collapsed} {unit} collapsed …"));
}

/// The first bold line of `content`, and how many lines are not blank.
fn thinking_heading(content: &TranscriptContent) -> (Option<String>, usize) {
    let read = content.read();
    let mut heading = None;
    let mut lines = 0;
    for line in (0..read.logical_line_count()).filter_map(|index| read.line(index)) {
        let line = smelt_buffer::text::trim_whitespace(&line);
        if line.is_empty() {
            continue;
        }
        lines += 1;
        if heading.is_none() {
            heading = line
                .strip_prefix("**")
                .and_then(|inner| inner.strip_suffix("**"))
                .map(smelt_buffer::text::trim_whitespace)
                .filter(|inner| !inner.is_empty())
                .map(str::to_owned);
        }
    }
    (heading, lines)
}

fn push_arguments(text: &mut String, tool: &str, args: &ToolArguments) {
    for (name, value) in args.iter() {
        push_line(text, name);
        // Strings are added whole below; here they are only previews.
        if !value.is_string() && !value.is_null() {
            push_line(text, &value.to_string());
        }
    }
    for content in args.contents() {
        push_content(text, content);
    }
    if tool == "edit_file" {
        let lines = |name: &str, side: &str| {
            let count = args.get(name).and_then(serde_json::Value::as_str);
            let count = count.map_or(0, |text| text.lines().count());
            format!("{count} {side} line{}", if count == 1 { "" } else { "s" })
        };
        let (old, new) = (lines("old_string", "old"), lines("new_string", "new"));
        push_line(text, &format!("{old}, {new}"));
    }
}

fn push_tool_state(text: &mut String, state: &ToolState) {
    push_line(text, state.status.label());
    if let Some(message) = &state.user_message {
        push_line(text, message);
    }
    for output in [&state.preview_output, &state.output].into_iter().flatten() {
        push_content(text, &output.content);
        for field in &output.content_fields {
            push_content(text, &field.content);
        }
        if let Some(count) = display_count(output) {
            push_line(text, &count);
        }
    }
}

/// The count that a tool shows for its output, as `metadata.display_count`
/// describes it.
fn display_count(output: &ToolOutput) -> Option<String> {
    let count = output
        .metadata
        .as_ref()?
        .get("display_count")?
        .as_object()?;
    let field = |name: &str| count.get(name).and_then(serde_json::Value::as_str);
    let value = match count.get("value") {
        Some(serde_json::Value::Number(number)) => number.as_f64(),
        Some(serde_json::Value::String(text)) => text.parse().ok(),
        _ => None,
    };
    let value = value.filter(|value| value.is_finite()).unwrap_or(0.0);
    let unit = field("unit").unwrap_or("item");
    Some(match (value == 1.0, field("plural"), unit) {
        (true, ..) => format!("{value} {unit}"),
        (_, Some(plural), _) => format!("{value} {plural}"),
        (_, None, "match") => format!("{value} matches"),
        _ => format!("{value} {unit}s"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript_model::{ToolOutputContentField, ToolStatus};
    use protocol::StyledLines;
    use serde_json::json;

    fn tool_call(name: &str, args: serde_json::Value) -> Block {
        let args: std::collections::HashMap<_, _> = serde_json::from_value(args).unwrap();
        Block::ToolCall {
            call_id: "call-1".into(),
            name: name.into(),
            summary: StyledLines::from_plain("the summary"),
            args: args.into(),
        }
    }

    fn state(output: ToolOutput) -> ToolState {
        ToolState {
            status: ToolStatus::Ok,
            elapsed: None,
            called_at_ms: None,
            elapsed_active: false,
            output: Some(Box::new(output)),
            user_message: None,
            preview_output: None,
            in_background: false,
            background_outcome: None,
        }
    }

    fn assert_holds(text: &str, parts: &[&str]) {
        for part in parts {
            assert!(text.contains(part), "{part:?} is missing in {text:?}");
        }
    }

    #[test]
    fn tool_text_holds_arguments_and_output_whole() {
        let long = format!("{}needle", "a".repeat(200_000));
        let block = tool_call("bash", json!({ "command": long, "limit": 7 }));
        let mut output = ToolOutput::new(
            format!("head\n{long}\ntail"),
            false,
            Some(json!({ "display_count": { "value": 2, "unit": "match" } })),
        );
        output.content_fields = vec![ToolOutputContentField {
            name: "old_content".into(),
            content: "fn retained() {}\n".into(),
        }];
        let text = transcript_search_text(&block, Some(&state(output))).unwrap();
        assert_holds(
            &text,
            &["bash", "the summary", "command", "7", "ok", "2 matches"],
        );
        assert_holds(&text, &["head\n", "\ntail", "fn retained() {}"]);
        assert_eq!(text.matches("needle").count(), 2);
    }

    #[test]
    fn edit_text_counts_its_lines() {
        let block = tool_call(
            "edit_file",
            json!({ "old_string": "alpha\nbeta", "new_string": "gamma" }),
        );
        let text = transcript_search_text(&block, None).unwrap();
        assert_holds(&text, &["2 old lines, 1 new line", "alpha\nbeta", "gamma"]);
    }

    #[test]
    fn thinking_text_holds_its_collapsed_summary() {
        let thinking = |title: Option<&str>, content: &str| Block::Thinking {
            title: title.map(Into::into),
            summary_titles: Vec::new(),
            content: content.into(),
            kind: protocol::ReasoningKind::default(),
        };
        for (block, summary) in [
            (
                thinking(Some("Title"), "one\n\ntwo"),
                "Title\n… 2 lines collapsed …",
            ),
            (
                thinking(None, "**Heading**\none"),
                "Heading\n… 1 line collapsed …",
            ),
            (thinking(None, "one"), "thinking\n… 1 line collapsed …"),
        ] {
            let text = transcript_search_text(&block, None).unwrap();
            assert!(text.ends_with(summary), "{text:?}");
        }
    }

    #[test]
    fn only_rendering_tells_the_text_of_math_and_entities() {
        for source in ["$x$", "\\(x\\)", "\\[x\\]", "&amp;"] {
            let block = Block::Text {
                content: source.into(),
            };
            assert_eq!(transcript_search_text(&block, None), None, "{source}");
        }
        let block = tool_call("bash", json!({ "command": "echo $HOME" }));
        assert!(transcript_search_text(&block, None).is_some());
    }
}
