//! smelt's system prompt for its own model loop.

/// Rules every agent smelt hosts follows, whichever loop runs it.
pub(crate) const HOST_INSTRUCTIONS: &str = include_str!("prompts/host.txt");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemPromptBehavior {
    Interactive,
    Autonomous,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemPromptCapabilities {
    pub tool_calling: bool,
}

impl SystemPromptCapabilities {
    pub fn from_tool_calling(tool_calling: bool) -> Self {
        Self { tool_calling }
    }
}

/// The part of the system prompt smelt ships.
pub fn build_system_prompt(
    behavior: SystemPromptBehavior,
    capabilities: SystemPromptCapabilities,
) -> String {
    collapse_blank_lines(&render_template(
        include_str!("prompts/system.txt"),
        behavior,
        capabilities,
    ))
}

fn render_template(
    template: &str,
    behavior: SystemPromptBehavior,
    capabilities: SystemPromptCapabilities,
) -> String {
    struct Frame {
        condition: bool,
    }

    let mut out = String::with_capacity(template.len());
    let mut stack: Vec<Frame> = Vec::new();

    for line in template.lines() {
        let trimmed = line.trim();
        match trimmed {
            "{% host_rules %}" if stack.iter().all(|frame| frame.condition) => {
                out.push_str(HOST_INSTRUCTIONS);
            }
            "{% host_rules %}" => {}
            "{% if tools_enabled %}" => {
                stack.push(Frame {
                    condition: capabilities.tool_calling,
                });
            }
            "{% if behavior == \"autonomous\" %}" => {
                stack.push(Frame {
                    condition: behavior == SystemPromptBehavior::Autonomous,
                });
            }
            "{% else %}" => {
                if let Some(frame) = stack.last_mut() {
                    frame.condition = !frame.condition;
                }
            }
            "{% endif %}" => {
                stack.pop();
            }
            _ if stack.iter().all(|frame| frame.condition) => {
                out.push_str(line);
                out.push('\n');
            }
            _ => {}
        }
    }

    out
}

fn collapse_blank_lines(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut blank_count = 0u32;
    for line in text.lines() {
        if line.trim().is_empty() {
            blank_count += 1;
            if blank_count <= 1 {
                result.push('\n');
            }
        } else {
            blank_count = 0;
            result.push_str(line);
            result.push('\n');
        }
    }
    smelt_text::trim_whitespace(&result).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(behavior: SystemPromptBehavior, tool_calling: bool) -> String {
        build_system_prompt(
            behavior,
            SystemPromptCapabilities::from_tool_calling(tool_calling),
        )
    }

    #[test]
    fn template_renders_without_markers_or_runs_of_blank_lines() {
        let rendered = prompt(SystemPromptBehavior::Interactive, true);
        assert!(rendered.contains("# Managed worktrees"));
        assert!(rendered.contains("Never expose, log, or commit secrets."));
        assert!(rendered.contains("Judge the work done against the requested behavior"));
        assert!(rendered.contains("Report what you verified and any remaining uncertainty"));
        assert!(!rendered.contains("{%"));
        assert!(!rendered.contains("\n\n\n"));
    }

    #[test]
    fn behavior_switches_interactive_and_autonomous_text() {
        let interactive = prompt(SystemPromptBehavior::Interactive, true);
        let autonomous = prompt(SystemPromptBehavior::Autonomous, true);
        assert!(interactive.contains("Collaborate with the user."));
        assert!(!interactive.contains("Work autonomously."));
        assert!(autonomous.contains("Work autonomously."));
        assert!(!autonomous.contains("Collaborate with the user."));
    }

    #[test]
    fn tool_guidance_is_only_for_models_that_call_tools() {
        let with_tools = prompt(SystemPromptBehavior::Interactive, true);
        let without_tools = prompt(SystemPromptBehavior::Interactive, false);
        assert!(with_tools.contains("# Tools"));
        assert!(with_tools.contains("read_file"));
        assert!(with_tools.contains("<attached_file ... tool=\"read_file\" already_read=\"true\">"));
        assert!(with_tools.contains("<command_output ... executed_by=\"smelt\">"));
        assert!(with_tools.contains("<skill ... included_by=\"smelt\">"));
        assert!(!without_tools.contains("# Tools"));
        assert!(!without_tools.contains("read_file"));
        assert!(!without_tools.contains("{%"));
        assert!(without_tools.contains("# Code"));
    }

    #[test]
    fn prompt_names_no_time_or_date() {
        // Text that changes with the clock would rotate the provider cache key.
        let lower = prompt(SystemPromptBehavior::Interactive, true).to_ascii_lowercase();
        for needle in [
            "current date",
            "current time",
            "today is",
            "current datetime",
            "now is",
        ] {
            assert!(!lower.contains(needle), "{needle}");
        }
    }
}
