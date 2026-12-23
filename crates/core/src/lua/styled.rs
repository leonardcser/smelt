//! Typed arguments for styled text: `smelt.Style` and `smelt.Span` values.

use mlua::prelude::*;

use super::lua_type::{LuaType, LuaTypeTuple};
use super::options::{option_name, LuaOptions};

macro_rules! styled_argument {
    ($(#[$doc:meta])* $name:ident($inner:ty), $ty:literal, $decode:path, $default:literal) => {
        $(#[$doc])*
        #[derive(Clone, Debug, Default)]
        pub struct $name(pub $inner);

        impl LuaType for $name {
            fn lua_type() -> String {
                $ty.into()
            }
        }

        impl LuaTypeTuple for $name {
            const ARITY: usize = 1;
            fn lua_param_list(names: &[&'static str]) -> String {
                format!("{}: {}", names.first().copied().unwrap_or($default), $ty)
            }
        }

        impl FromLua for $name {
            fn from_lua(value: mlua::Value, _: &Lua) -> LuaResult<Self> {
                $decode(value).map(Self)
            }
        }
    };
}

styled_argument!(
    /// A theme group name or a style table.
    LuaSpanStyle(protocol::SpanStyle),
    "string|smelt.Style",
    span_style,
    "style"
);

styled_argument!(
    /// One line: a string or a list of spans.
    LuaStyledLine(Vec<protocol::StyledSpan>),
    "string|smelt.Span[]",
    styled_line,
    "spans"
);

styled_argument!(
    /// Text: a string, or a list of lines.
    LuaStyledLines(protocol::StyledLines),
    "string|(string|smelt.Span[])[]",
    styled_lines,
    "lines"
);

/// Decode a Lua line - a string or a list of `smelt.Span` tables - into
/// styled spans.
fn styled_line(value: mlua::Value) -> LuaResult<Vec<protocol::StyledSpan>> {
    match value {
        mlua::Value::Nil => Ok(Vec::new()),
        mlua::Value::String(s) => Ok(vec![protocol::StyledSpan {
            text: s.to_string_lossy(),
            ..Default::default()
        }]),
        mlua::Value::Table(line) => {
            let len = sequence_len(&line, "a line (list of spans)")?;
            let mut spans = Vec::with_capacity(len);
            for span in line.sequence_values::<mlua::Value>() {
                spans.push(styled_span(span?)?);
            }
            Ok(spans)
        }
        other => Err(mlua::Error::external(format!(
            "expected a string or a list of spans, got {}",
            other.type_name()
        ))),
    }
}

/// Decode a Lua value into the styled-lines shape shared by tool summaries,
/// transcript blocks, and `smelt.layout.runs`: a string, or a list of lines.
pub(crate) fn styled_lines(value: mlua::Value) -> LuaResult<protocol::StyledLines> {
    use protocol::StyledLines;

    match value {
        mlua::Value::Nil => Ok(StyledLines::empty()),
        mlua::Value::String(s) => Ok(StyledLines::from_plain(s.to_string_lossy())),
        mlua::Value::Table(lines) => {
            let len = sequence_len(&lines, "a list of lines")?;
            let mut out = Vec::with_capacity(len);
            for line in lines.sequence_values::<mlua::Value>() {
                out.push(styled_line(line?)?);
            }
            Ok(StyledLines(out))
        }
        other => Err(mlua::Error::external(format!(
            "expected a string or a list of lines, got {}",
            other.type_name()
        ))),
    }
}

/// The length of a pure sequence. A table with other keys (such as a lone
/// span where a list is expected) raises instead of reading as empty.
fn sequence_len(table: &mlua::Table, expected: &str) -> LuaResult<usize> {
    let len = table.raw_len();
    for pair in table.pairs::<mlua::Value, mlua::Value>() {
        let (key, _) = pair?;
        if !matches!(key, mlua::Value::Integer(i) if i >= 1 && i as usize <= len) {
            return Err(mlua::Error::external(format!(
                "expected {expected}, got a table with key {key:?}"
            )));
        }
    }
    Ok(len)
}

fn styled_span(span: mlua::Value) -> LuaResult<protocol::StyledSpan> {
    let mlua::Value::Table(span) = span else {
        return Err(mlua::Error::external(format!(
            "expected a span table {{ text = ..., style? }}, got {}",
            span.type_name()
        )));
    };
    let mut span = LuaOptions::new(span, "smelt.Span");
    let decoded = protocol::StyledSpan {
        text: span.string("text")?.unwrap_or_default(),
        syntax: span.string("syntax")?,
        style: span.get::<LuaSpanStyle>("style")?.0,
        selectable: span.boolean("selectable")?.unwrap_or(true),
        title_suffix: span.boolean("title_suffix")?.unwrap_or(false),
        image: span
            .get::<Option<super::index::LuaIndex>>("image")?
            .map(|index| index.0),
    };
    span.finish()?;
    Ok(decoded)
}

/// Decode a Lua `smelt.Style` - a theme group name or a style table - for
/// transcript content. Unknown keys raise. Colors must name theme groups:
/// transcript styles stay theme-relative so they follow theme changes.
fn span_style(value: mlua::Value) -> LuaResult<protocol::SpanStyle> {
    let table = match value {
        mlua::Value::Nil => return Ok(protocol::SpanStyle::default()),
        mlua::Value::String(name) => {
            return Ok(protocol::SpanStyle::group(name.to_str()?.to_string()))
        }
        mlua::Value::Table(table) => table,
        other => {
            return Err(mlua::Error::external(format!(
                "expected a theme group or a style table, got {}",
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
                    "unknown option {}",
                    option_name(&key)
                )))
            }
        };
        let flag = match name.as_str() {
            "hl_group" => {
                let mlua::Value::String(group) = value else {
                    return Err(mlua::Error::external(format!(
                        "hl_group: expected string, got {}",
                        value.type_name()
                    )));
                };
                style.hl_group = Some(group.to_str()?.to_string());
                continue;
            }
            "fg" => {
                style.fg = Some(theme_color(value, "fg")?);
                continue;
            }
            "bg" => {
                style.bg = Some(theme_color(value, "bg")?);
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
                    "unknown option {}",
                    option_name(&key)
                )))
            }
        };
        let mlua::Value::Boolean(value) = value else {
            return Err(mlua::Error::external(format!(
                "{name}: expected boolean, got {}",
                value.type_name()
            )));
        };
        *flag = value;
    }
    Ok(style)
}

/// A transcript color: the name of a theme group, which starts with an
/// uppercase letter (`Comment`, `SmeltAccent`).
fn theme_color(value: mlua::Value, field: &str) -> LuaResult<String> {
    if let mlua::Value::String(name) = &value {
        let name = name.to_str()?;
        if name.starts_with(|c: char| c.is_ascii_uppercase()) {
            return Ok(name.to_string());
        }
        return Err(mlua::Error::external(format!(
            "{field}: transcript colors are theme group names such as \"Comment\", got '{}'; define a group with smelt.theme.set for other colors",
            &*name
        )));
    }
    Err(mlua::Error::external(format!(
        "{field}: transcript colors are theme group names such as \"Comment\", got {}; define a group with smelt.theme.set for other colors",
        value.type_name()
    )))
}
