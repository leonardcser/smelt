use chrono::{Datelike, TimeZone};
use std::time::Duration;

#[derive(Debug, Clone)]
pub enum ProviderError {
    Cancelled,
    RateLimited {
        resets_at: Option<u64>,
    },
    QuotaExceeded {
        body: String,
        resets_at: Option<u64>,
    },
    Auth(String),
    NotFound(String),
    CyberPolicy {
        message: String,
    },
    Server {
        status: u16,
        body: String,
    },
    Network(String),
    Stream(String),
    InvalidResponse(String),
    ContextWindow(String),
    MalformedResponse {
        issue: String,
        finish_reason: Option<String>,
        stop_reason: Option<protocol::request_log::StopReason>,
        system_fingerprint: Option<String>,
        usage: Box<protocol::TokenUsage>,
    },
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("cancelled"),
            Self::RateLimited { resets_at } => f.write_str(&format_rate_limit(resets_at)),
            Self::QuotaExceeded { .. } => f.write_str(quota_exceeded_message()),
            Self::Auth(message) => write!(f, "authentication failed: {message}"),
            Self::NotFound(message) => write!(f, "not found: {message}"),
            Self::CyberPolicy { message } => f.write_str(message),
            Self::Server { status, body } => write!(f, "server error {status}: {body}"),
            Self::Network(message) => write!(f, "network error: {message}"),
            Self::Stream(message) => write!(f, "stream error: {message}"),
            Self::InvalidResponse(message) => write!(f, "invalid response: {message}"),
            Self::ContextWindow(message) => write!(f, "context window exceeded: {message}"),
            Self::MalformedResponse { issue, .. } => write!(f, "malformed response: {issue}"),
        }
    }
}

impl std::error::Error for ProviderError {}

pub fn quota_exceeded_message() -> &'static str {
    "API quota exceeded; check your plan and billing details"
}

fn is_quota_error_body(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("insufficient_quota")
        || lower.contains("billing_not_active")
        || lower.contains("credit balance is too low")
        || lower.contains("usage_limit_reached")
        || lower.contains("usage limit")
        || lower.contains("quota exceeded")
        || lower.contains("quota exhausted")
}

const CYBER_POLICY_ERROR_CODE: &str = "cyber_policy";
const CYBER_POLICY_FALLBACK_MESSAGE: &str =
    "This request has been flagged for possible cybersecurity risk.";

struct OpenAiErrorPayload<'a> {
    code: &'a str,
    kind: &'a str,
    message: &'a str,
    resets_at: Option<u64>,
}

impl<'a> OpenAiErrorPayload<'a> {
    pub(crate) fn from_value(error: &'a serde_json::Value) -> Self {
        Self {
            code: error["code"].as_str().unwrap_or(""),
            kind: error["type"].as_str().unwrap_or(""),
            message: error["message"].as_str().unwrap_or(""),
            resets_at: json_as_u64(&error["resets_at"]),
        }
    }

    fn from_message(message: &'a str) -> Self {
        Self {
            code: "",
            kind: "",
            message,
            resets_at: None,
        }
    }
}

fn is_cyber_policy_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("flagged for possible cybersecurity risk")
        || lower.contains("flagged for potentially high-risk cyber activity")
}

fn cyber_policy_error(message: &str) -> ProviderError {
    let message = if message.trim().is_empty() {
        CYBER_POLICY_FALLBACK_MESSAGE
    } else {
        message
    };
    ProviderError::CyberPolicy {
        message: message.to_string(),
    }
}

fn classify_openai_error(
    error: &OpenAiErrorPayload<'_>,
    retry_after: Option<Duration>,
    now_secs: u64,
) -> Option<ProviderError> {
    if error.code == "rate_limit_exceeded" {
        let retry_after = retry_after.or_else(|| parse_retry_from_body(error.message));
        Some(rate_limit_error(error.resets_at, retry_after, now_secs))
    } else if error.code == "insufficient_quota"
        || error.code == "billing_not_active"
        || error.kind == "usage_limit_reached"
        || is_quota_error_body(error.message)
    {
        Some(ProviderError::QuotaExceeded {
            body: error.message.to_string(),
            resets_at: error
                .resets_at
                .or_else(|| retry_after.map(|delay| reset_time(now_secs, delay))),
        })
    } else if error.code == "context_length_exceeded" || error.kind == "exceed_context_size_error" {
        Some(ProviderError::ContextWindow(error.message.to_string()))
    } else if error.code == CYBER_POLICY_ERROR_CODE || is_cyber_policy_message(error.message) {
        Some(cyber_policy_error(error.message))
    } else {
        None
    }
}

