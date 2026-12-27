//! `smelt.provider` - config-time provider and model registration.

use crate::lua::value;
use mlua::prelude::*;
use std::sync::Arc;

use crate::config::{ModelConfig, ProviderConfig};
use crate::lua::doc::Tier;
use crate::lua::lua_type::{LuaType, LuaTypeTuple};
use crate::lua::module::LuaMod;
use crate::lua::reg::LuaReg;
use crate::lua::shared::lock;
use crate::lua::LuaShared;
use lua_doc_derive::LuaOpts;

/// One model entry in a provider's `models` list. Plugin authors can
/// pass either a bare model id string or a full table - the wrapper
/// handles both forms transparently.
#[derive(Debug, Default, LuaOpts)]
#[lua(name = "smelt.provider.Model")]
pub struct LuaProviderModel {
    /// Model id as it appears in API requests.
    pub name: Option<String>,
    /// Default sampling temperature.
    pub temperature: Option<f64>,
    /// Default nucleus-sampling cutoff.
    pub top_p: Option<f64>,
    /// Default top-k sampling cutoff.
    pub top_k: Option<u32>,
    /// Default minimum-probability cutoff.
    pub min_p: Option<f64>,
    /// JSON fields merged into the provider's `extra_body` for this model.
    pub extra_body: Option<mlua::Table>,
    /// Default repetition penalty. Sent as `repetition_penalty`.
    pub repeat_penalty: Option<f64>,
    /// JSON-compatible chat-template options forwarded to OpenAI-compatible servers, for example { enable_thinking = true }. Independent of reasoning_effort.
    pub chat_template_kwargs: Option<mlua::Table>,
    /// Whether the model supports tool calls.
    pub tool_calling: Option<bool>,
    /// Cost per 1M input tokens in USD.
    pub input_cost: Option<f64>,
    /// Cost per 1M output tokens in USD.
    pub output_cost: Option<f64>,
    /// Cost per 1M cache-read tokens in USD.
    pub cache_read_cost: Option<f64>,
    /// Cost per 1M cache-write tokens in USD.
    pub cache_write_cost: Option<f64>,
    /// Maximum output tokens for this model. Defaults to the model's own limit, falling back to 4096 if unknown.
    pub max_tokens: Option<u32>,
    /// Per-response reasoning token limit for OpenAI-compatible servers. Sent only when configured.
    pub thinking_token_budget: Option<u32>,
    /// Per-level token budgets for budget-based thinking.
    pub thinking_budgets: Option<LuaThinkingBudgets>,
    /// Total context window, in tokens.
    pub context_window: Option<u32>,
    /// Whether this model supports reasoning/thinking parameters.
    pub supports_reasoning: Option<bool>,
    /// Native reasoning labels for the picker and cycling, for example { "off", "low", "medium", "xhigh" }. Set supports_reasoning = true to enable request parameters. For OpenAI-compatible models, off sends reasoning_effort = "none".
    pub supported_reasoning_efforts: Option<Vec<String>>,
    /// Fallback when the selected effort is unsupported. Must be in supported_reasoning_efforts when supplied.
    pub default_reasoning_effort: Option<String>,
    /// Whether this model supports accelerated inference.
    pub supports_fast_mode: Option<bool>,
    /// Input modalities supported by this model, for example { "text", "image", "pdf" }.
    pub input_modalities: Option<Vec<String>>,
}

#[derive(Debug, Default, Clone)]
pub struct LuaThinkingBudgets {
    pub low: u32,
    pub medium: u32,
    pub high: u32,
    pub max: u32,
}

impl From<LuaThinkingBudgets> for protocol::ThinkingBudgets {
    fn from(t: LuaThinkingBudgets) -> Self {
        Self {
            low: t.low,
            medium: t.medium,
            high: t.high,
            max: t.max,
        }
    }
}

impl crate::lua::lua_type::LuaType for LuaThinkingBudgets {
    fn lua_type() -> String {
        "table".into()
    }
}

