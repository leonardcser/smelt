//! Provider request audit. Summary mode keeps metadata and stop diagnostics;
//! full mode also keeps compressed request and response bodies.

use protocol::request_log::{
    RequestAuditPayloadMode, RequestError, RequestLogEntry, RequestResponse,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

use crate::db::signed;
use crate::document::{self, Owner, RowKey};
use crate::error::Result;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ResponsePayloadKind {
    Full,
    Diagnostics,
}

impl ResponsePayloadKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Diagnostics => "diagnostics",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "full" => Some(Self::Full),
            "diagnostics" => Some(Self::Diagnostics),
            _ => None,
        }
    }
}

/// The stored payloads of one request.
pub(crate) struct RequestAuditPayloads {
    pub body: Option<Value>,
    pub response_payload_kind: Option<ResponsePayloadKind>,
    pub response: Option<Value>,
    pub error: Option<Value>,
}

/// Stop reasons and error envelope only, never provider bodies.
fn stop_diagnostics(payload: Option<&Value>, error: bool) -> Option<Value> {
    let payload = payload?.as_object()?;
    let mut diagnostics = serde_json::Map::new();
    for key in ["finish_reason", "stop_reason", "system_fingerprint"] {
        if let Some(value) = payload.get(key).filter(|value| !value.is_null()) {
            diagnostics.insert(key.into(), value.clone());
        }
    }
    if diagnostics.is_empty() {
        return None;
    }
    if error {
        for key in ["kind", "status", "message"] {
            if let Some(value) = payload.get(key) {
                diagnostics.insert(key.into(), value.clone());
            }
        }
    }
    Some(Value::Object(diagnostics))
}

fn error_summary(error: &RequestError) -> String {
    if error.message.is_empty() {
        error.kind.clone()
    } else {
        error.message.clone()
    }
}

fn response_summary(response: &RequestResponse) -> Option<String> {
    response
        .content
        .as_deref()
        .or(response.reasoning.as_deref())
        .map(|text| smelt_text::grapheme_prefix(text, 512).to_string())
}

fn cost_micros(cost_usd: Option<f64>) -> Option<i64> {
    cost_usd.filter(|cost| cost.is_finite()).map(|cost| {
        (cost * 1_000_000.0)
            .round()
            .clamp(i64::MIN as f64, i64::MAX as f64) as i64
    })
}

pub(crate) fn append(
    conn: &Connection,
    sid: i64,
    entry: &RequestLogEntry,
    mode: RequestAuditPayloadMode,
) -> Result<i64> {
    let full = mode == RequestAuditPayloadMode::Full;
    let response = entry
        .response
        .as_ref()
        .map(serde_json::to_value)
        .transpose()?;
    let error = entry.error.as_ref().map(serde_json::to_value).transpose()?;
    let raw_body_size = match mode {
        RequestAuditPayloadMode::Summary {
            raw_body_size: Some(size),
        } => size,
        _ => serde_json::to_vec(&entry.body)?.len() as u64,
    };
    let (response, kind) = if full {
        (response, ResponsePayloadKind::Full)
    } else {
        let diagnostics = stop_diagnostics(response.as_ref(), false);
        (diagnostics, ResponsePayloadKind::Diagnostics)
    };
    let response_kind = response.as_ref().map(|_| kind);
    let error = if full {
        error
    } else {
        stop_diagnostics(error.as_ref(), true)
    };
    // Payloads are documents of this row, so its id comes first. Ids are the
    // next rowid, as SQLite would choose.
    let id: i64 = conn.query_row("SELECT coalesce(max(id), 0) + 1 FROM requests", [], |row| {
        row.get(0)
    })?;
    let row = RowKey {
        sid,
        owner: Owner::Request,
        key: id,
    };
    let store = |value: &Value| document::store_json(conn, row, value);
    let body = full
        .then(|| document::store_json(conn, row, &entry.body))
        .transpose()?;
    let response = response.as_ref().map(store).transpose()?;
    let error = error.as_ref().map(store).transpose()?;
    let usage = entry.usage.as_ref();
    let completed_at = entry
        .elapsed_ms
        .map(|elapsed| signed(entry.timestamp_ms.saturating_add(elapsed)));
    conn.prepare_cached(
        "INSERT INTO requests (id, sid, request_id, kind, turn_id, ask_id, started_at, completed_at,
             provider, model, api_base, url, http_status, history_len, attempt, stream,
             prompt_cache_key, background, raw_body_size, response_kind, response_summary,
             error_summary, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
             reasoning_tokens, context_tokens, cost_micros, tokens_per_sec, usage, body,
             response, error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
             ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33,
             ?34)",
    )?
    .execute(params![
        id,
        sid,
        entry.request_id.to_string(),
        entry.kind,
        entry.turn_id.map(|id| id.to_string()),
        entry.ask_id.map(|id| id.to_string()),
        signed(entry.timestamp_ms),
        completed_at,
        entry.provider_kind,
        entry.model,
        entry.api_base,
        entry.url,
        entry.http_status.map(i64::from),
        entry.history_len.map(|len| len as i64),
        i64::from(entry.attempt),
        entry.stream,
        entry.prompt_cache_key,
        entry.background,
        signed(raw_body_size),
        response_kind.map(ResponsePayloadKind::as_str),
        entry.response.as_ref().and_then(response_summary),
        entry.error.as_ref().map(error_summary),
        usage.and_then(|usage| usage.prompt_tokens).map(i64::from),
        usage
            .and_then(|usage| usage.completion_tokens)
            .map(i64::from),
        usage
            .and_then(|usage| usage.cache_read_tokens)
            .map(i64::from),
        usage
            .and_then(|usage| usage.cache_write_tokens)
            .map(i64::from),
        usage
            .and_then(|usage| usage.reasoning_tokens)
            .map(i64::from),
        usage.and_then(|usage| usage.context_tokens).map(i64::from),
        cost_micros(entry.cost_usd),
        entry.tokens_per_sec,
        usage.map(serde_json::to_string).transpose()?,
        body,
        response,
        error,
    ])?;
    Ok(id)
}

pub(crate) fn payloads(
    conn: &Connection,
    sid: i64,
    id: i64,
) -> Result<Option<RequestAuditPayloads>> {
    let row = conn
        .prepare_cached(
            "SELECT body, response, response_kind, error FROM requests WHERE sid = ?1 AND id = ?2",
        )?
        .query_row(params![sid, id], |row| {
            Ok((
                row.get::<_, Option<Vec<u8>>>(0)?,
                row.get::<_, Option<Vec<u8>>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<Vec<u8>>>(3)?,
            ))
        })
        .optional()?;
    let Some((body, response, response_kind, error)) = row else {
        return Ok(None);
    };
    let decode = |cell: Option<Vec<u8>>| {
        cell.map(|cell| document::load_json(conn, &cell))
            .transpose()
    };
    Ok(Some(RequestAuditPayloads {
        body: decode(body)?,
        response_payload_kind: response_kind
            .as_deref()
            .and_then(ResponsePayloadKind::parse),
        response: decode(response)?,
        error: decode(error)?,
    }))
}