pub(crate) fn classify_openai_stream_error(
    value: &serde_json::Value,
    now_secs: u64,
) -> ProviderError {
    let value = value.get("response").unwrap_or(value);
    let payload = OpenAiErrorPayload::from_value(value.get("error").unwrap_or(value));
    let code = if payload.code.is_empty() {
        payload.kind
    } else {
        payload.code
    };
    let transient = matches!(
        code,
        "server_error"
            | "internal_error"
            | "internal_server_error"
            | "server_is_overloaded"
            | "service_unavailable"
            | "temporarily_unavailable"
            | "request_timeout"
    );
    let diagnostic = if transient || code == "context_length_exceeded" {
        format!("upstream error event: {code}")
    } else {
        "upstream error event".into()
    };
    match classify_openai_error(&payload, None, now_secs) {
        Some(error @ ProviderError::RateLimited { .. }) => error,
        Some(ProviderError::QuotaExceeded { resets_at, .. }) => ProviderError::QuotaExceeded {
            body: diagnostic,
            resets_at,
        },
        Some(ProviderError::ContextWindow(_)) => ProviderError::ContextWindow(diagnostic),
        Some(ProviderError::CyberPolicy { .. }) => cyber_policy_error(""),
        _ if transient => ProviderError::Server {
            status: 0,
            body: diagnostic,
        },
        _ => ProviderError::InvalidResponse(diagnostic),
    }
}

fn check_openai_stream_error(
    value: &serde_json::Value,
    now_secs: u64,
) -> Result<(), ProviderError> {
    if value.get("error").is_some_and(|error| !error.is_null())
        || value["type"].as_str() == Some("error")
    {
        return Err(classify_openai_stream_error(value, now_secs));
    }
    Ok(())
}

pub(crate) fn parse_openai_stream_event(
    event: &crate::sse::Event,
    now_secs: u64,
) -> Result<serde_json::Value, ProviderError> {
    if event.name == "error" {
        let value = serde_json::from_slice(&event.data).unwrap_or_default();
        return Err(classify_openai_stream_error(&value, now_secs));
    }
    let value = event.json()?;
    check_openai_stream_error(&value, now_secs)?;
    Ok(value)
}

fn classify_openai_error_body(
    body: &str,
    retry_after: Option<Duration>,
    now_secs: u64,
) -> Option<ProviderError> {
    let value = serde_json::from_str::<serde_json::Value>(body).ok();
    let error = value
        .as_ref()
        .map(|value| value.get("error").unwrap_or(value));
    let payload = error.map_or_else(
        || OpenAiErrorPayload::from_message(body),
        OpenAiErrorPayload::from_value,
    );
    if let Some(error) = classify_openai_error(&payload, retry_after, now_secs) {
        return Some(error);
    }
    error?;
    classify_openai_error(
        &OpenAiErrorPayload::from_message(body),
        retry_after,
        now_secs,
    )
}

/// Longest wait for an automatic retry. A server that asks for more fails the
/// request, so the user sees why instead of a turn that looks stuck.
const MAX_AUTO_RETRY_DELAY: Duration = Duration::from_secs(10 * 60);

fn reset_time(now_secs: u64, delay: Duration) -> u64 {
    now_secs.saturating_add(delay.as_secs())
}

pub fn rate_limit_error(
    resets_at: Option<u64>,
    retry_after: Option<Duration>,
    now_secs: u64,
) -> ProviderError {
    ProviderError::RateLimited {
        resets_at: resets_at.or_else(|| retry_after.map(|delay| reset_time(now_secs, delay))),
    }
}

pub fn retry_delay_for(
    err: &ProviderError,
    attempt: usize,
    retry_after: Option<Duration>,
    now_secs: u64,
) -> Option<Duration> {
    let requested = match err {
        ProviderError::Network(_)
        | ProviderError::CyberPolicy { .. }
        | ProviderError::Server { .. }
        | ProviderError::Stream(_)
        | ProviderError::MalformedResponse { .. }
        | ProviderError::RateLimited { resets_at: None } => retry_after.unwrap_or_default(),
        ProviderError::RateLimited {
            resets_at: Some(epoch),
        } => Duration::from_secs(epoch.saturating_sub(now_secs)),
        _ => return None,
    };
    (requested <= MAX_AUTO_RETRY_DELAY).then_some(requested.max(backoff_delay(attempt)))
}

