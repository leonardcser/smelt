//! Launching an agent: resolving its configuration and starting the services
//! its sessions run with.
//!
//! A headless agent is built from these steps:
//!
//! 1. Load Lua with [`smelt_core::lua::LuaRuntime::load_host`].
//! 2. Resolve its configuration with [`resolve`].
//! 3. Load prompt inputs with [`smelt_core::prompt_inputs::PromptInputs::load`].
//! 4. Start the MCP servers and engine with [`Services::start`].
//! 5. Build a [`smelt_core::Core`], run a [`crate::session::Session`] on it,
//!    and serve that with [`crate::headless::HeadlessClient`] or
//!    [`crate::acp::serve`].

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use protocol::AgentMode;
use smelt_core::config::Config;
use smelt_core::{ManagedModels, RuntimeSelections, RuntimeState, StartupOverrides};
use smelt_mcp::{McpManager, McpServerConfig};

/// What a launch chose before normal Lua configuration runs: overrides from
/// its command line and the selections remembered from earlier sessions.
#[derive(Clone, Default)]
pub struct StartupInputs {
    pub overrides: StartupOverrides,
    pub selections: RuntimeSelections,
}

/// A launch's configuration, resolved against Lua's declarations.
pub struct ResolvedStartup {
    pub runtime: RuntimeState,
    pub overrides: StartupOverrides,
    pub selections: RuntimeSelections,
    pub managed_models: ManagedModels,
}

/// Resolves configuration for an agent with no user to ask. Fails when no
/// model is available or the active model's credentials are missing.
pub fn resolve(
    inputs: StartupInputs,
    config: Config,
    registered_modes: &[AgentMode],
) -> Result<ResolvedStartup, String> {
    let resolved = resolve_inputs(inputs, config, registered_modes, true)?;
    if resolved.runtime.active_model().is_none() {
        return Err(
            "no model is available from static configuration or managed-provider cache".into(),
        );
    }
    let mut runtime = resolved.runtime;
    if let Some(error) =
        smelt_core::credentials::mark_missing_credentials(&mut runtime, &resolved.managed_models)
    {
        return Err(error);
    }
    Ok(ResolvedStartup {
        runtime,
        ..resolved
    })
}

/// Resolves a safe interactive shell before normal Lua configuration runs.
/// Model, endpoint, mode and reasoning choices wait until the frontend has
/// loaded the configuration that declares them; the result keeps them for that
/// pass.
pub fn resolve_provisional(
    inputs: &StartupInputs,
    config: Config,
    registered_modes: &[AgentMode],
) -> Result<ResolvedStartup, String> {
    let provisional = StartupInputs {
        overrides: StartupOverrides {
            model: None,
            api_base: None,
            api_key_env: None,
            provider_type: None,
            mode: None,
            mode_cycle: None,
            reasoning_effort: None,
            reasoning_cycle: None,
            ..inputs.overrides.clone()
        },
        selections: RuntimeSelections::default(),
    };
    let resolved = resolve_inputs(provisional, config, registered_modes, false)?;
    Ok(ResolvedStartup {
        overrides: inputs.overrides.clone(),
        selections: inputs.selections.clone(),
        ..resolved
    })
}

fn resolve_inputs(
    inputs: StartupInputs,
    mut config: Config,
    registered_modes: &[AgentMode],
    headless: bool,
) -> Result<ResolvedStartup, String> {
    let mut managed_models = ManagedModels::load(&config, 0);
    managed_models.inject_providers(&mut config);
    managed_models.sync_desired(&config, 0);
    let mut available_models = config.resolve_models();
    managed_models.inject(&config, &mut available_models);

    let runtime = smelt_core::resolve_runtime(smelt_core::RuntimeInputs {
        config: &config,
        startup: &inputs.overrides,
        available_models: &available_models,
        registered_modes,
        selections: &inputs.selections,
        previous: None,
        headless,
    })
    .map_err(|error| error.to_string())?;
    Ok(ResolvedStartup {
        runtime,
        overrides: inputs.overrides,
        selections: inputs.selections,
        managed_models,
    })
}

/// The MCP servers and engine an agent's sessions run with.
pub struct Services {
    pub mcp: Arc<McpManager>,
    pub engine: engine::EngineHandle,
}

impl Services {
    /// Starts `servers` in the background, and an engine whose core tools
    /// are theirs. The manager exists even with no servers, so a reload can
    /// add some later.
    pub fn start(
        servers: &HashMap<String, McpServerConfig>,
        cwd: &Path,
        clock: Arc<dyn protocol::clock::Clock>,
    ) -> Self {
        let mcp = McpManager::start_detached(servers, cwd);
        let tools = Box::new(smelt_mcp::tools::McpTools::new(Arc::clone(&mcp)));
        let engine = engine::start(engine::EngineConfig::new(cwd.to_path_buf(), clock), tools);
        Self { mcp, engine }
    }

    /// No MCP servers and no engine, for a process that runs no agent.
    pub fn idle(cwd: &Path) -> Self {
        Self {
            mcp: McpManager::start_detached(&HashMap::new(), cwd),
            engine: engine::EngineHandle::idle(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::ReasoningEffort;

    fn placeholder_config() -> Config {
        let mut config = Config::default();
        config.defaults.model = Some("placeholder/model".into());
        config.providers.push(smelt_core::config::ProviderConfig {
            name: Some("placeholder".into()),
            provider_type: Some("openai-compatible".into()),
            api_base: Some("https://example.invalid/v1".into()),
            api_key_env: None,
            models: vec![protocol::ModelConfig {
                name: Some("model".into()),
                supports_reasoning: Some(false),
                ..Default::default()
            }],
            agent: None,
        });
        config
    }

    #[test]
    fn provisional_startup_defers_model_choices_until_custom_models_are_loaded() {
        let inputs = StartupInputs {
            overrides: StartupOverrides {
                model: Some("custom-model".into()),
                api_base: Some("http://127.0.0.1:9/v1".into()),
                api_key_env: Some("CUSTOM_KEY".into()),
                provider_type: Some("anthropic".into()),
                reasoning_effort: Some(ReasoningEffort::Low),
                reasoning_cycle: Some(vec![ReasoningEffort::Off, ReasoningEffort::Low]),
                ..Default::default()
            },
            selections: RuntimeSelections::default(),
        };

        let resolved = resolve_provisional(&inputs, placeholder_config(), &[]).unwrap();

        assert_eq!(resolved.runtime.reasoning_effort, ReasoningEffort::Off);
        let active = resolved.runtime.active_model().unwrap();
        assert_eq!(active.api_base, "https://example.invalid/v1");
        assert_eq!(active.api_key_env, "");
        assert_eq!(active.provider_type, "openai-compatible");
        assert_eq!(resolved.overrides, inputs.overrides);
    }
}
