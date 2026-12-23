//! Typed changes to a live session. Only its owner can commit a review.
use super::{Core, EngineState};
use crate::modes::Above;
use crate::projects::WorkspaceChange;
use protocol::session::SessionChange;
use protocol::{Access, AgentMode, ReasoningEffort};

/// The session owner applies validated choices and handles presentation and storage.
pub trait SessionOps {
    fn core(&mut self) -> &mut Core;
    fn modes(&self) -> crate::modes::Modes;
    fn engine_state(&self) -> EngineState;
    fn set_model(&mut self, model: crate::ActiveModel) -> Result<(), String>;
    fn set_reasoning(&mut self, effort: ReasoningEffort) -> Result<(), String>;
    fn set_mode(&mut self, mode: AgentMode);
    fn fast_mode(&self) -> bool;
    fn set_fast_mode(&mut self, enabled: bool);
    fn update_workspace(&mut self, update: crate::projects::WorkspaceUpdate) -> Result<(), String>;
}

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

    pub fn approve(self, session: &mut dyn SessionOps) -> Result<(), String> {
        apply(self.change, session, Authority::Approved(self.policy)).map(|_| ())
    }
}

enum Authority {
    Local,
    Control,
    Approved(Option<(Access, Above)>),
}

pub fn apply_local(session: &mut dyn SessionOps, change: SessionChange) -> Result<(), String> {
    apply(change, session, Authority::Local).map(|_| ())
}

pub fn apply_controlled(
    session: &mut dyn SessionOps,
    change: SessionChange,
) -> Result<Option<Review>, String> {
    apply(change, session, Authority::Control)
}

fn apply(
    mut change: SessionChange,
    session: &mut dyn SessionOps,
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
        && session.engine_state().turn_active
    {
        return Err("session busy; retry when idle".into());
    }
    match &mut change {
        SetModel { model } => {
            let active = session.core().resolve_model(model)?;
            session.set_model(active)?;
        }
        SetReasoning { effort } => session.set_reasoning(effort.clone())?,
        SetFastMode { enabled } => {
            if *enabled && !session.core().config.fast_mode_supported() {
                return Err("fast mode is not supported by the current model".into());
            }
            session.set_fast_mode(*enabled);
        }
        SetMode { mode } => {
            let modes = session.modes();
            let next = modes
                .get(mode.as_str())
                .ok_or_else(|| format!("unknown mode `{}`", mode.as_str()))?;
            let policy = Some((next.access, next.above));
            match authority {
                Authority::Control => {
                    let current = &session.core().config.mode;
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
            session.set_mode(mode.clone());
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
            let update = session.core().resolve_workspace_update(workspace, path)?;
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
            session.update_workspace(update)?;
        }
    }
    Ok(None)
}
