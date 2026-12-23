use crate::McpManager;
use futures_util::future::BoxFuture;
use protocol::{ToolExecutionMode, ToolOutcome};
use serde_json::Value;
use smelt_kernel::{ToolCall, Tools};
use smelt_llm::{FunctionSchema, ToolDefinition};
use std::sync::Arc;

/// The tools of the MCP servers smelt connects to.
pub struct McpTools {
    manager: Arc<McpManager>,
}

impl McpTools {
    /// The tools `manager`'s servers offer. Nothing is cached: every access
    /// asks the manager, so a `/reload` that changes servers shows at once.
    pub fn new(manager: Arc<McpManager>) -> Self {
        Self { manager }
    }
}

impl Tools for McpTools {
    fn definitions(&self) -> Vec<ToolDefinition> {
        self.manager
            .tool_defs()
            .into_iter()
            .map(|d| {
                ToolDefinition::new(FunctionSchema {
                    name: d.qualified_name(),
                    description: d.description.clone(),
                    parameters: d.input_schema.clone(),
                })
            })
            .collect()
    }

    fn execution(&self, name: &str) -> Option<ToolExecutionMode> {
        self.manager
            .tool(name)
            .map(|_| ToolExecutionMode::Concurrent)
    }

    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, smelt_kernel::ToolResult> {
        Box::pin(async move {
            let args =
                serde_json::to_value(&call.args).unwrap_or(Value::Object(Default::default()));
            match self.manager.call(&call.name, args).await {
                Ok(output) => ToolOutcome {
                    attachments: output.attachments,
                    ..ToolOutcome::ok(output.text)
                },
                Err(error) => ToolOutcome::error(error),
            }
            .into()
        })
    }
}
