//! Approval requests the engine raises, settled against the policy first.

use super::SessionFrontend;
use smelt_core::confirms::ConfirmEntry;
use smelt_core::lua::PermissionTarget;
use smelt_core::{ConfirmChoice, ConfirmRequest, Core};

/// Only a pending request can grant access. Path grants use the scope the
/// policy recorded when asking, never a path supplied by a client.
pub fn resolve(
    core: &mut Core,
    entry: &ConfirmEntry,
    choice: ConfirmChoice,
    message: Option<String>,
) {
    let req = &entry.req;
    match (choice, &entry.scope) {
        (ConfirmChoice::Session, _) => core.permissions.allow(&req.tool_name, req.access),
        (ConfirmChoice::SessionPath, Some(scope)) => core.permissions.allow_path(scope, req.access),
        _ => {}
    }
    answer(
        core,
        req.request_id,
        !matches!(choice, ConfirmChoice::No),
        message,
    );
}

/// Complete a decision, whether supplied by policy or by the user.
pub fn answer(core: &smelt_core::Core, request_id: u64, approved: bool, message: Option<String>) {
    core.engine.send(protocol::UiCommand::PermissionDecision {
        request_id,
        approved,
        message,
    });
}

/// What becomes of a call that asked for approval.
pub enum Verdict {
    Allow,
    /// Denied, with what to tell the model beyond that.
    Deny(Option<String>),
    /// The user decides, about the path the prompt names.
    Ask(Option<PermissionTarget>),
}

/// Runs the policy on `request` again under `mode`. Session approvals and mode
/// changes since the engine asked can settle the request without the user, and
/// an unattended session has no user to ask.
pub fn recheck<F: SessionFrontend>(
    frontend: &mut F,
    mode: protocol::AgentMode,
    request: &ConfirmRequest,
) -> Verdict {
    let lua = frontend.lua();
    let check = frontend.lend(|| {
        lua.check_permission(
            &request.tool_name,
            &request.args,
            mode,
            smelt_core::lua::PermissionContext {
                access: Some(request.access),
                native: request.native.as_ref(),
                invocation_id: Some(request.invocation_id),
            },
        )
    });
    let (decision, target) = match check {
        Ok(check) => (check.decision, check.target),
        Err(error) => return Verdict::Deny(Some(error)),
    };
    match decision {
        protocol::Decision::Allow => Verdict::Allow,
        protocol::Decision::Deny => Verdict::Deny(None),
        protocol::Decision::Error(error) => Verdict::Deny(Some(error)),
        protocol::Decision::Ask if !frontend.audience().user => Verdict::Deny(Some(format!(
            "`{}` needs approval in this mode, and nobody can answer in an unattended session",
            request.tool_name
        ))),
        protocol::Decision::Ask => Verdict::Ask(target),
    }
}
