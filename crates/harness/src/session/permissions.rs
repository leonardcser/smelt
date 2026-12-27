//! Calls that need approval: the policy settles them first, then the user.

use super::turn::TurnEnd;
use super::Session;
use protocol::ask::{Approval, ToolRequest};
use smelt_control::Actor;
use smelt_core::confirms::{ConfirmEntry, Origin};
use smelt_core::lua::PermissionTarget;
use smelt_core::part::Part;
use smelt_core::{ConfirmChoice, ConfirmRequest, Core};
use smelt_transcript::transcript_model::ToolStatus;
use std::path::Path;

/// What becomes of a call that needs approval.
enum Verdict {
    Allow,
    /// Denied, with what to tell the model beyond that.
    Deny(Option<String>),
    /// The user decides, about the path the prompt names.
    Ask(Option<PermissionTarget>),
}

impl Session {
    /// Settles `request` by the policy, or asks the user. Session approvals and
    /// mode changes since the engine asked can settle it, and an unattended
    /// session has no user to ask.
    pub fn request_approval(&mut self, request: ConfirmRequest, origin: Origin) {
        let approved = match self.check_permission(&request) {
            Verdict::Ask(target) => {
                let shown = self.describe_request(&request, target.as_ref()).into();
                self.show_call_status(request.invocation_id, ToolStatus::Confirm);
                self.core.request_confirm(ConfirmEntry {
                    req: request,
                    origin,
                    target,
                    shown,
                });
                return;
            }
            Verdict::Allow => {
                self.send_decision(&request, true, None);
                true
            }
            Verdict::Deny(reason) => {
                self.send_decision(&request, false, reason);
                false
            }
        };
        self.show_decision(&request, approved);
    }

    /// Runs the permission policy again on every pending approval. The mode or
    /// what the user allowed may settle it now.
    pub fn recheck_confirms(&mut self) {
        for handle in self.core.confirms.handles(|_| true) {
            let Some(entry) = self.core.confirms.get(handle) else {
                continue;
            };
            let request = entry.req.clone();
            let (approved, decision, reason) = match self.check_permission(&request) {
                Verdict::Ask(_) => continue,
                Verdict::Allow => (true, "auto_allow", None),
                Verdict::Deny(reason) => (false, "auto_deny", reason),
            };
            if self.core.settle_confirm(handle, decision).is_some() {
                self.send_decision(&request, approved, reason);
                self.show_decision(&request, approved);
            }
        }
    }

    /// Applies the user's decision on approval `handle`. Only that can grant
    /// access. Path grants use the scope the policy recorded when asking, never
    /// a path supplied by a client.
    pub fn settle_approval(
        &mut self,
        handle: u64,
        approval: Approval,
        by: Actor,
    ) -> Result<(), String> {
        let Approval { choice, message } = approval;
        let entry = self.core.settle_confirm(handle, choice.as_str());
        let entry = entry.ok_or("permission request is no longer pending")?;
        let access = entry.req.access;
        match (choice, entry.scope()) {
            (ConfirmChoice::Session, _) => {
                self.core.permissions.allow(&entry.req.tool_name, access);
            }
            (ConfirmChoice::SessionPath, Some(scope)) => {
                self.core.permissions.allow_path(scope, access);
            }
            _ => {}
        }
        let request = entry.req;
        let approved = choice != ConfirmChoice::No;
        self.send_decision(&request, approved, message.clone());

        let stops_turn = !approved && message.is_none();
        if let Some(message) = message {
            let note = match choice {
                ConfirmChoice::Yes => format!("approved: {message}"),
                ConfirmChoice::Session | ConfirmChoice::SessionPath => {
                    format!("approved for this session: {message}")
                }
                ConfirmChoice::No => message,
            };
            self.conversation
                .set_tool_user_message(request.invocation_id, note);
        }
        if !approved {
            self.lua.release_tool_preparation(request.invocation_id);
        }
        if stops_turn {
            self.deny_tool(request.invocation_id);
            protocol::log::entry(
                protocol::log::Level::Info,
                "agent_stop",
                &serde_json::json!({
                    "reason": "confirm_denied",
                    "tool": request.tool_name,
                }),
            );
            self.conversation.drop_pending_tools(Origin::Turn);
            self.discard_turn(TurnEnd::Cancelled { by: Some(by) });
            return Ok(());
        }
        self.show_decision(&request, approved);
        if matches!(choice, ConfirmChoice::Session | ConfirmChoice::SessionPath) {
            self.recheck_confirms();
        }
        Ok(())
    }

    fn send_decision(&self, request: &ConfirmRequest, approved: bool, message: Option<String>) {
        let decision = protocol::UiCommand::PermissionDecision {
            request_id: request.request_id,
            approved,
            message,
        };
        self.core.engine.send(decision);
    }

    /// Shows in the transcript what was decided on a call.
    fn show_decision(&mut self, request: &ConfirmRequest, approved: bool) {
        let id = request.invocation_id;
        // The kernel sends ToolRejected next. Keep the same block active until
        // that event retires it together with its pending invocation.
        if approved || request.native.is_none() {
            self.show_call_status(id, ToolStatus::Pending);
            return;
        }
        // Native providers need not send a rejection event.
        self.deny_tool(id);
        self.conversation.take_pending_tool(id);
    }

    fn show_call_status(&mut self, id: protocol::InvocationId, status: ToolStatus) {
        let now = self.core.clock.instant_now();
        self.conversation.set_tool_status(id, status, now);
    }

    /// The transcript shows the call as denied.
    fn deny_tool(&mut self, id: protocol::InvocationId) {
        let now = self.core.clock.instant_now();
        self.conversation
            .finish_tool(id, ToolStatus::Denied, None, None, now);
    }

    fn check_permission(&mut self, request: &ConfirmRequest) -> Verdict {
        let mode = self.engine_mode().clone();
        let check = self.with_lua(|lua| {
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
            protocol::Decision::Ask if !self.audience().user => Verdict::Deny(Some(format!(
                "`{}` needs approval in this mode, and nobody can answer in an unattended session",
                request.tool_name
            ))),
            protocol::Decision::Ask => Verdict::Ask(target),
        }
    }

    /// What the user is asked about `request`.
    fn describe_request(
        &mut self,
        request: &ConfirmRequest,
        target: Option<&PermissionTarget>,
    ) -> ToolRequest {
        let preview = self.with_lua(|lua| lua.tool_preview(request));
        let path = |path: &Path| shown_path(&self.core, path);
        ToolRequest {
            call_id: request.call_id.clone(),
            tool: protocol::displayed_tool_name(request.provider.as_deref(), &request.tool_name),
            summary: request.summary.clone(),
            args: request.args.clone(),
            access: request.access,
            path: target.map(|target| path(&target.path)),
            intent: target.map(|target| target.intent.as_str().to_owned()),
            protected: target.is_some_and(|target| target.protected),
            scope: target.and_then(|target| target.scope.as_deref()).map(path),
            preview,
        }
    }
}

/// `path` as the user reads it: relative to the cwd or home, with a trailing
/// `/` for a directory.
fn shown_path(core: &Core, path: &Path) -> String {
    let cwd = core.env.cwd();
    let cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);
    let shown = smelt_tools::path_display::display_path_from(
        &path.to_string_lossy(),
        &cwd,
        core.env.home(),
    );
    match (shown.as_str(), path.is_dir()) {
        (".", _) => "./".into(),
        (_, true) if !shown.ends_with('/') => format!("{shown}/"),
        _ => shown,
    }
}
