//! smelt's system prompt for its own model loop.

/// Rules every agent smelt hosts follows, whichever loop runs it.
pub const HOST_INSTRUCTIONS: &str = include_str!("prompts/host.txt");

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

struct PromptContext<'a> {
    behavior: SystemPromptBehavior,
    capabilities: SystemPromptCapabilities,
    skills_section: Option<&'a str>,
    extra_instructions: Option<&'a str>,
}

pub fn build_system_prompt(
    behavior: SystemPromptBehavior,
    capabilities: SystemPromptCapabilities,
    extra_instructions: Option<&str>,
    skill_section: Option<&str>,
) -> String {
    let ctx = PromptContext {
        behavior,
        capabilities,
        skills_section: skill_section,
        extra_instructions,
    };
    render_system_prompt(&ctx)
}

pub fn assemble_system_prompt(
    system_prompt_override: Option<&str>,
    behavior: SystemPromptBehavior,
    capabilities: SystemPromptCapabilities,
    extra_instructions: Option<&str>,
    skill_section: Option<&str>,
) -> String {
    system_prompt_override
        .map(str::to_owned)
        .unwrap_or_else(|| {
            build_system_prompt(behavior, capabilities, extra_instructions, skill_section)
        })
}

fn render_system_prompt(ctx: &PromptContext<'_>) -> String {
    let rendered = render_builtin_prompt_template(include_str!("prompts/system.txt"), ctx);

    let mut result = collapse_blank_lines(&rendered);
    for section in [ctx.skills_section, ctx.extra_instructions]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|section| !section.is_empty())
    {
        if !result.is_empty() {
            result.push_str("\n\n");
        }
        result.push_str(section);
    }
    result
}

