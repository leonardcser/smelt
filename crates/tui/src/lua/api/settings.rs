//! `smelt.settings` - typed preferences (bool, number, or string) as
//! direct field access via `__index`/`__newindex`. Writes before app
//! init are stored in `LuaShared.settings_overrides` for later pickup.
//! Unknown keys raise at the access site; type mismatches raise on
//! assignment.
//!
//! The scalar schema lives in `smelt_core::config::SETTINGS`. Lua-owned
//! table preferences are initialized and guarded separately below, and
//! record settings (`defaults`, `remember`) proxy fixed fields that Rust
//! reads at startup.

use mlua::prelude::*;
use smelt_core::config::{setting_decl, ResolvedSettings, SettingKind, SettingValue, SETTINGS};
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;
use std::sync::Arc;

struct TableSettingDecl {
    key: &'static str,
    init: fn(&Lua) -> LuaResult<mlua::Table>,
}

const TABLE_SETTINGS: &[TableSettingDecl] = &[
    TableSettingDecl {
        key: "notifications",
        init: init_notifications_settings,
    },
    TableSettingDecl {
        key: "transcript",
        init: init_transcript_settings,
    },
    TableSettingDecl {
        key: "splits",
        init: |lua| lua.create_table(),
    },
];

fn table_setting_decl(key: &str) -> Option<&'static TableSettingDecl> {
    TABLE_SETTINGS.iter().find(|decl| decl.key == key)
}

type SharedRef = Arc<smelt_core::lua::LuaShared>;

/// A table setting with a fixed set of typed fields stored in `LuaShared`.
/// Reading the key returns a proxy whose fields read and write the shared
/// slots; assigning a whole table resets every field before applying it.
struct RecordSettingDecl {
    key: &'static str,
    fields: &'static [&'static str],
    /// Lua type every field accepts, besides `nil`.
    field_type: &'static str,
    read: fn(&SharedRef, &str, &Lua) -> LuaResult<mlua::Value>,
    /// Store a type-checked value; `nil` restores the field's default.
    write: fn(&SharedRef, &str, mlua::Value),
    reset: fn(&SharedRef),
}

const STARTUP_FIELDS: &[&str] = &["model", "mode", "reasoning_effort"];

const RECORD_SETTINGS: &[RecordSettingDecl] = &[
    RecordSettingDecl {
        key: "defaults",
        fields: STARTUP_FIELDS,
        field_type: "string",
        read: |shared, field, lua| {
            let defaults = shared.defaults.lock().unwrap_or_else(|e| e.into_inner());
            let value = match field {
                "model" => defaults.model.clone(),
                "mode" => defaults.mode.clone(),
                _ => defaults.reasoning_effort.clone(),
            };
            value.into_lua(lua)
        },
        write: |shared, field, value| {
            let value = match value {
                mlua::Value::String(text) => Some(text.to_string_lossy().to_string()),
                _ => None,
            };
            let mut defaults = shared.defaults.lock().unwrap_or_else(|e| e.into_inner());
            match field {
                "model" => defaults.model = value,
                "mode" => defaults.mode = value,
                _ => defaults.reasoning_effort = value,
            }
        },
        reset: |shared| {
            *shared.defaults.lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
        },
    },
    RecordSettingDecl {
        key: "remember",
        fields: STARTUP_FIELDS,
        field_type: "boolean",
        read: |shared, field, _| {
            let remember = shared.remember.lock().unwrap_or_else(|e| e.into_inner());
            Ok(mlua::Value::Boolean(match field {
                "model" => remember.model,
                "mode" => remember.mode,
                _ => remember.reasoning_effort,
            }))
        },
        write: |shared, field, value| {
            let value = !matches!(value, mlua::Value::Boolean(false));
            let mut remember = shared.remember.lock().unwrap_or_else(|e| e.into_inner());
            match field {
                "model" => remember.model = value,
                "mode" => remember.mode = value,
                _ => remember.reasoning_effort = value,
            }
        },
        reset: |shared| {
            *shared.remember.lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
        },
    },
];

fn record_setting_decl(key: &str) -> Option<&'static RecordSettingDecl> {
    RECORD_SETTINGS.iter().find(|decl| decl.key == key)
}

