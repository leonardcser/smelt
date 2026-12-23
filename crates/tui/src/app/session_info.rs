//! What fills the current session's context.

use super::TuiApp;

impl TuiApp {
    /// Bytes each part of the next request takes: system prompt sections, tools
    /// and history.
    pub(crate) fn context_breakdown(&self) -> Result<serde_json::Value, String> {
        let model = self.core.config.active_model();
        let native = model.is_some_and(|m| smelt_llm::BackendKind::is_agent(&m.provider_type));
        let tools_enabled = model.is_none_or(|m| m.config.tool_calling());
        let prompt = self.system_prompt_sections();
        let system_bytes = prompt.join().len();
        let mut sections: Vec<_> = prompt
            .iter()
            .map(|section| {
                serde_json::json!({
                    "kind": section.kind,
                    "name": section.name,
                    "bytes": section.text.len(),
                })
            })
            .collect();
        let separators = system_bytes - prompt.iter().map(|s| s.text.len()).sum::<usize>();
        if separators > 0 {
            sections.push(serde_json::json!({
                "kind": "system",
                "name": "Prompt separators",
                "bytes": separators,
            }));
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
                    if !plugin_tools.iter().any(|tool| tool.name == name) {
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
