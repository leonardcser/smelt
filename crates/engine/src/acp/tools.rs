//! How smelt shows and judges the tool calls an ACP agent runs itself.
//!
//! ACP describes a call by its kind, a human-readable title, the files it
//! touches and, optionally, the agent's raw input. The raw input's shape is
//! the agent's own, so policy reads the kind and the locations: a call is
//! checked as the smelt tool of the same capability on the paths it names.

use crate::native::CheckedAs;
use agent_client_protocol_schema::v1 as acp;
use protocol::Access;
use serde_json::{json, Value};
use std::collections::HashMap;

/// A tool call as smelt knows it, merged from the agent's updates.
#[derive(Debug, Clone)]
pub(super) struct Call {
    pub kind: acp::ToolKind,
    pub title: String,
    pub paths: Vec<String>,
    pub raw_input: Option<Value>,
}

impl Call {
    pub(super) fn new(call: &acp::ToolCall) -> Self {
        Self {
            kind: call.kind,
            title: call.title.clone(),
            paths: paths(&call.locations),
            raw_input: call.raw_input.clone(),
        }
    }

    /// Takes in what an update changed.
    pub(super) fn update(&mut self, fields: &acp::ToolCallUpdateFields) {
        if let Some(kind) = fields.kind {
            self.kind = kind;
        }
        if let Some(title) = &fields.title {
            self.title.clone_from(title);
        }
        if let Some(locations) = &fields.locations {
            self.paths = paths(locations);
        }
        if fields.raw_input.is_some() {
            self.raw_input.clone_from(&fields.raw_input);
        }
    }

    /// The call from the fields of a permission request, which may be all
    /// smelt hears of it.
    pub(super) fn from_update(fields: &acp::ToolCallUpdateFields) -> Self {
        let mut call = Self {
            kind: acp::ToolKind::Other,
            title: String::new(),
            paths: Vec::new(),
            raw_input: None,
        };
        call.update(fields);
        call
    }

    /// The name the call shows under, in the agent provider's namespace.
    pub(super) fn name(&self) -> &'static str {
        kind_name(self.kind)
    }

    /// The arguments the transcript shows: the title, which describes the
    /// call, and the agent's raw input.
    pub(super) fn args(&self) -> HashMap<String, Value> {
        let mut args: HashMap<String, Value> = match &self.raw_input {
            Some(Value::Object(input)) => input.clone().into_iter().collect(),
            Some(input) if !input.is_null() => HashMap::from([("input".into(), input.clone())]),
            _ => HashMap::new(),
        };
        args.insert("title".into(), json!(self.title));
        args
    }

    /// The smelt tool whose rules decide the call, with its arguments, and
    /// the access the call needs.
    pub(super) fn policy(&self) -> (Option<CheckedAs>, Option<Access>) {
        let path = self.paths.first().cloned();
        let on_path = |tool: &str, key: &str| {
            path.clone().map(|path| {
                (
                    tool.to_owned(),
                    HashMap::from([(key.to_owned(), json!(path))]),
                )
            })
        };
        match self.kind {
            acp::ToolKind::Read => (on_path("read_file", "file_path"), Some(Access::Read)),
            acp::ToolKind::Edit | acp::ToolKind::Delete | acp::ToolKind::Move => {
                (on_path("write_file", "file_path"), Some(Access::Write))
            }
            acp::ToolKind::Search => (on_path("grep", "path"), Some(Access::Read)),
            // The agent runs the command outside smelt's sandbox.
            acp::ToolKind::Execute => (
                Some((
                    "bash".into(),
                    HashMap::from([("command".into(), json!(self.command()))]),
                )),
                Some(Access::Full),
            ),
            acp::ToolKind::Fetch => (
                self.input_str("url").map(|url| {
                    (
                        "web_fetch".into(),
                        HashMap::from([("url".into(), json!(url))]),
                    )
                }),
                Some(Access::Read),
            ),
            acp::ToolKind::Think | acp::ToolKind::SwitchMode => (None, Some(Access::Read)),
            _ => (None, None),
        }
    }

    /// The command an execute call runs, as well as the agent says it.
    fn command(&self) -> String {
        match self.raw_input.as_ref().map(|input| &input["command"]) {
            Some(Value::String(command)) => command.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .map(|part| {
                    part.as_str()
                        .map_or_else(|| part.to_string(), str::to_owned)
                })
                .collect::<Vec<_>>()
                .join(" "),
            _ => self.title.clone(),
        }
    }

    fn input_str(&self, key: &str) -> Option<String> {
        self.raw_input.as_ref()?[key].as_str().map(str::to_owned)
    }
}

/// The name calls of `kind` show under.
pub(super) fn kind_name(kind: acp::ToolKind) -> &'static str {
    match kind {
        acp::ToolKind::Read => "read",
        acp::ToolKind::Edit => "edit",
        acp::ToolKind::Delete => "delete",
        acp::ToolKind::Move => "move",
        acp::ToolKind::Search => "search",
        acp::ToolKind::Execute => "execute",
        acp::ToolKind::Think => "think",
        acp::ToolKind::Fetch => "fetch",
        acp::ToolKind::SwitchMode => "switch_mode",
        _ => "other",
    }
}

fn paths(locations: &[acp::ToolCallLocation]) -> Vec<String> {
    locations
        .iter()
        .map(|location| location.path.to_string_lossy().into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(kind: acp::ToolKind, raw_input: Value, paths: &[&str]) -> Call {
        Call {
            kind,
            title: "title".into(),
            paths: paths.iter().map(|path| (*path).to_owned()).collect(),
            raw_input: Some(raw_input),
        }
    }

    #[test]
    fn calls_are_checked_as_the_smelt_tool_of_their_kind_on_their_paths() {
        let (checked, access) = call(acp::ToolKind::Edit, json!({}), &["/w/a.rs"]).policy();
        assert_eq!(
            checked,
            Some((
                "write_file".into(),
                HashMap::from([("file_path".into(), json!("/w/a.rs"))])
            ))
        );
        assert_eq!(access, Some(Access::Write));

        let (checked, access) = call(
            acp::ToolKind::Execute,
            json!({"command": ["ls", "-la"]}),
            &[],
        )
        .policy();
        assert_eq!(
            checked,
            Some((
                "bash".into(),
                HashMap::from([("command".into(), json!("ls -la"))])
            ))
        );
        assert_eq!(access, Some(Access::Full));
    }

    #[test]
    fn calls_without_a_path_or_kind_fall_back_to_their_own_access() {
        assert_eq!(
            call(acp::ToolKind::Read, json!({}), &[]).policy(),
            (None, Some(Access::Read))
        );
        assert_eq!(
            call(acp::ToolKind::Other, json!({}), &[]).policy(),
            (None, None)
        );
    }
}
