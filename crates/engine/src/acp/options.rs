//! The session settings an ACP agent offers, and how smelt's model, mode and
//! reasoning effort map onto them.
//!
//! Agents describe settings as config options with a category: `model`,
//! `mode`, `thought_level`. Older agents offer modes as a separate list set
//! with `session/set_mode`.

use agent_client_protocol_schema::v1 as acp;
use protocol::{AgentMode, ModelCatalogMetadata, ModelMetadata, ReasoningEffort};
use serde_json::{json, Value};

/// A request that changes one setting of the session.
pub(super) struct Change {
    pub method: &'static str,
    pub params: Value,
}

#[derive(Default)]
pub(super) struct Options {
    config: Vec<acp::SessionConfigOption>,
    modes: Option<acp::SessionModeState>,
    /// The mode the session started in, which smelt's modes other than plan use.
    initial_mode: Option<String>,
}

impl Options {
    pub(super) fn new(setup: &Value) -> Self {
        let config: Vec<acp::SessionConfigOption> = setup["configOptions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|option| serde_json::from_value(option.clone()).ok())
            .collect();
        let modes: Option<acp::SessionModeState> =
            serde_json::from_value(setup["modes"].clone()).ok();
        let mut options = Self {
            config,
            modes,
            initial_mode: None,
        };
        options.initial_mode = options.current_mode();
        options
    }

    /// Takes the agent's complete, current config options.
    pub(super) fn replace(&mut self, config: Vec<acp::SessionConfigOption>) {
        self.config = config;
    }

    /// Records the mode the agent says it switched to.
    pub(super) fn mode_changed(&mut self, mode: &str) {
        if let Some(modes) = &mut self.modes {
            modes.current_mode_id = acp::SessionModeId::new(mode);
        }
        if let Some(select) = self.select_mut(&acp::SessionConfigOptionCategory::Mode) {
            select.current_value = acp::SessionConfigValueId::new(mode);
        }
    }

    fn option(
        &self,
        category: &acp::SessionConfigOptionCategory,
    ) -> Option<&acp::SessionConfigOption> {
        self.config
            .iter()
            .find(|option| option.category.as_ref() == Some(category))
    }

    fn select(
        &self,
        category: &acp::SessionConfigOptionCategory,
    ) -> Option<(&acp::SessionConfigOption, &acp::SessionConfigSelect)> {
        let option = self.option(category)?;
        match &option.kind {
            acp::SessionConfigKind::Select(select) => Some((option, select)),
            _ => None,
        }
    }

    fn select_mut(
        &mut self,
        category: &acp::SessionConfigOptionCategory,
    ) -> Option<&mut acp::SessionConfigSelect> {
        let option = self
            .config
            .iter_mut()
            .find(|option| option.category.as_ref() == Some(category))?;
        match &mut option.kind {
            acp::SessionConfigKind::Select(select) => Some(select),
            _ => None,
        }
    }

    fn current_mode(&self) -> Option<String> {
        if let Some((_, select)) = self.select(&acp::SessionConfigOptionCategory::Mode) {
            return Some(select.current_value.0.to_string());
        }
        self.modes
            .as_ref()
            .map(|modes| modes.current_mode_id.0.to_string())
    }

    /// The change that selects `model`, or none when the agent picks its own
    /// or already uses it.
    pub(super) fn model(&self, session: &str, model: &str) -> Result<Option<Change>, String> {
        if model == protocol::ACP_DEFAULT_MODEL {
            return Ok(None);
        }
        let Some((option, select)) = self.select(&acp::SessionConfigOptionCategory::Model) else {
            return Err(format!(
                "the agent does not offer a model choice; select {}",
                protocol::ACP_DEFAULT_MODEL
            ));
        };
        let value = choices(select)
            .find(|choice| choice.value.0.as_ref() == model)
            .or_else(|| choices(select).find(|choice| choice.name.eq_ignore_ascii_case(model)))
            .map(|choice| choice.value.0.to_string())
            .ok_or_else(|| {
                let offered: Vec<String> = choices(select)
                    .map(|choice| choice.value.0.to_string())
                    .collect();
                format!(
                    "the agent has no model {model}; it offers {}",
                    offered.join(", ")
                )
            })?;
        Ok(set(session, option, select, value))
    }

    /// The change that puts the agent in the mode matching smelt's `mode`:
    /// its plan mode for plan, and the mode it started in otherwise. smelt's
    /// own policy decides the calls the agent asks permission for.
    pub(super) fn mode(&self, session: &str, mode: &AgentMode) -> Option<Change> {
        let plan = *mode == AgentMode::plan();
        let pick = |values: &mut dyn Iterator<Item = (String, String)>| -> Option<String> {
            let values: Vec<_> = values.collect();
            if plan {
                values
                    .iter()
                    .find(|(id, name)| {
                        id.eq_ignore_ascii_case("plan") || name.eq_ignore_ascii_case("plan")
                    })
                    .map(|(id, _)| id.clone())
            } else {
                self.initial_mode.clone()
            }
        };
        if let Some((option, select)) = self.select(&acp::SessionConfigOptionCategory::Mode) {
            let value = pick(
                &mut choices(select)
                    .map(|choice| (choice.value.0.to_string(), choice.name.clone())),
            )?;
            return set(session, option, select, value);
        }
        let modes = self.modes.as_ref()?;
        let value = pick(
            &mut modes
                .available_modes
                .iter()
                .map(|mode| (mode.id.0.to_string(), mode.name.clone())),
        )?;
        (modes.current_mode_id.0.as_ref() != value).then(|| Change {
            method: "session/set_mode",
            params: json!({"sessionId": session, "modeId": value}),
        })
    }

    /// The change that sets the agent's thought level to `effort`, when it
    /// offers that level.
    pub(super) fn effort(&self, session: &str, effort: &ReasoningEffort) -> Option<Change> {
        let (option, select) = self.select(&acp::SessionConfigOptionCategory::ThoughtLevel)?;
        let value = choices(select)
            .find(|choice| effort_of(choice) == *effort)
            .map(|choice| choice.value.0.to_string())?;
        set(session, option, select, value)
    }

    /// The models the agent offers, with the thought levels it offers.
    pub(super) fn models(&self) -> Vec<ModelMetadata> {
        let Some((_, select)) = self.select(&acp::SessionConfigOptionCategory::Model) else {
            return Vec::new();
        };
        let efforts: Vec<ReasoningEffort> = self
            .select(&acp::SessionConfigOptionCategory::ThoughtLevel)
            .map(|(_, levels)| choices(levels).map(effort_of).collect())
            .unwrap_or_default();
        let default_effort = self
            .select(&acp::SessionConfigOptionCategory::ThoughtLevel)
            .and_then(|(_, levels)| {
                choices(levels)
                    .find(|choice| choice.value == levels.current_value)
                    .map(effort_of)
            });
        choices(select)
            .map(|choice| ModelMetadata {
                id: choice.value.0.to_string(),
                display_name: Some(choice.name.clone()),
                context_window: None,
                max_output_tokens: None,
                supports_reasoning: Some(!efforts.is_empty()),
                supports_fast_mode: None,
                catalog: ModelCatalogMetadata {
                    description: choice.description.clone(),
                    supported_reasoning_efforts: efforts.clone(),
                    default_reasoning_effort: default_effort.clone(),
                    ..Default::default()
                },
                input_modalities: None,
            })
            .collect()
    }
}

fn set(
    session: &str,
    option: &acp::SessionConfigOption,
    select: &acp::SessionConfigSelect,
    value: String,
) -> Option<Change> {
    (select.current_value.0.as_ref() != value).then(|| Change {
        method: "session/set_config_option",
        params: json!({"sessionId": session, "configId": option.id.0.as_ref(), "value": value}),
    })
}

fn choices(
    select: &acp::SessionConfigSelect,
) -> Box<dyn Iterator<Item = &acp::SessionConfigSelectOption> + '_> {
    match &select.options {
        acp::SessionConfigSelectOptions::Ungrouped(options) => Box::new(options.iter()),
        acp::SessionConfigSelectOptions::Grouped(groups) => {
            Box::new(groups.iter().flat_map(|group| group.options.iter()))
        }
        _ => Box::new(std::iter::empty()),
    }
}

