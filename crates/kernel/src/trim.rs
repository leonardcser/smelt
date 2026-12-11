//! Tool-output trimming for model context windows.
//!
//! This is the single provider-facing budget for tool output. Tools may still
//! self-limit before producing output, but every model-visible tool result is
//! normalized here before it enters committed history.

use protocol::ToolInvocation;

const APPROX_BYTES_PER_TOKEN: usize = 4;
const TRUNCATION_NOTICE: &str = "[tool output truncated for model context]";

/// How much tool output the model sees. Output past a limit is cut, with a
/// notice saying so, before it joins the history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolOutputBudget {
    /// Lines of one result.
    pub lines: usize,
    /// Approximate tokens of one result.
    pub tokens: usize,
    /// Approximate tokens of all results of one model response, so many
    /// calls at once cannot fill the context window either.
    pub step_tokens: usize,
}

impl Default for ToolOutputBudget {
    fn default() -> Self {
        Self {
            lines: 2000,
            tokens: 10_000,
            step_tokens: 40_000,
        }
    }
}

impl ToolOutputBudget {
    /// Cuts the results of one model response's calls to fit.
    pub(crate) fn apply(&self, invocations: &mut [ToolInvocation]) {
        for inv in invocations.iter_mut() {
            inv.result.content = self.trim(&inv.result.content, self.tokens);
        }

        let mut used_tokens = 0usize;
        for inv in invocations.iter_mut() {
            let tokens = approx_token_count(&inv.result.content);
            if used_tokens.saturating_add(tokens) <= self.step_tokens {
                used_tokens += tokens;
                continue;
            }

            let remaining = self.step_tokens.saturating_sub(used_tokens);
            inv.result.content = if remaining < 64 {
                omitted_notice(&inv.result.content)
            } else {
                self.trim(&inv.result.content, remaining)
            };
            used_tokens = self.step_tokens;
        }
    }

    /// Cuts one result to `self.lines` and `max_tokens`. A result over the
    /// line limit starts with its total line count and ends with a notice;
    /// one over the token limit keeps its head and tail.
    fn trim(&self, content: &str, max_tokens: usize) -> String {
        if content == "no matches found" {
            return content.to_string();
        }
        if max_tokens == 0 {
            return omitted_notice(content);
        }

        let max_bytes = max_tokens.saturating_mul(APPROX_BYTES_PER_TOKEN);
        if approx_token_count(content) > max_tokens {
            return truncate_middle_to_bytes(content, max_bytes);
        }

        let total = content.lines().count();
        if total <= self.lines {
            return content.to_string();
        }

        let visible: String = content
            .lines()
            .take(self.lines)
            .collect::<Vec<_>>()
            .join("\n");
        let output = format!("Total output lines: {total}\n\n{visible}\n\n{TRUNCATION_NOTICE}");
        if approx_token_count(&output) > max_tokens {
            truncate_middle_to_bytes(&output, max_bytes)
        } else {
            output
        }
    }
}

fn omitted_notice(content: &str) -> String {
    format!(
        "[tool output omitted for model context: per-turn tool output budget exhausted; original output was {} bytes]",
        content.len()
    )
}

fn approx_token_count(text: &str) -> usize {
    text.len()
        .saturating_add(APPROX_BYTES_PER_TOKEN.saturating_sub(1))
        / APPROX_BYTES_PER_TOKEN
}

fn truncate_middle_to_bytes(content: &str, max_bytes: usize) -> String {
    if content.len() <= max_bytes {
        return content.to_string();
    }

    let marker = format!("\n\n{TRUNCATION_NOTICE}\n\n");
    if max_bytes <= marker.len() {
        return prefix_with_byte_budget(content, max_bytes);
    }

    let remaining = max_bytes - marker.len();
    let head_budget = remaining / 2 + remaining % 2;
    let tail_budget = remaining / 2;
    let head = prefix_with_byte_budget(content, head_budget);
    let tail = suffix_with_byte_budget(content, tail_budget);
    format!("{head}{marker}{tail}")
}

fn prefix_with_byte_budget(content: &str, max_bytes: usize) -> String {
    smelt_text::grapheme_prefix(content, max_bytes).to_string()
}

