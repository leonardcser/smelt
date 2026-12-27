//! Public projections of live state. Never serialize config, transport or login data.
use super::Session;
use engine::quota::{self, UsageProvider};
use smelt_control::{
    Capabilities, CommandInfo, Context, ModeInfo, ModelInfo, Permissions, ProviderInfo, Snapshot,
    Usage,
};
use smelt_core::host::SessionInfo;
use smelt_core::lua::RegisteredCommand;
use smelt_core::{ActiveModel, RuntimeState, SessionCore};
use std::collections::BTreeMap;

impl Session {
    /// The commands that other processes may run.
    pub(crate) fn control_commands(&self) -> Vec<CommandInfo> {
        if self.session_is_read_only() {
            return Vec::new();
        }
        self.commands_where(|command| command.control)
    }

    /// The commands that the session runs for its UIs.
    pub(super) fn session_commands(&self) -> Vec<CommandInfo> {
        self.commands_where(|command| command.in_session)
    }

    fn commands_where(&self, include: impl Fn(&RegisteredCommand) -> bool) -> Vec<CommandInfo> {
        let shared = self.lua.shared();
        let frontend = shared.frontend();
        let registry = shared.commands.lock();
        let registry = registry.unwrap_or_else(|error| error.into_inner());
        let mut rows = registry
            .iter()
            .filter(|(_, cmd)| cmd.available(frontend) && !cmd.hidden && include(cmd))
            .map(|(name, cmd)| CommandInfo {
                name: name.to_string(),
                desc: cmd.description.clone(),
                args: cmd.args.clone(),
                busy: cmd.busy.as_str().to_owned(),
                busy_varies: cmd.busy_fn.is_some(),
                headless: cmd.headless,
                spec: cmd.spec.as_ref().map(|spec| spec.discovery()),
            })
            .collect::<Vec<_>>();
        rows.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        rows
    }

    pub fn snapshot(&self) -> Snapshot {
        let selection = &self.core.config.model_selection;
        let requested_model = selection.requested_key.clone();
        let (availability, unavailable_reason) = selection.status();
        let status = self.session_status();
        let projects = self.core.projects.attached_roots();
        let reasoning_cycle = self.core.config.reasoning_cycle.clone();
        let queue_is_kept = self.conversation.queue_is_kept();
        let open = self.conversation.open();
        let model = status
            .active_model
            .as_ref()
            .map(|active| model_info(active, status.context_window));
        Snapshot {
            pid: std::process::id(),
            report: self.status_report(),
            requested_model,
            availability: availability.into(),
            unavailable_reason: unavailable_reason.map(str::to_owned),
            mode_pending: status.mode_pending,
            reasoning: status.reasoning,
            reasoning_pending: status.reasoning_pending,
            reasoning_cycle,
            fast_mode: self.fast_mode(),
            context: Context {
                tokens: status.context_tokens,
                window: status
                    .context_window
                    .or_else(|| model.as_ref()?.capabilities.context_window),
                stale: status.context_stale,
                recalculating: status.context_recalculating,
            },
            model,
            cost_usd: status.cost,
            tokens: open.session().session_usage.clone(),
            ephemeral: open.is_ephemeral(),
            read_only: open.is_read_only(),
            unflushed: open.has_unflushed_work() || !queue_is_kept,
            projects,
        }
    }

    /// What the session is, for the Lua of every process that shows it.
    pub(super) fn info(&self) -> SessionInfo {
        let core = &self.core;
        let (project, env) = (core.projects.active().clone(), core.env.clone());
        SessionInfo::read(self.conversation.open(), &project, env.home())
    }
}

fn model_info(model: &ActiveModel, window: Option<u32>) -> ModelInfo {
    let catalog =
        smelt_llm::catalog::local(&model.provider_type, &model.api_base, model.catalog_name())
            .unwrap_or_default();
    let rates = smelt_llm::resolve_rates(&model.config, catalog.pricing);
    let pricing = (rates.source != smelt_llm::PricingSource::None).then_some(rates);
    let caps = model.capabilities(window, catalog);
    let reasoning = model.reasoning_catalog();
    ModelInfo {
        key: model.key.clone(),
        name: model.model_name.clone(),
        display_name: model.display_name.clone(),
        resolved: model.catalog.resolved.clone(),
        provider: model.provider_name.clone(),
        provider_type: model.provider_type.clone(),
        visible: model.catalog.show_in_picker,
        pricing,
        capabilities: Capabilities {
            images: caps.input_modalities.iter().any(|m| m == "image"),
            input_modalities: caps.input_modalities,
            reasoning: caps.supports_reasoning,
            reasoning_efforts: reasoning.supported_reasoning_efforts,
            default_reasoning_effort: reasoning.default_reasoning_effort,
            fast_mode: model.fast_mode_supported(),
            tool_calling: model.config.tool_calling(),
            context_window: caps.context_window,
            max_tokens: caps.max_tokens,
        },
    }
}