impl mlua::FromLua for LuaThinkingBudgets {
    fn from_lua(value: mlua::Value, _lua: &mlua::Lua) -> mlua::Result<Self> {
        let t = match value {
            mlua::Value::Table(t) => t,
            other => {
                return Err(mlua::Error::external(format!(
                    "thinking_budgets must be a table, got {}",
                    other.type_name()
                )))
            }
        };
        Ok(Self {
            low: t.get("low").unwrap_or(2048),
            medium: t.get("medium").unwrap_or(8192),
            high: t.get("high").unwrap_or(16384),
            max: t.get("max").unwrap_or(16384),
        })
    }
}

/// Wrapper that accepts either a `string` model id or a full
/// [`LuaProviderModel`] table. The derive emits FromLua expecting a
/// table only; we hand-roll the union here.
#[derive(Debug)]
pub struct LuaModelEntry(pub ModelConfig);

type Object = serde_json::Map<String, serde_json::Value>;

fn object(lua: &Lua, table: mlua::Table, field: &str) -> LuaResult<Object> {
    match value::table_to_json(lua, &table)? {
        serde_json::Value::Object(fields) => Ok(fields),
        _ => Err(mlua::Error::external(format!("{field} must be an object"))),
    }
}

fn extra_body(lua: &Lua, table: Option<mlua::Table>) -> LuaResult<Object> {
    let Some(table) = table else {
        return Ok(Object::new());
    };
    let body = object(lua, table, "extra_body")?;
    if body.contains_key("repeat_penalty") && body.contains_key("repetition_penalty") {
        return Err(mlua::Error::external(
            "extra_body accepts either repeat_penalty or repetition_penalty, not both",
        ));
    }
    for key in [
        "model",
        "messages",
        "tools",
        "stream",
        "stream_options",
        "n",
        "max_tokens",
        "max_completion_tokens",
        "reasoning_effort",
    ] {
        if body.contains_key(key) {
            return Err(mlua::Error::external(format!(
                "extra_body.{key} is managed by smelt"
            )));
        }
    }
    if body
        .get("chat_template_kwargs")
        .is_some_and(|v| !v.is_object() && !v.is_null())
    {
        return Err(mlua::Error::external(
            "extra_body.chat_template_kwargs must be an object",
        ));
    }
    Ok(body)
}

fn merge(base: &mut Object, overrides: Object) {
    use serde_json::Value;
    for (key, value) in overrides {
        match value {
            Value::Object(fields) => {
                let mut nested = match base.remove(&key) {
                    Some(Value::Object(existing)) => existing,
                    _ => Object::new(),
                };
                merge(&mut nested, fields);
                base.insert(key, Value::Object(nested));
            }
            Value::Null => {
                base.remove(&key);
            }
            value => {
                base.insert(key, value);
            }
        }
    }
}

impl LuaModelEntry {
    fn resolve(self, defaults: &Object) -> ModelConfig {
        let mut model = self.0;
        let mut body = defaults.clone();
        if model.extra_body.contains_key("repetition_penalty") {
            body.remove("repeat_penalty");
        } else if model.extra_body.contains_key("repeat_penalty") {
            body.remove("repetition_penalty");
        }
        merge(&mut body, model.extra_body);
        if let Some(serde_json::Value::Object(mut kwargs)) = body.remove("chat_template_kwargs") {
            if let Some(explicit) = model.chat_template_kwargs {
                merge(&mut kwargs, explicit);
            }
            model.chat_template_kwargs = Some(kwargs);
        }
        model.extra_body = body;
        model
    }
}

