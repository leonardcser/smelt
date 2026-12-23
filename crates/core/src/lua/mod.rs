//! Lua runtime types for `smelt-core`.

pub mod api;
pub mod ask;
pub mod carried_state;
pub mod checkpoint;
pub mod children;
pub mod command_line;
mod control;
pub mod doc;
pub mod event_stream;
pub mod hooks;
pub mod keymaps;
mod load_error;
pub mod lua_type;
pub mod module;
pub mod options;
mod permission;
pub mod reg;
pub mod runtime;
mod shared;
mod signals;
mod task;
pub mod value;
pub mod watchers;

/// Maximum scheduled commands awaiting a frontend's next Lua pump.
pub const MAX_PENDING_LUA_COMMANDS: usize = 256;

pub use control::require_local;
pub use permission::PermissionContext;
pub use reg::LuaReg;

pub use command_line::{CommandArgs, CommandSpec, FlagKind, FlagSpec, FlagValue, Operand};
pub use hooks::HookRegistry;
pub use runtime::{
    args_summary, ensure_builtins_extracted, init_lua_path, load_bootstrap_chunks, GenerationLoad,
    Invocation, LoadSource, LuaLoadFailureLocation, LuaRuntime, PermissionCheck, PermissionTarget,
    ToolVisibility, OPTIONAL_PLUGINS,
};
pub use shared::{
    AskCallbacks, CommandBusyBehavior, Hooks, LaunchInputs, LuaResumeSink, LuaShared, LuaWorkGuard,
    Phase, RegisteredCommand, RegisteredWinRenderer, SessionServices, ToolHandles,
    TranscriptGroupBucket, TranscriptGroupFieldMatch, TranscriptGroupSelector, TranscriptGroupSpec,
    Wakeup, LUA_BUF_ID_BASE, LUA_WORK_BATCH, MAX_LUA_WORK_PER_PUMP,
};
pub(crate) use task::step_task_owned;
pub use task::{
    controlled, current_command_queue_target, current_command_sent_at_ms, current_task_cancel,
    current_task_scope, current_tool_invocation, with_control, with_task_cancel, with_task_scope,
    CommandReply, LuaTaskRuntime, TaskCompletion, TaskDriveOutput, TaskEvent, TaskScope, ToolEnv,
    ToolEvaluationRequest, ToolInvocationContext,
};

/// Identifiers carried together through one plugin tool execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolCallIds<'a> {
    pub invocation_id: protocol::InvocationId,
    pub request_id: u64,
    pub call_id: &'a str,
}

/// Outcome of invoking a plugin tool handler.
pub enum ToolExecResult {
    /// Handler returned synchronously; forward content to the engine immediately.
    Immediate(protocol::ToolOutcome),
    /// Handler yielded; result arrives later via `drive_tasks() -> TaskDriveOutput::ToolComplete`.
    Pending,
}

pub(crate) fn tool_result_from_lua_table(
    lua: &mlua::Lua,
    result: &mlua::Table,
) -> mlua::Result<protocol::ToolOutcome> {
    let content = result.get("content").unwrap_or_default();
    let is_error = result.get("is_error").unwrap_or(false);
    let mut display_content = tool_display_content_from_lua(result)?;
    let metadata_value = result
        .get::<mlua::Value>("metadata")
        .unwrap_or(mlua::Value::Nil);
    let metadata = tool_metadata_from_lua(lua, &metadata_value, &mut display_content)?;
    protocol::validate_tool_display_content(&display_content).map_err(mlua::Error::external)?;
    let attachments = tool_attachments_from_lua(result)?;
    Ok(protocol::ToolOutcome {
        content,
        is_error,
        metadata,
        display_content,
        attachments,
    })
}

