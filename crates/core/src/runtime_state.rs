use std::collections::{HashMap, HashSet};

use crate::config;
use protocol::{
    AgentMode, ModelCatalogMetadata, ModelConfig, ModelConfigOverrides, ModelTarget,
    ReasoningEffort, RequestAuditMode, RequestRuntimeConfig,
};

/// Immutable precedence values captured from CLI and environment policy at launch.
/// The model, mode and reasoning effort choose what the process starts with, see
/// [`RuntimeInputs::launch`]. Every resolution applies the rest.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StartupOverrides {
    pub model: Option<String>,
    pub api_base: Option<String>,
    pub api_key_env: Option<String>,
    pub provider_type: Option<String>,
    pub mode: Option<AgentMode>,
    pub mode_cycle: Option<Vec<AgentMode>>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub reasoning_cycle: Option<Vec<ReasoningEffort>>,
    pub model_config: ModelConfigOverrides,
    pub settings: HashMap<String, config::SettingValue>,
    pub request_audit_env: Option<RequestAuditMode>,
}

impl StartupOverrides {
    pub fn apply_to_active_model(&self, model: &mut ActiveModel) {
        if let Some(value) = &self.api_base {
            model.api_base = value.clone();
        }
        if let Some(value) = &self.api_key_env {
            model.api_key_env = value.clone();
        }
        if let Some(value) = &self.provider_type {
            model.provider_type = value.clone();
        } else if self.api_base.is_some() {
            model.provider_type = smelt_llm::ProviderKind::detect_from_url(&model.api_base)
                .as_config_str()
                .to_string();
        }
        model.config = model.config.clone().with_overrides(&self.model_config);
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ModelSelectionSource {
    Cli,
    Session,
    Remembered,
    Default,
    /// First picker-visible model in stable configuration or provider priority order.
    CatalogDefault,
    Direct,
    User,
    #[default]
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelUnavailableReason {
    MissingCredentials,
    Unauthenticated,
    InvalidTransport,
    Other(String),
}

impl ModelUnavailableReason {
    pub fn status_reason(&self) -> &'static str {
        match self {
            Self::MissingCredentials => "missing_credentials",
            Self::Unauthenticated => "unauthenticated",
            Self::InvalidTransport => "invalid_transport",
            Self::Other(_) => "other",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelAvailability {
    Available,
    StaleCatalog,
    Unavailable { reason: ModelUnavailableReason },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActiveModel {
    pub key: String,
    /// Configured provider name, or the provider type for a direct model.
    pub provider_name: String,
    pub model_name: String,
    pub display_name: Option<String>,
    pub api_base: String,
    pub api_key_env: String,
    pub provider_type: String,
    pub config: ModelConfig,
    pub catalog: ModelCatalogMetadata,
    pub availability: ModelAvailability,
    /// How to start the agent of an `acp` provider.
    pub agent: Option<protocol::AgentCommand>,
}

pub struct ModelCapabilities {
    pub input_modalities: Vec<String>,
    pub catalog_modalities: bool,
    pub context_window: Option<u32>,
    pub max_tokens: Option<u32>,
    pub supports_reasoning: Option<bool>,
}

impl ActiveModel {
    pub fn fast_mode_supported(&self) -> bool {
        smelt_llm::BackendKind::from_config(&self.provider_type).supports_fast_mode()
            && self.config.supports_fast_mode == Some(true)
    }

    pub fn capabilities(
        &self,
        runtime_window: Option<u32>,
        catalog: smelt_llm::catalog::ModelEntry,
    ) -> ModelCapabilities {
        ModelCapabilities {
            catalog_modalities: catalog.input_modalities.is_some(),
            input_modalities: smelt_llm::merged_input_modalities(
                &self.config,
                catalog.input_modalities,
            ),
            context_window: self
                .config
                .context_window
                .or(runtime_window)
                .or(catalog.context_window),
            max_tokens: self.config.max_tokens.or(catalog.output_tokens),
            supports_reasoning: self
                .config
                .supports_reasoning
                .or(catalog.supports_reasoning),
        }
    }

    pub fn pricing(&self) -> smelt_llm::ResolvedPricing {
        smelt_llm::resolve_pricing(
            self.catalog_name(),
            &self.provider_type,
            &self.api_base,
            &self.config,
        )
    }

    pub fn from_resolved(model: &config::ResolvedModel) -> Self {
        Self {
            key: model.key.clone(),
            provider_name: model.provider_name.clone(),
            model_name: model.model_name.clone(),
            display_name: model.display_name.clone(),
            api_base: model.api_base.clone(),
            api_key_env: model.api_key_env.clone(),
            provider_type: model.provider_type.clone(),
            config: model.config.clone(),
            catalog: model.catalog.clone(),
            availability: ModelAvailability::Available,
            agent: model.agent.clone(),
        }
    }

    pub fn reasoning_catalog(&self) -> ModelCatalogMetadata {
        smelt_llm::reasoning_catalog(
            &self.provider_type,
            &self.api_base,
            &self.model_name,
            &self.config,
            &self.catalog,
        )
    }

    /// The model for auxiliary requests, such as titles and predictions, that
    /// name none.
    pub fn auxiliary(&self, available_models: &[config::ResolvedModel]) -> Self {
        let backend = smelt_llm::BackendKind::from_config(&self.provider_type);
        let latest = available_models
            .iter()
            .filter(|model| {
                model.provider_type == self.provider_type
                    && model.provider_name == self.provider_name
            })
            .filter_map(|model| {
                auxiliary_model_version(backend, model)
                    .map(|(name, version)| (version, name, model))
            })
            .max_by(|(a, name_a, _), (b, name_b, _)| a.cmp(b).then_with(|| name_a.cmp(name_b)));
        let (name, source) = match latest {
            Some((_, name, model)) => (name, Some(model)),
            None if backend == smelt_llm::BackendKind::Agent(smelt_llm::AgentKind::ClaudeCode) => {
                ("haiku", None)
            }
            None => return self.clone(),
        };
        let provider = self.key.strip_suffix(&self.model_name).unwrap_or_default();
        Self {
            key: format!("{provider}{name}"),
            model_name: name.into(),
            display_name: source.and_then(|model| model.display_name.clone()),
            config: ModelConfig {
                name: Some(name.into()),
                ..source.map(|model| model.config.clone()).unwrap_or_default()
            },
            catalog: source
                .map(|model| model.catalog.clone())
                .unwrap_or_default(),
            ..self.clone()
        }
    }

    /// The name the model catalog knows the model by: the provider's own
    /// model ID when discovery resolved one, which can differ from the
    /// selected name.
    pub fn catalog_name(&self) -> &str {
        self.catalog.resolved.as_deref().unwrap_or(&self.model_name)
    }

    /// The input modalities the model takes, by configuration and catalog.
    pub fn input_modalities(&self) -> Vec<String> {
        smelt_llm::resolved_input_modalities(
            &self.config,
            &self.provider_type,
            &self.api_base,
            self.catalog_name(),
        )
    }

    /// A dispatch-ready target. Its config holds the resolved input
    /// modalities, which request building reads.
    pub fn target(&self, api_key: String) -> ModelTarget {
        let mut config = self.config.clone();
        config.input_modalities = Some(self.input_modalities());
        ModelTarget {
            model: self.model_name.clone(),
            api_base: self.api_base.clone(),
            api_key,
            provider_type: self.provider_type.clone(),
            provider: self.provider_name.clone(),
            config,
            agent: self.agent.clone(),
        }
    }
}

fn auxiliary_model_version(
    backend: smelt_llm::BackendKind,
    model: &config::ResolvedModel,
) -> Option<(&str, Vec<u32>)> {
    use smelt_llm::{AgentKind, BackendKind, ClaudeModelFamily, ProviderKind};
    match backend {
        BackendKind::Http(ProviderKind::Codex) => {
            Some((&model.model_name, codex_luna_version(&model.model_name)?))
        }
        BackendKind::Agent(AgentKind::ClaudeCode) => {
            let name = model
                .catalog
                .resolved
                .as_deref()
                .unwrap_or(&model.model_name);
            if name == "haiku" {
                return Some((name, Vec::new()));
            }
            let version = smelt_llm::parse_claude_model_version(name)?;
            (version.family == Some(ClaudeModelFamily::Haiku)).then(|| {
                (
                    name,
                    vec![u32::from(version.major), u32::from(version.minor)],
                )
            })
        }
        _ => None,
    }
}

fn codex_luna_version(model: &str) -> Option<Vec<u32>> {
    model
        .strip_prefix("gpt-")?
        .strip_suffix("-luna")?
        .split('.')
        .map(|part| {
            if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            part.parse().ok()
        })
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelSelectionState {
    pub requested_key: Option<String>,
    pub requested_by: ModelSelectionSource,
    pub active: Option<ActiveModel>,
}

impl ModelSelectionState {
    pub fn status(&self) -> (&'static str, Option<&'static str>) {
        match self.active.as_ref().map(|model| &model.availability) {
            Some(ModelAvailability::Available) => ("available", None),
            Some(ModelAvailability::StaleCatalog) => ("stale_catalog", None),
            Some(ModelAvailability::Unavailable { reason }) => {
                ("unavailable", Some(reason.status_reason()))
            }
            None if self.requested_key.is_some() => ("pending", None),
            None => ("none", None),
        }
    }
}

/// User choices remembered across launches or saved with a conversation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RuntimeSelections {
    pub model: Option<String>,
    pub model_source: ModelSelectionSource,
    pub mode: Option<AgentMode>,
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Why a session cannot work with what the command line or the config chose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupError {
    /// There is no such model. `by_option` tells whether the command line chose
    /// it, not the config or an earlier choice.
    Model { error: String, by_option: bool },
    /// The model does not support the reasoning effort of the command line.
    Reasoning(String),
}

impl StartupError {
    /// Whether the command line asks for what the session cannot do. Anything
    /// else can be put right while the session runs.
    pub fn is_fatal(&self) -> bool {
        match self {
            Self::Model { by_option, .. } => *by_option,
            Self::Reasoning(_) => true,
        }
    }
}

impl std::fmt::Display for StartupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Model {
                error,
                by_option: true,
            } => write!(f, "{error}; `smelt models` lists what your config has"),
            Self::Model { error, .. } | Self::Reasoning(error) => f.write_str(error),
        }
    }
}

/// One authoritative resolved application state.
#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeState {
    pub revision: u64,
    pub settings: config::ResolvedSettings,
    pub defaults: config::DefaultsConfig,
    pub remember: config::RememberConfig,
    pub providers: Vec<config::ProviderConfig>,
    pub available_models: Vec<config::ResolvedModel>,
    pub model_selection: ModelSelectionState,
    pub mode: AgentMode,
    pub mode_cycle: Vec<AgentMode>,
    pub reasoning_effort: ReasoningEffort,
    pub reasoning_cycle: Vec<ReasoningEffort>,
    pub request_audit: RequestAuditMode,
    pub context_window: Option<u32>,
    pub mcp: HashMap<String, smelt_mcp::McpServerConfig>,
    pub lsp: crate::lsp::LspConfig,
}

impl RuntimeState {
    pub fn active_model(&self) -> Option<&ActiveModel> {
        self.model_selection.active.as_ref()
    }

    pub fn fast_mode_supported(&self) -> bool {
        self.active_model()
            .is_some_and(ActiveModel::fast_mode_supported)
    }

    pub fn restored_reasoning(&self, effort: ReasoningEffort) -> ReasoningEffort {
        reconcile_reasoning_effort(effort, self.active_model())
    }

    pub fn check_reasoning(&self, effort: &ReasoningEffort) -> Result<(), String> {
        if let Some(model) = self.active_model() {
            if !model.reasoning_catalog().supports_reasoning_effort(effort) {
                return Err(format!(
                    "reasoning effort '{}' is not supported by model '{}'",
                    effort.label(),
                    model.key
                ));
            }
        }
        Ok(())
    }

    /// Whether the session can work with what `startup` and the config chose.
    /// Only the session can tell: it knows more models than a UI does, which
    /// keeps the name to show.
    pub fn check_startup(&self, startup: &StartupOverrides) -> Result<(), StartupError> {
        self.check_model(startup)
            .map_err(|error| StartupError::Model {
                error,
                by_option: startup.model.is_some() || startup.api_base.is_some(),
            })?;
        match &startup.reasoning_effort {
            Some(effort) => self
                .check_reasoning(effort)
                .map_err(StartupError::Reasoning),
            None => Ok(()),
        }
    }

    fn check_model(&self, startup: &StartupOverrides) -> Result<(), String> {
        let selection = &self.model_selection;
        if selection.active.is_some() {
            return Ok(());
        }
        let Some(requested) = &selection.requested_key else {
            return match &startup.api_base {
                Some(_) => Err(
                    "--model is required when using --api-base without a configured model".into(),
                ),
                None => Ok(()),
            };
        };
        if managed_model_selection_is_pending(&self.providers, &self.available_models, requested) {
            return Ok(());
        }
        config::resolve_model_ref(&self.available_models, requested)
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// The model a session's token counts are taken on.
    pub fn context_token_identity(&self) -> smelt_session::ContextTokenIdentity {
        let active = self.active_model();
        smelt_session::ContextTokenIdentity {
            model: active.map(|model| model.model_name.clone()),
            api_base: active.map(|model| model.api_base.clone()),
            provider_type: active.map(|model| model.provider_type.clone()),
        }
    }

    /// The runtime settings a save records with `session`.
    pub fn session_metadata(
        &self,
        session: &smelt_session::Session,
        updated_at_ms: u64,
    ) -> smelt_session::RuntimeSessionMetadata {
        smelt_session::RuntimeSessionMetadata {
            updated_at_ms,
            mode: self.mode.as_str().to_string(),
            reasoning_effort: self.reasoning_effort.clone(),
            model: self.model_selection.requested_key.clone(),
            fast_mode: session.fast_mode.unwrap_or(self.settings.fast_mode),
        }
    }

    pub fn active_model_mut(&mut self) -> Option<&mut ActiveModel> {
        self.model_selection.active.as_mut()
    }

    /// Install a model selection and refresh its model-dependent reasoning cycle.
    pub fn set_model_selection(
        &mut self,
        selection: ModelSelectionState,
        startup: &StartupOverrides,
    ) {
        if !same_context_target(self.active_model(), selection.active.as_ref()) {
            self.context_window = None;
        }
        self.reasoning_effort =
            reconcile_reasoning_effort(self.reasoning_effort.clone(), selection.active.as_ref());
        self.reasoning_cycle = resolve_reasoning_cycle(startup, selection.active.as_ref());
        self.model_selection = selection;
    }

    pub fn request_runtime_config(&self) -> RequestRuntimeConfig {
        RequestRuntimeConfig {
            cache_ttl_long: self.settings.cache_ttl_long,
            request_audit: self.request_audit,
        }
    }
}

pub struct RuntimeInputs<'a> {
    pub config: &'a config::Config,
    pub startup: &'a StartupOverrides,
    pub available_models: &'a [config::ResolvedModel],
    pub registered_modes: &'a [AgentMode],
    pub selections: &'a RuntimeSelections,
    pub previous: Option<&'a RuntimeState>,
}

impl<'a> RuntimeInputs<'a> {
    /// What the launch chose, until the process has a state of its own. From
    /// then on the user, a client or Lua may have chosen something else.
    fn launch(&self) -> Option<&'a StartupOverrides> {
        self.previous.is_none().then_some(self.startup)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveError(pub String);

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ResolveError {}

fn validate_floats(
    owner: &str,
    values: impl IntoIterator<Item = (&'static str, Option<f64>)>,
) -> Result<(), ResolveError> {
    for (name, value) in values {
        if value.is_some_and(|value| !value.is_finite()) {
            return Err(ResolveError(format!("{owner} '{name}' must be finite")));
        }
    }
    Ok(())
}

fn validate_model_overrides(overrides: &ModelConfigOverrides) -> Result<(), ResolveError> {
    validate_floats(
        "model override",
        [
            ("temperature", overrides.temperature),
            ("top_p", overrides.top_p),
        ],
    )
}

fn validate_model(model: &config::ResolvedModel) -> Result<(), ResolveError> {
    let owner = format!("model '{}' field", model.key);
    validate_floats(
        &owner,
        [
            ("temperature", model.config.temperature),
            ("top_p", model.config.top_p),
            ("input_cost", model.config.input_cost),
            ("output_cost", model.config.output_cost),
            ("cache_read_cost", model.config.cache_read_cost),
            ("cache_write_cost", model.config.cache_write_cost),
        ],
    )
}

fn dedup_preserving_order<T: PartialEq>(values: Vec<T>) -> Vec<T> {
    let mut deduped = Vec::with_capacity(values.len());
    for value in values {
        if !deduped.contains(&value) {
            deduped.push(value);
        }
    }
    deduped
}

fn resolve_mode_cycle(inputs: &RuntimeInputs<'_>) -> Vec<AgentMode> {
    let fixed_cycle = inputs.startup.mode_cycle.is_some();
    let mut cycle = inputs
        .startup
        .mode_cycle
        .clone()
        .unwrap_or_else(|| inputs.registered_modes.to_vec());
    if !inputs.registered_modes.is_empty() {
        cycle.retain(|mode| inputs.registered_modes.contains(mode));
        if fixed_cycle && cycle.is_empty() {
            cycle = inputs.registered_modes.to_vec();
        }
    }
    if cycle.is_empty() {
        AgentMode::default_cycle()
    } else {
        dedup_preserving_order(cycle)
    }
}

fn resolve_mode(inputs: &RuntimeInputs<'_>, cycle: &mut Vec<AgentMode>) -> AgentMode {
    let registered = |mode: &AgentMode| {
        inputs.registered_modes.is_empty() || inputs.registered_modes.contains(mode)
    };
    let selected = inputs
        .launch()
        .and_then(|startup| startup.mode.clone())
        .or_else(|| inputs.previous.map(|state| state.mode.clone()))
        .or_else(|| {
            inputs
                .config
                .remember
                .mode
                .then(|| inputs.selections.mode.clone())
                .flatten()
        })
        .or_else(|| {
            inputs
                .config
                .defaults
                .mode
                .as_deref()
                .and_then(AgentMode::parse)
        })
        .filter(registered)
        .unwrap_or_else(|| {
            let read = AgentMode::read();
            if registered(&read) {
                read
            } else {
                inputs.registered_modes.first().cloned().unwrap_or(read)
            }
        });
    if inputs.startup.mode_cycle.is_none() && !cycle.contains(&selected) {
        cycle.push(selected.clone());
    }
    selected
}

fn resolve_reasoning_cycle(
    startup: &StartupOverrides,
    active: Option<&ActiveModel>,
) -> Vec<ReasoningEffort> {
    let supported = active.map_or_else(
        || vec![ReasoningEffort::Off],
        |model| model.reasoning_catalog().supported_reasoning_efforts,
    );
    let Some(configured) = &startup.reasoning_cycle else {
        return dedup_preserving_order(supported);
    };
    let cycle = dedup_preserving_order(
        configured
            .iter()
            .filter(|effort| supported.is_empty() || supported.contains(effort))
            .cloned()
            .collect(),
    );
    if cycle.is_empty() && !configured.is_empty() {
        dedup_preserving_order(supported)
    } else {
        cycle
    }
}

fn reconcile_reasoning_effort(
    selected: ReasoningEffort,
    active: Option<&ActiveModel>,
) -> ReasoningEffort {
    match active {
        Some(model) => model
            .reasoning_catalog()
            .reconcile_reasoning_effort(selected),
        None => selected,
    }
}

/// The model `model_name` of the endpoint that `startup` names, if it does.
fn direct_model(startup: &StartupOverrides, model_name: &str) -> Option<ActiveModel> {
    let api_base = match startup.api_base.clone() {
        Some(base) => base,
        None if startup.provider_type.as_deref() == Some("claude-code") => String::new(),
        None => return None,
    };
    let provider_type = startup.provider_type.clone().unwrap_or_else(|| {
        smelt_llm::ProviderKind::detect_from_url(&api_base)
            .as_config_str()
            .to_string()
    });
    Some(ActiveModel {
        key: format!("@direct/{model_name}"),
        provider_name: provider_type.clone(),
        model_name: model_name.to_string(),
        display_name: None,
        api_base,
        api_key_env: startup.api_key_env.clone().unwrap_or_default(),
        provider_type,
        config: ModelConfig::default().with_overrides(&startup.model_config),
        catalog: ModelCatalogMetadata::default(),
        availability: ModelAvailability::Available,
        agent: None,
    })
}

fn apply_transport_overrides(model: &mut ActiveModel, startup: &StartupOverrides) {
    startup.apply_to_active_model(model);
}

/// Return whether a stable `provider/model` selection is unresolved only
/// because a configured managed provider has no cached catalog yet.
pub fn managed_model_selection_is_pending(
    providers: &[config::ProviderConfig],
    available_models: &[config::ResolvedModel],
    reference: &str,
) -> bool {
    let Some((provider_name, _)) = reference.split_once('/') else {
        return false;
    };
    let managed_provider = providers.iter().any(|provider| {
        provider.name.as_deref() == Some(provider_name)
            && matches!(
                smelt_llm::BackendKind::from_config_and_url(
                    provider.provider_type.as_deref().unwrap_or_default(),
                    provider.api_base.as_deref().unwrap_or_default(),
                ),
                smelt_llm::BackendKind::Http(
                    smelt_llm::ProviderKind::Codex
                        | smelt_llm::ProviderKind::Copilot
                        | smelt_llm::ProviderKind::KimiCode
                )
            )
    });
    managed_provider
        && !available_models
            .iter()
            .any(|model| model.provider_name == provider_name)
}

fn inherit_unavailable_state(inputs: &RuntimeInputs<'_>, active: &mut ActiveModel) {
    let Some(previous) = inputs.previous.and_then(RuntimeState::active_model) else {
        return;
    };
    if previous.key == active.key
        && previous.model_name == active.model_name
        && previous.api_base == active.api_base
        && previous.api_key_env == active.api_key_env
        && previous.provider_type == active.provider_type
        && matches!(
            previous.availability,
            ModelAvailability::Unavailable {
                reason: ModelUnavailableReason::Unauthenticated
                    | ModelUnavailableReason::InvalidTransport
                    | ModelUnavailableReason::Other(_),
            }
        )
    {
        active.availability = previous.availability.clone();
    }
}

fn resolved_selection(
    inputs: &RuntimeInputs<'_>,
    resolved: &config::ResolvedModel,
    source: ModelSelectionSource,
) -> ModelSelectionState {
    let mut active = ActiveModel::from_resolved(resolved);
    apply_transport_overrides(&mut active, inputs.startup);
    inherit_unavailable_state(inputs, &mut active);
    ModelSelectionState {
        requested_key: Some(resolved.key.clone()),
        requested_by: source,
        active: Some(active),
    }
}

fn pending_selection(requested: String, source: ModelSelectionSource) -> ModelSelectionState {
    ModelSelectionState {
        requested_key: Some(requested),
        requested_by: source,
        active: None,
    }
}

/// The choice of `requested`, without an active model as long as nothing here
/// knows it. A remembered model that is gone counts as no choice.
fn resolve_requested_selection(
    inputs: &RuntimeInputs<'_>,
    requested: &str,
    source: ModelSelectionSource,
) -> Option<ModelSelectionState> {
    let models = inputs.available_models;
    let missing = match config::resolve_model_ref(models, requested) {
        Ok(resolved) => return Some(resolved_selection(inputs, resolved, source)),
        Err(error) => matches!(error, config::ResolveModelRefError::NotFound { .. }),
    };
    let direct = (missing && source == ModelSelectionSource::Cli)
        .then(|| direct_model(inputs.startup, requested));
    if let Some(mut active) = direct.flatten() {
        inherit_unavailable_state(inputs, &mut active);
        return Some(ModelSelectionState {
            requested_key: Some(active.key.clone()),
            requested_by: ModelSelectionSource::Direct,
            active: Some(active),
        });
    }
    let remembered = matches!(
        source,
        ModelSelectionSource::Session | ModelSelectionSource::Remembered
    );
    if missing
        && remembered
        && !managed_model_selection_is_pending(&inputs.config.providers, models, requested)
    {
        return None;
    }
    Some(pending_selection(requested.to_string(), source))
}

fn resolve_model_selection(inputs: &RuntimeInputs<'_>) -> ModelSelectionState {
    let choose = |requested: &str, source| {
        resolve_requested_selection(inputs, requested, source)
            .unwrap_or_else(|| pending_selection(requested.to_string(), source))
    };
    let launched = inputs.launch().and_then(|startup| startup.model.as_deref());
    if let Some(requested) = launched {
        return choose(requested, ModelSelectionSource::Cli);
    }

    // The config may name another default by now than one that was not found.
    let previous = inputs.previous.filter(|previous| {
        let selection = &previous.model_selection;
        selection.active.is_some() || selection.requested_by != ModelSelectionSource::Default
    });
    if let Some(previous) = previous {
        let mut selection = previous.model_selection.clone();
        if let Some(requested) = selection.requested_key.as_deref() {
            if let Some(active) = selection.active.as_mut() {
                if matches!(
                    config::resolve_model_ref(inputs.available_models, requested),
                    Err(config::ResolveModelRefError::NotFound { .. })
                ) {
                    if selection.requested_by != ModelSelectionSource::Direct {
                        active.availability = ModelAvailability::StaleCatalog;
                    }
                    apply_transport_overrides(active, inputs.startup);
                    return selection;
                }
            }
            if let Some(resolved) =
                resolve_requested_selection(inputs, requested, selection.requested_by)
            {
                return resolved;
            }
        } else if selection.active.is_some() {
            return selection;
        }
    }

    if inputs.config.remember.model {
        if let Some(requested) = inputs.selections.model.as_deref() {
            if let Some(selection) =
                resolve_requested_selection(inputs, requested, inputs.selections.model_source)
            {
                return selection;
            }
        }
    }

    if let Some(requested) = inputs.config.defaults.model.as_deref() {
        return choose(requested, ModelSelectionSource::Default);
    }

    // Static catalogs retain configuration order, while managed catalogs retain
    // provider recommendation order. Prefer their first picker-visible entry,
    // falling back to the first internal entry when a catalog has no visible models.
    let Some(resolved) = inputs
        .available_models
        .iter()
        .find(|model| model.catalog.show_in_picker)
        .or_else(|| inputs.available_models.first())
    else {
        return ModelSelectionState::default();
    };
    resolved_selection(inputs, resolved, ModelSelectionSource::CatalogDefault)
}

fn same_context_target(left: Option<&ActiveModel>, right: Option<&ActiveModel>) -> bool {
    matches!((left, right), (Some(left), Some(right))
        if left.key == right.key
            && left.model_name == right.model_name
            && left.api_base == right.api_base
            && left.api_key_env == right.api_key_env
            && left.provider_type == right.provider_type
            && left.config == right.config)
}

/// Resolve a coherent runtime snapshot without side effects.
pub fn resolve_runtime(inputs: RuntimeInputs<'_>) -> Result<RuntimeState, ResolveError> {
    validate_model_overrides(&inputs.startup.model_config)?;
    for provider_type in ["codex", "copilot", "kimi-code"] {
        let providers = inputs
            .config
            .providers
            .iter()
            .filter(|provider| config::is_managed_provider_kind(provider, provider_type))
            .collect::<Vec<_>>();
        if providers.len() > 1 {
            let names = providers
                .iter()
                .filter_map(|provider| provider.name.as_deref())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(ResolveError(format!(
                "managed provider type '{provider_type}' must be unique; found: {names}"
            )));
        }
    }
    let mut model_keys = HashSet::with_capacity(inputs.available_models.len());
    for model in inputs.available_models {
        validate_model(model)?;
        if !model_keys.insert(model.key.as_str()) {
            return Err(ResolveError(format!(
                "duplicate resolved model key '{}'",
                model.key
            )));
        }
    }

    let mut settings = inputs.config.settings.clone();
    for (key, value) in &inputs.startup.settings {
        settings.set(key, value).map_err(ResolveError)?;
    }
    let request_audit = inputs
        .startup
        .request_audit_env
        .unwrap_or_else(|| RequestAuditMode::parse(&settings.request_audit).unwrap_or_default());

    let model_selection = resolve_model_selection(&inputs);
    let mut mode_cycle = resolve_mode_cycle(&inputs);
    let mode = resolve_mode(&inputs, &mut mode_cycle);
    let configured_reasoning_effort = inputs
        .config
        .defaults
        .reasoning_effort
        .as_deref()
        .and_then(ReasoningEffort::parse);
    let launched_effort = inputs
        .launch()
        .and_then(|startup| startup.reasoning_effort.clone());
    let reasoning_effort = launched_effort
        .or_else(|| inputs.previous.map(|state| state.reasoning_effort.clone()))
        .or_else(|| {
            inputs
                .config
                .remember
                .reasoning_effort
                .then(|| inputs.selections.reasoning_effort.clone())
                .flatten()
        })
        .or(configured_reasoning_effort)
        .or_else(|| {
            model_selection
                .active
                .as_ref()
                .and_then(|model| model.reasoning_catalog().default_reasoning_effort)
        })
        .unwrap_or(ReasoningEffort::Off);
    let reasoning_effort =
        reconcile_reasoning_effort(reasoning_effort, model_selection.active.as_ref());
    let reasoning_cycle = resolve_reasoning_cycle(inputs.startup, model_selection.active.as_ref());
    let context_window = inputs.previous.and_then(|previous| {
        same_context_target(
            previous.model_selection.active.as_ref(),
            model_selection.active.as_ref(),
        )
        .then_some(previous.context_window)
        .flatten()
    });

    Ok(RuntimeState {
        revision: inputs.previous.map_or(0, |state| state.revision),
        settings,
        defaults: inputs.config.defaults.clone(),
        remember: inputs.config.remember.clone(),
        providers: inputs.config.providers.clone(),
        available_models: inputs.available_models.to_vec(),
        model_selection,
        mode,
        mode_cycle,
        reasoning_effort,
        reasoning_cycle,
        request_audit,
        context_window,
        mcp: inputs.config.mcp.clone(),
        lsp: inputs.config.lsp.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sonnet() -> ActiveModel {
        ActiveModel {
            key: "claude/sonnet".into(),
            provider_name: "claude".into(),
            model_name: "sonnet".into(),
            display_name: None,
            api_base: String::new(),
            api_key_env: String::new(),
            provider_type: "claude-code".into(),
            config: Default::default(),
            catalog: Default::default(),
            availability: ModelAvailability::Available,
            agent: None,
        }
    }

    #[test]
    fn catalog_uses_discovered_model_id_without_changing_selection() {
        let mut active = sonnet();
        assert_eq!(active.catalog_name(), "sonnet");
        active.catalog.resolved = Some("claude-sonnet-4-6".into());
        assert_eq!(active.catalog_name(), "claude-sonnet-4-6");
        assert_eq!(active.model_name, "sonnet");
    }

    #[test]
    fn target_carries_the_resolved_input_modalities() {
        let mut active = sonnet();
        assert_eq!(
            active.target(String::new()).config.input_modalities,
            Some(vec!["text".to_string()])
        );

        active.config.input_modalities = Some(vec!["image".into(), "text".into()]);
        assert_eq!(
            active.target(String::new()).config.input_modalities,
            Some(vec!["image".to_string(), "text".to_string()])
        );
    }

    #[test]
    fn auxiliary_requests_preserve_the_selected_http_model() {
        let mut terra = ActiveModel {
            key: "codex/gpt-6.1-terra".into(),
            provider_name: "codex".into(),
            model_name: "gpt-6.1-terra".into(),
            display_name: Some("GPT-6.1 Terra".into()),
            api_base: String::new(),
            api_key_env: String::new(),
            provider_type: "codex".into(),
            config: ModelConfig {
                name: Some("gpt-6.1-terra".into()),
                supports_fast_mode: Some(true),
                ..Default::default()
            },
            catalog: ModelCatalogMetadata::default(),
            availability: ModelAvailability::Available,
            agent: None,
        };
        assert_eq!(terra.auxiliary(&[]), terra);
        assert_eq!(
            terra.auxiliary(&[]).target(String::new()).model,
            "gpt-6.1-terra"
        );

        terra.provider_type = "openai".into();
        assert_eq!(terra.auxiliary(&[]), terra);
    }

    #[test]
    fn auxiliary_requests_select_the_newest_luna_in_the_same_codex_provider() {
        let luna = |name: &str| config::ResolvedModel {
            key: format!("codex/{name}"),
            provider_name: "codex".into(),
            model_name: name.into(),
            display_name: Some(name.into()),
            api_base: "https://example.test/codex".into(),
            api_key_env: "CODEX_KEY".into(),
            provider_type: "codex".into(),
            config: ModelConfig {
                name: Some(name.into()),
                supports_fast_mode: Some(true),
                ..Default::default()
            },
            catalog: ModelCatalogMetadata {
                default_reasoning_effort: Some(ReasoningEffort::Low),
                supported_reasoning_efforts: vec![ReasoningEffort::Low],
                ..Default::default()
            },
            agent: None,
        };
        let mut active = ActiveModel::from_resolved(&luna("gpt-6.1-terra"));
        active.api_base = "https://override.test/codex".into();
        active.api_key_env = "OVERRIDE_KEY".into();
        let mut models = vec![luna("gpt-5.6-luna"), luna("gpt-6-luna")];
        assert_eq!(active.auxiliary(&models).model_name, "gpt-6-luna");
        models.extend([luna("gpt-6.10-luna"), luna("gpt-6.9-luna")]);
        let mut foreign = luna("gpt-99-luna");
        foreign.provider_name = "other-codex".into();
        models.push(foreign);
        models.extend([luna("luna"), luna("gpt-next-luna"), luna("gpt-7-sol")]);
        let selected = active.auxiliary(&models);
        assert_eq!(selected.model_name, "gpt-6.10-luna");
        assert_eq!(selected.config, models[2].config);
        assert_eq!(selected.catalog, models[2].catalog);
        assert_eq!(selected.api_base, active.api_base);
        assert_eq!(selected.api_key_env, active.api_key_env);
        models.push(luna("gpt-10-luna"));
        assert_eq!(active.auxiliary(&models).model_name, "gpt-10-luna");
        active.provider_type = "openai".into();
        assert_eq!(active.auxiliary(&models), active);
    }

    #[test]
    fn auxiliary_requests_select_the_newest_haiku_including_resolved_aliases() {
        let haiku = |name: &str| config::ResolvedModel {
            key: format!("claude-code/{name}"),
            provider_name: "claude-code".into(),
            model_name: name.into(),
            display_name: Some(name.into()),
            api_base: String::new(),
            api_key_env: String::new(),
            provider_type: "claude-code".into(),
            config: ModelConfig {
                name: Some(name.into()),
                supports_reasoning: Some(true),
                ..Default::default()
            },
            catalog: ModelCatalogMetadata {
                supported_reasoning_efforts: vec![ReasoningEffort::Low],
                ..Default::default()
            },
            agent: None,
        };
        let active = ActiveModel::from_resolved(&haiku("opus"));
        let mut alias = haiku("haiku");
        alias.catalog.resolved = Some("claude-haiku-5-5".into());
        let mut foreign = haiku("claude-haiku-99-0");
        foreign.provider_name = "other-claude-code".into();
        let mut models = vec![
            alias.clone(),
            haiku("claude-haiku-4-5-20251001"),
            haiku("claude-3-5-haiku-20241022"),
            haiku("claude-sonnet-99-0"),
            foreign,
        ];
        let selected = active.auxiliary(&models);
        assert_eq!(selected.model_name, "claude-haiku-5-5");
        assert_eq!(selected.key, "claude-code/claude-haiku-5-5");
        assert_eq!(selected.config.name.as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(selected.config.supports_reasoning, Some(true));
        assert_eq!(selected.catalog, alias.catalog);
        models.extend([haiku("claude-haiku-6-10"), haiku("claude-haiku-6-9")]);
        assert_eq!(active.auxiliary(&models).model_name, "claude-haiku-6-10");
        alias.catalog.resolved = None;
        let selected = active.auxiliary(&[alias.clone()]);
        assert_eq!(selected.model_name, "haiku");
        assert_eq!(selected.catalog, alias.catalog);
    }

    #[test]
    fn auxiliary_requests_fall_back_to_haiku_only_on_claude_code() {
        let mut opus = ActiveModel {
            key: "claude-code/opus".into(),
            provider_name: "claude-code".into(),
            model_name: "opus".into(),
            display_name: Some("Opus".into()),
            api_base: String::new(),
            api_key_env: String::new(),
            provider_type: "claude-code".into(),
            config: ModelConfig {
                name: Some("opus".into()),
                supports_fast_mode: Some(true),
                ..Default::default()
            },
            catalog: ModelCatalogMetadata::default(),
            availability: ModelAvailability::Available,
            agent: None,
        };
        let haiku = opus.auxiliary(&[]);
        assert_eq!(haiku.key, "claude-code/haiku");
        assert_eq!(haiku.target(String::new()).model, "haiku");
        assert_eq!(haiku.config.supports_fast_mode, None);

        opus.provider_type = "anthropic".into();
        assert_eq!(opus.auxiliary(&[]), opus);
    }

    fn provider_config() -> config::Config {
        config::Config {
            providers: vec![config::ProviderConfig {
                name: Some("test".into()),
                provider_type: Some("openai-compatible".into()),
                api_base: Some("https://example.test/v1".into()),
                api_key_env: Some("TEST_KEY".into()),
                models: vec![
                    ModelConfig {
                        name: Some("model-a".into()),
                        ..Default::default()
                    },
                    ModelConfig {
                        name: Some("model-b".into()),
                        ..Default::default()
                    },
                ],
                agent: None,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn startup_and_noop_resolution_are_identical() {
        let config = provider_config();
        let models = config.resolve_models();
        let startup = StartupOverrides::default();
        let selections = RuntimeSelections::default();
        let modes = vec![AgentMode::read()];
        let initial = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &startup,
            available_models: &models,
            registered_modes: &modes,
            selections: &selections,
            previous: None,
        })
        .unwrap();
        let resolved_again = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &startup,
            available_models: &models,
            registered_modes: &modes,
            selections: &selections,
            previous: Some(&initial),
        })
        .unwrap();

        assert_eq!(resolved_again, initial);
    }

    #[test]
    fn remembered_reasoning_distinguishes_missing_from_explicit_off() {
        let mut config = provider_config();
        config.defaults.reasoning_effort = Some("high".into());
        let models = config.resolve_models();
        let resolve = |reasoning_effort| {
            resolve_runtime(RuntimeInputs {
                config: &config,
                startup: &StartupOverrides::default(),
                available_models: &models,
                registered_modes: &[],
                selections: &RuntimeSelections {
                    reasoning_effort,
                    ..Default::default()
                },
                previous: None,
            })
            .unwrap()
            .reasoning_effort
        };

        assert_eq!(resolve(None), ReasoningEffort::High);
        assert_eq!(resolve(Some(ReasoningEffort::Off)), ReasoningEffort::Off);
    }

    #[test]
    fn changed_target_metadata_clears_resolved_context_window() {
        let config = provider_config();
        let mut models = config.resolve_models();
        let startup = StartupOverrides::default();
        let selections = RuntimeSelections::default();
        let mut initial = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &startup,
            available_models: &models,
            registered_modes: &[],
            selections: &selections,
            previous: None,
        })
        .unwrap();
        initial.context_window = Some(128_000);
        models[0].api_base = "https://changed.example/v1".into();

        let next = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &startup,
            available_models: &models,
            registered_modes: &[],
            selections: &selections,
            previous: Some(&initial),
        })
        .unwrap();

        assert_eq!(next.active_model().unwrap().key, "test/model-a");
        assert_eq!(next.context_window, None);
    }

    #[test]
    fn model_selection_keeps_context_window_only_for_the_same_target() {
        let config = provider_config();
        let models = config.resolve_models();
        let startup = StartupOverrides::default();
        let mut initial = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &startup,
            available_models: &models,
            registered_modes: &[],
            selections: &RuntimeSelections::default(),
            previous: None,
        })
        .unwrap();
        initial.context_window = Some(128_000);

        let mut unchanged = initial.clone();
        unchanged.set_model_selection(initial.model_selection.clone(), &startup);
        assert_eq!(unchanged.context_window, Some(128_000));

        let changes: [fn(&mut ActiveModel); 6] = [
            |model| model.key = "test/model-b".into(),
            |model| model.model_name = "model-b".into(),
            |model| model.api_base = "https://changed.example/v1".into(),
            |model| model.api_key_env = "OTHER_KEY".into(),
            |model| model.provider_type = "anthropic-compatible".into(),
            |model| model.config.context_window = Some(64_000),
        ];
        for change in changes {
            let mut next = initial.clone();
            let mut selection = initial.model_selection.clone();
            change(selection.active.as_mut().unwrap());
            next.set_model_selection(selection, &startup);
            assert_eq!(next.context_window, None);
        }

        let mut cleared = initial;
        cleared.set_model_selection(ModelSelectionState::default(), &startup);
        assert_eq!(cleared.context_window, None);
    }

    #[test]
    fn empty_catalog_keeps_pending_selection_without_empty_active_model() {
        let mut config = config::Config {
            providers: vec![config::ProviderConfig {
                name: Some("managed".into()),
                provider_type: Some("codex".into()),
                api_base: Some("https://chatgpt.com/backend-api/codex".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        config.remember.model = true;
        let startup = StartupOverrides::default();
        let selections = RuntimeSelections {
            model: Some("managed/model-a".into()),
            model_source: ModelSelectionSource::Session,
            ..Default::default()
        };
        let state = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &startup,
            available_models: &[],
            registered_modes: &[],
            selections: &selections,
            previous: None,
        })
        .unwrap();

        assert_eq!(
            state.model_selection.requested_key.as_deref(),
            Some("managed/model-a")
        );
        assert!(state.active_model().is_none());
    }

    #[test]
    fn immutable_overrides_reapply_to_noop_resolution() {
        let config = provider_config();
        let models = config.resolve_models();
        let startup = StartupOverrides {
            api_base: Some("https://cli.example/v1".into()),
            provider_type: Some("openai".into()),
            model_config: ModelConfigOverrides {
                temperature: Some(0.2),
                tool_calling: Some(false),
                ..Default::default()
            },
            settings: HashMap::from([("cache_ttl_long".into(), config::SettingValue::Bool(true))]),
            request_audit_env: Some(RequestAuditMode::Off),
            ..Default::default()
        };
        let selections = RuntimeSelections::default();
        let initial = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &startup,
            available_models: &models,
            registered_modes: &[],
            selections: &selections,
            previous: None,
        })
        .unwrap();
        let next = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &startup,
            available_models: &models,
            registered_modes: &[],
            selections: &selections,
            previous: Some(&initial),
        })
        .unwrap();

        assert_eq!(next, initial);
        let active = next.active_model().unwrap();
        assert_eq!(active.api_base, "https://cli.example/v1");
        assert_eq!(active.provider_type, "openai");
        assert_eq!(active.config.temperature, Some(0.2));
        assert_eq!(active.config.tool_calling, Some(false));
        assert!(next.settings.cache_ttl_long);
        assert_eq!(next.request_audit, RequestAuditMode::Off);
    }

