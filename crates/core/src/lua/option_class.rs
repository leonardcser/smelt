//! What bundled Lua reads from its own LuaCATS docs. `__smelt_internal.options`
//! checks option tables against their documented `---@class`, with the errors
//! that `#[derive(LuaOpts)]` gives Rust ones. `__smelt_internal.literals` lists
//! the names in an `---@alias`.

use mlua::prelude::*;

/// One documented field of an option class. `kinds` and `literals` are what
/// the value may be; with neither, the function that reads it checks it.
pub(crate) struct OptionField {
    pub name: &'static str,
    pub required: bool,
    pub ty: &'static str,
    pub kinds: &'static [&'static str],
    pub literals: &'static [&'static str],
}

include!(concat!(env!("OUT_DIR"), "/option_classes.rs"));

impl OptionField {
    fn accepts(&self, value: &LuaValue) -> bool {
        if self.kinds.is_empty() && self.literals.is_empty() {
            return true;
        }
        let kind = match value {
            LuaValue::Boolean(true) if self.kinds.contains(&"true") => return true,
            LuaValue::Boolean(false) if self.kinds.contains(&"false") => return true,
            LuaValue::Integer(_) if self.kinds.contains(&"integer") => return true,
            LuaValue::Number(number)
                if number.fract() == 0.0 && self.kinds.contains(&"integer") =>
            {
                return true
            }
            LuaValue::Integer(_) | LuaValue::Number(_) => "number",
            LuaValue::Boolean(_) => "boolean",
            LuaValue::String(text) => {
                if self.literals.iter().any(|literal| text == *literal) {
                    return true;
                }
                "string"
            }
            LuaValue::Table(_) => "table",
            LuaValue::Function(_) => "function",
            _ => return false,
        };
        self.kinds.contains(&kind)
    }
}

/// Raise unless `opts` has only the documented fields of `class`, each of its
/// documented type.
fn check(class: &str, opts: &LuaTable) -> LuaResult<()> {
    let Ok(index) = OPTION_CLASSES.binary_search_by_key(&class, |(name, _)| name) else {
        return Err(LuaError::external(format!(
            "unknown option class `{class}`"
        )));
    };
    let fields = OPTION_CLASSES[index].1;
    for pair in opts.pairs::<LuaValue, LuaValue>() {
        let (key, value) = pair?;
        let name = match &key {
            LuaValue::String(name) => name.to_str()?.to_owned(),
            LuaValue::Integer(index) => format!("[{index}]"),
            _ => return Err(super::options::unknown_option(class, &key)),
        };
        let Some(field) = fields.iter().find(|field| field.name == name) else {
            return Err(super::options::unknown_option(class, &key));
        };
        if !field.accepts(&value) {
            let got = match &value {
                LuaValue::String(text) if !field.literals.is_empty() => {
                    format!("{:?}", text.to_string_lossy())
                }
                other => other.type_name().to_owned(),
            };
            return Err(LuaError::external(format!(
                "{class}.{name}: expected {}, got {got}",
                field.ty
            )));
        }
    }
    for field in fields.iter().filter(|field| field.required) {
        if !opts.contains_key(field.name)? {
            return Err(LuaError::external(format!(
                "{class}.{}: required",
                field.name
            )));
        }
    }
    Ok(())
}

/// Install `options(class, opts)`, which returns `opts` or a new table for
/// nil, and `literals(alias)` in the internal API table.
pub fn register(lua: &Lua, internal: &LuaTable) -> LuaResult<()> {
    internal.raw_set(
        "options",
        lua.create_function(|lua, (class, opts): (String, LuaValue)| {
            let opts = match opts {
                LuaValue::Nil => lua.create_table()?,
                LuaValue::Table(opts) => opts,
                other => {
                    return Err(LuaError::external(format!(
                        "{class}: expected table, got {}",
                        other.type_name()
                    )))
                }
            };
            check(&class, &opts)?;
            Ok(opts)
        })?,
    )?;
    internal.raw_set(
        "literals",
        lua.create_function(|_, alias: String| {
            ALIAS_LITERALS
                .iter()
                .find(|(name, _)| *name == alias)
                .map(|(_, literals)| literals.to_vec())
                .ok_or_else(|| LuaError::external(format!("unknown alias `{alias}`")))
        })?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_are_checked_against_their_documented_types() {
        let lua = Lua::new();
        let internal = lua.create_table().unwrap();
        register(&lua, &internal).unwrap();
        let options: LuaFunction = internal.get("options").unwrap();
        for (class, opts, error) in [
            ("InlineCompleterSpec", "{ inline = print }", None),
            // The callback may return nil, but has to be there.
            ("InlineCompleterSpec", "{}", Some("inline: required")),
            (
                "InlineCompleterSpec",
                "{ inline = print, _x = 1 }",
                Some("unknown option `_x`"),
            ),
            (
                "CompleterSpec",
                "{ detect = print, accept = print, input = 'word' }",
                Some(r#"input: expected "prompt"|"token"|"command", got "word""#),
            ),
            (
                "CompleterSpec",
                "{ detect = print, accept = 1 }",
                Some("accept: expected fun("),
            ),
        ] {
            let table: LuaTable = lua.load(opts).eval().unwrap();
            let result = options.call::<LuaTable>((format!("smelt.prompt.{class}"), table));
            match error {
                None => assert!(result.is_ok(), "{opts}"),
                Some(text) => {
                    let message = result.unwrap_err().to_string();
                    assert!(message.contains(text), "{opts}: {message}");
                }
            }
        }
    }
}
