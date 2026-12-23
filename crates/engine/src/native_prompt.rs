use crate::prompt::HOST_INSTRUCTIONS;
use smelt_llm::AgentKind;

/// What smelt adds to the agent, and which of its own tools smelt shows.
fn introduction(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::ClaudeCode => "You are running inside smelt through the Claude Code agent. Use your native tools for coding, shell commands, search, questions, and planning. The smelt MCP server adds application capabilities and explicitly configured custom replacements. AskUserQuestion and ExitPlanMode are connected to smelt's native UI. Use smelt's workspace tools rather than a shell cd to change smelt's workspace binding. Claude Code owns native context management and native background tasks; smelt job IDs belong only to smelt-managed jobs.",
        AgentKind::Acp => "You are running inside smelt, which drives you through the Agent Client Protocol. Use your own tools for coding, shell commands, search, questions, and planning. The smelt MCP server, when connected, adds application capabilities and explicitly configured custom replacements. Use smelt's workspace tools rather than a shell cd to change smelt's workspace binding. You own your context management and background tasks; smelt job IDs belong only to smelt-managed jobs.",
    }
}

/// Compose host additions without inserting smelt's model-agent persona or tool
/// conventions into a native agent's preset. An explicit override replaces only
/// that preset; application invariants and registered additions remain in force.
pub fn build_native_system_prompt(
    agent: AgentKind,
    override_prompt: Option<&str>,
    instructions: Option<&protocol::Instructions>,
    skills: Option<&str>,
    fragments: &[String],
) -> protocol::NativeSystemPrompt {
    let mut sections = vec![
        introduction(agent).to_owned(),
        HOST_INSTRUCTIONS.trim().to_owned(),
    ];
    for section in [
        instructions.map(|instructions| instructions.text.as_str()),
        skills,
    ]
    .into_iter()
    .flatten()
    .chain(fragments.iter().map(String::as_str))
    {
        if !section.trim().is_empty() {
            sections.push(section.to_owned());
        }
    }
    protocol::NativeSystemPrompt {
        override_prompt: override_prompt.map(str::to_owned),
        append: sections.join("\n\n"),
        loaded_files: instructions
            .map(|instructions| instructions.files.clone())
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_preset_and_explicit_override_keep_host_and_plugin_rules_separate() {
        for replacement in [None, Some("custom native persona")] {
            let prompt = build_native_system_prompt(
                AgentKind::ClaudeCode,
                replacement,
                Some(&protocol::Instructions {
                    text: "project rules".into(),
                    files: vec!["/repo/AGENTS.md".into()],
                }),
                Some("smelt-only skills"),
                &["plugin guidance".into()],
            );
            assert_eq!(prompt.override_prompt.as_deref(), replacement);
            assert_eq!(
                prompt.loaded_files,
                vec![std::path::PathBuf::from("/repo/AGENTS.md")]
            );
            for expected in [
                "project rules",
                "smelt-only skills",
                "plugin guidance",
                "Do not create a pull request, push a branch",
            ] {
                assert!(prompt.append.contains(expected));
            }
            assert!(!prompt
                .append
                .contains("edit_file and write_file refuse existing files"));
            assert!(!prompt.append.contains("custom native persona"));
        }
    }

    #[test]
    fn each_agent_is_told_only_about_its_own_host() {
        let append = |agent| build_native_system_prompt(agent, None, None, None, &[]).append;
        assert!(append(AgentKind::ClaudeCode).contains("through the Claude Code agent"));
        let acp = append(AgentKind::Acp);
        assert!(acp.contains("Agent Client Protocol"));
        for claude_code in ["Claude Code", "AskUserQuestion", "ExitPlanMode"] {
            assert!(!acp.contains(claude_code), "{claude_code}");
        }
    }
}
