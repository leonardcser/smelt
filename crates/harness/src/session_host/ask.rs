//! Auxiliary model requests from native callers and Lua plugins.

use smelt_core::lua::ask::{AskContext, AskRequest};

use super::SessionFrontend;

/// Sends `request`. With `system`, it stands alone; without, it inherits the
/// session's system prompt, the tools this frontend can run, its reasoning
/// effort, and its history when `request.messages` is empty.
pub fn send<F: SessionFrontend>(
    frontend: &mut F,
    system: Option<String>,
    mut request: AskRequest,
) -> Result<(), String> {
    let session_id = frontend.session_id();
    let context = match system {
        Some(system) => AskContext::standalone(system, session_id),
        None => {
            let open = frontend.open_session();
            request.inherit_history(open.document().model_history_read(), open.artifact_dir())?;
            let fast_mode = open.session().fast_mode;
            let visibility = frontend.tool_visibility();
            let lua = frontend.lua();
            let core = frontend.core();
            let project = super::prompt::project_context(core, &lua, visibility);
            AskContext {
                system: project.system_prompt,
                tools: project
                    .tools
                    .into_iter()
                    .filter(|tool| visibility.includes(tool.headless))
                    .collect(),
                mode: core.config.mode.clone(),
                reasoning_effort: core.config.reasoning_effort.clone(),
                fast_mode: fast_mode.unwrap_or(core.config.settings.fast_mode),
                session_id,
            }
        }
    };
    smelt_core::lua::ask::send(frontend.core(), context, request)
}