fn tool_display_content_from_lua(
    result: &mlua::Table,
) -> mlua::Result<Vec<protocol::ToolDisplayContent>> {
    let Some(fields) = result.get::<Option<mlua::Table>>("display_content")? else {
        return Ok(Vec::new());
    };
    let mut display_content = Vec::new();
    for pair in fields.pairs::<mlua::Value, mlua::Value>() {
        if display_content.len() >= protocol::TOOL_DISPLAY_CONTENT_MAX_FIELDS {
            return Err(mlua::Error::external(
                protocol::ToolResultValidationError::TooManyDisplayFields,
            ));
        }
        let (name, content) = pair?;
        let mlua::Value::String(name) = name else {
            return Err(mlua::Error::external(
                "tool display content field names must be strings",
            ));
        };
        let mlua::Value::String(content) = content else {
            return Err(mlua::Error::external(
                "tool display content field values must be strings",
            ));
        };
        display_content.push(protocol::ToolDisplayContent::new(
            name.to_string_lossy(),
            content.to_string_lossy(),
        ));
    }
    display_content.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    protocol::validate_tool_display_content(&display_content).map_err(mlua::Error::external)?;
    Ok(display_content)
}

fn tool_metadata_from_lua(
    lua: &mlua::Lua,
    value: &mlua::Value,
    display_content: &mut Vec<protocol::ToolDisplayContent>,
) -> mlua::Result<Option<serde_json::Value>> {
    if matches!(value, mlua::Value::Nil) {
        return Ok(None);
    }
    let mlua::Value::Table(table) = value else {
        let metadata = value::tool_metadata(lua, value, &[]).map_err(mlua::Error::external)?;
        return Ok(Some(metadata));
    };

    let mut ignored_keys = Vec::with_capacity(protocol::TOOL_DISPLAY_METADATA_FIELDS.len());
    for name in protocol::TOOL_DISPLAY_METADATA_FIELDS {
        let value = table
            .raw_get::<mlua::Value>(name)
            .unwrap_or(mlua::Value::Nil);
        let mlua::Value::String(content) = value else {
            continue;
        };
        ignored_keys.push(name);
        if display_content.iter().any(|field| field.name == name) {
            continue;
        }
        display_content.push(protocol::ToolDisplayContent::new(
            name,
            content.to_string_lossy(),
        ));
    }

    let metadata =
        value::tool_metadata(lua, value, &ignored_keys).map_err(mlua::Error::external)?;
    Ok(Some(metadata))
}

/// The `attachments` of a tool result: a list of
/// `{ modality, mime, data_url, label? }` tables.
fn tool_attachments_from_lua(result: &mlua::Table) -> mlua::Result<Vec<protocol::ToolAttachment>> {
    let Some(list) = result.get::<Option<mlua::Table>>("attachments")? else {
        return Ok(Vec::new());
    };
    list.sequence_values::<mlua::Table>()
        .map(|attachment| {
            let attachment = attachment?;
            let modality = attachment.get::<String>("modality")?;
            let modality = protocol::ToolAttachmentModality::parse(&modality).ok_or_else(|| {
                mlua::Error::external(format!(
                    "tool attachment has unsupported modality `{modality}`"
                ))
            })?;
            protocol::ToolAttachment::new(
                modality,
                attachment.get::<String>("mime")?,
                attachment.get::<String>("data_url")?,
                attachment.get::<Option<String>>("label")?,
            )
            .map_err(mlua::Error::external)
        })
        .collect()
}

use mlua::prelude::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Session-scoped counters of `LuaHandle` lifecycle events. The pair is a
/// **drop-counter ledger**: every `from_func` increments `created`, every
/// `Drop` increments `dropped`. The difference is the net live count of
/// registry-backed callables.
///
/// The ledger is shared by every Lua generation in one session, keeping the
/// fuzz harness leak oracle isolated from other sessions running in parallel.
#[derive(Default)]
pub(crate) struct LuaHandleLedger {
    created: AtomicU64,
    dropped: AtomicU64,
}

impl LuaHandleLedger {
    fn live(&self) -> u64 {
        self.created
            .load(Ordering::Relaxed)
            .saturating_sub(self.dropped.load(Ordering::Relaxed))
    }
}

/// A Lua callable parked in the registry so it survives GC.
pub struct LuaHandle {
    pub key: mlua::RegistryKey,
    ledger: Arc<LuaHandleLedger>,
}

impl LuaHandle {
    pub fn from_func(lua: &Lua, func: mlua::Function) -> LuaResult<Self> {
        Self::new(lua, control::capture(lua, func)?)
    }