fn render_builtin_prompt_template(template: &str, ctx: &PromptContext<'_>) -> String {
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
                    condition: ctx.capabilities.tool_calling,
                });
            }
            "{% if behavior == \"autonomous\" %}" => {
                stack.push(Frame {
                    condition: ctx.behavior == SystemPromptBehavior::Autonomous,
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

    #[test]
    fn render_system_prompt_includes_static_sections_and_extra_instructions() {
        let ctx = PromptContext {
            behavior: SystemPromptBehavior::Interactive,
            capabilities: SystemPromptCapabilities::from_tool_calling(true),
            skills_section: None,
            extra_instructions: Some("MARK-EXTRA-7384"),
        };
        let out = render_system_prompt(&ctx);
        assert!(out.contains("# Managed worktrees"));
        assert!(out.contains("Never expose, log, or commit secrets."));
        assert!(out.contains("Judge the work done against the requested behavior"));
        assert!(out.contains("Report what you verified and any remaining uncertainty"));
        assert!(out.contains("MARK-EXTRA-7384"));
    }

    #[test]
    fn render_system_prompt_collapses_runs_of_blank_lines() {
        let ctx = PromptContext {
            behavior: SystemPromptBehavior::Interactive,
            capabilities: SystemPromptCapabilities::from_tool_calling(true),
            skills_section: None,
            extra_instructions: None,
        };
        let out = render_system_prompt(&ctx);
        // No more than two consecutive newlines anywhere.
        assert!(!out.contains("\n\n\n"));
    }

    #[test]
    fn system_prompt_behavior_switches_interactive_and_autonomous_text() {
        let interactive = build_system_prompt(
            SystemPromptBehavior::Interactive,
            SystemPromptCapabilities::from_tool_calling(true),
            None,
            None,
        );
        let autonomous = build_system_prompt(
            SystemPromptBehavior::Autonomous,
            SystemPromptCapabilities::from_tool_calling(true),
            None,
            None,
        );

        assert!(interactive.contains("Collaborate with the user."));
        assert!(!interactive.contains("Work autonomously."));
        assert!(autonomous.contains("Work autonomously."));
        assert!(!autonomous.contains("Collaborate with the user."));
    }

    #[test]
    fn system_prompt_omits_tool_guidance_when_tools_disabled() {
        let with_tools = build_system_prompt(
            SystemPromptBehavior::Interactive,
            SystemPromptCapabilities::from_tool_calling(true),
            None,
            None,
        );
        let without_tools = build_system_prompt(
            SystemPromptBehavior::Interactive,
            SystemPromptCapabilities::from_tool_calling(false),
            None,
            None,
        );

        assert!(with_tools.contains("# Tools"));
        assert!(with_tools.contains("read_file"));
        assert!(with_tools.contains("<attached_file ... tool=\"read_file\" already_read=\"true\">"));
        assert!(with_tools.contains("<command_output ... executed_by=\"smelt\">"));
        assert!(with_tools.contains("<skill ... included_by=\"smelt\">"));
        assert!(!without_tools.contains("# Tools"));
        assert!(!without_tools.contains("read_file"));
        assert!(without_tools.contains("# Code"));
    }

    #[test]
    fn system_prompt_is_byte_stable_for_session_inputs() {
        // The same (skills, instructions) must produce identical bytes
        // every time so /mode and cwd switches don't bust the cache.
        let a = build_system_prompt(
            SystemPromptBehavior::Interactive,
            SystemPromptCapabilities::from_tool_calling(true),
            Some("hi"),
            Some("# Skills\nfoo"),
        );
        let b = build_system_prompt(
            SystemPromptBehavior::Interactive,
            SystemPromptCapabilities::from_tool_calling(true),
            Some("hi"),
            Some("# Skills\nfoo"),
        );
        let c = build_system_prompt(
            SystemPromptBehavior::Interactive,
            SystemPromptCapabilities::from_tool_calling(true),
            Some("hi"),
            Some("# Skills\nfoo"),
        );
        assert_eq!(a, b);
        assert_eq!(a, c);
    }

    #[test]
    fn system_prompt_contains_no_time_or_date_substitutions() {
        // Time-varying values (current date, current time, wall-clock
        // timestamps) would silently rotate the cache key. pi-mono embeds
        // `Current date:`; we explicitly don't. Scan the rendered prompt
        // for tokens that would suggest a future regression sneaks one in.
        let prompt = build_system_prompt(
            SystemPromptBehavior::Interactive,
            SystemPromptCapabilities::from_tool_calling(true),
            Some("instructions"),
            Some("# Skills\nfoo"),
        );
        let lower = prompt.to_ascii_lowercase();
        for needle in [
            "current date",
            "current time",
            "today is",
            "current datetime",
            "now is",
        ] {
            assert!(
                !lower.contains(needle),
                "system prompt must not embed a time-varying substring (found `{needle}` in rendered output)",
            );
        }
        // Also pin: rendering twice produces identical bytes - the template
        // itself must not call into any time-of-day source.
        let a = build_system_prompt(
            SystemPromptBehavior::Interactive,
            SystemPromptCapabilities::from_tool_calling(true),
            Some("instructions"),
            Some("# Skills\nfoo"),
        );
        let b = build_system_prompt(
            SystemPromptBehavior::Interactive,
            SystemPromptCapabilities::from_tool_calling(true),
            Some("instructions"),
            Some("# Skills\nfoo"),
        );
        assert_eq!(
            a, b,
            "system prompt drifted between calls with identical inputs",
        );
    }

    fn prompt(behavior: SystemPromptBehavior, tool_calling: bool) -> String {
        build_system_prompt(
            behavior,
            SystemPromptCapabilities::from_tool_calling(tool_calling),
            Some("Extra instructions."),
            Some("# Skills\nLoaded skill."),
        )
    }

    #[test]
    fn interactive_prompt_renders_collaborator_behavior_and_tools() {
        let rendered = prompt(SystemPromptBehavior::Interactive, true);
        assert!(rendered.contains("# Tools"));
        assert!(rendered.contains("Collaborate with the user."));
        assert!(!rendered.contains("Work autonomously."));
        assert!(rendered.contains("# Skills\nLoaded skill."));
        assert!(rendered.ends_with("Extra instructions."));
        assert!(!rendered.contains("{%"));
    }

    #[test]
    fn autonomous_prompt_can_omit_tools() {
        let rendered = prompt(SystemPromptBehavior::Autonomous, false);
        assert!(!rendered.contains("# Tools"));
        assert!(rendered.contains("Work autonomously."));
        assert!(!rendered.contains("Collaborate with the user."));
        assert!(!rendered.contains("{%"));
    }
}
