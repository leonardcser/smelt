use super::*;
use crate::swarm::SwarmWeights;
use arbitrary::Unstructured;

const KINDS: &[&str] = &[
    "Start",
    "Steer",
    "Withdraw",
    "Note",
    "Cancel",
    "SetMode",
    "SetModel",
    "SetEffort",
    "SetFast",
    "Move",
    "StopAgent",
    "StopShell",
    "ReadShell",
    "Background",
    "Resolve",
    "Advance",
    "End",
    "Init",
    "Reply",
    "Take",
    "State",
    "Stream",
    "Assistant",
    "ApiError",
    "RateLimit",
    "ToolResult",
    "Hook",
    "CanUse",
    "Edited",
    "Mcp",
    "CancelControl",
    "Result",
    "Compact",
    "TaskStart",
    "TaskUpdate",
    "TaskNotify",
    "TaskProgress",
    "TasksChanged",
    "Child",
    "PeerMessage",
    "Mutate",
    "Garbage",
    "Exit",
];

fn build(kind: &str, u: &mut Unstructured<'_>) -> arbitrary::Result<Op> {
    Ok(match kind {
        "Start" => Op::Start {
            kind: u.arbitrary()?,
            words: u.arbitrary()?,
            model: u.arbitrary()?,
            effort: u.arbitrary()?,
            fast: u.arbitrary()?,
        },
        "Steer" => Op::Steer {
            words: u.arbitrary()?,
        },
        "Withdraw" => Op::Withdraw {
            pick: u.arbitrary()?,
        },
        "Note" => Op::Note {
            words: u.arbitrary()?,
        },
        "Cancel" => Op::Cancel,
        "SetMode" => Op::SetMode {
            mode: u.arbitrary()?,
        },
        "SetModel" => Op::SetModel {
            model: u.arbitrary()?,
        },
        "SetEffort" => Op::SetEffort {
            effort: u.arbitrary()?,
        },
        "SetFast" => Op::SetFast { on: u.arbitrary()? },
        "Move" => Op::Move {
            workspace: u.arbitrary()?,
        },
        "StopAgent" => Op::StopAgent {
            pick: u.arbitrary()?,
        },
        "StopShell" => Op::StopShell {
            pick: u.arbitrary()?,
        },
        "ReadShell" => Op::ReadShell {
            pick: u.arbitrary()?,
        },
        "Background" => Op::Background {
            pick: u.arbitrary()?,
        },
        "Resolve" => Op::Resolve {
            slot: u.arbitrary()?,
            outcome: u.arbitrary()?,
        },
        "Advance" => Op::Advance {
            centis: u.arbitrary()?,
        },
        "End" => Op::End,
        "Init" => Op::Init {
            ok: u.ratio(7u8, 8u8)?,
        },
        "Reply" => Op::Reply {
            pick: u.arbitrary()?,
            how: u.arbitrary()?,
        },
        "Take" => Op::Take {
            pick: u.arbitrary()?,
            how: u.arbitrary()?,
        },
        "State" => Op::State {
            state: u.arbitrary()?,
        },
        "Stream" => Op::Stream {
            op: u.arbitrary()?,
            words: u.arbitrary()?,
        },
        "Assistant" => Op::Assistant {
            text: u.arbitrary()?,
            thinking: u.arbitrary()?,
            tools: u.arbitrary()?,
            usage: u.arbitrary()?,
        },
        "ApiError" => Op::ApiError {
            limit: u.arbitrary()?,
        },
        "RateLimit" => Op::RateLimit {
            rejected: u.arbitrary()?,
            resets_in: u.arbitrary()?,
        },
        "ToolResult" => Op::ToolResult {
            pick: u.arbitrary()?,
            outcome: u.arbitrary()?,
        },
        "Hook" => Op::Hook {
            pick: u.arbitrary()?,
        },
        "CanUse" => Op::CanUse {
            pick: u.arbitrary()?,
        },
        "Edited" => Op::Edited {
            pick: u.arbitrary()?,
        },
        "Mcp" => Op::Mcp {
            kind: u.arbitrary()?,
        },
        "CancelControl" => Op::CancelControl {
            pick: u.arbitrary()?,
        },
        "Result" => Op::Result {
            kind: u.arbitrary()?,
        },
        "Compact" => Op::Compact {
            phase: u.arbitrary()?,
            tokens: u.arbitrary()?,
        },
        "TaskStart" => Op::TaskStart {
            agent: u.arbitrary()?,
            pick: u.arbitrary()?,
            background: u.arbitrary()?,
            restart: u.ratio(1u8, 4u8)?,
        },
        "TaskUpdate" => Op::TaskUpdate {
            pick: u.arbitrary()?,
            patch: u.arbitrary()?,
        },
        "TaskNotify" => Op::TaskNotify {
            pick: u.arbitrary()?,
            status: u.arbitrary()?,
            waiting: u.arbitrary()?,
        },
        "TaskProgress" => Op::TaskProgress {
            pick: u.arbitrary()?,
        },
        "TasksChanged" => Op::TasksChanged {
            mask: u.arbitrary()?,
        },
        "Child" => Op::Child {
            pick: u.arbitrary()?,
            kind: u.arbitrary()?,
        },
        "PeerMessage" => Op::PeerMessage {
            words: u.arbitrary()?,
            repeat: u.arbitrary()?,
        },
        "Mutate" => Op::Mutate {
            base: u.arbitrary()?,
            key: u.arbitrary()?,
            value: u.arbitrary()?,
        },
        "Garbage" => Op::Garbage {
            kind: u.arbitrary()?,
        },
        "Exit" => Op::Exit,
        other => unreachable!("unknown op kind {other}"),
    })
}

