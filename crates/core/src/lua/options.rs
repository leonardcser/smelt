//! Strict option records, including readers shared by layered constructors.
use mlua::prelude::*;

use super::lua_type::{LuaType, Scalar};

/// `key` as an error message shows it.
pub fn option_name(key: &mlua::Value) -> String {
    let name = key.to_string().unwrap_or_else(|_| key.type_name().into());
    format!("`{name}`")
}

/// Whether a `home` option names the session, or `default` without one.
pub(crate) fn home_is_session(home: Option<&str>, default: bool, context: &str) -> LuaResult<bool> {
    match home {
        None => Ok(default),
        Some("session") => Ok(true),
        Some("ui") => Ok(false),
        Some(other) => Err(LuaError::runtime(format!(
            "{context}: home must be `session` or `ui`, not `{other}`"
        ))),
    }
}

pub(crate) fn unknown_option(context: &str, key: &mlua::Value) -> LuaError {
    LuaError::external(format!("{context}: unknown option {}", option_name(key)))
}

pub fn validate_keys(table: &mlua::Table, keys: &[&str], context: &str) -> LuaResult<()> {
    for pair in table.clone().pairs::<mlua::Value, mlua::Value>() {
        let (key, _) = pair?;
        if !matches!(&key, mlua::Value::String(name) if keys.contains(&name.to_str()?.as_ref())) {
            return Err(unknown_option(context, &key));
        }
    }
    Ok(())
}

/// Read one field of an option record. A wrong type names the field.
pub fn field<T: FromLua + LuaType, K: IntoLua + std::fmt::Display + Copy>(
    table: &mlua::Table,
    key: K,
    context: &str,
) -> LuaResult<T> {
    let scalar = T::scalar();
    if let Some(scalar) = scalar {
        let value: mlua::Value = table.get(key)?;
        if !value.is_nil() && !scalar.accepts(&value) {
            return Err(LuaError::external(format!(
                "{context}.{key}: expected {}, got {}",
                scalar.name(),
                value.type_name()
            )));
        }
    }
    table.get(key).map_err(|error| match error {
        LuaError::FromLuaConversionError { .. } if scalar == Some(Scalar::Integer) => {
            LuaError::external(format!("{context}.{key}: integer out of range"))
        }
        LuaError::FromLuaConversionError { from, to, message } => {
            let detail = message.map(|m| format!(" ({m})")).unwrap_or_default();
            LuaError::external(format!(
                "{context}.{key}: expected {to}, got {from}{detail}"
            ))
        }
        LuaError::ExternalError(error) => LuaError::external(format!("{context}.{key}: {error}")),
        error => error,
    })
}

/// Consumes field names, not the caller's table. Layered constructors read
/// their fields in order and reject unconsumed keys before allocating anything.
pub struct LuaOptions {
    table: mlua::Table,
    keys: Vec<&'static str>,
    context: &'static str,
}

impl LuaOptions {
    pub fn new(table: mlua::Table, context: &'static str) -> Self {
        Self {
            table,
            keys: Vec::new(),
            context,
        }
    }

    pub fn get<T: FromLua + LuaType>(&mut self, key: &'static str) -> LuaResult<T> {
        self.keys.push(key);
        field(&self.table, key, self.context)
    }

    pub fn string(&mut self, key: &'static str) -> LuaResult<Option<String>> {
        self.get(key)
    }

    pub fn boolean(&mut self, key: &'static str) -> LuaResult<Option<bool>> {
        self.get(key)
    }

    pub fn finish(self) -> LuaResult<()> {
        self.finish_after(0)
    }

    /// Reject unread keys past `positional` leading array elements.
    pub fn finish_after(self, positional: i64) -> LuaResult<()> {
        for pair in self.table.pairs::<mlua::Value, mlua::Value>() {
            let (key, _) = pair?;
            let known = match &key {
                mlua::Value::String(name) => self.keys.contains(&name.to_str()?.as_ref()),
                mlua::Value::Integer(index) => (1..=positional).contains(index),
                _ => false,
            };
            if !known {
                return Err(unknown_option(self.context, &key));
            }
        }
        Ok(())
    }
}
