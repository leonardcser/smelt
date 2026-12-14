//! Scenario generation: `Scenario`, its swarm profiles, and the op builder table.

use super::*;

#[derive(Arbitrary, Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FuzzMode {
    Read,
    Plan,
    Write,
    Yolo,
}

impl From<FuzzMode> for AgentMode {
    fn from(m: FuzzMode) -> Self {
        match m {
            FuzzMode::Read => AgentMode::read(),
            FuzzMode::Plan => AgentMode::parse("plan").unwrap(),
            FuzzMode::Write => AgentMode::parse("write").unwrap(),
            FuzzMode::Yolo => AgentMode::parse("yolo").unwrap(),
        }
    }
}

/// A full reproducible scenario: initial app config plus the event stream.
/// `Arbitrary` selects one named workload
/// profile up front, then samples operations from that profile. JSON
/// serialization round-trips the resulting operations; generator profile
/// state does not need to be persisted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scenario {
    pub vim: bool,
    pub mode: FuzzMode,
    pub ops: Vec<FuzzOp>,
}

/// Lua reloads per generated scenario. Each one rebuilds the whole Lua
/// runtime and costs as much as dozens of other ops; a few reach every
/// reload state.
const MAX_RELOADS: usize = 8;

impl<'a> Arbitrary<'a> for Scenario {
    fn arbitrary(u: &mut Unstructured<'a>) -> arbitrary::Result<Self> {
        let vim = u.arbitrary()?;
        let mode = u.arbitrary()?;
        // One profile byte selects a coherent workload without consuming one
        // byte for every operation variant before any operation can decode.
        let swarm = app_swarm(u)?;
        let mut ops = Vec::new();
        let mut reloads = 0;
        while !u.is_empty() && ops.len() < MAX_OPS {
            let op = (FUZZOP_BUILDERS[swarm.pick(u)?].1)(u)?;
            if op.reloads_lua() {
                if reloads == MAX_RELOADS {
                    continue;
                }
                reloads += 1;
            }
            ops.push(op);
        }
        Ok(Scenario { vim, mode, ops })
    }
}

impl FuzzOp {
    fn reloads_lua(&self) -> bool {
        match self {
            FuzzOp::ReloadLua | FuzzOp::ScheduleReload => true,
            FuzzOp::ProbePromptCursorAfterTurn { variant } => {
                TestApp::prompt_cursor_probe_reloads(*variant)
            }
            _ => false,
        }
    }
}

/// Workload profiles, by op kind. Kinds are the ops' serialized names, so the
/// builder table can grow or reorder without changing what a profile means.
struct Profile {
    enabled: &'static [&'static str],
    boosted: &'static [&'static str],
}

const EDITING: Profile = Profile {
    enabled: &[
        "key_unicode",
        "key_ctrl",
        "key_shift",
        "key_special",
        "key_special_shift",
        "paste",
        "mouse",
        "tick",
        "lua_wakeup",
        "resize",
        "push_queued_message",
        "insert_attachment",
        "toggle_pane_focus",
        "open_overlay",
        "install_placeholder",
        "clear_placeholder",
        "cancel",
        "set_agent_mode",
        "install_prompt_cursor_trap",
        "start_custom_command",
        "probe_prompt_cursor_after_turn",
        "macro_prompt_edit",
    ],
    boosted: &[
        "key_unicode",
        "key_special",
        "paste",
        "resize",
        "macro_prompt_edit",
    ],
};

const ENGINE: Profile = Profile {
    enabled: &[
        "tick",
        "resize",
        "start_turn",
        "engine_ready",
        "engine_text",
        "engine_text_delta",
        "engine_thinking",
        "engine_thinking_delta",
        "engine_tool_start",
        "engine_tool_output",
        "engine_tool_finish",
        "exec_output",
        "exec_done",
        "engine_turn_error",
        "engine_steered",
        "engine_retrying",
        "engine_token_usage",
        "push_queued_message",
        "job_completed",
        "engine_messages",
        "engine_tool_draft_delta",
        "engine_turn_complete",
        "engine_tool_dispatch",
        "engine_request_permission",
        "engine_shutdown",
        "engine_ask_response_pending",
        "engine_ask_error_pending",
        "start_exec",
        "cancel",
        "engine_request_permission_bash",
        "steer",
        "unsteer",
        "start_engine_ask",
        "macro_stream_turn",
    ],
    boosted: &[
        "start_turn",
        "engine_text",
        "engine_text_delta",
        "engine_turn_complete",
        "start_engine_ask",
        "macro_stream_turn",
    ],
};