impl RecordSettingDecl {
    fn check(&self, field: &str, value: &mlua::Value) -> LuaResult<()> {
        if !self.fields.contains(&field) {
            return Err(unknown_setting(
                &format!("{}.{field}", self.key),
                field,
                self.fields,
            ));
        }
        let got = value.type_name();
        if value.is_nil() || got == self.field_type {
            return Ok(());
        }
        Err(LuaError::external(format!(
            "smelt.settings.{}.{field}: expected {} or nil, got {got}",
            self.key, self.field_type
        )))
    }

    fn assign(&self, shared: &SharedRef, table: mlua::Table) -> LuaResult<()> {
        let mut fields = Vec::new();
        for pair in table.pairs::<mlua::Value, mlua::Value>() {
            let (field, value) = pair?;
            let mlua::Value::String(field) = field else {
                return Err(LuaError::external(format!(
                    "smelt.settings.{}: expected string keys, got {}",
                    self.key,
                    field.type_name()
                )));
            };
            let field = field.to_string_lossy().to_string();
            self.check(&field, &value)?;
            fields.push((field, value));
        }
        (self.reset)(shared);
        for (field, value) in fields {
            (self.write)(shared, &field, value);
        }
        changed(shared);
        Ok(())
    }

    fn proxy(&'static self, lua: &Lua, shared: &SharedRef) -> LuaResult<mlua::Table> {
        let proxy = lua.create_table()?;
        let mt = lua.create_table()?;
        let read_shared = Arc::clone(shared);
        mt.set(
            "__index",
            lua.create_function(move |lua, (_, field): (mlua::Table, String)| {
                self.check(&field, &mlua::Value::Nil)?;
                (self.read)(&read_shared, &field, lua)
            })?,
        )?;
        let write_shared = Arc::clone(shared);
        mt.set(
            "__newindex",
            lua.create_function(
                move |_, (_, field, value): (mlua::Table, String, mlua::Value)| {
                    self.check(&field, &value)?;
                    (self.write)(&write_shared, &field, value);
                    changed(&write_shared);
                    Ok(())
                },
            )?,
        )?;
        let pairs_shared = Arc::clone(shared);
        mt.set(
            "__pairs",
            lua.create_function(move |lua, _: mlua::Table| {
                let values = lua.create_table()?;
                for field in self.fields {
                    values.set(*field, (self.read)(&pairs_shared, field, lua)?)?;
                }
                let next: mlua::Function = lua.globals().get("next")?;
                Ok((next, values, mlua::Value::Nil))
            })?,
        )?;
        proxy.set_metatable(Some(mt))?;
        Ok(proxy)
    }
}

/// Let a live runtime pick up a changed setting.
fn changed(shared: &SharedRef) {
    if shared.is_live() {
        crate::lua::try_with_runtime_host(|host| host.schedule_runtime_reconcile());
    }
}

fn init_notifications_settings(lua: &Lua) -> LuaResult<mlua::Table> {
    let table = lua.create_table()?;
    table.set("turn_end", false)?;
    Ok(table)
}

fn init_transcript_settings(lua: &Lua) -> LuaResult<mlua::Table> {
    let table = lua.create_table()?;
    table.set("view", lua.create_table()?)?;
    table.set("limits", lua.create_table()?)?;
    Ok(table)
}

fn validate_transcript_key(key: &str) -> LuaResult<()> {
    const KEYS: &[&str] = &["show_timestamps", "view", "limits"];
    if KEYS.contains(&key) {
        Ok(())
    } else {
        Err(unknown_setting(&format!("transcript.{key}"), key, KEYS))
    }
}

/// `smelt.settings.<path>: unknown setting`, naming the closest of `known`.
fn unknown_setting(path: &str, key: &str, known: &[&str]) -> LuaError {
    let closest = known
        .iter()
        .map(|name| (strsim::jaro_winkler(key, name), name))
        .filter(|(score, _)| *score >= 0.8)
        .max_by(|a, b| a.0.total_cmp(&b.0));
    LuaError::external(match closest {
        Some((_, name)) => format!("smelt.settings.{path}: unknown setting, did you mean {name}?"),
        None => format!("smelt.settings.{path}: unknown setting"),
    })
}