pub fn format_rate_limit(resets_at: &Option<u64>) -> String {
    let Some(epoch) = resets_at else {
        return "rate limited".to_string();
    };
    let time_str = format_epoch_local(*epoch);
    format!("rate limited; try again at {time_str}")
}

pub fn format_epoch_local(epoch_secs: u64) -> String {
    i64::try_from(epoch_secs)
        .ok()
        .and_then(|secs| chrono::Local.timestamp_opt(secs, 0).single())
        .map_or_else(|| "later".to_string(), |time| format_reset_time(&time))
}

fn format_reset_time<Tz: chrono::TimeZone>(time: &chrono::DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let day = time.day();
    let suffix = match day % 10 {
        1 if day != 11 => "st",
        2 if day != 12 => "nd",
        3 if day != 13 => "rd",
        _ => "th",
    };
    format!(
        "{} {day}{suffix}, {}",
        time.format("%b"),
        time.format("%Y %-I:%M %p")
    )
}

pub fn unix_now() -> u64 {
    protocol::clock::unix_secs(std::time::SystemTime::now())
}

impl ProviderError {
    /// Some compatible servers only describe an overflow in the diagnostic.
    pub fn is_context_window(&self) -> bool {
        let body = match self {
            Self::ContextWindow(_) => return true,
            Self::InvalidResponse(body) | Self::Server { body, .. } => body,
            _ => return false,
        };
        let lower = body.to_ascii_lowercase();
        [
            "context_length_exceeded",
            "context length",
            "context window",
            "maximum context",
            "prompt is too long",
            "prompt too long",
            "too many tokens",
            "model token limit",
        ]
        .iter()
        .any(|pattern| lower.contains(pattern))
    }

    pub fn from_http_at(
        code: u16,
        body: String,
        retry_after: Option<Duration>,
        now_secs: u64,
    ) -> Self {
        if let Some(error) = classify_openai_error_body(&body, retry_after, now_secs) {
            return error;
        }
        let is_quota = is_quota_error_body(&body);

        match code {
            _ if is_quota => ProviderError::QuotaExceeded {
                resets_at: parse_resets_at(&body)
                    .or_else(|| retry_after.map(|delay| reset_time(now_secs, delay))),
                body,
            },
            401 | 403 => ProviderError::Auth(body),
            404 => ProviderError::NotFound(body),
            429 => rate_limit_error(parse_resets_at(&body), retry_after, now_secs),
            // A timeout or conflict may pass on a retry; any other client
            // error, such as a request too large, comes back the same.
            408 | 409 | 425 => ProviderError::Server { status: code, body },
            400..=499 => ProviderError::InvalidResponse(body),
            _ => ProviderError::Server { status: code, body },
        }
    }

    pub fn from_http(code: u16, body: String, retry_after: Option<Duration>) -> Self {
        Self::from_http_at(code, body, retry_after, unix_now())
    }
}

pub fn parse_resets_at(body: &str) -> Option<u64> {
    let json: serde_json::Value = serde_json::from_str(body).ok()?;
    json.get("error")
        .and_then(|e| e.get("resets_at"))
        .and_then(json_as_u64)
}

pub fn json_as_u64(v: &serde_json::Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|i| u64::try_from(i).ok()))
}

pub fn parse_retry_from_body(body: &str) -> Option<Duration> {
    let lower = body.to_ascii_lowercase();
    let idx = lower.find("try again in")?;
    let after = &lower[idx + "try again in".len()..];
    let trimmed = after.trim_start();

    let end = trimmed
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(trimmed.len());
    let value: f64 = trimmed[..end].parse().ok()?;

    let unit = trimmed[end..].trim_start();
    if unit.starts_with("ms") {
        Some(Duration::from_millis(value as u64))
    } else {
        Duration::try_from_secs_f64(value).ok()
    }
}

