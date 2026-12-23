//! The system prompt a turn sends.

use smelt_core::runtime::Core;

/// What a native agent appends to its own system prompt.
pub fn native(
    core: &Core,
    agent: smelt_llm::AgentKind,
    fragments: &[String],
) -> protocol::NativeSystemPrompt {
    let inputs = &core.prompt_inputs;
    engine::build_native_system_prompt(
        agent,
        inputs.system_prompt_override.as_deref(),
        inputs.instructions.as_ref(),
        core.skills
            .as_ref()
            .and_then(|skills| skills.native_prompt_section()),
        fragments,
    )
}

/// The prompt smelt sends. An agent backend keeps its own preset, so this
/// is only what smelt appends to it.
pub fn system(core: &Core, fragments: &[String], behavior: engine::SystemPromptBehavior) -> String {
    let active = core.config.active_model();
    let agent = active.and_then(|model| smelt_llm::BackendKind::agent_of(&model.provider_type));
    if let Some(agent) = agent {
        return native(core, agent, fragments).append;
    }
    let inputs = &core.prompt_inputs;
    let mut prompt = engine::assemble_system_prompt(
        inputs.system_prompt_override.as_deref(),
        behavior,
        capabilities(core),
        inputs.instructions_text(),
        inputs.skill_section.as_deref(),
    );
    if !fragments.is_empty() {
        prompt.push_str("\n\n");
        prompt.push_str(&fragments.join("\n\n"));
    }
    prompt
}

/// The prompt, tools and on-disk inputs a turn runs with, for a frontend
/// that can ask the user, or one that cannot. The tools are the whole
/// registry: an agent backend must see the frontend-only tools too, since
/// those still replace its native tools. The turn's visibility filters them.
pub fn project_context(
    core: &Core,
    lua: &smelt_core::lua::LuaRuntime,
    visibility: smelt_core::lua::ToolVisibility,
) -> protocol::AgentProjectContext {
    let behavior = match visibility {
        smelt_core::lua::ToolVisibility::Interactive => engine::SystemPromptBehavior::Interactive,
        smelt_core::lua::ToolVisibility::Headless => engine::SystemPromptBehavior::Autonomous,
    };
    let mut tools = lua.tool_defs(smelt_core::lua::ToolVisibility::Interactive);
    if core
        .skills
        .as_ref()
        .and_then(|skills| skills.prompt_section())
        .is_none()
    {
        tools.retain(|tool| tool.name != "load_skill");
    }
    protocol::AgentProjectContext {
        cwd: core.env.cwd(),
        system_prompt: system(core, &lua.system_prompt_fragments(), behavior),
        tools,
    }
}

/// What the active model can do, as the prompt describes it.
pub fn capabilities(core: &Core) -> engine::SystemPromptCapabilities {
    engine::SystemPromptCapabilities::from_tool_calling(
        core.config
            .active_model()
            .is_none_or(|model| model.config.tool_calling()),
    )
}
