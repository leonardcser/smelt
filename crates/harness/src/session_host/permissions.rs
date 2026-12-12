//! Approval requests the engine raises, settled against the policy first.

use std::collections::HashMap;

use super::SessionFrontend;
use smelt_core::lua::PermissionTarget;

/// A call the engine asks approval for.
pub struct ApprovalRequest<'a> {
    pub invocation_id: protocol::InvocationId,
    pub tool_name: &'a str,
    pub args: &'a HashMap<String, serde_json::Value>,
    /// The access the engine's policy check resolved.
    pub access: protocol::Access,
    pub native: Option<&'a protocol::NativeTool>,
}

/// Runs the policy on `request` again under `mode`, returning its decision
/// and the path an approval prompt names. Session approvals and mode changes
/// since the engine asked can settle the request without the user.
pub fn recheck<F: SessionFrontend>(
    frontend: &mut F,
    mode: protocol::AgentMode,
    request: &ApprovalRequest<'_>,
) -> (protocol::Decision, Option<PermissionTarget>) {
    let lua = frontend.lua();
    let check = frontend.lend(|| {
        lua.check_permission(
            request.tool_name,
            request.args,
            mode,
            smelt_core::lua::PermissionContext {
                access: Some(request.access),
                native: request.native,
                invocation_id: Some(request.invocation_id),
            },
        )
    });
    match check {
        Ok(check) => (check.decision, check.target),
        Err(error) => (protocol::Decision::Error(error), None),
    }
}