    #[test]
    fn launch_flags_choose_the_first_state_and_leave_later_choices_alone() {
        let config = provider_config();
        let models = config.resolve_models();
        let startup = StartupOverrides {
            model: Some("test/model-b".into()),
            mode: Some(AgentMode::parse("yolo").unwrap()),
            reasoning_effort: Some(ReasoningEffort::High),
            ..Default::default()
        };
        let resolve = |previous: Option<&RuntimeState>| {
            resolve_runtime(RuntimeInputs {
                config: &config,
                startup: &startup,
                available_models: &models,
                registered_modes: &[],
                selections: &RuntimeSelections::default(),
                previous,
            })
            .unwrap()
        };
        let choices = |state: &RuntimeState| {
            (
                state.active_model().unwrap().key.clone(),
                state.mode.as_str().to_owned(),
                state.reasoning_effort.clone(),
            )
        };

        let mut state = resolve(None);
        let launched = ("test/model-b".into(), "yolo".into(), ReasoningEffort::High);
        assert_eq!(choices(&state), launched);
        assert_eq!(choices(&resolve(Some(&state))), launched);

        state.model_selection = ModelSelectionState {
            requested_key: Some("test/model-a".into()),
            requested_by: ModelSelectionSource::User,
            active: Some(ActiveModel::from_resolved(&models[0])),
        };
        state.mode = AgentMode::read();
        state.reasoning_effort = ReasoningEffort::Low;
        let chosen = ("test/model-a".into(), "read".into(), ReasoningEffort::Low);
        assert_eq!(choices(&resolve(Some(&state))), chosen);
    }