impl FromLua for LuaModelEntry {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        match value {
            mlua::Value::String(s) => Ok(Self(ModelConfig {
                name: Some(s.to_string_lossy().to_string()),
                ..Default::default()
            })),
            mlua::Value::Table(_) => {
                let m: LuaProviderModel = FromLua::from_lua(value, lua)?;
                let parse_effort = |label: String| {
                    protocol::ReasoningEffort::parse(&label)
                        .ok_or_else(|| mlua::Error::external("reasoning effort must not be empty"))
                };
                let supported_reasoning_efforts = m
                    .supported_reasoning_efforts
                    .map(|labels| {
                        labels
                            .into_iter()
                            .map(parse_effort)
                            .collect::<LuaResult<Vec<_>>>()
                    })
                    .transpose()?;
                let default_reasoning_effort =
                    m.default_reasoning_effort.map(parse_effort).transpose()?;
                if let (Some(efforts), Some(default)) =
                    (&supported_reasoning_efforts, &default_reasoning_effort)
                {
                    if !efforts.contains(default) {
                        return Err(mlua::Error::external(
                            "default_reasoning_effort must be in supported_reasoning_efforts",
                        ));
                    }
                }
                Ok(Self(ModelConfig {
                    name: m.name,
                    temperature: m.temperature,
                    top_p: m.top_p,
                    top_k: m.top_k,
                    min_p: m.min_p,
                    repeat_penalty: m.repeat_penalty,
                    extra_body: extra_body(lua, m.extra_body)?,
                    chat_template_kwargs: m
                        .chat_template_kwargs
                        .map(|table| object(lua, table, "chat_template_kwargs"))
                        .transpose()?,
                    tool_calling: m.tool_calling,
                    input_cost: m.input_cost,
                    output_cost: m.output_cost,
                    cache_read_cost: m.cache_read_cost,
                    cache_write_cost: m.cache_write_cost,
                    max_tokens: m.max_tokens,
                    thinking_token_budget: m.thinking_token_budget,
                    thinking_budgets: m.thinking_budgets.map(Into::into),
                    context_window: m.context_window,
                    supports_reasoning: m.supports_reasoning,
                    supported_reasoning_efforts,
                    default_reasoning_effort,
                    supports_fast_mode: m.supports_fast_mode,
                    input_modalities: m.input_modalities,
                }))
            }
            other => Err(mlua::Error::external(format!(
                "smelt.provider.register: each model entry must be a string or table, got {}",
                other.type_name()
            ))),
        }
    }
}

impl LuaType for LuaModelEntry {
    fn lua_type() -> String {
        // Trigger the LuaProviderModel class registration so the
        // sibling type page picks it up even though we never type
        // `LuaProviderModel` directly in a sig.
        let _ = <LuaProviderModel as LuaType>::lua_type();
        "string|smelt.provider.Model".into()
    }
}