/// Delay before the first retry, in milliseconds. `SMELT_RETRY_BASE_DELAY_MS`
/// overrides it so end-to-end tests do not sleep through real backoff.
fn backoff_base_ms() -> u64 {
    static BASE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BASE.get_or_init(|| {
        std::env::var("SMELT_RETRY_BASE_DELAY_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(500)
    })
}

pub fn backoff_delay(attempt: usize) -> Duration {
    Duration::from_millis(backoff_base_ms() * 2u64.pow(attempt as u32))
}

pub fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let seconds: f64 = headers.get("retry-after")?.to_str().ok()?.parse().ok()?;
    Duration::try_from_secs_f64(seconds)
        .ok()
        .filter(|delay| !delay.is_zero())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_time_uses_ordinal_day_and_twelve_hour_clock() {
        let at = |secs| format_reset_time(&chrono::Utc.timestamp_opt(secs, 0).unwrap());
        assert_eq!(at(1_700_000_000), "Nov 14th, 2023 10:13 PM");
        assert_eq!(at(1_704_067_200), "Jan 1st, 2024 12:00 AM");
        assert_eq!(at(1_704_283_200), "Jan 3rd, 2024 12:00 PM");
        assert_eq!(at(1_705_017_600), "Jan 12th, 2024 12:00 AM");
    }

    #[test]
    fn transient_stream_errors_are_retryable_and_sanitized() {
        for code in [
            "server_error",
            "internal_error",
            "internal_server_error",
            "server_is_overloaded",
            "service_unavailable",
            "temporarily_unavailable",
            "request_timeout",
        ] {
            for field in ["code", "type"] {
                let payload = serde_json::json!({field: code, "message": "sensitive-fixture"});
                for value in [
                    serde_json::json!({"error": payload}),
                    serde_json::json!({"response": {"error": payload}}),
                ] {
                    let error = classify_openai_stream_error(&value, 0);
                    assert!(matches!(error, ProviderError::Server { status: 0, .. }));
                    assert_eq!(
                        retry_delay_for(&error, 0, None, 0),
                        Some(Duration::from_millis(500))
                    );
                    assert!(error.to_string().contains(code));
                    assert!(!error.to_string().contains("sensitive-fixture"));
                }
            }
        }
    }

    #[test]
    fn terminal_stream_errors_do_not_retry_or_expose_payloads() {
        for code in [
            "invalid_request_error",
            "invalid_prompt",
            "authentication_error",
            "context_length_exceeded",
            "insufficient_quota",
            "unknown_error",
        ] {
            let payload = serde_json::json!({"code": code, "type": "server_error", "message": "sensitive-fixture"});
            for value in [
                serde_json::json!({"error": payload}),
                serde_json::json!({"response": {"error": payload}}),
            ] {
                let error = classify_openai_stream_error(&value, 0);
                assert_eq!(retry_delay_for(&error, 0, None, 0), None);
                assert!(!error.to_string().contains("sensitive-fixture"));
            }
        }
    }

    #[test]
    fn structured_context_errors_trigger_recovery_without_matching_message_text() {
        for payload in [
            serde_json::json!({"code": 400, "type": "exceed_context_size_error"}),
            serde_json::json!({"code": "context_length_exceeded"}),
        ] {
            let body = serde_json::json!({"error": payload});
            assert!(matches!(
                ProviderError::from_http(400, body.to_string(), None),
                ProviderError::ContextWindow(_)
            ));
            assert!(matches!(
                classify_openai_stream_error(&body, 0),
                ProviderError::ContextWindow(_)
            ));
        }
    }

    #[test]
    fn http_cyber_policy_code_preserves_provider_message() {
        let error = ProviderError::from_http(
            400,
            serde_json::json!({
                "error": {
                    "code": "cyber_policy",
                    "message": "This request was flagged."
                }
            })
            .to_string(),
            None,
        );

        assert!(matches!(
            error,
            ProviderError::CyberPolicy { message } if message == "This request was flagged."
        ));
    }

    #[test]
    fn http_cyber_policy_message_is_classified_without_code() {
        let message = "This content was flagged for possible cybersecurity risk.";
        let error = ProviderError::from_http(400, message.to_string(), None);

        assert!(matches!(
            error,
            ProviderError::CyberPolicy { message: actual } if actual == message
        ));
    }

    #[test]
    fn cyber_policy_without_message_uses_fallback() {
        let error = ProviderError::from_http(
            400,
            serde_json::json!({"error": {"code": "cyber_policy"}}).to_string(),
            None,
        );

        assert_eq!(error.to_string(), CYBER_POLICY_FALLBACK_MESSAGE);
    }
}
