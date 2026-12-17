//! `smelt.model` - selector for the configured provider/model.
//! `smelt.signal.get("model")` reads the active key, `smelt.model.set(v)` switches,
//! and `smelt.model.list()` returns the available models.

use mlua::prelude::*;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;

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
    let m = LuaMod::public(
        lua,
        smelt,
        "model",
        "Model selector. `smelt.signal.get(\"model\")` reads the active model key, `smelt.model.set(v)` switches, and `smelt.model.list()` returns the available models.",
        Tier::UiHost,
    )?;
    let host = LuaMod::extend(lua, m.tbl.clone(), "smelt.model", Tier::Host);
    host.fn_(
        "list",
        "Return picker-visible `{ key, name, display_name?, provider, api_base, provider_type }` records. Hidden catalog models remain selectable by explicit key.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            let out = lua.create_table()?;
            let models = smelt_core::host::try_with_core(|core| {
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
        },
    )?;

    host.fn_(
        "config",
        "Sampling overrides configured for the active model as `{ temperature, top_p, top_k, min_p, repeat_penalty, thinking_token_budget, thinking_budgets }`. Each field is `nil` unless the provider config sets it; `thinking_budgets` is `{ low, medium, high, max }`. Returns `nil` when no model is active. Capabilities, pricing and reasoning levels live in `capabilities()`, `pricing()` and `smelt.reasoning.options()`.",
        &[],
        |lua, ()| -> LuaResult<Option<mlua::Table>> {
            let Some(config) = smelt_core::host::try_with_core(|core| {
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
        },
    )?;

    m.declaration_fn(
        "pricing",
        "Resolved pricing for the active model as `{ input, output, cache_read, cache_write, source }`. `source` is one of `\"config override\"`, `\"models.dev\"`, or `\"none\"`. Prices are USD per 1M tokens.",
        &[],
        |lua, ()| -> LuaResult<Option<mlua::Table>> {
            let Some(active) = crate::lua::try_with_runtime_host(|host| host.active_model()).flatten()
            else {
                return Ok(None);
            };
            let resolved = smelt_llm::resolve_pricing(
                active.catalog_name(),
                &active.provider_type,
                &active.api_base,
                &active.config,
            );
            let t = lua.create_table()?;
            t.set("input", resolved.pricing.input)?;
            t.set("output", resolved.pricing.output)?;
            t.set("cache_read", resolved.pricing.cache_read)?;
            t.set("cache_write", resolved.pricing.cache_write)?;
            t.set("source", resolved.source.label())?;
            Ok(Some(t))
        },
    )?;

    host.fn_(
        "capabilities",
        "Resolved capabilities for the active model/provider as `{ provider, provider_type, model, api_base, input_modalities, supports_image, supports_pdf, supports_video, supports_reasoning, tool_calling, max_tokens, context_window, transport = { ... }, sources = { ... } }`.",
        &[],
        |lua, ()| -> LuaResult<Option<mlua::Table>> {
            let Some((active, runtime_context_window)) = smelt_core::host::try_with_core(|core| {
                core.config
                    .active_model()
                    .cloned()
                    .map(|active| (active, core.config.context_window))
            })
            .flatten()
            else {
                return Ok(None);
            };
            let modalities = active.input_modalities();
            let catalog = smelt_llm::catalog::lookup(
                &active.provider_type,
                &active.api_base,
                active.catalog_name(),
            );
            let max_tokens = active
                .config
                .max_tokens
                .or_else(|| catalog.as_ref().and_then(|entry| entry.output_tokens));
            let context_window = active
                .config
                .context_window
                .or(runtime_context_window)
                .or_else(|| catalog.as_ref().and_then(|entry| entry.context_window));
            let supports_reasoning = active
                .config
                .supports_reasoning
                .or_else(|| catalog.as_ref().and_then(|entry| entry.supports_reasoning));
            let data = (
                modalities,
                active.provider_type,
                active.api_base,
                active.api_key_env,
                active.model_name,
                max_tokens,
                context_window,
                supports_reasoning,
                active.config.tool_calling(),
                active.config.input_modalities.is_some(),
                catalog.and_then(|entry| entry.input_modalities).is_some(),
            );
            let (
                modalities,
                provider_type,
                api_base,
                api_key_env,
                model,
                max_tokens,
                context_window,
                supports_reasoning,
                tool_calling,
                has_config_modalities,
                has_catalog_modalities,
            ) = data;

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
        },
    )?;

    m.declaration_fn(
        "status",
        "Return `{ current, requested, availability, reason?, providers, context_window }` for model selection. `availability` is `available`, `stale_catalog`, `unavailable`, `pending`, or `none`; unavailable reasons are stable snake-case strings. Each managed provider reports sanitized `authenticated`, `status`, `error`, `request_id`, `auth_revision`, and `desired_revision` fields. `context_window` reports the active model's context window probe as `{ status, error, desired_revision, observed_revision }`, where `status` is `ready`, `pending`, or `degraded`. No credential values are included.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            let out = lua.create_table()?;
            let Some(status) = crate::lua::try_with_runtime_host(|host| host.model_status()) else {
                out.set("availability", "none")?;
                return Ok(out);
            };
            out.set("current", status.current)?;
            out.set("requested", status.requested)?;
            out.set("availability", status.availability)?;
            out.set("reason", status.reason)?;
            let provider_status = lua.create_table()?;
            for provider in status.providers {
                let row = lua.create_table()?;
                row.set("authenticated", provider.authenticated)?;
                row.set("status", provider.status)?;
                row.set("error", provider.error)?;
                row.set("request_id", provider.request_id)?;
                row.set("auth_revision", provider.auth_revision)?;
                row.set("desired_revision", provider.desired_revision)?;
                provider_status.set(provider.name, row)?;
            }
            out.set("providers", provider_status)?;
            let probe = status.context_window;
            let context_window = lua.create_table()?;
            context_window.set(
                "status",
                if probe.error.is_some() {
                    "degraded"
                } else if probe.desired_revision == probe.observed_revision {
                    "ready"
                } else {
                    "pending"
                },
            )?;
            context_window.set("error", probe.error)?;
            context_window.set("desired_revision", probe.desired_revision)?;
            context_window.set("observed_revision", probe.observed_revision)?;
            out.set("context_window", context_window)?;
            Ok(out)
        },
    )?;
    m.declaration_fn(
        "fast",
        "Return `{ supported, active }`: whether the active model supports accelerated inference, and whether it is on for this session.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            let (supported, active) = crate::lua::try_with_session_host(|host| host.fast_mode())
                .unwrap_or((false, false));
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
        |_, enabled: bool| -> LuaResult<()> {
            crate::lua::with_session_host(|host| host.set_fast_mode(enabled))
        },
    )?;
    m.live_only_fn(
        "set",
        "Switch the active model by key. Errors when the name cannot be resolved.",
        &["name"],
        |_, name: String| -> LuaResult<()> {
            crate::lua::try_with_runtime_host(|host| host.apply_model_ref(&name))
                .ok_or_else(|| LuaError::external("smelt.model.set: app not initialized"))?
                .map_err(LuaError::external)
        },
    )?;
    Ok(())
}