impl LuaTypeTuple for LuaModelEntry {
    const ARITY: usize = 1;
    fn lua_param_list(param_names: &[&'static str]) -> String {
        let name = param_names.first().copied().unwrap_or("arg1");
        format!("{}: {}", name, <Self as LuaType>::lua_type())
    }
}

/// Spec accepted by `smelt.provider.register`.
#[derive(Default, Debug, LuaOpts)]
#[lua(name = "smelt.provider.Config")]
pub struct LuaProviderConfig {
    /// Provider kind tag (`"openai"`, `"anthropic"`, `"claude-code"`, `"acp"`, etc.). `"claude-code"` runs the installed Claude Code, and `"acp"` runs `command` as an Agent Client Protocol agent; both use the agent's own authentication, so omit `api_base` and `api_key_env`.
    #[lua(rename = "type", default)]
    pub provider_type: String,
    /// Executable of an `"acp"` agent, found on `PATH` unless it is a path.
    pub command: Option<String>,
    /// Arguments of `command`.
    #[lua(default)]
    pub args: Vec<String>,
    /// Environment variables set on the `command` process.
    #[lua(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// Base URL the engine talks to.
    #[lua(default)]
    pub api_base: String,
    /// Environment variable that holds the bearer token.
    pub api_key_env: Option<String>,
    /// Default top-level JSON fields for all listed `openai-compatible` models.
    pub extra_body: Option<mlua::Table>,
    /// Models offered by this provider.
    #[lua(default)]
    pub models: Vec<LuaModelEntry>,
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "provider",
        "Register custom model providers and list the registered ones. Headless-safe.",
        Tier::Host,
    )?;
    {
        let shared = Arc::clone(shared);
        m.fn_(
            "register",
            "Declare a provider named `name`. Registering an existing name replaces that provider until the returned `Reg` is removed.",
            &["name", "cfg"],
            move |lua, (name, cfg): (String, LuaProviderConfig)| -> LuaResult<LuaReg> {
                let mut defaults = Object::new();
                merge(&mut defaults, extra_body(lua, cfg.extra_body)?);
                if !matches!(cfg.provider_type.as_str(), "" | "openai-compatible")
                    && (!defaults.is_empty() || cfg.models.iter().any(|m| !m.0.extra_body.is_empty())) {
                    return Err(mlua::Error::external("extra_body requires an openai-compatible provider"));
                }
                let models = cfg.models.into_iter().map(|m| m.resolve(&defaults)).collect();
                let acp = cfg.provider_type == smelt_llm::AgentKind::Acp.as_config_str();
                let agent = match (acp, cfg.command) {
                    (true, Some(program)) => Some(protocol::AgentCommand {
                        program,
                        args: cfg.args,
                        env: cfg.env,
                    }),
                    (true, None) => {
                        return Err(mlua::Error::external(format!(
                            "smelt.provider.register: provider {name} of type \"acp\" needs a `command`"
                        )))
                    }
                    (false, Some(_)) => {
                        return Err(mlua::Error::external(format!(
                            "smelt.provider.register: `command` is only for providers of type \"acp\", not {name}"
                        )))
                    }
                    (false, None) => None,
                };
                let provider = ProviderConfig {
                    name: Some(name.clone()),
                    provider_type: Some(cfg.provider_type),
                    api_base: Some(cfg.api_base),
                    api_key_env: cfg.api_key_env,
                    models,
                    agent,
                };
                let token = lock(&shared.providers).register(&name, provider);
                let shared = Arc::clone(&shared);
                Ok(LuaReg::new(move || {
                    lock(&shared.providers).remove(&name, token)
                }))
            },
        )?;
    }