fn guard_table_setting(lua: &Lua, key: &str, table: mlua::Table) -> LuaResult<mlua::Table> {
    if key != "transcript" {
        return Ok(table);
    }
    for pair in table.clone().pairs::<String, mlua::Value>() {
        validate_transcript_key(&pair?.0)?;
    }
    let mt = lua.create_table()?;
    mt.set(
        "__index",
        lua.create_function(|_, (_, key): (mlua::Table, String)| {
            validate_transcript_key(&key)?;
            Ok(mlua::Value::Nil)
        })?,
    )?;
    mt.set(
        "__newindex",
        lua.create_function(
            |_, (table, key, value): (mlua::Table, String, mlua::Value)| {
                validate_transcript_key(&key)?;
                table.raw_set(key, value)
            },
        )?,
    )?;
    table.set_metatable(Some(mt))?;
    Ok(table)
}

/// Every settings key, in `pairs` order: scalar settings, then table settings.
fn setting_keys() -> impl Iterator<Item = &'static str> {
    SETTINGS
        .iter()
        .map(|decl| decl.key)
        .chain(TABLE_SETTINGS.iter().map(|decl| decl.key))
        .chain(RECORD_SETTINGS.iter().map(|decl| decl.key))
}

fn unknown_key_err(key: &str) -> LuaError {
    let names: Vec<&str> = setting_keys().collect();
    unknown_setting(key, key, &names)
}

fn apply_setting(shared: &SharedRef, key: String, parsed: SettingValue) -> LuaResult<()> {
    shared
        .settings_overrides
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(key, parsed);
    changed(shared);
    Ok(())
}

fn scalar_value(shared: &SharedRef, decl: &smelt_core::config::SettingDecl) -> SettingValue {
    let desired = shared
        .settings_overrides
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(decl.key)
        .cloned();
    desired
        .or_else(|| smelt_core::host::try_with_core(|core| (decl.read)(&core.config.settings)))
        .or_else(|| crate::lua::try_with_runtime_host(|host| host.setting_value(decl.key))?)
        .unwrap_or_else(|| (decl.read)(&ResolvedSettings::default()))
}

fn setting_to_lua(lua: &Lua, value: &SettingValue) -> LuaResult<mlua::Value> {
    Ok(match value {
        SettingValue::Bool(b) => mlua::Value::Boolean(*b),
        SettingValue::Number(n) => mlua::Value::Number(*n),
        SettingValue::String(s) => mlua::Value::String(lua.create_string(s)?),
    })
}