fn suffix_with_byte_budget(content: &str, max_bytes: usize) -> String {
    smelt_text::grapheme_suffix(content, max_bytes).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn max_tool_output_bytes() -> usize {
        ToolOutputBudget::default().tokens * APPROX_BYTES_PER_TOKEN
    }

    fn trim_tool_output(content: &str, lines: usize) -> String {
        let budget = ToolOutputBudget {
            lines,
            ..ToolOutputBudget::default()
        };
        budget.trim(content, budget.tokens)
    }

    #[test]
    fn no_matches_found_sentinel_passes_through_unchanged() {
        assert_eq!(trim_tool_output("no matches found", 0), "no matches found");
    }

    #[test]
    fn content_under_max_lines_unchanged() {
        let input = "a\nb\nc";
        assert_eq!(trim_tool_output(input, 10), input);
    }

    #[test]
    fn content_exactly_max_lines_unchanged() {
        let input = "a\nb\nc";
        assert_eq!(trim_tool_output(input, 3), input);
    }

    #[test]
    fn content_over_max_lines_truncated_with_header_and_notice() {
        let input = "a\nb\nc\nd\ne";
        let out = trim_tool_output(input, 2);
        assert!(out.starts_with("Total output lines: 5\n\n"));
        assert!(out.contains("a\nb"));
        assert!(out.contains(TRUNCATION_NOTICE));
    }

    #[test]
    fn empty_string_under_max_unchanged() {
        assert_eq!(trim_tool_output("", 5), "");
    }

    #[test]
    fn header_reports_total_line_count() {
        let input = "1\n2\n3\n4";
        let out = trim_tool_output(input, 1);
        assert!(out.contains("Total output lines: 4"));
    }

    #[test]
    fn dense_single_line_over_token_cap_is_middle_truncated() {
        let tail = "z".repeat(128);
        let input = format!("{}{}", "a".repeat(max_tool_output_bytes()), tail);
        let out = trim_tool_output(&input, ToolOutputBudget::default().lines);

        assert!(out.len() <= max_tool_output_bytes());
        assert!(out.starts_with("aaaa"));
        assert!(out.ends_with(&tail));
        assert!(out.contains(TRUNCATION_NOTICE));
    }

    #[test]
    fn middle_truncation_preserves_prefix_and_suffix() {
        let input = format!("{}{}", "a".repeat(100), "z".repeat(100));
        let out = truncate_middle_to_bytes(&input, 120);

        assert!(out.len() <= 120);
        assert!(out.starts_with("aaaa"));
        assert!(out.ends_with("zzzz"));
        assert!(out.contains(TRUNCATION_NOTICE));
    }

    #[test]
    fn middle_truncation_respects_utf8_boundaries() {
        let input = "é".repeat(max_tool_output_bytes() / 2 + 10);
        let out = trim_tool_output(&input, ToolOutputBudget::default().lines);

        assert!(out.len() <= max_tool_output_bytes());
        assert!(out.contains(TRUNCATION_NOTICE));
    }

    #[test]
    fn byte_budget_truncation_keeps_grapheme_clusters_atomic() {
        assert_eq!(prefix_with_byte_budget("e\u{301}x", 1), "");
        assert_eq!(suffix_with_byte_budget("xe\u{301}", 2), "");
        assert_eq!(prefix_with_byte_budget("👩\u{200d}💻x", 8), "");
        assert_eq!(suffix_with_byte_budget("x🇨🇦", 4), "");
    }

    fn invocation(call_id: &str, content: String) -> ToolInvocation {
        ToolInvocation {
            call_id: call_id.into(),
            name: "tool".into(),
            arguments: "{}".into(),
            result: protocol::ToolOutcome::new(content, false, None),
            elapsed_ms: None,
            called_at_ms: None,
            provider: None,
        }
    }

    #[test]
    fn invocation_budget_caps_each_tool_output() {
        let input = "x".repeat(max_tool_output_bytes() + 1024);
        let mut invocations = vec![invocation("call_1", input)];

        ToolOutputBudget::default().apply(&mut invocations);

        let output = &invocations[0].result.content;
        assert!(output.len() <= max_tool_output_bytes());
        assert!(output.contains(TRUNCATION_NOTICE));
    }

    #[test]
    fn invocation_budget_caps_aggregate_output() {
        let step_tokens = ToolOutputBudget::default().step_tokens;
        let body = "x".repeat((step_tokens / 2) * APPROX_BYTES_PER_TOKEN);
        let mut invocations = vec![
            invocation("call_1", body.clone()),
            invocation("call_2", body.clone()),
            invocation("call_3", body),
        ];

        ToolOutputBudget::default().apply(&mut invocations);

        let total_tokens: usize = invocations
            .iter()
            .map(|inv| approx_token_count(&inv.result.content))
            .sum();
        assert!(total_tokens <= step_tokens + 64);
        assert!(
            invocations[2].result.content.contains(TRUNCATION_NOTICE)
                || invocations[2]
                    .result
                    .content
                    .contains("omitted for model context")
        );
    }
}