    {
        let shared = Arc::clone(shared);
        m.fn_(
            "agent",
            "Return the type of agent that provider `name` runs, `\"claude-code\"` or `\"acp\"`, or nil when it runs none.",
            &["name"],
            move |_lua, name: String| -> LuaResult<Option<&'static str>> {
                Ok(shared.agent_of_provider(&name).map(|agent| agent.as_config_str()))
            },
        )?;
    }

    {
        let shared = Arc::clone(shared);
        m.fn_(
            "list",
            "Return every registered provider as an array of tables. Each entry has `name`, `type`, `api_base`, `api_key_env`, a `models` array, and for an `\"acp\"` provider its `command`, `args` and `env`.",
            &[],
            move |lua, ()| -> LuaResult<mlua::Table> {
                let providers = lock(&shared.providers);
                let out = lua.create_table()?;
                for (i, p) in providers.values().enumerate() {
                    let t = lua.create_table()?;
                    t.set("name", p.name.clone())?;
                    t.set("type", p.provider_type.clone())?;
                    t.set("api_base", p.api_base.clone())?;
                    t.set("api_key_env", p.api_key_env.clone())?;
                    if let Some(agent) = &p.agent {
                        t.set("command", agent.program.clone())?;
                        t.set("args", agent.args.clone())?;
                        t.set("env", agent.env.clone())?;
                    }
                    let models = lua.create_table()?;
                    for (j, m) in p.models.iter().enumerate() {
                        let row = lua.create_table()?;
                        row.set("name", m.name.clone())?;
                        row.set("temperature", m.temperature)?;
                        row.set("top_p", m.top_p)?;
                        row.set("top_k", m.top_k)?;
                        row.set("min_p", m.min_p)?;
                        row.set("repeat_penalty", m.repeat_penalty)?;
                        if !m.extra_body.is_empty() {
                            row.set("extra_body", value::from_json_preserving_nulls(lua, &serde_json::json!(m.extra_body))?)?;
                        }
                        if let Some(kwargs) = &m.chat_template_kwargs {
                            row.set("chat_template_kwargs", value::from_json(lua, &serde_json::json!(kwargs))?)?;
                        }
                        row.set("tool_calling", m.tool_calling)?;
                        row.set("input_cost", m.input_cost)?;
                        row.set("output_cost", m.output_cost)?;
                        row.set("cache_read_cost", m.cache_read_cost)?;
                        row.set("cache_write_cost", m.cache_write_cost)?;
                        row.set("max_tokens", m.max_tokens)?;
                        row.set("thinking_token_budget", m.thinking_token_budget)?;
                        row.set("supports_reasoning", m.supports_reasoning)?;
                        if let Some(efforts) = &m.supported_reasoning_efforts {
                            row.set("supported_reasoning_efforts", efforts.iter().map(|effort| effort.label()).collect::<Vec<_>>())?;
                        }
                        row.set("default_reasoning_effort", m.default_reasoning_effort.as_ref().map(|effort| effort.label()))?;
                        if let Some(tb) = &m.thinking_budgets {
                            let t = lua.create_table()?;
                            t.set("low", tb.low)?;
                            t.set("medium", tb.medium)?;
                            t.set("high", tb.high)?;
                            t.set("max", tb.max)?;
                            row.set("thinking_budgets", t)?;
                        }
                        models.set(j + 1, row)?;
                    }
                    t.set("models", models)?;
                    out.set(i + 1, t)?;
                }
                Ok(out)
            },
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_body_rejects_arrays_and_protocol_overrides() {
        let lua = Lua::new();
        for fields in ["'a'", "messages = {}", "stream = false", "tools = {}"] {
            let source = format!("return {{ extra_body = {{ {fields} }} }}");
            assert!(lua.load(source).eval::<LuaModelEntry>().is_err());
        }
    }

    #[test]
    fn model_parses_explicit_thinking_token_budget() {
        let lua = Lua::new();
        for budget in [0, 8192, u32::MAX] {
            let model: LuaModelEntry = lua
                .load(format!("return {{ thinking_token_budget = {budget} }}"))
                .eval()
                .unwrap();
            assert_eq!(model.0.thinking_token_budget, Some(budget));
        }
        let model: LuaModelEntry = lua.load("return {}").eval().unwrap();
        assert_eq!(model.0.thinking_token_budget, None);
        for budget in ["-1", "4294967296"] {
            assert!(lua
                .load(format!("return {{ thinking_token_budget = {budget} }}"))
                .eval::<LuaModelEntry>()
                .is_err());
        }
    }

    #[test]
    fn custom_reasoning_model_parses_native_levels() {
        let lua = Lua::new();
        let model: LuaModelEntry = lua
            .load(
                r#"return {
            name = "orcarouter/Qwen3.8-27B-Uncensored-NVFP4",
            supports_reasoning = true,
            supported_reasoning_efforts = { "off", "low", "medium", "xhigh", "custom" },
            default_reasoning_effort = "xhigh",
        }"#,
            )
            .eval()
            .unwrap();
        assert_eq!(model.0.supports_reasoning, Some(true));
        assert_eq!(
            model.0.default_reasoning_effort,
            Some(protocol::ReasoningEffort::XHigh)
        );
        assert_eq!(
            model.0.supported_reasoning_efforts.unwrap(),
            vec![
                protocol::ReasoningEffort::Off,
                protocol::ReasoningEffort::Low,
                protocol::ReasoningEffort::Medium,
                protocol::ReasoningEffort::XHigh,
                protocol::ReasoningEffort::Custom("custom".into()),
            ]
        );
    }

    #[test]
    fn custom_reasoning_model_rejects_empty_labels_and_invalid_default() {
        let lua = Lua::new();
        for source in [
            r#"return { supported_reasoning_efforts = { " " } }"#,
            r#"return { default_reasoning_effort = " " }"#,
            r#"return { supported_reasoning_efforts = { "off", "low" }, default_reasoning_effort = "high" }"#,
        ] {
            assert!(
                lua.load(source).eval::<LuaModelEntry>().is_err(),
                "{source}"
            );
        }
    }
}
