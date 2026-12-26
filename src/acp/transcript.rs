//! Turns the entries of a session's transcript into ACP updates.

use engine::acp::schema::ToolKind;
use protocol::feed::{Entry, Mirror};
use serde_json::{json, Map, Value};
use smelt_control::feed::EntryChange;
use std::collections::{HashMap, HashSet, VecDeque};

/// What the editor heard of a transcript. ACP only adds text, so each entry is
/// sent as it grows.
#[derive(Default)]
pub struct Told {
    /// The text of each known entry.
    texts: HashMap<u64, String>,
    /// The status of each known tool call.
    calls: HashMap<u64, &'static str>,
    /// What the editor calls the last tool call of each ID. Some models use an
    /// ID again.
    names: HashMap<String, String>,
    /// How many entries the transcript had, and the last one.
    records: u64,
    last: Option<u64>,
    /// The kind of the text sent last, which the next entry of that kind
    /// continues as a new paragraph.
    open: Option<&'static str>,
    /// Prompts that the editor shows itself.
    prompts: VecDeque<String>,
}

/// What one entry says.
enum Said<'a> {
    Text(&'static str, String),
    Call(Call<'a>),
    /// Nothing an editor shows.
    Nothing,
}

struct Call<'a> {
    id: String,
    name: &'a str,
    args: Value,
    status: &'static str,
    output: &'a str,
}

const USER: &str = "user_message_chunk";
const AGENT: &str = "agent_message_chunk";
const THOUGHT: &str = "agent_thought_chunk";

fn said(entry: &Entry) -> Said<'_> {
    let block = &entry.block;
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    match entry.kind.as_str() {
        "user" => Said::Text(USER, text(&block["User"]["text"])),
        "assistant" => Said::Text(AGENT, text(&block["Text"]["content"])),
        "code" => Said::Text(AGENT, text(&block["CodeLine"]["content"])),
        "thinking" => {
            let thought = &block["Thinking"];
            let title = thought["title"]
                .as_str()
                .map(|title| format!("{title}\n\n"));
            let title = title.unwrap_or_default();
            Said::Text(THOUGHT, title + &text(&thought["content"]))
        }
        "tool" => {
            let call = &block["ToolCall"];
            let (Some(id), Some(name)) = (call["call_id"].as_str(), call["name"].as_str()) else {
                return Said::Nothing;
            };
            let state = entry.tool.as_ref().unwrap_or(&Value::Null);
            Said::Call(Call {
                id: id.to_owned(),
                name,
                args: call["args"].clone(),
                status: match state["status"].as_str() {
                    Some("Ok") => "completed",
                    Some("Err" | "Denied") => "failed",
                    Some("Confirm") => "pending",
                    _ => "in_progress",
                },
                output: state["output"]["content"].as_str().unwrap_or_default(),
            })
        }
        "exec" => Said::Call(Call {
            id: format!("exec-{}", entry.id),
            name: "bash",
            args: json!({"command": block["Exec"]["command"]}),
            status: if entry.streaming {
                "in_progress"
            } else {
                "completed"
            },
            output: block["Exec"]["output"].as_str().unwrap_or_default(),
        }),
        _ => Said::Nothing,
    }
}

impl Told {
    /// The editor shows `prompt` itself.
    pub fn sent(&mut self, prompt: String) {
        self.prompts.push_back(prompt);
    }

    /// Take what `mirror` holds as known.
    pub fn know(&mut self, mirror: &Mirror) {
        self.know_until(mirror, u64::MAX);
        self.count(mirror);
    }

