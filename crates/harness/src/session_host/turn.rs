//! What a turn changes in its session, the same under every frontend.

use std::rc::Rc;

use protocol::{TokenUsage, TurnMeta};
use smelt_core::runtime::Core;
use smelt_core::signals;
use smelt_session::document::{TurnStateMutation, UsageMutation};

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

/// A turn a frontend starts: its input and what it runs with.
pub struct TurnRequest {
    pub turn_id: u64,
    pub input: protocol::StartTurnInput,
    pub mode: protocol::AgentMode,
    pub model_target: protocol::ModelTarget,
    pub request_config: protocol::RequestRuntimeConfig,
    pub reasoning_effort: protocol::ReasoningEffort,
    pub fast_mode: bool,
    pub system_prompt: String,
    pub tools: Vec<protocol::ToolDef>,
    pub history: protocol::TurnHistory,
}

/// Records that the turn starts, and returns what asks the engine to run it.
pub fn start<F: SessionFrontend>(
    frontend: &mut F,
    request: TurnRequest,
) -> protocol::StartTurnPayload {
    let TurnRequest {
        turn_id,
        input,
        mode,
        model_target,
        request_config,
        reasoning_effort,
        fast_mode,
        system_prompt,
        tools,
        history,
    } = request;
    let open = frontend.open_session_mut();
    open.document_mut().record_started_turn(turn_id);
    let session_id = open.session().id.clone();
    let artifact_dir = open.artifact_dir();
    let ephemeral = open.is_ephemeral();
    let tool_visibility = frontend.tool_visibility();
    let fragments = frontend.lua().system_prompt_fragments();
    let core = frontend.core();
    core.session_control.begin_turn(&session_id, turn_id);
    protocol::StartTurnPayload {
        turn_id,
        input,
        mode,
        model_target,
        request_config,
        reasoning_effort,
        fast_mode,
        control_env: core.session_control.agent_env(),
        history,
        session_id,
        artifact_dir,
        ephemeral,
        system_prompt,
        native_prompt: super::prompt::native(core, &fragments),
        tool_visibility,
        tools,
    }
}

/// Records how the turn ended - how long it ran, how fast, whether it was
/// interrupted - and its context reading, so a rewind restores them.
/// `engine` is what the engine measured, `local` what the frontend saw.
pub fn record_end<F: SessionFrontend>(
    frontend: &mut F,
    engine: Option<TurnMeta>,
    local: TurnMeta,
    context_tokens_updated: bool,
) -> TurnMeta {
    let mut meta = match engine {
        Some(engine) => TurnMeta {
            elapsed_ms: local.elapsed_ms,
            avg_tps: engine.avg_tps.or(local.avg_tps),
            display_tps: engine.display_tps.or(local.display_tps),
            interrupted: engine.interrupted || local.interrupted,
        },
        None => local,
    };
    meta.display_tps = meta.display_tps.or(meta.avg_tps);
    let document = frontend.open_session_mut().document_mut();
    let history_len = document.history_len();
    document.apply_turn_state(TurnStateMutation::Finish {
        history_len,
        meta: meta.clone(),
        update_context_token_history_len: context_tokens_updated,
    });
    meta
}

/// Tells Lua a turn starts, before its request is built.
pub fn announce_start(core: &mut Core) {
    core.signals
        .emit_dyn("turn_start", Rc::new(signals::EventStub));
}

/// Tells Lua the engine finished the turn.
pub fn announce_complete(core: &mut Core, meta: Option<&TurnMeta>) {
    let meta = meta.cloned().unwrap_or(TurnMeta {
        elapsed_ms: 0,
        avg_tps: None,
        display_tps: None,
        interrupted: false,
    });
    core.signals.emit_dyn("turn_complete", Rc::new(meta));
}

/// Tells Lua the turn failed with `message`.
pub fn announce_error(core: &mut Core, message: &str) {
    core.signals.emit_dyn(
        "turn_error",
        Rc::new(signals::TurnError {
            message: message.to_owned(),
        }),
    );
}

/// Tells Lua how the turn ended.
pub fn announce_end(core: &mut Core, end: signals::TurnEnd) {
    core.signals.emit_dyn("turn_end", Rc::new(end));
}
