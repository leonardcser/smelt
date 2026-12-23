//! The system prompt a turn sends.

use smelt_core::lua::LuaRuntime;
use smelt_core::runtime::Core;

/// One source of the system prompt.
pub struct Section {
    /// Groups sections in `/context`.
    pub kind: &'static str,
    pub name: String,
    pub text: String,
}

/// The prompt's sections in the order the model reads them, without blank ones.
#[derive(Default)]
pub struct Sections(Vec<Section>);

impl Sections {
    fn add(&mut self, kind: &'static str, name: impl Into<String>, text: Option<&str>) {
        let text = text.unwrap_or_default().trim();
        if !text.is_empty() {
            self.0.push(Section {
                kind,
                name: name.into(),
                text: text.to_owned(),
            });
        }
    }

    /// What plugins and MCP servers add to any prompt.
    fn add_extensions(&mut self, core: &Core, lua: &LuaRuntime) {
        for (i, fragment) in lua.system_prompt_fragments().iter().enumerate() {
            let name = format!("Plugin guidance {}", i + 1);
            self.add("plugins", name, Some(fragment));
        }
        if capabilities(core).tool_calling {
            let mcp = core.mcp.as_ref().and_then(|mcp| mcp.prompt_section());
            self.add("mcp", "MCP server instructions", mcp.as_deref());
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &Section> {
        self.0.iter()
    }

    /// The prompt text.
    pub fn join(&self) -> String {
        let texts: Vec<_> = self.iter().map(|section| section.text.as_str()).collect();
        texts.join("\n\n")
    }
}

/// What the active model gets. An agent backend keeps its own preset, so its
/// sections are only what smelt appends to it.
pub fn sections(core: &Core, lua: &LuaRuntime, behavior: engine::SystemPromptBehavior) -> Sections {
    let active = core.config.active_model();
    if let Some(agent) =
        active.and_then(|model| smelt_llm::BackendKind::agent_of(&model.provider_type))
    {
        return native_sections(core, lua, agent);
    }
    let inputs = &core.prompt_inputs;
    let mut sections = Sections::default();
    if let Some(prompt) = &inputs.system_prompt_override {
        sections.add("system", "System prompt override", Some(prompt));
    } else {
        let base = engine::build_system_prompt(behavior, capabilities(core));
        sections.add("system", "Base system prompt", Some(&base));
        sections.add("skills", "Skill catalog", inputs.skill_section.as_deref());
        sections.add(
            "instructions",
            "AGENTS.md instructions",
            inputs.instructions_text(),
        );
    }
    sections.add_extensions(core, lua);
    sections
}

fn native_sections(core: &Core, lua: &LuaRuntime, agent: smelt_llm::AgentKind) -> Sections {
    let host = engine::build_native_system_prompt(agent);
    let skills = core.skills.as_ref();
    let mut sections = Sections::default();
    sections.add("system", "Native host guidance", Some(&host));
    sections.add(
        "instructions",
        "AGENTS.md instructions",
        core.prompt_inputs.instructions_text(),
    );
    sections.add(
        "skills",
        "Skill catalog",
        skills.and_then(|skills| skills.native_prompt_section()),
    );
    sections.add_extensions(core, lua);
    sections
}

/// What a native agent runs with. An override replaces only the agent's own
/// preset: smelt's sections stay in force.
pub fn native(
    core: &Core,
    lua: &LuaRuntime,
    agent: smelt_llm::AgentKind,
) -> protocol::NativeSystemPrompt {
    let inputs = &core.prompt_inputs;
    protocol::NativeSystemPrompt {
        override_prompt: inputs.system_prompt_override.clone(),
        append: native_sections(core, lua, agent).join(),
        loaded_files: inputs
            .instructions
            .as_ref()
            .map(|instructions| instructions.files.clone())
            .unwrap_or_default(),
    }
}

/// The prompt, tools and on-disk inputs a turn runs with, for a frontend
/// that can ask the user, or one that cannot. The tools are the whole
/// registry: an agent backend must see the frontend-only tools too, since
/// those still replace its native tools. The turn's visibility filters them.
pub fn project_context(
    core: &Core,
    lua: &LuaRuntime,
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
        system_prompt: sections(core, lua, behavior).join(),
        tools,
    }
}

/// What the active model can do, as the prompt describes it.
fn capabilities(core: &Core) -> engine::SystemPromptCapabilities {
    engine::SystemPromptCapabilities::from_tool_calling(
        core.config
            .active_model()
            .is_none_or(|model| model.config.tool_calling()),
    )
}