    /// `mirror` starts over, maybe from another process of the session, whose
    /// entries have other IDs. Their order is the same.
    pub fn match_up(&mut self, mirror: &Mirror) {
        let last = self.last.and_then(|last| self.texts.remove(&last));
        let running = self.calls.values().any(|status| !settled(status));
        self.texts.clear();
        self.calls.clear();
        self.know_until(mirror, self.records);
        let index = self.records.checked_sub(mirror.earlier() + 1);
        let entry = index.and_then(|index| saved(mirror).nth(index as usize));
        if let (Some(entry), Some(last)) = (entry, last) {
            self.texts.insert(entry.id, last);
        }
        if running {
            // The calls of the last step ended meanwhile, or will.
            let known: Vec<_> = saved(mirror).collect();
            let calls = known.iter().rev().take_while(|entry| entry.kind == "tool");
            for entry in calls {
                if let Some(status) = self.calls.get_mut(&entry.id) {
                    *status = "in_progress";
                }
            }
        }
    }

    fn know_until(&mut self, mirror: &Mirror, records: u64) {
        let known = records.saturating_sub(mirror.earlier());
        let known = usize::try_from(known).unwrap_or(usize::MAX);
        for entry in saved(mirror).take(known) {
            match said(entry) {
                Said::Text(_, text) => {
                    self.texts.insert(entry.id, text);
                }
                Said::Call(call) => {
                    self.calls.insert(entry.id, call.status);
                    self.names.entry(call.id.clone()).or_insert(call.id);
                }
                Said::Nothing => {}
            }
        }
    }

    fn count(&mut self, mirror: &Mirror) {
        self.records = mirror.earlier() + saved(mirror).count() as u64;
        self.last = saved(mirror).last().map(|entry| entry.id);
    }

    /// The ACP updates that bring the editor to what `mirror` holds. Only the
    /// entries in `changed` are news, or all of them without it.
    pub fn news(&mut self, mirror: &Mirror, changed: Option<&HashSet<u64>>) -> Vec<Value> {
        let mut updates = Vec::new();
        for entry in saved(mirror) {
            if changed.is_some_and(|changed| !changed.contains(&entry.id)) {
                continue;
            }
            match said(entry) {
                Said::Text(kind, text) => updates.extend(self.text(entry.id, kind, text)),
                Said::Call(call) => updates.extend(self.call(entry.id, &call)),
                Said::Nothing => {}
            }
        }
        self.count(mirror);
        updates
    }

    fn text(&mut self, id: u64, kind: &'static str, text: String) -> Option<Value> {
        let known = self.texts.get(&id);
        if known.is_none() && kind == USER && self.prompts.front() == Some(&text) {
            self.prompts.pop_front();
            self.texts.insert(id, text);
            self.open = None;
            return None;
        }
        // Text that became something else cannot be taken back.
        let added = text.strip_prefix(known.map_or("", String::as_str))?;
        if added.is_empty() {
            return None;
        }
        let paragraph = known.is_none() && self.open == Some(kind);
        let added = if paragraph {
            format!("\n\n{added}")
        } else {
            added.to_owned()
        };
        self.open = Some(kind);
        self.texts.insert(id, text);
        let content = json!({"type": "text", "text": added});
        Some(json!({"sessionUpdate": kind, "content": content}))
    }

    /// What the editor calls the last tool call `id`.
    pub fn name<'a>(&'a self, id: &'a str) -> &'a str {
        self.names.get(id).map_or(id, String::as_str)
    }

    fn call(&mut self, entry: u64, call: &Call) -> Option<Value> {
        let known = self.calls.insert(entry, call.status);
        if known == Some(call.status) {
            return None;
        }
        self.open = None;
        if known.is_none() {
            let name = match self.names.contains_key(&call.id) {
                true => format!("{}-{entry}", call.id),
                false => call.id.clone(),
            };
            self.names.insert(call.id.clone(), name);
        }
        let name = self.name(&call.id);
        let mut update = if known.is_none() {
            let mut update = describe(name, call.name, &call.args);
            update.insert("sessionUpdate".into(), "tool_call".into());
            update
        } else {
            let mut update = Map::new();
            update.insert("sessionUpdate".into(), "tool_call_update".into());
            update.insert("toolCallId".into(), name.into());
            update
        };
        update.insert("status".into(), call.status.into());
        if settled(call.status) {
            update.insert("content".into(), text_content(call.output));
        }
        Some(update.into())
    }
}