fn lua_to_setting(key: &str, value: mlua::Value) -> LuaResult<SettingValue> {
    let decl = setting_decl(key).ok_or_else(|| unknown_key_err(key))?;
    let parsed = match (decl.kind, value) {
        (SettingKind::Bool, mlua::Value::Boolean(b)) => SettingValue::Bool(b),
        (SettingKind::Number, mlua::Value::Number(n)) => SettingValue::Number(n),
        (SettingKind::Number, mlua::Value::Integer(i)) => SettingValue::Number(i as f64),
        (SettingKind::String, mlua::Value::String(s)) => {
            SettingValue::String(s.to_string_lossy().to_string())
        }
        (expected, got) => {
            let expected = match expected {
                SettingKind::Bool => "a boolean",
                SettingKind::Number => "a number",
                SettingKind::String => "a string",
            };
            let got = match got {
                mlua::Value::Integer(_) => "number",
                other => other.type_name(),
            };
            return Err(LuaError::external(format!(
                "smelt.settings.{key}: expected {expected}, got {got}"
            )));
        }
    };
    if matches!(parsed, SettingValue::Number(number) if !number.is_finite()) {
        return Err(LuaError::external(format!(
            "smelt.settings.{key}: number must be finite"
        )));
    }
    // Validate string choices up front so the error references the Lua
    // call site, not an internal write.
    if let (SettingValue::String(ref s), Some(choices)) = (&parsed, decl.choices) {
        if !choices.contains(&s.as_str()) {
            let quoted: Vec<String> = choices.iter().map(|c| format!("\"{c}\"")).collect();
            return Err(LuaError::external(format!(
                "smelt.settings.{key}: expected {}, got \"{s}\"",
                quoted.join(" or ")
            )));
        }
    }
    Ok(parsed)
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &SharedRef) -> LuaResult<()> {
    let settings_tbl = LuaMod::supported(
        lua,
        smelt,
        "settings",
        "Metatable-backed proxy table for preferences. Read and write scalar keys directly (`settings.foo = true`, `settings.compact_threshold = 0.65`) or iterate with `pairs`. Values are typed per the schema; type mismatches raise. Every scalar key publishes its value as the `settings_<key>` signal, such as `settings_vim`. `settings.defaults` and `settings.remember` hold startup choices with fields `model`, `mode` and `reasoning_effort`: `defaults` sets the strings a fresh session starts from, and `remember` takes `false` for a field that should start from `defaults` instead of the last-used pick (every field defaults to `true`). CLI flags and resumed sessions still win. `settings.notifications`, `settings.splits` and `settings.transcript` are Lua tables for plugin preferences. `settings.splits` maps a split key such as `diff` or `file_finder` to its default size (cells, a percentage such as 30%, or ratio:N/M); a size the user dragged wins. Transcript keys are `show_timestamps`, `view`, and `limits`. Unknown keys raise in `defaults`, `remember` and `transcript`, including on table replacement; replacing `defaults` or `remember` resets the fields it omits. Nested `view` and `limits` tables remain extensible. Available during configuration loading and in headless mode.",
        Tier::Host,
    )?;
    // Keep table settings behind the proxy so replacing an existing table is validated too.
    let table_values = lua.create_table()?;
    for decl in TABLE_SETTINGS {
        table_values.raw_set(
            decl.key,
            guard_table_setting(lua, decl.key, (decl.init)(lua)?)?,
        )?;
    }
    for decl in RECORD_SETTINGS {
        table_values.raw_set(decl.key, decl.proxy(lua, shared)?)?;
    }
    let mt_tbl = lua.create_table()?;
    let mt = LuaMod::extend_supported(lua, mt_tbl.clone(), "smelt.settings", Tier::Host);

    {
        let shared = Arc::clone(shared);
        let table_values = table_values.clone();
        mt.private_metamethod(
            "__index",
            &["_", "key"],
            move |lua, (_, key): (mlua::Value, String)| -> LuaResult<mlua::Value> {
                if table_setting_decl(&key).is_some() || record_setting_decl(&key).is_some() {
                    return table_values.raw_get(key);
                }
                let decl = setting_decl(&key).ok_or_else(|| unknown_key_err(&key))?;
                setting_to_lua(lua, &scalar_value(&shared, decl))
            },
        )?;
    }

    {
        let shared = Arc::clone(shared);
        let table_values = table_values.clone();
        mt.private_metamethod(
            "__newindex",
            &["_", "key", "value"],
            move |lua, (_, key, value): (mlua::Table, String, mlua::Value)| -> LuaResult<()> {
                if setting_decl(&key).is_some() {
                    let parsed = lua_to_setting(&key, value)?;
                    return apply_setting(&shared, key, parsed);
                }
                let is_record = record_setting_decl(&key);
                if is_record.is_none() && table_setting_decl(&key).is_none() {
                    return Err(unknown_key_err(&key));
                }
                let mlua::Value::Table(table) = value else {
                    return Err(LuaError::external(format!(
                        "smelt.settings.{key}: expected table, got {}",
                        value.type_name()
                    )));
                };
                if let Some(decl) = is_record {
                    return decl.assign(&shared, table);
                }
                let table = guard_table_setting(lua, &key, table)?;
                table_values.raw_set(key, table)
            },
        )?;
    }

    {
        let shared = Arc::clone(shared);
        mt.private_metamethod(
            "__pairs",
            &["settings"],
            move |lua, _: mlua::Table| -> LuaResult<(mlua::Function, mlua::Value, mlua::Value)> {
                let shared = Arc::clone(&shared);
                let table_values = table_values.clone();
                let next =
                    lua.create_function(move |lua, (_, prev): (mlua::Value, mlua::Value)| {
                        let prev_key = match prev {
                            mlua::Value::String(s) => Some(s.to_string_lossy().to_string()),
                            _ => None,
                        };
                        let mut keys = setting_keys();
                        let key = match prev_key {
                            None => keys.next(),
                            Some(prev) => keys.skip_while(|key| *key != prev).nth(1),
                        };
                        let Some(key) = key else {
                            return Ok((mlua::Value::Nil, mlua::Value::Nil));
                        };
                        let value = match setting_decl(key) {
                            Some(decl) => setting_to_lua(lua, &scalar_value(&shared, decl))?,
                            None => table_values.raw_get::<mlua::Value>(key)?,
                        };
                        Ok((mlua::Value::String(lua.create_string(key)?), value))
                    })?;
                Ok((next, mlua::Value::Nil, mlua::Value::Nil))
            },
        )?;
    }

    settings_tbl.tbl.set_metatable(Some(mt_tbl))?;
    Ok(())
}