/// smelt's effort for a thought level the agent offers.
fn effort_of(choice: &acp::SessionConfigSelectOption) -> ReasoningEffort {
    let named = |text: &str| match text
        .to_ascii_lowercase()
        .replace([' ', '_', '-'], "")
        .as_str()
    {
        "off" | "none" | "minimal" => Some(ReasoningEffort::Off),
        "low" => Some(ReasoningEffort::Low),
        "medium" => Some(ReasoningEffort::Medium),
        "high" => Some(ReasoningEffort::High),
        "xhigh" | "extra" | "extrahigh" => Some(ReasoningEffort::XHigh),
        "max" | "maximum" => Some(ReasoningEffort::Max),
        _ => None,
    };
    named(&choice.value.0)
        .or_else(|| named(&choice.name))
        .unwrap_or_else(|| ReasoningEffort::Custom(choice.value.0.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Options {
        Options::new(&json!({
            "configOptions": [
                {"id": "model", "name": "Model", "category": "model", "type": "select",
                 "currentValue": "flash", "options": [
                    {"value": "flash", "name": "Flash"},
                    {"value": "pro", "name": "Pro", "description": "Deep reasoning"}]},
                {"id": "thinking", "name": "Thinking", "category": "thought_level", "type": "select",
                 "currentValue": "medium", "options": [
                    {"value": "low", "name": "Low"},
                    {"value": "medium", "name": "Medium"},
                    {"value": "extra", "name": "Extra"}]},
                {"id": "mode", "name": "Mode", "category": "mode", "type": "select",
                 "currentValue": "default", "options": [
                    {"value": "default", "name": "Default"},
                    {"value": "plan", "name": "Plan"}]}
            ]
        }))
    }

    fn value(change: Option<Change>) -> Option<Value> {
        change.map(|change| change.params["value"].clone())
    }

    #[test]
    fn settings_map_to_the_agents_config_options() {
        let options = options();
        assert_eq!(
            value(options.model("s", "Pro").unwrap()),
            Some(json!("pro"))
        );
        assert!(options.model("s", "flash").unwrap().is_none());
        assert!(options
            .model("s", protocol::ACP_DEFAULT_MODEL)
            .unwrap()
            .is_none());
        assert!(options.model("s", "ultra").is_err());
        assert_eq!(
            value(options.effort("s", &ReasoningEffort::XHigh)),
            Some(json!("extra"))
        );
        assert!(options.effort("s", &ReasoningEffort::Max).is_none());
        assert_eq!(
            value(options.mode("s", &AgentMode::plan())),
            Some(json!("plan"))
        );
        assert!(options.mode("s", &AgentMode::read()).is_none());
    }

    #[test]
    fn models_carry_the_thought_levels_the_agent_offers() {
        let models = options().models();
        assert_eq!(models.len(), 2);
        assert_eq!(models[1].id, "pro");
        assert_eq!(
            models[1].catalog.description.as_deref(),
            Some("Deep reasoning")
        );
        assert_eq!(
            models[1].catalog.supported_reasoning_efforts,
            vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::XHigh
            ]
        );
        assert_eq!(
            models[1].catalog.default_reasoning_effort,
            Some(ReasoningEffort::Medium)
        );
    }

    #[test]
    fn modes_fall_back_to_the_session_mode_list() {
        let options = Options::new(
            &json!({"modes": {"currentModeId": "ask", "availableModes": [
            {"id": "ask", "name": "Ask"}, {"id": "architect", "name": "Plan"}]}}),
        );
        let change = options.mode("s", &AgentMode::plan()).unwrap();
        assert_eq!(change.method, "session/set_mode");
        assert_eq!(change.params["modeId"], "architect");
    }
}
