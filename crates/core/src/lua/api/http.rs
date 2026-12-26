//! `smelt.http` - asynchronous HTTP get/post. `bootstrap/async.lua` defines
//! `smelt.http.get` and `smelt.http.post` over `__get` and `__post` below,
//! which start the request and return the ID the calling task waits for.

use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::{LuaJson, LuaShared};
use smelt_tools::http;

pub(super) fn register(
    lua: &Lua,
    smelt: &mlua::Table,
    shared: &Arc<LuaShared>,
    cache_root: &std::path::Path,
) -> LuaResult<()> {
    let http = LuaMod::public(
        lua,
        smelt,
        "http",
        "Asynchronous HTTP get/post. Yields the calling coroutine until the response lands; runtime stays responsive. Errors use the `(value, err_string)` convention.",
        Tier::Host,
    )?;

    let get = Arc::clone(shared);
    http.private_live_only_fn(
        "__get",
        &["url", "opts"],
        move |_, (url, opts): (String, Option<RequestOpts>)| -> LuaResult<u64> {
            let opts = opts.map(Into::into).unwrap_or_default();
            let client = Arc::clone(&get.services.http_client);
            Ok(get.start_cancellable(async move { response(client.get(&url, &opts).await) }))
        },
    )?;
    let post = Arc::clone(shared);
    http.private_live_only_fn(
        "__post",
        &["url", "body", "opts"],
        move |_,
              (url, body, opts): (String, Option<mlua::LuaString>, Option<RequestOpts>)|
              -> LuaResult<u64> {
            let opts = opts.map(Into::into).unwrap_or_default();
            let body = body.map(|s| s.as_bytes().to_vec()).unwrap_or_default();
            let client = Arc::clone(&post.services.http_client);
            Ok(post
                .start_cancellable(async move { response(client.post(&url, body, &opts).await) }))
        },
    )?;
    // The web tools' response cache, keyed by request: the stored string or
    // `nil`, and a store under `key`.
    let read_cache_root = cache_root.to_path_buf();
    http.private_fn("__cache_read", &["key"], move |_, key: String| {
        Ok(http::cache::get(&read_cache_root, &key))
    })?;
    let write_cache_root = cache_root.to_path_buf();
    http.private_live_only_fn(
        "__cache_write",
        &["key", "value"],
        move |_, (key, value): (String, String)| -> LuaResult<()> {
            http::cache::put(&write_cache_root, &key, &value);
            Ok(())
        },
    )?;

    Ok(())
}

fn response(result: Result<http::Response, http::Error>) -> Result<LuaJson, String> {
    let response = result.map_err(|err| err.to_string())?;
    LuaJson::new(response_to_json(&response))
}

/// Options of `smelt.http.get` and `smelt.http.post`.
#[derive(LuaOpts)]
#[lua(name = "smelt.http.RequestOpts")]
struct RequestOpts {
    /// Request headers.
    #[lua(default)]
    headers: HashMap<String, String>,
    /// Total time limit in milliseconds, retries included.
    timeout_ms: Option<u64>,
    /// Most redirects to follow.
    max_redirects: Option<usize>,
    /// Cut the body at this many bytes and set `truncated`.
    max_response_bytes: Option<usize>,
    /// Most times to try again after a transient failure.
    max_retries: Option<usize>,
}

impl From<RequestOpts> for http::Options {
    fn from(opts: RequestOpts) -> Self {
        Self {
            timeout: opts.timeout_ms.map(Duration::from_millis),
            max_redirects: opts.max_redirects,
            max_response_bytes: opts.max_response_bytes,
            max_retries: opts.max_retries,
            headers: opts.headers,
        }
    }
}

fn response_to_json(resp: &http::Response) -> serde_json::Value {
    let content_type = resp
        .headers
        .get("content-type")
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .unwrap_or("");
    let textual = content_type.starts_with("text/")
        || content_type.ends_with("+json")
        || content_type.ends_with("+xml")
        || matches!(
            content_type,
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-www-form-urlencoded"
        );
    let utf8 = std::str::from_utf8(&resp.body).ok();
    let (body, body_encoding) = if let Some(body) =
        utf8.filter(|_| textual || content_type.is_empty())
    {
        (body.to_owned(), None)
    } else {
        let data_url = protocol::image::data_url_from_bytes(&resp.body, "application/octet-stream");
        let encoded = data_url
            .split_once(',')
            .map(|(_, encoded)| encoded)
            .unwrap_or_default()
            .to_owned();
        (encoded, Some("base64"))
    };
    serde_json::json!({
        "status": resp.status,
        "final_url": resp.final_url,
        "body": body,
        "body_encoding": body_encoding,
        "headers": resp.headers,
        "truncated": resp.truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_response_crosses_json_boundary_as_base64() {
        let response = http::Response {
            status: 200,
            final_url: "https://example.com/image.png".into(),
            headers: HashMap::from([("content-type".into(), "image/png".into())]),
            body: vec![0, 159, 146, 150],
            truncated: false,
        };
        let json = response_to_json(&response);
        assert_eq!(json["body"], "AJ+Slg==");
        assert_eq!(json["body_encoding"], "base64");
    }
}