struct Profile {
    enabled: &'static [&'static str],
    boosted: &'static [&'static str],
}

const PROFILES: &[Profile] = &[
    // Prompts, steers and notes queued while Claude Code works, and cancels.
    Profile {
        enabled: &[
            "Start",
            "Init",
            "Take",
            "State",
            "Result",
            "Assistant",
            "Resolve",
            "Reply",
            "Steer",
            "Withdraw",
            "Note",
            "Cancel",
            "Stream",
            "PeerMessage",
            "ToolResult",
        ],
        boosted: &["Take", "Steer", "Note", "Cancel", "Result", "State"],
    },
    // Tool calls, permission gates and smelt's own tools.
    Profile {
        enabled: &[
            "Start",
            "Init",
            "Take",
            "State",
            "Result",
            "Assistant",
            "Resolve",
            "Reply",
            "ToolResult",
            "Hook",
            "CanUse",
            "Edited",
            "Mcp",
            "CancelControl",
            "SetMode",
            "Cancel",
            "Stream",
        ],
        boosted: &[
            "Assistant",
            "Hook",
            "CanUse",
            "ToolResult",
            "Resolve",
            "Mcp",
        ],
    },
    // Background agents and shells outliving turns.
    Profile {
        enabled: &[
            "Start",
            "Init",
            "Take",
            "State",
            "Result",
            "Assistant",
            "Resolve",
            "Reply",
            "ToolResult",
            "TaskStart",
            "TaskUpdate",
            "TaskNotify",
            "TaskProgress",
            "TasksChanged",
            "Child",
            "StopAgent",
            "StopShell",
            "ReadShell",
            "Background",
            "Advance",
            "Cancel",
            "Hook",
        ],
        boosted: &["TaskStart", "TaskNotify", "Child", "TasksChanged", "State"],
    },
    // Streaming messages, compaction and the notes they hold back.
    Profile {
        enabled: &[
            "Start",
            "Init",
            "Take",
            "State",
            "Result",
            "Assistant",
            "Resolve",
            "Reply",
            "Stream",
            "Compact",
            "Note",
            "PeerMessage",
            "Cancel",
            "TaskStart",
            "TaskNotify",
            "ToolResult",
        ],
        boosted: &["Stream", "Compact", "Note", "PeerMessage"],
    },
    // Limits, failures, malformed output and exits.
    Profile {
        enabled: &[
            "Start",
            "Init",
            "Take",
            "State",
            "Result",
            "Assistant",
            "Resolve",
            "Reply",
            "ApiError",
            "RateLimit",
            "Mutate",
            "Garbage",
            "Exit",
            "Advance",
            "End",
            "Cancel",
        ],
        boosted: &["ApiError", "RateLimit", "Result", "Mutate", "Exit"],
    },
    // Settings changes and workspace moves during turns.
    Profile {
        enabled: &[
            "Start",
            "Init",
            "Take",
            "State",
            "Result",
            "Assistant",
            "Resolve",
            "Reply",
            "SetMode",
            "SetModel",
            "SetEffort",
            "SetFast",
            "Move",
            "Hook",
            "CanUse",
            "Mcp",
            "ToolResult",
            "Cancel",
            "Advance",
        ],
        boosted: &["Move", "Reply", "SetMode", "SetModel", "SetEffort"],
    },
];

/// One byte picks the uniform workload or one of [`PROFILES`].
fn swarm(u: &mut Unstructured<'_>) -> arbitrary::Result<SwarmWeights> {
    let pick = usize::from(u.arbitrary::<u8>()?) % (PROFILES.len() + 1);
    Ok(match pick.checked_sub(1).map(|index| &PROFILES[index]) {
        None => SwarmWeights::uniform(KINDS.len()),
        Some(profile) => SwarmWeights::profile(KINDS, profile.enabled, profile.boosted),
    })
}

impl<'a> Arbitrary<'a> for Input {
    fn arbitrary(u: &mut Unstructured<'a>) -> arbitrary::Result<Self> {
        let setup = u.arbitrary()?;
        let policy = u.arbitrary()?;
        let swarm = swarm(u)?;
        let mut ops = Vec::new();
        while !u.is_empty() && ops.len() < MAX_OPS {
            ops.push(build(KINDS[swarm.pick(u)?], u)?);
        }
        Ok(Self { setup, policy, ops })
    }
}