const TOOLS: Profile = Profile {
    enabled: &[
        "start_turn",
        "engine_tool_start",
        "engine_tool_output",
        "engine_tool_finish",
        "approve_first_confirm",
        "deny_first_confirm",
        "engine_core_tool_result",
        "engine_tool_evaluation_request",
        "engine_tool_draft_delta",
        "engine_tool_dispatch",
        "engine_request_permission",
        "engine_request_permission_bash",
        "call_core_tool",
        "macro_tool_round_trip",
    ],
    boosted: &[
        "start_turn",
        "engine_tool_start",
        "engine_tool_finish",
        "approve_first_confirm",
        "deny_first_confirm",
        "engine_request_permission",
        "macro_tool_round_trip",
    ],
};

const RELOAD: Profile = Profile {
    enabled: &[
        "key_unicode",
        "key_special",
        "tick",
        "lua_wakeup",
        "resize",
        "start_turn",
        "push_queued_message",
        "engine_turn_complete",
        "engine_shutdown",
        "reload_lua",
        "open_overlay",
        "install_placeholder",
        "clear_placeholder",
        "engine_ask_response_pending",
        "engine_ask_error_pending",
        "start_exec",
        "cancel",
        "set_agent_mode",
        "install_prompt_cursor_trap",
        "start_custom_command",
        "start_engine_ask",
        "schedule_reload",
        "probe_prompt_cursor_after_turn",
        "probe_compaction_prepare_request",
        "macro_stream_turn",
    ],
    boosted: &[
        "start_turn",
        "engine_turn_complete",
        "reload_lua",
        "cancel",
        "schedule_reload",
        "macro_stream_turn",
    ],
};

const PROFILES: &[Profile] = &[EDITING, ENGINE, TOOLS, RELOAD];

fn op_kinds() -> Vec<&'static str> {
    FUZZOP_BUILDERS.iter().map(|(kind, _)| *kind).collect()
}

/// One byte picks the uniform workload or one of [`PROFILES`].
pub(crate) fn app_swarm(u: &mut Unstructured<'_>) -> arbitrary::Result<SwarmWeights> {
    let kinds = op_kinds();
    let pick = usize::from(u.arbitrary::<u8>()?) % (PROFILES.len() + 1);
    Ok(match pick.checked_sub(1).map(|index| &PROFILES[index]) {
        None => SwarmWeights::uniform(kinds.len()),
        Some(profile) => SwarmWeights::profile(&kinds, profile.enabled, profile.boosted),
    })
}

