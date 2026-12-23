use crate::lua::options::{field, validate_keys};
use crate::lua::shared::{
    TranscriptGroupBucket, TranscriptGroupFieldMatch, TranscriptGroupSelector, TranscriptGroupSpec,
};
use mlua::prelude::*;
use smelt_transcript::transcript_model::ViewState;

fn non_empty_string(value: Option<String>, label: &str) -> LuaResult<String> {
    let Some(value) = value else {
        return Err(mlua::Error::external(format!("{label} is required")));
    };
    if value.is_empty() {
        return Err(mlua::Error::external(format!("{label} must be non-empty")));
    }
    Ok(value)
}

fn optional_non_empty_string(
    table: &mlua::Table,
    key: &str,
    label: &str,
) -> LuaResult<Option<String>> {
    let value: Option<String> = table.get(key)?;
    if value.as_deref() == Some("") {
        return Err(mlua::Error::external(format!("{label} must be non-empty")));
    }
    Ok(value)
}

fn selector_match_value(value: mlua::Value, label: &str) -> LuaResult<Option<String>> {
    match value {
        mlua::Value::Nil => Ok(None),
        mlua::Value::String(s) => {
            let value = s.to_string_lossy();
            if value.is_empty() {
                return Err(mlua::Error::external(format!("{label} must be non-empty")));
            }
            Ok(Some(value))
        }
        mlua::Value::Integer(n) => Ok(Some(n.to_string())),
        mlua::Value::Number(n) if n.fract() == 0.0 => Ok(Some(format!("{n:.0}"))),
        other => Err(mlua::Error::external(format!(
            "{label} must be a string or integer, got {}",
            other.type_name()
        ))),
    }
}

fn set_selector_field(
    fields: &mut Vec<TranscriptGroupFieldMatch>,
    field: &str,
    value: mlua::Value,
    label: &str,
) -> LuaResult<()> {
    let Some(value) = selector_match_value(value, label)? else {
        return Ok(());
    };
    fields.push(TranscriptGroupFieldMatch {
        field: field.to_string(),
        value,
    });
    Ok(())
}

fn parse_selector_names(table: &mlua::Table) -> LuaResult<Vec<String>> {
    let Some(values) = table.get::<Option<mlua::Table>>("names")? else {
        return Ok(Vec::new());
    };
    let mut names = Vec::new();
    for value in values.sequence_values::<String>() {
        let name = value?;
        if name.is_empty() {
            return Err(mlua::Error::external(
                "selector.names entries must be non-empty",
            ));
        }
        if !names.contains(&name) {
            names.push(name);
        }
    }
    if names.is_empty() {
        return Err(mlua::Error::external(
            "selector.names must be a non-empty array of strings",
        ));
    }
    Ok(names)
}

fn parse_selector(table: mlua::Table) -> LuaResult<TranscriptGroupSelector> {
    validate_keys(
        &table,
        &["kind", "name", "names", "terminal", "fields"],
        "smelt.transcript.GroupSelector",
    )?;
    let mut fields = Vec::new();
    if let Some(field_table) = table.get::<Option<mlua::Table>>("fields")? {
        for pair in field_table.pairs::<String, mlua::Value>() {
            let (field, value) = pair?;
            if field.is_empty() {
                return Err(mlua::Error::external(
                    "selector.fields keys must be non-empty",
                ));
            }
            set_selector_field(
                &mut fields,
                &field,
                value,
                &format!("selector.fields.{field}"),
            )?;
        }
    }
    let name = optional_non_empty_string(&table, "name", "selector.name")?;
    let names = parse_selector_names(&table)?;
    if name.is_some() && !names.is_empty() {
        return Err(mlua::Error::external(
            "selector.name and selector.names cannot both be set",
        ));
    }
    let selector = TranscriptGroupSelector {
        kind: optional_non_empty_string(&table, "kind", "selector.kind")?,
        name,
        names,
        terminal: table.get("terminal")?,
        fields,
    };
    if selector.kind.is_none()
        && selector.name.is_none()
        && selector.names.is_empty()
        && selector.terminal.is_none()
        && selector.fields.is_empty()
    {
        return Err(mlua::Error::external(
            "selector must set at least one of kind, name, names, terminal, or fields",
        ));
    }
    Ok(selector)
}

fn parse_through(value: Option<mlua::Table>) -> LuaResult<Vec<TranscriptGroupSelector>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let through = value
        .sequence_values::<mlua::Table>()
        .map(|selector| parse_selector(selector?))
        .collect::<LuaResult<Vec<_>>>()?;
    if through.is_empty() {
        return Err(mlua::Error::external(
            "through must be a non-empty array of selectors",
        ));
    }
    Ok(through)
}

fn parse_bucket(value: mlua::Value) -> LuaResult<Option<TranscriptGroupBucket>> {
    match value {
        mlua::Value::Nil => Ok(None),
        mlua::Value::String(s) => {
            let field = s.to_string_lossy();
            if field.is_empty() {
                return Err(mlua::Error::external("bucket field must be non-empty"));
            }
            Ok(Some(TranscriptGroupBucket {
                fields: vec![field],
            }))
        }
        mlua::Value::Table(table) => {
            let mut fields = Vec::new();
            for value in table.sequence_values::<String>() {
                let value = value?;
                if value.is_empty() {
                    return Err(mlua::Error::external("bucket fields must be non-empty"));
                }
                fields.push(value);
            }
            if fields.is_empty() {
                if let Some(field) = optional_non_empty_string(&table, "field", "bucket.field")? {
                    fields.push(field);
                }
            }
            if fields.is_empty() {
                return Err(mlua::Error::external(
                    "bucket must be a string or a non-empty array of strings",
                ));
            }
            Ok(Some(TranscriptGroupBucket { fields }))
        }
        other => Err(mlua::Error::external(format!(
            "bucket must be a string or table, got {}",
            other.type_name()
        ))),
    }
}

pub(super) fn parse_view_state(name: String) -> LuaResult<ViewState> {
    name.parse()
        .map_err(|error: String| mlua::Error::external(format!("default_view: {error}")))
}

pub(crate) fn parse_group(lua: &Lua, spec: mlua::Table) -> LuaResult<TranscriptGroupSpec> {
    const CONTEXT: &str = "smelt.transcript.GroupSpec";
    validate_keys(
        &spec,
        &[
            "name",
            "priority",
            "min",
            "default_view",
            "selector",
            "bucket",
            "through",
        ],
        CONTEXT,
    )?;
    let name = non_empty_string(spec.get("name")?, "name")?;
    let min = field::<Option<usize>, _>(&spec, "min", CONTEXT)?.unwrap_or(2);
    if min < 2 {
        return Err(mlua::Error::external("min must be at least 2"));
    }
    let default_view = match spec.get("default_view")? {
        mlua::Value::Boolean(false) => None,
        mlua::Value::Nil => Some(ViewState::Expanded),
        value => Some(parse_view_state(String::from_lua(value, lua)?)?),
    };
    Ok(TranscriptGroupSpec {
        name,
        priority: field::<Option<i64>, _>(&spec, "priority", CONTEXT)?.unwrap_or(0),
        min,
        default_view,
        selector: parse_selector(spec.get::<mlua::Table>("selector")?)?,
        bucket: parse_bucket(spec.get::<mlua::Value>("bucket")?)?,
        through: parse_through(spec.get::<Option<mlua::Table>>("through")?)?,
    })
}