    /// Keep `value` alive in the registry for as long as the handle lives.
    pub fn new(lua: &Lua, value: impl mlua::IntoLua) -> LuaResult<Self> {
        let key = lua.create_registry_value(value)?;
        let ledger = lua
            .app_data_ref::<Arc<LuaHandleLedger>>()
            .map(|ledger| Arc::clone(&ledger))
            .unwrap_or_else(|| {
                let ledger = Arc::new(LuaHandleLedger::default());
                lua.set_app_data(Arc::clone(&ledger));
                ledger
            });
        ledger.created.fetch_add(1, Ordering::Relaxed);
        Ok(Self { key, ledger })
    }
}

impl Drop for LuaHandle {
    fn drop(&mut self) {
        self.ledger.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

/// Serialize a value for Lua-facing views, mapping JSON nulls to nil.
/// Use [`serde_to_lua_preserving_nulls`] for protocol data that must round-trip.
pub fn serde_to_lua<T: serde::Serialize>(lua: &Lua, value: &T) -> LuaResult<mlua::Value> {
    let json = serde_json::to_value(value).map_err(mlua::Error::external)?;
    value::from_json(lua, &json)
}

/// JSON built off the main thread, for host work whose result Lua receives
/// with nulls as nil.
pub struct LuaJson(serde_json::Value);

impl LuaJson {
    pub fn new(value: impl serde::Serialize) -> Result<Self, String> {
        serde_json::to_value(value)
            .map(Self)
            .map_err(|error| error.to_string())
    }
}

impl IntoLua for LuaJson {
    fn into_lua(self, lua: &Lua) -> LuaResult<mlua::Value> {
        value::from_json(lua, &self.0)
    }
}

/// Serialize protocol data without dropping JSON null fields or array entries.
/// Nulls use mlua's non-nil sentinel so opaque provider payloads round-trip
/// through Lua tables; ordinary Lua-facing APIs can use [`serde_to_lua`].
pub fn serde_to_lua_preserving_nulls<T: serde::Serialize>(
    lua: &Lua,
    value: &T,
) -> LuaResult<mlua::Value> {
    let json = serde_json::to_value(value).map_err(mlua::Error::external)?;
    value::from_json_preserving_nulls(lua, &json)
}

/// Deserialize a Lua value into a `DeserializeOwned` Rust type via JSON.
/// Inverse of [`serde_to_lua_preserving_nulls`]. Returns `None` if the Lua value
/// can't be converted to JSON, or the JSON doesn't match the target shape. Callers treat `None` as "no
/// mutation" (the original payload stays in flight).
pub fn lua_to_serde<T: serde::de::DeserializeOwned>(lua: &Lua, value: &mlua::Value) -> Option<T> {
    serde_json::from_value(value::to_json(lua, value).ok()?).ok()
}

/// Project styled lines to Lua as a list of lines, each a list of
/// `smelt.Span` tables - the shape [`styled_lines_from_lua`] reads back.
pub(crate) fn styled_lines_to_lua(
    lua: &Lua,
    lines: &protocol::StyledLines,
) -> LuaResult<mlua::Table> {
    let out = lua.create_table_with_capacity(lines.0.len(), 0)?;
    for line in &lines.0 {
        out.raw_push(styled_line_to_lua(lua, line)?)?;
    }
    Ok(out)
}

/// Project one styled line to Lua as a list of `smelt.Span` tables.
pub(crate) fn styled_line_to_lua(
    lua: &Lua,
    spans: &[protocol::StyledSpan],
) -> LuaResult<mlua::Table> {
    let out = lua.create_table_with_capacity(spans.len(), 0)?;
    for span in spans {
        out.raw_push(styled_span_to_lua(lua, span)?)?;
    }
    Ok(out)
}

fn styled_span_to_lua(lua: &Lua, span: &protocol::StyledSpan) -> LuaResult<mlua::Table> {
    let out = lua.create_table_with_capacity(0, 2)?;
    out.set("text", span.text.as_str())?;
    if let Some(syntax) = &span.syntax {
        out.set("syntax", syntax.as_str())?;
    }
    if !span.style.is_empty() {
        out.set("style", span_style_to_lua(lua, &span.style)?)?;
    }
    if !span.selectable {
        out.set("selectable", false)?;
    }
    if span.title_suffix {
        out.set("title_suffix", true)?;
    }
    if let Some(image) = span.image {
        out.set("image", image)?;
    }
    Ok(out)
}

fn span_style_to_lua(lua: &Lua, style: &protocol::SpanStyle) -> LuaResult<mlua::Table> {
    let out = lua.create_table()?;
    for (key, value) in [
        ("hl_group", &style.hl_group),
        ("fg", &style.fg),
        ("bg", &style.bg),
    ] {
        if let Some(value) = value {
            out.set(key, value.as_str())?;
        }
    }
    for (key, value) in [
        ("bold", style.bold),
        ("dim", style.dim),
        ("italic", style.italic),
        ("underline", style.underline),
        ("crossedout", style.crossedout),
        ("reverse", style.reverse),
    ] {
        if value {
            out.set(key, true)?;
        }
    }
    Ok(out)
}

/// Decode a Lua line - a string or a list of `smelt.Span` tables - into
/// styled spans.
pub(crate) fn styled_line_from_lua(
    value: mlua::Value,
    label: &str,
) -> LuaResult<Vec<protocol::StyledSpan>> {
    match value {
        mlua::Value::Nil => Ok(Vec::new()),
        mlua::Value::String(s) => Ok(vec![protocol::StyledSpan {
            text: s.to_string_lossy(),
            ..Default::default()
        }]),
        mlua::Value::Table(line) => {
            let len = sequence_len(&line, label, "a line (list of spans)")?;
            let mut spans = Vec::with_capacity(len);
            for span in line.sequence_values::<mlua::Value>() {
                spans.push(styled_span_from_lua(span?, label)?);
            }
            Ok(spans)
        }
        other => Err(mlua::Error::external(format!(
            "{label}: expected a string or a list of spans, got {}",
            other.type_name()
        ))),
    }
}

/// Decode a Lua value into the styled-lines shape shared by tool summaries,
/// transcript blocks, and `smelt.layout.runs`: a string, or a list of lines.
pub(crate) fn styled_lines_from_lua(
    value: mlua::Value,
    label: &str,
) -> LuaResult<protocol::StyledLines> {
    use protocol::StyledLines;

    match value {
        mlua::Value::Nil => Ok(StyledLines::empty()),
        mlua::Value::String(s) => Ok(StyledLines::from_plain(s.to_string_lossy())),
        mlua::Value::Table(lines) => {
            let len = sequence_len(&lines, label, "a list of lines")?;
            let mut out = Vec::with_capacity(len);
            for line in lines.sequence_values::<mlua::Value>() {
                out.push(styled_line_from_lua(line?, label)?);
            }
            Ok(StyledLines(out))
        }
        other => Err(mlua::Error::external(format!(
            "{label}: expected a string or a list of lines, got {}",
            other.type_name()
        ))),
    }
}

/// The length of a pure sequence. A table with other keys (such as a lone
/// span where a list is expected) raises instead of reading as empty.
fn sequence_len(table: &mlua::Table, label: &str, expected: &str) -> LuaResult<usize> {
    let len = table.raw_len();
    for pair in table.pairs::<mlua::Value, mlua::Value>() {
        let (key, _) = pair?;
        if !matches!(key, mlua::Value::Integer(i) if i >= 1 && i as usize <= len) {
            return Err(mlua::Error::external(format!(
                "{label}: expected {expected}, got a table with key {key:?}"
            )));
        }
    }
    Ok(len)
}

fn styled_span_from_lua(span: mlua::Value, label: &str) -> LuaResult<protocol::StyledSpan> {
    let mlua::Value::Table(span) = span else {
        return Err(mlua::Error::external(format!(
            "{label}: expected a span table {{ text = ..., style? }}, got {}",
            span.type_name()
        )));
    };
    options::validate_keys(
        &span,
        &[
            "text",
            "style",
            "syntax",
            "selectable",
            "title_suffix",
            "image",
        ],
        &format!("{label} span"),
    )?;
    Ok(protocol::StyledSpan {
        text: span.get::<Option<String>>("text")?.unwrap_or_default(),
        syntax: span.get::<Option<String>>("syntax")?,
        style: span_style_from_lua(span.get("style")?, label)?,
        selectable: span.get::<Option<bool>>("selectable")?.unwrap_or(true),
        title_suffix: span.get::<Option<bool>>("title_suffix")?.unwrap_or(false),
        image: span.get("image")?,
    })
}

/// Decode a Lua `smelt.Style` - a theme group name or a style table - for
/// transcript content. Unknown keys raise. Colors must name theme groups:
/// transcript styles stay theme-relative so they follow theme changes.
pub(crate) fn span_style_from_lua(
    value: mlua::Value,
    label: &str,
) -> LuaResult<protocol::SpanStyle> {
    let table = match value {
        mlua::Value::Nil => return Ok(protocol::SpanStyle::default()),
        mlua::Value::String(name) => {
            return Ok(protocol::SpanStyle::group(name.to_str()?.to_string()))
        }
        mlua::Value::Table(table) => table,
        other => {
            return Err(mlua::Error::external(format!(
                "{label}: style: expected a theme group or a style table, got {}",
                other.type_name()
            )))
        }
    };
    let mut style = protocol::SpanStyle::default();
    for pair in table.pairs::<mlua::Value, mlua::Value>() {
        let (key, value) = pair?;
        let name = match &key {
            mlua::Value::String(name) => name.to_str()?.to_string(),
            _ => {
                return Err(mlua::Error::external(format!(
                    "{label}: style: unknown option {key:?}"
                )))
            }
        };
        let flag = match name.as_str() {
            "hl_group" => {
                let mlua::Value::String(group) = value else {
                    return Err(mlua::Error::external(format!(
                        "{label}: style.hl_group: expected string, got {}",
                        value.type_name()
                    )));
                };
                style.hl_group = Some(group.to_str()?.to_string());
                continue;
            }
            "fg" => {
                style.fg = Some(theme_color(value, label, "fg")?);
                continue;
            }
            "bg" => {
                style.bg = Some(theme_color(value, label, "bg")?);
                continue;
            }
            "bold" => &mut style.bold,
            "dim" => &mut style.dim,
            "italic" => &mut style.italic,
            "underline" => &mut style.underline,
            "crossedout" => &mut style.crossedout,
            "reverse" => &mut style.reverse,
            _ => {
                return Err(mlua::Error::external(format!(
                    "{label}: style: unknown option {key:?}"
                )))
            }
        };
        let mlua::Value::Boolean(value) = value else {
            return Err(mlua::Error::external(format!(
                "{label}: style.{name}: expected boolean, got {}",
                value.type_name()
            )));
        };
        *flag = value;
    }
    Ok(style)
}

/// A transcript color: the name of a theme group, which starts with an
/// uppercase letter (`Comment`, `SmeltAccent`).
fn theme_color(value: mlua::Value, label: &str, field: &str) -> LuaResult<String> {
    if let mlua::Value::String(name) = &value {
        let name = name.to_str()?;
        if name.starts_with(|c: char| c.is_ascii_uppercase()) {
            return Ok(name.to_string());
        }
        return Err(mlua::Error::external(format!(
            "{label}: style.{field}: transcript colors are theme group names such as \"Comment\", got '{}'; define a group with smelt.theme.set for other colors",
            &*name
        )));
    }
    Err(mlua::Error::external(format!(
        "{label}: style.{field}: transcript colors are theme group names such as \"Comment\", got {}; define a group with smelt.theme.set for other colors",
        value.type_name()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_json_round_trip_preserves_nulls_and_empty_containers() {
        let lua = Lua::new();
        for json in [
            serde_json::Value::Null,
            serde_json::json!([null, {}, [], null]),
            serde_json::json!({
                "encrypted_content": "synthetic-encrypted-reasoning",
                "content": null,
                "summary": [],
                "metadata": {"items": [null, {}, [], [null, true]], "empty": {}},
            }),
        ] {
            let value = serde_to_lua_preserving_nulls(&lua, &json).unwrap();
            assert_eq!(lua_to_serde::<serde_json::Value>(&lua, &value), Some(json));
        }
    }

    #[test]
    fn ordinary_json_conversion_uses_nil_for_null() {
        let lua = Lua::new();
        assert_eq!(
            serde_to_lua(&lua, &serde_json::Value::Null).unwrap(),
            mlua::Value::Nil
        );
        let value = serde_to_lua(&lua, &serde_json::json!({"content": null})).unwrap();
        let table = value.as_table().unwrap();
        assert_eq!(
            table.get::<mlua::Value>("content").unwrap(),
            mlua::Value::Nil
        );
    }
}