pub fn models(config: &RuntimeState) -> Vec<ModelInfo> {
    let active = config.active_model();
    let mut models: Vec<_> = config
        .available_models
        .iter()
        .filter(|m| active.is_none_or(|a| a.key != m.key))
        .map(|m| model_info(&ActiveModel::from_resolved(m), None))
        .collect();
    if let Some(active) = active {
        models.push(model_info(active, config.context_window));
    }
    models.sort_by(|a, b| a.key.cmp(&b.key));
    models
}

impl Session {
    pub(crate) fn mode_infos(&self) -> Vec<ModeInfo> {
        self.lua
            .modes()
            .iter()
            .map(|m| ModeInfo {
                name: m.name.as_str().into(),
                label: m.label.clone(),
                access: m.access,
                above: m.above.as_str().into(),
            })
            .collect()
    }
}

pub fn permissions(core: &SessionCore) -> Permissions {
    let grants = &core.permissions;
    Permissions {
        projects: core
            .projects
            .iter()
            .map(|p| (p.active_root.display().to_string(), core.projects.label(p)))
            .collect(),
        roots: core
            .projects
            .roots()
            .allowed()
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
        directories: grants
            .directories()
            .iter()
            .map(|(p, a)| (p.display().to_string(), a.as_str().to_owned()))
            .collect(),
        tools: grants
            .tool_approvals()
            .iter()
            .map(|(t, a)| (t.clone(), *a))
            .collect(),
        paths: grants
            .path_approvals()
            .iter()
            .map(|(p, a)| (p.display().to_string(), *a))
            .collect(),
    }
}

pub struct Providers {
    entries: BTreeMap<String, (String, Option<bool>)>,
    reports: quota::Reports,
}

impl Providers {
    pub fn read(session: &Session) -> Self {
        let reports = session.lua.shared().services.usage.clone();
        let config = &session.core.config;
        let mut providers = BTreeMap::new();
        let mut add = |name: &str, kind: &str, key: &str| {
            let present =
                (!key.is_empty()).then(|| std::env::var_os(key).is_some_and(|v| !v.is_empty()));
            providers.insert(name.to_owned(), (kind.to_owned(), present));
        };
        for p in &config.providers {
            let kind = p.provider_type.as_deref().unwrap_or_default();
            add(
                p.name.as_deref().unwrap_or(kind),
                kind,
                p.api_key_env.as_deref().unwrap_or_default(),
            );
        }
        for model in &config.available_models {
            add(
                &model.provider_name,
                &model.provider_type,
                &model.api_key_env,
            );
        }
        if let Some(model) = config.active_model() {
            add(
                &model.provider_name,
                &model.provider_type,
                &model.api_key_env,
            );
        }
        Self {
            entries: providers,
            reports,
        }
    }

    pub fn list(self) -> Vec<ProviderInfo> {
        self.entries
            .into_iter()
            .map(|(name, (provider_type, present))| {
                let backend = UsageProvider::parse(&provider_type).ok();
                let plan = backend
                    .and_then(|provider| self.reports.cached(provider))
                    .and_then(|entry| entry.report.plan);
                let authenticated =
                    smelt_llm::auth::AuthProvider::from_provider_type(&provider_type)
                        .map(smelt_llm::auth::is_logged_in)
                        .or_else(|| backend.and_then(quota::scope).map(|_| true))
                        .or(present);
                ProviderInfo {
                    name,
                    provider_type,
                    authenticated,
                    managed_usage: backend.is_some(),
                    plan,
                }
            })
            .collect()
    }

    pub async fn usage(self, mut result: Usage, refresh: Option<String>) -> Result<Usage, String> {
        if let Some(name) = &refresh {
            let (kind, _) = self.entries.get(name).ok_or("unknown provider")?;
            let backend = UsageProvider::parse(kind)?;
            let login = quota::scope(backend).ok_or("no managed login for provider")?;
            tokio::time::timeout(
                std::time::Duration::from_secs(30),
                self.reports.refresh(backend),
            )
            .await
            .map_err(|_| "provider usage timed out")?
            .map_err(|_| "provider usage unavailable")?;
            if quota::scope(backend).as_ref() != Some(&login) {
                return Err("usage account changed during refresh".into());
            }
        }
        for (name, (kind, _)) in self.entries {
            let Ok(p) = UsageProvider::parse(&kind) else {
                continue;
            };
            if let Some(entry) = self.reports.cached(p) {
                result.accounts.insert(name, entry);
            }
        }
        Ok(result)
    }
}
