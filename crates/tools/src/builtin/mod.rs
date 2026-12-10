//! The built-in tools.

mod edit_file;
mod glob;
mod grep;
mod read_file;
mod write_file;

pub use edit_file::EditFile;
pub use glob::Glob;
pub use grep::Grep;
pub use read_file::ReadFile;
pub use write_file::WriteFile;

use crate::Tool;
use std::sync::Arc;

/// Every built-in tool.
pub fn all() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ReadFile),
        Arc::new(WriteFile),
        Arc::new(EditFile),
        Arc::new(Glob),
        Arc::new(Grep),
    ]
}

/// The built-in tool `name`.
pub fn get(name: &str) -> Option<Arc<dyn Tool>> {
    all().into_iter().find(|tool| tool.name() == name)
}

/// A result counting `value` items of `unit`, for the transcript.
fn display_count(value: usize, unit: &str) -> serde_json::Value {
    serde_json::json!({ "display_count": { "value": value, "unit": unit } })
}

#[cfg(test)]
mod tests;
