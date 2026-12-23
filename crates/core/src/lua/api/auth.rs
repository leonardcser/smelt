//! `smelt.auth` - authenticated provider helpers that keep credentials inside Rust.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::{LuaJson, LuaShared};
use mlua::prelude::*;
use std::sync::Arc;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let auth = LuaMod::public(
        lua,
        smelt,
        "auth",
        "Authenticated provider helpers. Requests use smelt-managed credentials without exposing bearer tokens to Lua.",
        Tier::Host,
    )?;

    auth.fn_(
        "usage_scope",
        "Return an opaque login scope for account-usage caches, or nil when managed credentials are unavailable (including externally authenticated providers). Never contains credentials.",
        &["provider"],
        |_, provider: String| Ok(engine::quota::scope(parse_usage_provider(&provider)?)),
    )?;

    let reports = shared.session.usage.clone();
    auth.fn_(
        "usage_status",
        "Read this account's last managed usage without fetching. Returns `{ report?, error?, fresh, due, refreshing, redeeming }`. Use `managed_usage(provider)` to refresh when `due`; a failed refresh keeps the last report but marks it stale.",
        &["provider"],
        move |lua, provider: String| -> LuaResult<mlua::Table> {
            let status = reports.status(parse_usage_provider(&provider)?);
            mlua::Table::from_lua(crate::lua::serde_to_lua(lua, &status)?, lua)
        },
    )?;

    let request = Arc::clone(shared);
    auth.private_live_only_fn(
        "__request",
        &["provider", "opts"],
        move |_, (provider, opts): (String, mlua::Table)| -> LuaResult<u64> {
            let req = parse_request(provider, opts)?;
            Ok(request.start_cancellable(async move {
                let client = smelt_llm::http_client();
                let response = smelt_llm::auth::authenticated_request(
                    req.provider,
                    &req.method,
                    &req.path,
                    req.body,
                    &client,
                )
                .await?;
                LuaJson::new(
                    serde_json::json!({ "status": response.status, "body": response.body }),
                )
            }))
        },
    )?;

    let usage = Arc::clone(shared);
    auth.private_live_only_fn(
        "__managed_usage",
        &["provider"],
        move |_, provider: String| -> LuaResult<u64> {
            let provider = parse_usage_provider(&provider)?;
            let reports = usage.session.usage.clone();
            Ok(usage
                .start_cancellable(async move { LuaJson::new(reports.refresh(provider).await?) }))
        },
    )?;

    let redeem = Arc::clone(shared);
    auth.private_live_only_fn(
        "__redeem_usage_reset",
        &["provider", "scope", "request_id", "credit_id"],
        move |_,
              (provider, scope, request_id, credit_id): (
            String,
            String,
            String,
            Option<String>,
        )|
              -> LuaResult<u64> {
            let provider = parse_usage_provider(&provider)?;
            let reports = redeem.session.usage.clone();
            Ok(redeem.start_cancellable(async move {
                reports
                    .redeem(provider, &scope, credit_id.as_deref(), &request_id)
                    .await
            }))
        },
    )
}

struct AuthRequest {
    provider: smelt_llm::auth::AuthProvider,
    method: String,
    path: String,
    body: Option<Vec<u8>>,
}

fn parse_usage_provider(provider: &str) -> LuaResult<engine::quota::UsageProvider> {
    engine::quota::UsageProvider::parse(provider).map_err(mlua::Error::external)
}

fn parse_provider(provider: &str) -> LuaResult<smelt_llm::auth::AuthProvider> {
    match provider {
        "codex" => Ok(smelt_llm::auth::AuthProvider::Codex),
        "copilot" => Ok(smelt_llm::auth::AuthProvider::Copilot),
        "kimi-code" => Ok(smelt_llm::auth::AuthProvider::KimiCode),
        other => Err(mlua::Error::external(format!(
            "unsupported authenticated provider: {other}"
        ))),
    }
}

fn parse_request(provider: String, opts: mlua::Table) -> LuaResult<AuthRequest> {
    let provider = parse_provider(&provider)?;
    let method = opts
        .get::<Option<String>>("method")?
        .unwrap_or_else(|| "GET".to_string());
    let path = opts.get::<String>("path")?;
    let body = opts
        .get::<Option<mlua::LuaString>>("body")?
        .map(|s| s.as_bytes().to_vec());
    Ok(AuthRequest {
        provider,
        method,
        path,
        body,
    })
}
