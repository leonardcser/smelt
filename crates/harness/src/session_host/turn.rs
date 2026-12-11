//! What a turn changes in its session, the same under every frontend.

use protocol::TokenUsage;
use smelt_session::document::UsageMutation;

use super::SessionFrontend;

/// Records the usage of one model call: its cost in the session and in the
/// usage totals, and, for the conversation's own requests, the context it
/// read. Returns whether the session's context reading changed.
pub fn record_usage<F: SessionFrontend>(
    frontend: &mut F,
    model: String,
    usage: &TokenUsage,
    cost_usd: Option<f64>,
    background: bool,
) -> bool {
    let core = frontend.core();
    let at_ms = protocol::clock::unix_time_ms(core.clock.as_ref());
    // The totals count every call, saved or not: the model was paid for.
    let _ = core.sessions.record_usage(model, usage, cost_usd, at_ms);
    if frontend.open_session().is_read_only() {
        return false;
    }
    let updated = !background && record_context(frontend, usage.clone());
    frontend
        .open_session_mut()
        .document_mut()
        .apply_usage(UsageMutation::Accumulate {
            usage: usage.clone(),
            cost_usd: cost_usd.unwrap_or(0.0),
        });
    updated
}

/// Records how much context the conversation's last request read. Returns
/// whether the session's context reading changed.
pub fn record_context<F: SessionFrontend>(frontend: &mut F, usage: TokenUsage) -> bool {
    if frontend.open_session().is_read_only() {
        return false;
    }
    let identity = frontend.core().config.context_token_identity();
    let document = frontend.open_session_mut().document_mut();
    let history_len = document.history_len();
    document
        .apply_usage(UsageMutation::RecordTokens {
            usage,
            history_len,
            identity,
        })
        .context_tokens_updated
}