    #[test]
    fn missing_remembered_static_model_falls_back_to_catalog_default() {
        let config = provider_config();
        let models = config.resolve_models();
        let resolved = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &StartupOverrides::default(),
            available_models: &models,
            registered_modes: &[],
            selections: &RuntimeSelections {
                model: Some("removed/model".into()),
                model_source: ModelSelectionSource::Remembered,
                ..Default::default()
            },
            previous: None,
        })
        .unwrap();

        assert_eq!(resolved.active_model().unwrap().key, "test/model-a");
        assert_eq!(
            resolved.model_selection.requested_by,
            ModelSelectionSource::CatalogDefault
        );
    }

    #[test]
    fn missing_remembered_managed_model_uses_provider_priority() {
        let config = config::Config {
            providers: vec![config::ProviderConfig {
                name: Some("codex".into()),
                provider_type: Some("codex".into()),
                api_base: Some("https://chatgpt.com/backend-api/codex".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let metadata = |id: &str| protocol::ModelMetadata {
            id: id.into(),
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            supports_reasoning: None,
            supports_fast_mode: None,
            input_modalities: None,
            catalog: protocol::ModelCatalogMetadata::default(),
        };
        let mut models = config.resolve_models();
        config.inject_codex_models(
            &mut models,
            &[metadata("gpt-5.6-sol"), metadata("gpt-5.3-codex-spark")],
        );

        let resolved = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &StartupOverrides::default(),
            available_models: &models,
            registered_modes: &[],
            selections: &RuntimeSelections {
                model: Some("codex/removed-model".into()),
                model_source: ModelSelectionSource::Remembered,
                ..Default::default()
            },
            previous: None,
        })
        .unwrap();

        assert_eq!(resolved.active_model().unwrap().key, "codex/gpt-5.6-sol");
        assert_eq!(
            resolved.model_selection.requested_by,
            ModelSelectionSource::CatalogDefault
        );
    }

    #[test]
    fn catalog_default_skips_hidden_models_but_explicit_selection_accepts_them() {
        let config = provider_config();
        let mut models = config.resolve_models();
        models[0].catalog.show_in_picker = false;
        models[0].catalog.default_reasoning_effort = Some(ReasoningEffort::Ultra);
        models[0].catalog.supported_reasoning_efforts = vec![
            ReasoningEffort::Low,
            ReasoningEffort::XHigh,
            ReasoningEffort::Max,
            ReasoningEffort::Ultra,
        ];
        models[1].catalog.default_reasoning_effort = Some(ReasoningEffort::Low);

        let default = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &StartupOverrides::default(),
            available_models: &models,
            registered_modes: &[],
            selections: &RuntimeSelections::default(),
            previous: None,
        })
        .unwrap();
        assert_eq!(default.active_model().unwrap().key, "test/model-b");
        assert_eq!(default.reasoning_effort, ReasoningEffort::Low);

        let explicit = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &StartupOverrides {
                model: Some("test/model-a".into()),
                ..Default::default()
            },
            available_models: &models,
            registered_modes: &[],
            selections: &RuntimeSelections::default(),
            previous: None,
        })
        .unwrap();
        assert_eq!(explicit.active_model().unwrap().key, "test/model-a");
        assert_eq!(explicit.reasoning_effort, ReasoningEffort::Ultra);
        assert_eq!(
            explicit.reasoning_cycle,
            vec![
                ReasoningEffort::Low,
                ReasoningEffort::XHigh,
                ReasoningEffort::Max,
                ReasoningEffort::Ultra,
            ]
        );
    }

    #[test]
    fn budget_reasoning_accepts_max_from_cli_and_defaults() {
        let mut config = provider_config();
        config.providers[0].provider_type = Some("anthropic".into());
        config.providers[0].models[0].name = Some("claude-sonnet-4-5".into());
        let models = config.resolve_models();

        for from_cli in [false, true] {
            config.defaults.reasoning_effort = (!from_cli).then(|| "max".into());
            let resolved = resolve_runtime(RuntimeInputs {
                config: &config,
                startup: &StartupOverrides {
                    model: Some(models[0].key.clone()),
                    reasoning_effort: from_cli.then_some(ReasoningEffort::Max),
                    ..Default::default()
                },
                available_models: &models,
                registered_modes: &[],
                selections: &RuntimeSelections::default(),
                previous: None,
            })
            .unwrap();
            assert_eq!(resolved.reasoning_effort, ReasoningEffort::Max);
            assert!(resolved.reasoning_cycle.contains(&ReasoningEffort::Max));
        }
    }

    #[test]
    fn explicit_unsupported_startup_reasoning_is_rejected() {
        let config = provider_config();
        let mut models = config.resolve_models();
        models[0].catalog.supported_reasoning_efforts =
            vec![ReasoningEffort::Low, ReasoningEffort::High];

        let startup = StartupOverrides {
            reasoning_effort: Some(ReasoningEffort::Ultra),
            ..Default::default()
        };

        let state = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &startup,
            available_models: &models,
            registered_modes: &[],
            selections: &RuntimeSelections::default(),
            previous: None,
        })
        .unwrap();

        let error = state.check_startup(&startup).unwrap_err();
        assert!(error.is_fatal());
        assert_eq!(
            error.to_string(),
            "reasoning effort 'ultra' is not supported by model 'test/model-a'"
        );
    }

    #[test]
    fn unsupported_configured_reasoning_falls_back_to_model_default() {
        let mut config = provider_config();
        config.defaults.reasoning_effort = Some("medium".into());
        let mut models = config.resolve_models();
        models[0].catalog.supported_reasoning_efforts =
            vec![ReasoningEffort::Low, ReasoningEffort::High];
        models[0].catalog.default_reasoning_effort = Some(ReasoningEffort::High);

        let state = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &StartupOverrides::default(),
            available_models: &models,
            registered_modes: &[],
            selections: &RuntimeSelections::default(),
            previous: None,
        })
        .unwrap();

        assert_eq!(state.reasoning_effort, ReasoningEffort::High);
    }

    #[test]
    fn cli_managed_selection_remains_pending_with_an_empty_catalog() {
        let config = config::Config {
            providers: vec![config::ProviderConfig {
                name: Some("codex".into()),
                provider_type: Some("codex".into()),
                api_base: Some("https://chatgpt.com/backend-api/codex".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let state = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &StartupOverrides {
                model: Some("codex/future-model".into()),
                ..Default::default()
            },
            available_models: &[],
            registered_modes: &[],
            selections: &RuntimeSelections::default(),
            previous: None,
        })
        .unwrap();

        assert_eq!(
            state.model_selection.requested_key.as_deref(),
            Some("codex/future-model")
        );
        assert_eq!(
            state.model_selection.requested_by,
            ModelSelectionSource::Cli
        );
        assert!(state.active_model().is_none());
    }

    #[test]
    fn model_selection_precedence_ends_with_catalog_default() {
        let mut config = provider_config();
        config.defaults.model = Some("test/model-b".into());
        let models = config.resolve_models();
        let selections = RuntimeSelections {
            model: Some("test/model-a".into()),
            model_source: ModelSelectionSource::Remembered,
            ..Default::default()
        };
        let resolve = |config: &config::Config,
                       startup: &StartupOverrides,
                       selections: &RuntimeSelections| {
            resolve_runtime(RuntimeInputs {
                config,
                startup,
                available_models: &models,
                registered_modes: &[],
                selections,
                previous: None,
            })
            .unwrap()
        };

        let cli = resolve(
            &config,
            &StartupOverrides {
                model: Some("test/model-b".into()),
                ..Default::default()
            },
            &selections,
        );
        assert_eq!(cli.active_model().unwrap().key, "test/model-b");
        assert_eq!(cli.model_selection.requested_by, ModelSelectionSource::Cli);

        let remembered = resolve(&config, &StartupOverrides::default(), &selections);
        assert_eq!(remembered.active_model().unwrap().key, "test/model-a");
        assert_eq!(
            remembered.model_selection.requested_by,
            ModelSelectionSource::Remembered
        );

        config.remember.model = false;
        let defaulted = resolve(&config, &StartupOverrides::default(), &selections);
        assert_eq!(defaulted.active_model().unwrap().key, "test/model-b");
        assert_eq!(
            defaulted.model_selection.requested_by,
            ModelSelectionSource::Default
        );

        config.defaults.model = None;
        let first = resolve(&config, &StartupOverrides::default(), &selections);
        assert_eq!(first.active_model().unwrap().key, "test/model-a");
        assert_eq!(
            first.model_selection.requested_by,
            ModelSelectionSource::CatalogDefault
        );
    }

    #[test]
    fn an_unknown_model_keeps_its_name_and_only_the_check_fails() {
        let startup = StartupOverrides {
            model: Some("claude-code/opus".into()),
            settings: [("vim".to_string(), config::SettingValue::Bool(true))].into(),
            ..Default::default()
        };
        let state = resolve_runtime(RuntimeInputs {
            config: &config::Config::default(),
            startup: &startup,
            available_models: &[],
            registered_modes: &[],
            selections: &RuntimeSelections::default(),
            previous: None,
        })
        .unwrap();
        assert!(state.settings.vim);
        assert!(state.active_model().is_none());
        let requested = state.model_selection.requested_key.as_deref();
        assert_eq!(requested, Some("claude-code/opus"));
        let error = state.check_startup(&startup).unwrap_err();
        assert!(error.is_fatal());
        let error = error.to_string();
        assert!(error.contains("claude-code/opus") && error.contains("`smelt models`"));
    }

    #[test]
    fn a_default_model_that_was_not_found_follows_the_config() {
        let mut config = provider_config();
        let models = config.resolve_models();
        let startup = StartupOverrides::default();
        let resolve = |config: &config::Config, previous: Option<&RuntimeState>| {
            resolve_runtime(RuntimeInputs {
                config,
                startup: &startup,
                available_models: &models,
                registered_modes: &[],
                selections: &RuntimeSelections::default(),
                previous,
            })
            .unwrap()
        };
        config.defaults.model = Some("test/missing".into());
        let launched = resolve(&config, None);
        let error = launched.check_startup(&startup).unwrap_err();
        assert!(!error.is_fatal(), "no option chose it");

        config.defaults.model = Some("test/model-a".into());
        let reloaded = resolve(&config, Some(&launched));
        assert_eq!(reloaded.active_model().unwrap().key, "test/model-a");
    }

    #[test]
    fn pending_selection_activates_when_its_model_appears() {
        let mut empty_config = config::Config {
            providers: vec![config::ProviderConfig {
                name: Some("test".into()),
                provider_type: Some("codex".into()),
                api_base: Some("https://chatgpt.com/backend-api/codex".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        empty_config.remember.model = true;
        let startup = StartupOverrides::default();
        let selections = RuntimeSelections {
            model: Some("test/model-b".into()),
            model_source: ModelSelectionSource::Session,
            ..Default::default()
        };
        let pending = resolve_runtime(RuntimeInputs {
            config: &empty_config,
            startup: &startup,
            available_models: &[],
            registered_modes: &[],
            selections: &selections,
            previous: None,
        })
        .unwrap();
        let config = provider_config();
        let models = config.resolve_models();

        let resolved = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &startup,
            available_models: &models,
            registered_modes: &[],
            selections: &RuntimeSelections::default(),
            previous: Some(&pending),
        })
        .unwrap();

        assert_eq!(resolved.active_model().unwrap().key, "test/model-b");
        assert_eq!(
            resolved.model_selection.requested_by,
            ModelSelectionSource::Session
        );
    }

    #[test]
    fn runtime_without_selection_activates_first_model_when_catalog_appears() {
        let empty_config = config::Config::default();
        let startup = StartupOverrides::default();
        let selections = RuntimeSelections::default();
        let empty = resolve_runtime(RuntimeInputs {
            config: &empty_config,
            startup: &startup,
            available_models: &[],
            registered_modes: &[],
            selections: &selections,
            previous: None,
        })
        .unwrap();
        let config = provider_config();
        let models = config.resolve_models();
        let resolved = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &startup,
            available_models: &models,
            registered_modes: &[],
            selections: &selections,
            previous: Some(&empty),
        })
        .unwrap();

        assert_eq!(resolved.active_model().unwrap().key, "test/model-a");
    }

    #[test]
    fn changed_transport_does_not_inherit_unavailable_status() {
        let config = provider_config();
        let mut models = config.resolve_models();
        let startup = StartupOverrides::default();
        let mut initial = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &startup,
            available_models: &models,
            registered_modes: &[],
            selections: &RuntimeSelections::default(),
            previous: None,
        })
        .unwrap();
        initial.active_model_mut().unwrap().availability = ModelAvailability::Unavailable {
            reason: ModelUnavailableReason::MissingCredentials,
        };
        models[0].api_key_env.clear();

        let next = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &startup,
            available_models: &models,
            registered_modes: &[],
            selections: &RuntimeSelections::default(),
            previous: Some(&initial),
        })
        .unwrap();

        assert_eq!(
            next.active_model().unwrap().availability,
            ModelAvailability::Available
        );
    }

    #[test]
    fn runtime_cycles_are_deduplicated_without_reordering() {
        let config = provider_config();
        let models = config.resolve_models();
        let read = AgentMode::read();
        let plan = AgentMode::parse("plan").unwrap();
        let startup = StartupOverrides {
            mode_cycle: Some(vec![read.clone(), plan.clone(), read.clone()]),
            reasoning_cycle: Some(vec![
                ReasoningEffort::Off,
                ReasoningEffort::High,
                ReasoningEffort::Off,
            ]),
            ..Default::default()
        };
        let state = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &startup,
            available_models: &models,
            registered_modes: &[read.clone(), plan.clone()],
            selections: &RuntimeSelections::default(),
            previous: None,
        })
        .unwrap();

        assert_eq!(state.mode_cycle, vec![read, plan]);
        assert_eq!(
            state.reasoning_cycle,
            vec![ReasoningEffort::Off, ReasoningEffort::High]
        );
    }

    #[test]
    fn reasoning_cycle_falls_back_when_all_configured_levels_are_unsupported() {
        let models = provider_config().resolve_models();
        let mut active = ActiveModel::from_resolved(&models[0]);
        active.catalog.supported_reasoning_efforts =
            vec![ReasoningEffort::Low, ReasoningEffort::High];
        let startup = StartupOverrides {
            reasoning_cycle: Some(vec![ReasoningEffort::Ultra]),
            ..Default::default()
        };
        assert_eq!(
            resolve_reasoning_cycle(&startup, Some(&active)),
            vec![ReasoningEffort::Low, ReasoningEffort::High]
        );
        let disabled = StartupOverrides {
            reasoning_cycle: Some(Vec::new()),
            ..startup
        };
        assert!(resolve_reasoning_cycle(&disabled, Some(&active)).is_empty());
    }

    #[test]
    fn cli_cycles_remain_immutable_when_current_selections_are_outside_them() {
        let config = provider_config();
        let models = config.resolve_models();
        let read = AgentMode::read();
        let plan = AgentMode::parse("plan").unwrap();
        let state = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &StartupOverrides {
                mode: Some(read.clone()),
                mode_cycle: Some(vec![plan.clone()]),
                reasoning_effort: Some(ReasoningEffort::High),
                reasoning_cycle: Some(vec![ReasoningEffort::Off]),
                ..Default::default()
            },
            available_models: &models,
            registered_modes: &[read.clone(), plan.clone()],
            selections: &RuntimeSelections::default(),
            previous: None,
        })
        .unwrap();

        assert_eq!(state.mode, read);
        assert_eq!(state.mode_cycle, vec![plan]);
        assert_eq!(state.reasoning_effort, ReasoningEffort::High);
        assert_eq!(state.reasoning_cycle, vec![ReasoningEffort::Off]);
    }

    #[test]
    fn runtime_rejects_duplicate_model_keys() {
        let config = provider_config();
        let mut models = config.resolve_models();
        models.push(models[0].clone());
        let error = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &StartupOverrides::default(),
            available_models: &models,
            registered_modes: &[],
            selections: &RuntimeSelections::default(),
            previous: None,
        })
        .unwrap_err();

        assert_eq!(error.0, "duplicate resolved model key 'test/model-a'");
    }

    #[test]
    fn runtime_rejects_duplicate_managed_provider_kinds() {
        let config = config::Config {
            providers: vec![
                config::ProviderConfig {
                    name: Some("kimi-code".into()),
                    provider_type: Some("kimi-code".into()),
                    ..Default::default()
                },
                config::ProviderConfig {
                    name: Some("second-kimi".into()),
                    api_base: Some(smelt_llm::kimi_code::API_BASE.into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let error = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &StartupOverrides::default(),
            available_models: &[],
            registered_modes: &[],
            selections: &RuntimeSelections::default(),
            previous: None,
        })
        .unwrap_err();

        assert_eq!(
            error.0,
            "managed provider type 'kimi-code' must be unique; found: kimi-code, second-kimi"
        );
    }

    #[test]
    fn runtime_rejects_non_finite_model_values() {
        let config = provider_config();
        let mut models = config.resolve_models();
        models[0].config.temperature = Some(f64::INFINITY);
        let error = resolve_runtime(RuntimeInputs {
            config: &config,
            startup: &StartupOverrides::default(),
            available_models: &models,
            registered_modes: &[],
            selections: &RuntimeSelections::default(),
            previous: None,
        })
        .unwrap_err();

        assert_eq!(
            error.0,
            "model 'test/model-a' field 'temperature' must be finite"
        );
    }
}
