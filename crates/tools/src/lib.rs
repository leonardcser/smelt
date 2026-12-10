//! The tools a coding agent works with: files, search, shell commands,
//! notebooks and the web.

pub mod fs;
pub mod grep;
pub mod html;
pub mod http;
pub mod notebook;
pub mod output_limit;
pub mod path_display;
pub mod process;

use serde_json::Value;
use std::collections::HashMap;

/// The string argument `key` of a tool call, or `""`.
pub fn str_arg(args: &HashMap<String, Value>, key: &str) -> String {
    args.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}
