//! Typed changes to the session, and which of them a controller needs approval
//! for.

use super::Session;
use protocol::session::SessionChange;
use protocol::Access;
use smelt_core::modes::Above;
use smelt_core::projects::WorkspaceChange;

/// A change that waits for an approver.
pub struct Review {
    change: SessionChange,
    policy: Option<(Access, Above)>,
}

impl Review {
    pub fn description(&self) -> serde_json::Value {
        let mut value = serde_json::json!(self.change);
        if let Some((access, above)) = self.policy {
            value["access"] = serde_json::json!(access);
            value["above"] = serde_json::json!(above.as_str());
        }
        value
    }

    pub fn method(&self) -> String {
        self.description()["method"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }
}

enum Authority {
    Local,
    Control,
    Approved(Option<(Access, Above)>),
}

impl Session {
    /// Applies a change of a user, or of Lua under the authority of the running
    /// task.
    pub(crate) fn change(&mut self, change: SessionChange) -> Result<(), String> {
        if !smelt_core::lua::controlled() {
            return self.apply_change(change, Authority::Local).map(|_| ());
        }
        match self.apply_change(change, Authority::Control)? {
            None => Ok(()),
            Some(review) => Err(format!(
                "requires approval; call sessions/{}",
                review.method()
            )),
        }
    }

    /// Applies a change that a controller asks for, unless it needs approval.
    pub(crate) fn change_for_controller(
        &mut self,
        change: SessionChange,
    ) -> Result<Option<Review>, String> {
        smelt_core::lua::with_control(|| self.apply_change(change, Authority::Control))
    }

    pub(crate) fn approve(&mut self, review: Review) -> Result<(), String> {
        let Review { change, policy } = review;
        smelt_core::lua::with_control(|| self.apply_change(change, Authority::Approved(policy)))
            .map(|_| ())
    }

    fn apply_change(
        &mut self,
        mut change: SessionChange,
        authority: Authority,
    ) -> Result<Option<Review>, String> {
        use SessionChange::*;
        // Do not let a delayed decision or an indirect call change the
        // permission policy of a turn that started while awaiting review.
        if !matches!(authority, Authority::Local)
            && !matches!(
                change,
                SetModel { .. } | SetReasoning { .. } | SetFastMode { .. }
            )
            && self.engine_state().turn_active
        {
            return Err("session busy; retry when idle".into());
        }
        match &mut change {
            SetModel { model } => {
                let active = self.core.resolve_model(model)?;
                self.apply_resolved_model(active, true);
            }
            SetReasoning { effort } => self.set_reasoning_effort(effort.clone(), true)?,
            SetFastMode { enabled } => {
                if *enabled && !self.core.config.fast_mode_supported() {
                    return Err("fast mode is not supported by the current model".into());
                }
                self.set_fast_mode(*enabled);
            }
            SetMode { mode } => {
                let modes = self.lua.modes();
                let next = modes
                    .get(mode.as_str())
                    .ok_or_else(|| format!("unknown mode `{}`", mode.as_str()))?;
                let policy = Some((next.access, next.above));
                match authority {
                    Authority::Control => {
                        let current = &self.core.config.mode;
                        let reduced = modes.get(current.as_str()).is_some_and(|old| {
                            next.access <= old.access
                                && (old.above == Above::Ask || next.above == Above::Deny)
                        });
                        if !reduced {
                            return Ok(Some(Review { change, policy }));
                        }
                    }
                    Authority::Approved(expected) if policy != expected => {
                        return Err("mode policy changed".into())
                    }
                    _ => {}
                }
                self.set_mode(mode.clone(), true);
            }
            _ => {
                let (workspace, path) = match &mut change {
                    AttachProject { path } => (WorkspaceChange::Attach, path),
                    DetachProject { path } => (WorkspaceChange::Detach, path),
                    GrantDirectory { path, access } => (WorkspaceChange::Grant(*access), path),
                    RevokeDirectory { path } => (WorkspaceChange::Revoke, path),
                    _ => unreachable!(),
                };
                if path.as_os_str().is_empty() {
                    return Err("expected a directory path".into());
                }
                let update = self.core.resolve_workspace_update(workspace, path)?;
                match authority {
                    Authority::Control => {
                        update.path.to_str().ok_or("directory path is not UTF-8")?;
                        *path = update.path;
                        return Ok(Some(Review {
                            change,
                            policy: None,
                        }));
                    }
                    Authority::Approved(_) if *path != update.path => {
                        return Err("directory changed".into())
                    }
                    _ => {}
                }
                self.update_workspace(update)?;
            }
        }
        Ok(None)
    }
}
