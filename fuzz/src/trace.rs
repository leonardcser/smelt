//! Stable event comparisons across simulator runs.

use serde_json::Value;
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct TraceIds(HashMap<(&'static str, u64), usize>);

impl TraceIds {
    fn number(&mut self, kind: &'static str, id: u64) -> usize {
        let next = self.0.len();
        *self.0.entry((kind, id)).or_insert(next)
    }

    pub fn normalize(&mut self, event: &mut Value) {
        // Map iteration order must not affect the assignment of IDs.
        event.sort_all_objects();
        self.visit(event);
    }

    fn visit(&mut self, value: &mut Value) {
        match value {
            Value::Object(map) => {
                for (key, value) in map {
                    match (key.as_str(), value.as_u64()) {
                        ("request_id", Some(id)) => *value = self.number("request", id).into(),
                        ("invocation_id", Some(id)) => {
                            *value = self.number("invocation", id).into()
                        }
                        ("arguments", _) => {
                            // History stores the tool map as JSON text.
                            if let Some(mut args) = value
                                .as_str()
                                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                            {
                                args.sort_all_objects();
                                *value = Value::String(args.to_string());
                            }
                        }
                        _ => self.visit(value),
                    }
                }
            }
            Value::Array(values) => values.iter_mut().for_each(|v| self.visit(v)),
            Value::String(text) => {
                if let Some(id) = text
                    .strip_prefix("smelt-mcp-")
                    .and_then(|id| id.parse().ok())
                {
                    *text = format!("smelt-mcp-#{}", self.number("smelt-mcp", id));
                }
            }
            _ => {}
        }
    }
}