fn settled(status: &str) -> bool {
    matches!(status, "completed" | "failed")
}

fn saved(mirror: &Mirror) -> impl Iterator<Item = &Entry> {
    mirror.entries().iter().filter(|entry| entry.saved)
}

/// The entry that `change` is about.
pub fn changed(change: &EntryChange) -> u64 {
    match change {
        EntryChange::Insert { entry, .. } | EntryChange::Put { entry } => entry.id,
        EntryChange::Remove { id }
        | EntryChange::Append { id, .. }
        | EntryChange::Streaming { id, .. } => *id,
    }
}

/// The fields of a `tool_call` that say what it does.
pub fn describe(id: &str, tool: &str, args: &Value) -> Map<String, Value> {
    let mut call = Map::new();
    call.insert("toolCallId".into(), id.into());
    call.insert("title".into(), title(tool, args).into());
    call.insert("kind".into(), json!(kind(tool)));
    call.insert("rawInput".into(), args.clone());
    let path = ["file_path", "path"]
        .iter()
        .find_map(|key| args[*key].as_str());
    if let Some(path) = path {
        call.insert("locations".into(), json!([{"path": path}]));
    }
    call
}

/// How the editor groups the tool.
fn kind(tool: &str) -> ToolKind {
    match tool {
        "read_file" => ToolKind::Read,
        "write_file" | "edit_file" | "edit_notebook" => ToolKind::Edit,
        "grep" | "glob" => ToolKind::Search,
        "bash" => ToolKind::Execute,
        "web_fetch" | "web_search" => ToolKind::Fetch,
        _ => ToolKind::Other,
    }
}

/// The tool, and the argument that says most about the call.
fn title(tool: &str, args: &Value) -> String {
    let telling = [
        "command",
        "file_path",
        "path",
        "pattern",
        "url",
        "query",
        "description",
    ];
    let detail = telling.iter().find_map(|key| args[*key].as_str());
    match detail.and_then(|detail| detail.lines().next()) {
        Some(detail) => format!("{tool}: {detail}"),
        None => tool.to_owned(),
    }
}

pub fn text_content(text: &str) -> Value {
    if text.is_empty() {
        return json!([]);
    }
    json!([{"type": "content", "content": {"type": "text", "text": text}}])
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::feed::{Cursor, TranscriptUpdate, Update};

    fn paragraph(id: u64, text: &str) -> Entry {
        Entry {
            id,
            kind: "assistant".into(),
            streaming: false,
            saved: true,
            history: None,
            waiting: false,
            block: json!({"Text": {"content": text}}),
            tool: None,
        }
    }

    fn mirror(entries: &[Entry]) -> Mirror {
        let mut after = None;
        let changes = entries.iter().map(|entry| EntryChange::Insert {
            after: after.replace(entry.id),
            entry: entry.clone(),
        });
        let changes = changes.collect();
        let mut mirror = Mirror::default();
        let update = Update {
            cursor: Cursor("1".into()),
            reset: true,
            transcript: Some(TranscriptUpdate {
                records: entries.len() as u64,
                changes,
            }),
            ..Update::default()
        };
        mirror.apply(update).unwrap();
        mirror
    }

    fn text(updates: &[Value]) -> String {
        let text = updates.iter().map(|update| &update["content"]["text"]);
        text.filter_map(Value::as_str).collect()
    }

    #[test]
    fn a_session_that_comes_back_with_other_ids_repeats_nothing() {
        let mut told = Told::default();
        let before = mirror(&[paragraph(4, "one"), paragraph(7, "tw")]);
        assert_eq!(text(&told.news(&before, None)), "one\n\ntw");

        let after = mirror(&[
            paragraph(0, "one"),
            paragraph(1, "two"),
            paragraph(2, "three"),
        ]);
        told.match_up(&after);
        assert_eq!(text(&told.news(&after, None)), "o\n\nthree");
    }
}
