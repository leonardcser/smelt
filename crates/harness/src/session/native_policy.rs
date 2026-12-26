//! Apply smelt policy to an agent's native tools without dispatching them.

use engine::NativeToolCall;
use protocol::{AgentMode, Decision, ToolEvaluation, ToolMetadata};
use smelt_core::lua::LuaRuntime;
use smelt_core::permissions::Access;

/// Decide a native tool call with `smelt.permissions.check`. A call checked
/// as a smelt tool uses that tool's rules and paths, and the summary is the
/// one the transcript shows for it under the agent provider's namespace.
/// Path arguments arrive absolute. Call inside a host scope.
pub(super) fn evaluate(lua: &LuaRuntime, mode: AgentMode, call: &NativeToolCall) -> ToolEvaluation {
    let summary = lua.tool_summary(&format!("{}/{}", call.provider, call.tool), &call.args);
    let (tool, args) = call
        .checked_as
        .as_ref()
        .map_or((call.tool.as_str(), &call.args), |(tool, args)| {
            (tool.as_str(), args)
        });
    let native = protocol::NativeTool {
        origin: call.agent.as_config_str().into(),
        name: call.tool.clone(),
    };
    let (decision, access) = match lua.check_permission(
        tool,
        args,
        mode,
        smelt_core::lua::PermissionContext {
            access: call.access,
            native: Some(&native),
            ..Default::default()
        },
    ) {
        Ok(check) => (check.decision, check.access),
        Err(error) => (Decision::Error(error), Access::Full),
    };
    ToolEvaluation {
        decision,
        metadata: ToolMetadata {
            summary,
            access,
            ..Default::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::collections::HashMap;

    fn native(
        lua: &LuaRuntime,
        mode: AgentMode,
        tool: &str,
        args: &HashMap<String, Value>,
    ) -> ToolEvaluation {
        evaluate(
            lua,
            mode,
            &engine::claude_code::tool_call("claude-code", tool, args),
        )
    }
    use protocol::Decision::{Allow, Ask};

    fn decide(tool: &str, mode: &str) -> (Decision, Access) {
        let lua = LuaRuntime::new();
        let mode = AgentMode::parse(mode).unwrap();
        let evaluation = native(&lua, mode, tool, &HashMap::new());
        (evaluation.decision, evaluation.metadata.access)
    }

    #[test]
    fn native_tools_without_a_smelt_tool_need_their_own_access() {
        assert_eq!(decide("ToolSearch", "read"), (Allow, Access::Read));
        assert_eq!(decide("KillShell", "read"), (Ask, Access::Write));
        assert_eq!(decide("KillShell", "write"), (Allow, Access::Write));
        assert_eq!(decide("TaskOutput", "read"), (Allow, Access::Read));
        assert_eq!(decide("TaskStop", "read"), (Ask, Access::Write));
        assert_eq!(decide("TaskStop", "write"), (Allow, Access::Write));
        assert_eq!(decide("Agent", "write"), (Ask, Access::Full));
        assert_eq!(decide("SomeFutureTool", "write"), (Ask, Access::Full));
    }

    #[test]
    fn native_tools_sharing_a_smelt_tool_use_its_summary() {
        let lua = LuaRuntime::new();
        lua.lua
            .load(
                r#"smelt.tools.register({
                    name = "edit_file",
                    access = "write",
                    summary = function(args) return "edit " .. args.file_path end,
                    execute = function() return "ok" end,
                })"#,
            )
            .exec()
            .unwrap();
        let args = HashMap::from([("file_path".to_string(), Value::from("/w/init.lua"))]);
        let evaluation = native(&lua, AgentMode::parse("write").unwrap(), "Edit", &args);
        assert_eq!(
            evaluation.metadata.summary.as_plain_text(),
            "edit /w/init.lua"
        );
    }

    #[test]
    fn native_tools_of_their_own_use_their_presentation_summary() {
        let lua = LuaRuntime::new();
        let args = HashMap::from([("id".to_string(), Value::from("c1"))]);
        let mode = AgentMode::parse("write").unwrap();
        let evaluation = native(&lua, mode.clone(), "CronDelete", &args);
        assert_eq!(evaluation.metadata.summary.as_plain_text(), "cancel job c1");
        let evaluation = native(&lua, mode, "SomeFutureTool", &args);
        assert_eq!(evaluation.metadata.summary.as_plain_text(), "id c1");
    }

    #[test]
    fn every_native_presentation_is_for_a_tool_smelt_knows() {
        let lua = LuaRuntime::new();
        let names: Vec<String> = lua
            .lua
            .load(
                "local names = {}
                for name in pairs(require('smelt.transcript.native').presentations) do
                  names[#names + 1] = name
                end
                return names",
            )
            .eval()
            .unwrap();
        assert!(!names.is_empty());
        let unknown: Vec<_> = names
            .iter()
            .filter(|name| !engine::claude_code::knows(name))
            .collect();
        assert!(
            unknown.is_empty(),
            "presentations for unknown tools: {unknown:?}"
        );
    }

    #[test]
    fn native_monitor_runs_as_bash() {
        let lua = LuaRuntime::new();
        lua.lua
            .load(
                r#"smelt.tools.register({
                    name = "bash",
                    access = "write",
                    summary = function(args)
                        return "$ " .. args.command .. (args.run_mode == "background" and " &" or "")
                    end,
                    execute = function() return "ok" end,
                })"#,
            )
            .exec()
            .unwrap();
        let args = HashMap::from([("command".to_string(), Value::from("tail -f log"))]);
        let evaluation = native(&lua, AgentMode::parse("write").unwrap(), "Monitor", &args);
        assert_eq!(evaluation.decision, Ask);
        assert_eq!(evaluation.metadata.access, Access::Full);
        assert_eq!(
            evaluation.metadata.summary.as_plain_text(),
            "$ tail -f log &"
        );
    }

    #[test]
    fn policy_sees_the_origin_and_native_name_of_native_calls() {
        let lua = LuaRuntime::new();
        lua.lua
            .load(
                r#"smelt.tools.register({
                    name = "bash",
                    access = "write",
                    execute = function() return "ok" end,
                })
                smelt.extend("permissions.check", "test.policy", function(_, call)
                    if call.origin == "claude-code" and call.native_tool == "Bash" and call.tool == "bash" then
                        return "deny"
                    end
                    return "allow"
                end)"#,
            )
            .exec()
            .unwrap();
        let args = HashMap::from([("command".to_string(), Value::from("ls"))]);
        let mode = AgentMode::parse("write").unwrap();
        let native = native(&lua, mode.clone(), "Bash", &args);
        assert_eq!(native.decision, Decision::Deny);
        let own = lua.check_permission("bash", &args, mode, Default::default());
        assert_eq!(own.unwrap().decision, Allow);
    }
}