pub(crate) type FuzzOpBuilder = fn(&mut Unstructured<'_>) -> arbitrary::Result<FuzzOp>;

/// Every generated op kind with the builder that mints it with a random
/// payload. Each kind is the op's serialized `kind` tag, which a test checks.
pub(crate) const FUZZOP_BUILDERS: &[(&str, FuzzOpBuilder)] = &[
    ("key_unicode", |u| {
        Ok(FuzzOp::KeyUnicode(crate::arb::char(u)?))
    }),
    ("key_ctrl", |u| Ok(FuzzOp::KeyCtrl(u.arbitrary()?))),
    ("key_shift", |u| Ok(FuzzOp::KeyShift(u.arbitrary()?))),
    ("key_special", |u| Ok(FuzzOp::KeySpecial(u.arbitrary()?))),
    ("key_special_shift", |u| {
        Ok(FuzzOp::KeySpecialShift(u.arbitrary()?))
    }),
    ("paste", |u| Ok(FuzzOp::Paste(u.arbitrary()?))),
    ("mouse", |u| Ok(FuzzOp::Mouse(u.arbitrary()?))),
    ("tick", |u| Ok(FuzzOp::Tick(u.arbitrary()?))),
    ("lua_wakeup", |_| Ok(FuzzOp::LuaWakeup)),
    ("resize", |u| {
        Ok(FuzzOp::Resize {
            w: u.int_in_range(RESIZE_MIN..=RESIZE_MAX)?,
            h: u.int_in_range(RESIZE_MIN..=RESIZE_MAX)?,
        })
    }),
    ("start_turn", |_| Ok(FuzzOp::StartTurn)),
    ("engine_ready", |_| Ok(FuzzOp::EngineReady)),
    ("engine_text", |u| Ok(FuzzOp::EngineText(u.arbitrary()?))),
    ("engine_text_delta", |u| {
        Ok(FuzzOp::EngineTextDelta(u.arbitrary()?))
    }),
    ("engine_thinking", |u| {
        Ok(FuzzOp::EngineThinking(u.arbitrary()?))
    }),
    ("engine_thinking_delta", |u| {
        Ok(FuzzOp::EngineThinkingDelta(u.arbitrary()?))
    }),
    ("engine_tool_start", |u| {
        Ok(FuzzOp::EngineToolStart {
            call_id: u.arbitrary()?,
            tool_name: u.arbitrary()?,
            args: u.arbitrary()?,
        })
    }),
    ("engine_tool_output", |u| {
        Ok(FuzzOp::EngineToolOutput {
            call_id: u.arbitrary()?,
            chunk: u.arbitrary()?,
        })
    }),
    ("engine_tool_finish", |u| {
        Ok(FuzzOp::EngineToolFinish {
            call_id: u.arbitrary()?,
            is_error: u.arbitrary()?,
            content: u.arbitrary()?,
        })
    }),
    ("exec_output", |u| Ok(FuzzOp::ExecOutput(u.arbitrary()?))),
    ("exec_done", |_| Ok(FuzzOp::ExecDone)),
    ("engine_turn_error", |u| {
        Ok(FuzzOp::EngineTurnError(u.arbitrary()?))
    }),
    ("engine_steered", |u| {
        Ok(FuzzOp::EngineSteered {
            text: u.arbitrary()?,
            count: u.arbitrary()?,
        })
    }),
    ("engine_retrying", |u| {
        Ok(FuzzOp::EngineRetrying {
            delay_ms: u.arbitrary()?,
            attempt: u.arbitrary()?,
        })
    }),
    ("engine_token_usage", |u| {
        Ok(FuzzOp::EngineTokenUsage {
            prompt: u.arbitrary()?,
            completion: u.arbitrary()?,
            tps: u.arbitrary()?,
            cost_cents: u.arbitrary()?,
            background: u.arbitrary()?,
        })
    }),
    ("push_queued_message", |u| {
        Ok(FuzzOp::PushQueuedMessage(u.arbitrary()?))
    }),
    ("job_completed", |u| {
        Ok(FuzzOp::JobCompleted {
            id: u.arbitrary()?,
            exit_code: u.arbitrary()?,
            termination: u.arbitrary()?,
        })
    }),
    ("engine_messages", |u| {
        Ok(FuzzOp::EngineMessages {
            msg_count: u.arbitrary()?,
        })
    }),
    ("approve_first_confirm", |_| Ok(FuzzOp::ApproveFirstConfirm)),
    ("deny_first_confirm", |u| {
        Ok(FuzzOp::DenyFirstConfirm {
            message: u.arbitrary()?,
        })
    }),
    ("engine_core_tool_result", |u| {
        Ok(FuzzOp::EngineCoreToolResult {
            req_id: u.arbitrary()?,
            content: u.arbitrary()?,
            is_error: u.arbitrary()?,
        })
    }),
    ("engine_tool_evaluation_request", |u| {
        Ok(FuzzOp::EngineToolEvaluationRequest {
            req_id: u.arbitrary()?,
            call_id: u.arbitrary()?,
            tool_name: u.arbitrary()?,
            args: u.arbitrary()?,
        })
    }),
    ("insert_attachment", |u| {
        Ok(FuzzOp::InsertAttachment {
            label: u.arbitrary()?,
        })
    }),
    ("toggle_pane_focus", |_| Ok(FuzzOp::TogglePaneFocus)),
    ("engine_tool_draft_delta", |u| {
        Ok(FuzzOp::EngineToolDraftDelta {
            call_id: u.arbitrary()?,
            tool_name: u.arbitrary()?,
            delta: u.arbitrary()?,
        })
    }),
    ("engine_turn_complete", |u| {
        Ok(FuzzOp::EngineTurnComplete {
            msg_count: u.arbitrary()?,
        })
    }),
    ("engine_tool_dispatch", |u| {
        Ok(FuzzOp::EngineToolDispatch {
            req_id: u.arbitrary()?,
            call_id: u.arbitrary()?,
            tool_name: u.arbitrary()?,
            args: u.arbitrary()?,
        })
    }),
    ("engine_request_permission", |u| {
        Ok(FuzzOp::EngineRequestPermission {
            req_id: u.arbitrary()?,
            call_id: u.arbitrary()?,
            tool_name: u.arbitrary()?,
            summary: u.arbitrary()?,
            args: u.arbitrary()?,
        })
    }),
    ("engine_shutdown", |u| {
        Ok(FuzzOp::EngineShutdown {
            reason: u.arbitrary()?,
        })
    }),
    ("reload_lua", |_| Ok(FuzzOp::ReloadLua)),
    ("open_overlay", |u| {
        Ok(FuzzOp::OpenOverlay {
            variant: u.arbitrary()?,
        })
    }),
    ("install_placeholder", |u| {
        Ok(FuzzOp::InstallPlaceholder {
            text: u.arbitrary()?,
        })
    }),
    ("clear_placeholder", |_| Ok(FuzzOp::ClearPlaceholder)),
    ("engine_ask_response_pending", |u| {
        Ok(FuzzOp::EngineAskResponsePending {
            content: u.arbitrary()?,
        })
    }),
    ("engine_ask_error_pending", |u| {
        Ok(FuzzOp::EngineAskErrorPending {
            kind_idx: u.arbitrary()?,
            message: u.arbitrary()?,
        })
    }),
    ("start_exec", |u| {
        Ok(FuzzOp::StartExec {
            command: u.arbitrary()?,
        })
    }),
    ("cancel", |_| Ok(FuzzOp::Cancel)),
    ("engine_request_permission_bash", |u| {
        Ok(FuzzOp::EngineRequestPermissionBash {
            req_id: u.arbitrary()?,
            call_id: u.arbitrary()?,
            command: u.arbitrary()?,
        })
    }),
    ("steer", |u| {
        Ok(FuzzOp::Steer {
            text: u.arbitrary()?,
        })
    }),
    ("unsteer", |u| {
        Ok(FuzzOp::Unsteer {
            count: u.arbitrary()?,
        })
    }),
    ("call_core_tool", |u| {
        Ok(FuzzOp::CallCoreTool {
            tool_name: u.arbitrary()?,
            args: u.arbitrary()?,
        })
    }),
    ("set_agent_mode", |u| {
        Ok(FuzzOp::SetAgentMode {
            mode: u.arbitrary()?,
        })
    }),
    ("install_prompt_cursor_trap", |u| {
        Ok(FuzzOp::InstallPromptCursorTrap {
            variant: u.arbitrary()?,
        })
    }),
    ("start_custom_command", |u| {
        Ok(FuzzOp::StartCustomCommand {
            variant: u.arbitrary()?,
        })
    }),
    ("start_engine_ask", |u| {
        Ok(FuzzOp::StartEngineAsk {
            question: u.arbitrary()?,
        })
    }),
    ("schedule_reload", |_| Ok(FuzzOp::ScheduleReload)),
    ("probe_prompt_cursor_after_turn", |u| {
        Ok(FuzzOp::ProbePromptCursorAfterTurn {
            variant: u.arbitrary()?,
        })
    }),
    ("probe_compaction_prepare_request", |u| {
        Ok(FuzzOp::ProbeCompactionPrepareRequest {
            variant: u.arbitrary()?,
        })
    }),
    ("macro_prompt_edit", |u| {
        Ok(FuzzOp::MacroPromptEdit {
            text: u.arbitrary()?,
            repetitions: u.arbitrary()?,
            movement: u.arbitrary()?,
            submit: u.arbitrary()?,
        })
    }),
    ("macro_tool_round_trip", |u| {
        Ok(FuzzOp::MacroToolRoundTrip {
            call_id: u.arbitrary()?,
            tool_name: u.arbitrary()?,
            args: u.arbitrary()?,
            output: u.arbitrary()?,
            is_error: u.arbitrary()?,
        })
    }),
    ("macro_stream_turn", |u| {
        Ok(FuzzOp::MacroStreamTurn {
            text: u.arbitrary()?,
            thinking: u.arbitrary()?,
            chunks: u.arbitrary()?,
            error: u.arbitrary()?,
        })
    }),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builders_mint_the_kind_they_are_named_for() {
        let bytes: Vec<u8> = (0..4096u32).map(|i| (i * 31 % 251) as u8).collect();
        for (kind, build) in FUZZOP_BUILDERS {
            let op = build(&mut Unstructured::new(&bytes)).expect("builder decodes");
            let json = serde_json::to_value(&op).expect("op serializes");
            assert_eq!(json["kind"], *kind, "builder {kind} minted {op:?}");
        }
        let kinds = op_kinds();
        let unique: std::collections::BTreeSet<_> = kinds.iter().collect();
        assert_eq!(unique.len(), kinds.len(), "duplicate builder kinds");
    }

    #[test]
    fn profiles_name_only_generated_kinds() {
        let kinds = op_kinds();
        for profile in PROFILES {
            for kind in profile.enabled.iter().chain(profile.boosted) {
                assert!(kinds.contains(kind), "profile names unknown op kind {kind}");
            }
            for kind in profile.boosted {
                assert!(
                    profile.enabled.contains(kind),
                    "boosted op kind {kind} is not enabled"
                );
            }
        }
    }
}
