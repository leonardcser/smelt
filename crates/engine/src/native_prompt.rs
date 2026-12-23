use crate::prompt::HOST_INSTRUCTIONS;
use smelt_llm::AgentKind;

/// What smelt adds to the agent, and which of its own tools smelt shows.
fn introduction(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::ClaudeCode => "You are running inside smelt through the Claude Code agent. Use your native tools for coding, shell commands, search, questions, and planning. The smelt MCP server adds application capabilities and explicitly configured custom replacements. AskUserQuestion and ExitPlanMode are connected to smelt's native UI. Use smelt's workspace tools rather than a shell cd to change smelt's workspace binding. Claude Code owns native context management and native background tasks; smelt job IDs belong only to smelt-managed jobs.",
        AgentKind::Acp => "You are running inside smelt, which drives you through the Agent Client Protocol. Use your own tools for coding, shell commands, search, questions, and planning. The smelt MCP server, when connected, adds application capabilities and explicitly configured custom replacements. Use smelt's workspace tools rather than a shell cd to change smelt's workspace binding. You own your context management and background tasks; smelt job IDs belong only to smelt-managed jobs.",
    }
}

/// What smelt tells every session of a native agent, on top of the agent's own
/// preset. It carries none of smelt's model-agent persona or tool conventions.
pub fn build_native_system_prompt(agent: AgentKind) -> String {
    format!("{}\n\n{}", introduction(agent), HOST_INSTRUCTIONS.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_rules_come_without_smelt_tool_conventions() {
        let prompt = build_native_system_prompt(AgentKind::ClaudeCode);
        assert!(prompt.contains("Do not create a pull request, push a branch"));
        assert!(!prompt.contains("edit_file and write_file refuse existing files"));
    }

    #[test]
    fn each_agent_is_told_only_about_its_own_host() {
        assert!(build_native_system_prompt(AgentKind::ClaudeCode)
            .contains("through the Claude Code agent"));
        let acp = build_native_system_prompt(AgentKind::Acp);
        assert!(acp.contains("Agent Client Protocol"));
        for claude_code in ["Claude Code", "AskUserQuestion", "ExitPlanMode"] {
            assert!(!acp.contains(claude_code), "{claude_code}");
        }
    }
}
