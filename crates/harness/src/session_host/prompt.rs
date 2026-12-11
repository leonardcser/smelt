//! The system prompt a turn sends.

use smelt_core::prompt_inputs::PromptInputs;
use smelt_core::runtime::Core;

/// What a native agent appends to its own system prompt.
pub fn native(
    core: &Core,
    inputs: &PromptInputs,
    fragments: &[String],
) -> protocol::NativeSystemPrompt {
    engine::build_native_system_prompt(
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
pub fn system(
    core: &Core,
    inputs: &PromptInputs,
    fragments: &[String],
    behavior: smelt_kernel::SystemPromptBehavior,
) -> String {
    let active = core.config.active_model();
    if active.is_some_and(|model| smelt_llm::BackendKind::is_agent(&model.provider_type)) {
        return native(core, inputs, fragments).append;
    }
    let mut prompt = smelt_kernel::assemble_system_prompt(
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
    inputs: &PromptInputs,
    lua: &smelt_core::lua::LuaRuntime,
    visibility: smelt_core::lua::ToolVisibility,
) -> protocol::AgentProjectContext {
    let behavior = match visibility {
        smelt_core::lua::ToolVisibility::Interactive => {
            smelt_kernel::SystemPromptBehavior::Interactive
        }
        smelt_core::lua::ToolVisibility::Headless => smelt_kernel::SystemPromptBehavior::Autonomous,
    };
    protocol::AgentProjectContext {
        cwd: core.env.cwd(),
        system_prompt: system(core, inputs, &lua.system_prompt_fragments(), behavior),
        tools: lua.tool_defs(smelt_core::lua::ToolVisibility::Interactive),
    }
}

/// What the active model can do, as the prompt describes it.
pub fn capabilities(core: &Core) -> smelt_kernel::SystemPromptCapabilities {
    smelt_kernel::SystemPromptCapabilities::from_tool_calling(
        core.config
            .active_model()
            .is_none_or(|model| model.config.tool_calling()),
    )
}
