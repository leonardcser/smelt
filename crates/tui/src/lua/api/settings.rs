//! `smelt.settings` - typed preferences (bool, number, or string) as
//! direct field access via `__index`/`__newindex`. Writes before app
//! init are stored in `LuaShared.settings_overrides` for later pickup.
//! Unknown keys raise at the access site; type mismatches raise on
//! assignment.
//!
//! The scalar schema lives in `smelt_core::config::SETTINGS`. Lua-owned
//! table preferences are initialized and guarded separately below.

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

fn unknown_key_err(key: &str) -> LuaError {
    let mut names: Vec<&str> = SETTINGS.iter().map(|d| d.key).collect();
    names.extend(TABLE_SETTINGS.iter().map(|decl| decl.key));
    unknown_setting(key, key, &names)
}

fn apply_setting(
    shared: &Arc<smelt_core::lua::LuaShared>,
    key: String,
    parsed: SettingValue,
) -> LuaResult<()> {
    shared
        .settings_overrides
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(key, parsed);
    if shared.external_effects_active() {
        crate::lua::try_with_runtime_host(|host| host.schedule_runtime_reconcile());
    }
    Ok(())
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

pub(super) fn register(
    lua: &Lua,
    smelt: &mlua::Table,
    shared: &Arc<smelt_core::lua::LuaShared>,
) -> LuaResult<()> {
    let settings_tbl = LuaMod::supported(
        lua,
        smelt,
        "settings",
        "Metatable-backed proxy table for preferences. Read and write scalar keys directly (`settings.foo = true`, `settings.compact_threshold = 0.65`) or iterate with `pairs`. Values are typed per the schema; type mismatches raise. `settings.notifications`, `settings.splits` and `settings.transcript` are Lua tables for plugin preferences. `settings.splits` maps a split key such as `diff` or `file_finder` to its default size (cells, a percentage such as 30%, or ratio:N/M); a size the user dragged wins. Transcript keys are `show_timestamps`, `view`, and `limits`; unknown keys raise, including on table replacement. Nested `view` and `limits` tables remain extensible. Available during configuration loading and in headless mode.",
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
    let mt_tbl = lua.create_table()?;
    let mt = LuaMod::extend_supported(lua, mt_tbl.clone(), "smelt.settings", Tier::Host);

    {
        let shared = Arc::clone(shared);
        let table_values = table_values.clone();
        mt.private_metamethod(
            "__index",
            &["_", "key"],
            move |lua, (_, key): (mlua::Value, String)| -> LuaResult<mlua::Value> {
                if table_setting_decl(&key).is_some() {
                    return table_values.raw_get(key);
                }
                let decl = setting_decl(&key).ok_or_else(|| unknown_key_err(&key))?;
                let desired = shared
                    .settings_overrides
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .get(&key)
                    .cloned();
                let value = desired
                    .or_else(|| {
                        smelt_core::host::try_with_core(|core| (decl.read)(&core.config.settings))
                    })
                    .or_else(|| crate::lua::try_with_runtime_host(|host| host.setting_value(&key))?)
                    .unwrap_or_else(|| (decl.read)(&ResolvedSettings::default()));
                setting_to_lua(lua, &value)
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
                if setting_decl(&key).is_none() {
                    if table_setting_decl(&key).is_some() {
                        let mlua::Value::Table(table) = value else {
                            return Err(LuaError::external(format!(
                                "smelt.settings.{key}: expected table, got {}",
                                value.type_name()
                            )));
                        };
                        let table = guard_table_setting(lua, &key, table)?;
                        table_values.raw_set(key, table)?;
                        return Ok(());
                    }
                    return Err(unknown_key_err(&key));
                }
                let parsed = lua_to_setting(&key, value)?;
                apply_setting(&shared, key, parsed)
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
                        let mut keys: Vec<String> =
                            SETTINGS.iter().map(|decl| decl.key.to_string()).collect();
                        keys.extend(TABLE_SETTINGS.iter().map(|decl| decl.key.to_string()));
                        keys.sort_by_key(|key| {
                            SETTINGS
                                .iter()
                                .position(|decl| decl.key == key.as_str())
                                .unwrap_or(SETTINGS.len())
                        });

                        let idx = match prev_key {
                            None => 0,
                            Some(k) => match keys.iter().position(|key| key == &k) {
                                Some(i) => i + 1,
                                None => keys.len(),
                            },
                        };
                        if idx >= keys.len() {
                            return Ok((mlua::Value::Nil, mlua::Value::Nil));
                        }
                        let key = &keys[idx];
                        if let Some(decl) = setting_decl(key) {
                            let desired = shared
                                .settings_overrides
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .get(key)
                                .cloned();
                            let value = desired
                                .or_else(|| {
                                    smelt_core::host::try_with_core(|core| {
                                        (decl.read)(&core.config.settings)
                                    })
                                })
                                .or_else(|| {
                                    crate::lua::try_with_runtime_host(|host| {
                                        host.setting_value(decl.key)
                                    })?
                                });
                            let value =
                                value.unwrap_or_else(|| (decl.read)(&ResolvedSettings::default()));
                            let value = setting_to_lua(lua, &value)?;
                            return Ok((mlua::Value::String(lua.create_string(key)?), value));
                        }
                        let value = table_values.raw_get::<mlua::Value>(key.as_str())?;
                        Ok((mlua::Value::String(lua.create_string(key)?), value))
                    })?;
                Ok((next, mlua::Value::Nil, mlua::Value::Nil))
            },
        )?;
    }

    settings_tbl.fn_(
        "schema",
        "Return the settings schema as an array of `{ key, kind, choices? }` rows. `kind` is `\"bool\"`, `\"number\"`, or `\"string\"`. `choices` is present for `\"string\"` keys with a closed value set. Useful for config tooling and introspection.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            let out = lua.create_table()?;
            for decl in SETTINGS {
                let row = lua.create_table()?;
                row.set("key", decl.key)?;
                row.set(
                    "kind",
                    match decl.kind {
                        SettingKind::Bool => "bool",
                        SettingKind::Number => "number",
                        SettingKind::String => "string",
                    },
                )?;
                if let Some(choices) = decl.choices {
                    let arr = lua.create_table()?;
                    for (i, c) in choices.iter().enumerate() {
                        arr.set(i + 1, *c)?;
                    }
                    row.set("choices", arr)?;
                }
                out.push(row)?;
            }
            Ok(out)
        },
    )?;

    settings_tbl.tbl.set_metatable(Some(mt_tbl))?;
    Ok(())
}
