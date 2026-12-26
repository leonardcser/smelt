use crate::host::{try_with_core, SessionChange, SessionStatus};
use crate::lua::{doc::Tier, module::LuaMod};
use crate::ActiveModel;
use mlua::prelude::*;

fn modalities_table(lua: &Lua, values: &[String]) -> LuaResult<mlua::Table> {
    let out = lua.create_table()?;
    for (i, value) in values.iter().enumerate() {
        out.set(i + 1, value.as_str())?;
    }
    Ok(out)
}

fn has_modality(values: &[String], modality: &str) -> bool {
    values
        .iter()
        .any(|value| value.eq_ignore_ascii_case(modality))
}

fn pdf_tool_results(provider_type: &str, api_base: &str) -> bool {
    smelt_llm::BackendKind::from_config_and_url(provider_type, api_base).supports_pdf_tool_results()
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(lua, smelt, "model", "Model selector. `smelt.signal.get(\"model\")` reads the active model key, `smelt.model.set(v)` switches, and `smelt.model.list()` returns the available models.", Tier::Host)?;
    m.fn_(
        "fast",
        "Return `{ supported, active }`: whether the active model supports accelerated inference, and whether it is on for this session.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            let status = SessionStatus::current();
            let supported = status
                .as_ref()
                .and_then(|status| status.active_model.as_ref())
                .is_some_and(ActiveModel::fast_mode_supported);
            let active = supported && status.is_some_and(|status| status.fast_mode);
            let out = lua.create_table()?;
            out.set("supported", supported)?;
            out.set("active", active)?;
            Ok(out)
        },
    )?;
    m.live_only_fn(
        "set_fast",
        "Enable or disable accelerated inference for the current session. See `fast()`.",
        &["enabled"],
        move |_, enabled: bool| crate::lua::control::set(SessionChange::SetFastMode { enabled }),
    )?;
    m.live_only_fn(
        "set",
        "Switch the active model by key. Errors when the name cannot be resolved.",
        &["name"],
        move |_, model: String| crate::lua::control::set(SessionChange::SetModel { model }),
    )?;
    m.fn_("list",
        "Return picker-visible `{ key, name, display_name?, provider, api_base, provider_type }` records. Hidden catalog models remain selectable by explicit key.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            let out = lua.create_table()?;
            let models = try_with_core(|core| {
                core.config.available_models.clone()
            })
            .unwrap_or_default();
            for (index, model) in models
                .into_iter()
                .filter(|model| model.catalog.show_in_picker)
                .enumerate()
            {
                let entry = lua.create_table()?;
                entry.set("key", model.key)?;
                entry.set("name", model.model_name)?;
                entry.set("display_name", model.display_name)?;
                entry.set("provider", model.provider_name)?;
                entry.set("api_base", model.api_base)?;
                entry.set("provider_type", model.provider_type)?;
                out.set(index + 1, entry)?;
            }
            Ok(out)
        })?;

    m.fn_("config",
        "Sampling overrides configured for the active model as `{ temperature, top_p, top_k, min_p, repeat_penalty, thinking_token_budget, thinking_budgets }`. Each field is `nil` unless the provider config sets it; `thinking_budgets` is `{ low, medium, high, max }`. Returns `nil` when no model is active. Capabilities, pricing and reasoning levels live in `capabilities()`, `pricing()` and `smelt.reasoning.options()`.",
        &[],
        |lua, ()| -> LuaResult<Option<mlua::Table>> {
            let Some(config) = try_with_core(|core| {
                core.config.active_model().map(|active| active.config.clone())
            })
            .flatten() else {
                return Ok(None);
            };
            let t = lua.create_table()?;
            t.set("temperature", config.temperature)?;
            t.set("top_p", config.top_p)?;
            t.set("top_k", config.top_k)?;
            t.set("min_p", config.min_p)?;
            t.set("repeat_penalty", config.repeat_penalty)?;
            t.set("thinking_token_budget", config.thinking_token_budget)?;
            if let Some(budgets) = config.thinking_budgets {
                let b = lua.create_table()?;
                b.set("low", budgets.low)?;
                b.set("medium", budgets.medium)?;
                b.set("high", budgets.high)?;
                b.set("max", budgets.max)?;
                t.set("thinking_budgets", b)?;
            }
            Ok(Some(t))
        })?;

    m.fn_(
        "pricing",
        "Resolved pricing for the active model as `{ input, output, cache_read, cache_write, source }`. `source` is one of `\"config override\"`, `\"models.dev\"`, or `\"none\"`. Prices are USD per 1M tokens.",
        &[],
        |lua, ()| -> LuaResult<Option<mlua::Table>> {
            let Some(active) = try_with_core(|core| core.config.active_model().cloned()).flatten()
            else {
                return Ok(None);
            };
            let resolved = active.pricing();
            let t = lua.create_table()?;
            t.set("input", resolved.pricing.input)?;
            t.set("output", resolved.pricing.output)?;
            t.set("cache_read", resolved.pricing.cache_read)?;
            t.set("cache_write", resolved.pricing.cache_write)?;
            t.set("source", resolved.source.label())?;
            Ok(Some(t))
        },
    )?;

    m.fn_("capabilities",
        "Resolved capabilities for the active model/provider as `{ provider, provider_type, model, api_base, input_modalities, supports_image, supports_pdf, supports_video, supports_reasoning, tool_calling, max_tokens, context_window, transport = { ... }, sources = { ... } }`.",
        &[],
        |lua, ()| -> LuaResult<Option<mlua::Table>> {
            let Some((active, runtime_context_window)) = try_with_core(|core| {
                core.config
                    .active_model()
                    .cloned()
                    .map(|active| (active, core.config.context_window))
            })
            .flatten()
            else {
                return Ok(None);
            };
            let catalog = smelt_llm::catalog::lookup(&active.provider_type, &active.api_base, active.catalog_name()).unwrap_or_default();
            let crate::runtime_state::ModelCapabilities {
                input_modalities: modalities, max_tokens, context_window, supports_reasoning,
                catalog_modalities: has_catalog_modalities,
            } = active.capabilities(runtime_context_window, catalog);
            let provider_type = active.provider_type;
            let api_base = active.api_base;
            let api_key_env = active.api_key_env;
            let model = active.model_name;
            let tool_calling = active.config.tool_calling();
            let has_config_modalities = active.config.input_modalities.is_some();

            let t = lua.create_table()?;
            t.set("model", model)?;
            t.set("provider", active.provider_name)?;
            t.set("provider_type", provider_type.clone())?;
            t.set("api_base", api_base.clone())?;
            t.set("input_modalities", modalities_table(lua, &modalities)?)?;
            t.set("supports_text", has_modality(&modalities, "text"))?;
            t.set("supports_image", has_modality(&modalities, "image"))?;
            t.set("supports_pdf", has_modality(&modalities, "pdf"))?;
            t.set("supports_video", has_modality(&modalities, "video"))?;
            t.set("supports_audio", has_modality(&modalities, "audio"))?;
            if let Some(v) = supports_reasoning {
                t.set("supports_reasoning", v)?;
            }
            t.set("tool_calling", tool_calling)?;
            if let Some(v) = max_tokens {
                t.set("max_tokens", v)?;
            }
            if let Some(v) = context_window {
                t.set("context_window", v)?;
            }

            let transport = lua.create_table()?;
            let pdf_tool_results = pdf_tool_results(&provider_type, &api_base);
            transport.set("provider_type", provider_type)?;
            transport.set("api_base", api_base)?;
            transport.set("api_key_env", api_key_env)?;
            transport.set("pdf_tool_results", pdf_tool_results)?;
            t.set("transport", transport)?;

            let sources = lua.create_table()?;
            sources.set(
                "input_modalities",
                if has_config_modalities {
                    "config/provider"
                } else if has_catalog_modalities {
                    "models.dev"
                } else {
                    "default"
                },
            )?;
            sources.set(
                "context_window",
                if context_window.is_some() {
                    "resolved"
                } else {
                    "unknown"
                },
            )?;
            sources.set(
                "max_tokens",
                if max_tokens.is_some() {
                    "resolved"
                } else {
                    "unknown"
                },
            )?;
            sources.set(
                "supports_reasoning",
                if supports_reasoning.is_some() {
                    "resolved"
                } else {
                    "unknown"
                },
            )?;
            t.set("sources", sources)?;
            Ok(Some(t))
        })?;

    Ok(())
}
