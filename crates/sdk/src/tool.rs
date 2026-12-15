//! Typed adapters for the kernel's Tools trait. No built-in tools required.
use crate::{
    BoxFuture, FunctionSchema, ToolCall, ToolDefinition, ToolExecutionMode, ToolOutcome,
    ToolResult, Tools,
};
mod schema;
pub use schema::ToolSchemaError;
use schemars::JsonSchema;
use serde::{de::DeserializeOwned, Serialize};
use std::{fmt::Display, future::Future, sync::Arc};

type Handler = dyn Fn(&ToolCall) -> BoxFuture<'static, ToolResult> + Send + Sync;

/// A typed handler for an object argument. Successful results become JSON;
/// errors are shown to the model. Capture application state in a closure.
/// Use `#[serde(deny_unknown_fields)]` for strict field checking.
#[derive(Clone)]
pub struct Tool {
    definition: ToolDefinition,
    mode: ToolExecutionMode,
    terminal: bool,
    handler: Arc<Handler>,
}

impl Tool {
    /// Build a handler for `(args, context)`. Use `context.cancel` for child work.
    /// Arguments must have an object schema or be a union of objects. For a
    /// tagged enum, the model sees the shared required fields and optional
    /// variant fields. Serde checks the chosen variant before the handler runs.
    pub fn new<A, R, E, F, Fut>(
        name: &str,
        description: &str,
        handler: F,
    ) -> Result<Self, ToolSchemaError>
    where
        A: DeserializeOwned + JsonSchema,
        R: Serialize,
        E: Display,
        F: Fn(A, crate::TurnContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R, E>> + Send + 'static,
    {
        let parameters = schema::parameters::<A>()?;
        let definition = ToolDefinition::new(FunctionSchema {
            name: name.into(),
            description: description.into(),
            parameters,
        });
        let handler: Arc<Handler> = Arc::new(move |call| {
            let args = serde::de::value::MapDeserializer::<_, serde_json::Error>::new(
                call.args.iter().map(|(name, value)| (name.as_str(), value)),
            );
            let future = A::deserialize(args).map(|args| handler(args, call.context.clone()));
            Box::pin(async move {
                let future = match future {
                    Ok(future) => future,
                    Err(error) => {
                        return ToolOutcome::error(format!("invalid arguments: {error}")).into()
                    }
                };
                let result = future
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|value| serde_json::to_value(value).map_err(|e| e.to_string()));
                match result {
                    Err(error) => ToolOutcome::error(error).into(),
                    Ok(value) => ToolResult::Json(value),
                }
            })
        });
        Ok(Self {
            definition,
            mode: ToolExecutionMode::Sequential,
            terminal: false,
            handler,
        })
    }

    /// Like [`Tool::new`], but runs inline. Use only for short, non-blocking work.
    pub fn sync<A, R, E, F>(
        name: &str,
        description: &str,
        handler: F,
    ) -> Result<Self, ToolSchemaError>
    where
        A: DeserializeOwned + JsonSchema,
        R: Serialize + Send + 'static,
        E: Display + Send + 'static,
        F: Fn(A, crate::TurnContext) -> Result<R, E> + Send + Sync + 'static,
    {
        Self::new(name, description, move |args, context| {
            std::future::ready(handler(args, context))
        })
    }

    /// Require a standalone call. `Ok` finishes the turn; `Err` allows repair.
    pub fn terminal(mut self) -> Self {
        self.terminal = true;
        self
    }

    pub fn concurrent(mut self) -> Self {
        self.mode = ToolExecutionMode::Concurrent;
        self
    }
}

impl Tools for Tool {
    fn definitions(&self) -> Vec<ToolDefinition> {
        vec![self.definition.clone()]
    }
    fn execution(&self, name: &str) -> Option<ToolExecutionMode> {
        (self.definition.function.name == name).then_some(self.mode)
    }
    fn is_terminal(&self, name: &str) -> bool {
        self.terminal && self.definition.function.name == name
    }
    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolResult> {
        if self.execution(&call.name).is_some() {
            (self.handler)(call)
        } else {
            smelt_kernel::NoTools.call(call)
        }
    }
}
