//! What the current session is, and what fills its context.

use super::TuiApp;

pub(crate) struct SessionInfoSnapshot {
    pub(crate) id: String,
    pub(crate) artifact_dir: std::path::PathBuf,
    pub(crate) ephemeral: bool,
    pub(crate) title: Option<String>,
    pub(crate) slug: Option<String>,
    pub(crate) first_user_message: Option<std::sync::Arc<str>>,
    pub(crate) parent_id: Option<String>,
    pub(crate) created_at_ms: u64,
    pub(crate) updated_at_ms: u64,
    pub(crate) session_cwd: Option<String>,
    pub(crate) history_count: usize,
    pub(crate) message_count: usize,
    pub(crate) message_count_approximate: bool,
    pub(crate) turn_count: usize,
    pub(crate) usage: protocol::TokenUsage,
    pub(crate) managed_worktree: bool,
    pub(crate) project: String,
    pub(crate) branch: String,
    pub(crate) worktree: String,
    pub(crate) worktree_path: String,
}

impl TuiApp {
    pub(crate) fn session_info(&mut self) -> Result<SessionInfoSnapshot, String> {
        let session = self.conversation.session();
        let history = self.conversation.document().history();
        let message_count = history.message_count();
        Ok(SessionInfoSnapshot {
            id: session.id.clone(),
            artifact_dir: self.current_artifact_dir(),
            ephemeral: self.ephemeral(),
            title: session.title.clone(),
            slug: session.slug.clone(),
            first_user_message: session.first_user_message.clone(),
            parent_id: session.parent_id.clone(),
            created_at_ms: session.created_at_ms,
            updated_at_ms: session.updated_at_ms,
            session_cwd: session.cwd.clone(),
            history_count: history.len(),
            message_count: message_count.unwrap_or(history.len()),
            message_count_approximate: message_count.is_none(),
            turn_count: history.navigation().user_turn_count(),
            usage: session.session_usage.clone(),
            managed_worktree: self.core.projects.active().managed_worktree,
            project: self.core.projects.active().project_name.clone(),
            branch: self.core.projects.active().branch.clone(),
            worktree: self
                .core
                .projects
                .active()
                .worktree_name
                .clone()
                .unwrap_or_default(),
            worktree_path: self.worktree_display_path(),
        })
    }

    /// Bytes each part of the next request takes: system prompt sections, tools
    /// and history.
    pub(crate) fn context_breakdown(&self) -> Result<serde_json::Value, String> {
        let model = self.core.config.active_model();
        let native = model.is_some_and(|m| smelt_llm::BackendKind::is_agent(&m.provider_type));
        let tools_enabled = model.is_none_or(|m| m.config.tool_calling());
        let mut sections = Vec::new();
        let mut accounted = 0usize;
        let mut add = |kind: &str, name: &str, text: &str| {
            if !text.is_empty() {
                accounted += text.len();
                sections
                    .push(serde_json::json!({ "kind": kind, "name": name, "bytes": text.len() }));
            }
        };
        if let Some(prompt) = &self.core.prompt_inputs.system_prompt_override {
            if !native {
                add("system", "System prompt override", prompt);
            }
        } else if !native {
            let base = engine::build_system_prompt(
                engine::SystemPromptBehavior::Interactive,
                engine::SystemPromptCapabilities::from_tool_calling(tools_enabled),
                None,
                None,
            );
            add("system", "Base system prompt", &base);
        }
        if native || self.core.prompt_inputs.system_prompt_override.is_none() {
            let skills = (
                "skills",
                "Skill catalog",
                if native {
                    self.core
                        .skills
                        .as_ref()
                        .and_then(|skills| skills.native_prompt_section())
                } else {
                    self.core.prompt_inputs.skill_section.as_deref()
                },
            );
            let instructions = (
                "instructions",
                "AGENTS.md instructions",
                self.core.prompt_inputs.instructions_text(),
            );
            let extras = if native {
                [instructions, skills]
            } else {
                [skills, instructions]
            };
            for (kind, name, text) in extras {
                if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
                    add(kind, name, if native { text } else { text.trim() });
                }
            }
        }
        for (i, fragment) in self.lua.system_prompt_fragments().iter().enumerate() {
            if !native || !fragment.trim().is_empty() {
                add("plugins", &format!("Plugin guidance {}", i + 1), fragment);
            }
        }
        let system_bytes = self.assemble_system_prompt().len();
        if system_bytes > accounted {
            let separators = serde_json::json!({
                "kind": "system",
                "name": if native { "Native host guidance and separators" } else { "Prompt separators" },
                "bytes": system_bytes - accounted,
            });
            if native {
                sections.insert(0, separators);
            } else {
                sections.push(separators);
            }
        }
        let plugin_tools = if tools_enabled {
            self.lua
                .tool_defs(smelt_core::lua::ToolVisibility::Interactive)
        } else {
            Vec::new()
        };
        let mut tools: Vec<_> = plugin_tools
            .iter()
            .filter(|tool| {
                tool.modes
                    .as_ref()
                    .is_none_or(|modes| modes.contains(&self.core.config.mode))
            })
            .map(|tool| {
                smelt_llm::ToolDefinition::new(smelt_llm::FunctionSchema {
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    parameters: tool.parameters.clone(),
                })
            })
            .collect();
        if tools_enabled {
            if let Some(mcp) = &self.core.mcp {
                for tool in mcp.tool_defs() {
                    let name = tool.qualified_name();
                    let overridden = plugin_tools
                        .iter()
                        .any(|p| p.override_core && p.name == name);
                    if !overridden {
                        tools.push(smelt_llm::ToolDefinition::new(smelt_llm::FunctionSchema {
                            name,
                            description: tool.description,
                            parameters: tool.input_schema,
                        }));
                    }
                }
            }
        }
        // Count array brackets and commas without serializing the schemas again.
        let mut tool_bytes = 2 + tools.len().saturating_sub(1);
        let tool_rows: Vec<_> = tools
            .iter()
            .map(|tool| {
                let bytes = smelt_kernel::serialized_json_len(tool);
                tool_bytes += bytes;
                serde_json::json!({ "name": tool.function.name, "bytes": bytes })
            })
            .collect();
        let messages = self.model_history_messages()?;
        let history_bytes = smelt_kernel::serialized_json_len(&messages);
        Ok(serde_json::json!({
            "sections": sections,
            "system_bytes": system_bytes,
            "tools": tool_rows,
            "tool_bytes": tool_bytes,
            "history_bytes": history_bytes,
            "message_count": messages.len(),
            "native": native,
        }))
    }

    pub(crate) fn delete_session(&self, id: &str) -> Result<(), String> {
        let target = self
            .conversation
            .open()
            .sessions()
            .resolve_prefix(id)
            .map_err(|error| error.to_string())?;
        if target.as_str() == self.conversation.session().id {
            return Err("cannot delete the active session".to_owned());
        }
        self.conversation
            .open()
            .sessions()
            .delete(target.as_str())
            .map_err(|error| error.to_string())
    }
}
