//! `smelt.settings` - typed preferences (bool, number, or string) as
//! direct field access via `__index`/`__newindex`. Writes before app
//! init are stored in `LuaShared.settings_overrides` for later pickup.
//! Unknown keys raise at the access site; type mismatches raise on
//! assignment.
//!
//! The scalar schema lives in `smelt_core::config::SETTINGS`. Table
//! settings are Lua tables behind a guard; the typed ones (`defaults`,
//! `remember`) parse on every write into the config Rust reads at startup.

use mlua::prelude::*;
use serde::de::DeserializeOwned;
use serde::Serialize;
use smelt_core::config::{setting_decl, ResolvedSettings, SettingKind, SettingValue, SETTINGS};
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;
use std::sync::Arc;

type SharedRef = Arc<smelt_core::lua::LuaShared>;

/// Parse a candidate table, store what Rust reads from it, and return the
/// table to keep.
type CommitTable = fn(&Lua, &SharedRef, mlua::Table) -> LuaResult<mlua::Table>;

struct TableSettingDecl {
    key: &'static str,
    init: fn(&Lua, &SharedRef) -> LuaResult<mlua::Table>,
    /// The keys the table accepts. `None` leaves it open.
    fields: Option<&'static [&'static str]>,
    /// `None` keeps tables as given.
    commit: Option<CommitTable>,
}

const STARTUP_FIELDS: &[&str] = &["model", "mode", "reasoning_effort"];

const TABLE_SETTINGS: &[TableSettingDecl] = &[
    TableSettingDecl {
        key: "wheel",
        init: |lua, shared| commit_wheel(lua, shared, lua.create_table()?),
        fields: Some(&["lines", "max_lines", "smooth_ms"]),
        commit: Some(commit_wheel),
    },
    TableSettingDecl {
        key: "notifications",
        init: |lua, _| {
            let table = lua.create_table()?;
            table.set("turn_end", false)?;
            Ok(table)
        },
        fields: None,
        commit: None,
    },
    TableSettingDecl {
        key: "transcript",
        init: |lua, _| {
            let table = lua.create_table()?;
            table.set("preset", "default")?;
            table.set("view", lua.create_table()?)?;
            table.set("limits", lua.create_table()?)?;
            Ok(table)
        },
        fields: Some(&["preset", "show_timestamps", "view", "limits"]),
        commit: None,
    },
    TableSettingDecl {
        key: "directory_roots",
        init: |lua, _| lua.create_sequence_from(["~"]),
        fields: None,
        commit: Some(commit_directory_roots),
    },
    TableSettingDecl {
        key: "editor",
        init: |lua, _| {
            let table = lua.create_table()?;
            table.set("default", "internal")?;
            Ok(table)
        },
        fields: Some(&["default"]),
        commit: None,
    },
    TableSettingDecl {
        key: "splits",
        init: |lua, _| lua.create_table(),
        fields: None,
        commit: None,
    },
    TableSettingDecl {
        key: "defaults",
        init: |lua, shared| commit_defaults(lua, shared, lua.create_table()?),
        fields: Some(STARTUP_FIELDS),
        commit: Some(commit_defaults),
    },
    TableSettingDecl {
        key: "remember",
        init: |lua, shared| commit_remember(lua, shared, lua.create_table()?),
        fields: Some(STARTUP_FIELDS),
        commit: Some(commit_remember),
    },
];

fn table_setting_decl(key: &str) -> Option<&'static TableSettingDecl> {
    TABLE_SETTINGS.iter().find(|decl| decl.key == key)
}

fn commit_wheel(lua: &Lua, _: &SharedRef, table: mlua::Table) -> LuaResult<mlua::Table> {
    use crate::app::scroll::WheelSettings;
    let mut opts = smelt_core::lua::options::LuaOptions::new(table, "smelt.settings.wheel");
    let lines = opts.get::<Option<u16>>("lines")?.unwrap_or(1);
    let max_lines = opts
        .get::<Option<u16>>("max_lines")?
        .unwrap_or(3.max(lines));
    if lines == 0 || max_lines < lines {
        return Err(LuaError::external(
            "smelt.settings.wheel: expected 1 <= lines <= max_lines",
        ));
    }
    let smooth_ms = opts.get::<Option<u16>>("smooth_ms")?.unwrap_or_default();
    if smooth_ms > 1000 {
        return Err(LuaError::external(
            "smelt.settings.wheel.smooth_ms: maximum is 1000",
        ));
    }
    let normalized = lua.create_table()?;
    normalized.set("lines", lines)?;
    normalized.set("max_lines", max_lines)?;
    normalized.set("smooth_ms", smooth_ms)?;
    lua.set_app_data(WheelSettings {
        lines,
        max_lines,
        smooth_ms,
    });
    Ok(normalized)
}

fn commit_defaults(lua: &Lua, shared: &SharedRef, table: mlua::Table) -> LuaResult<mlua::Table> {
    let (defaults, table) = parse_table("defaults", lua, &table)?;
    *shared.defaults.lock().unwrap_or_else(|e| e.into_inner()) = defaults;
    changed(shared);
    Ok(table)
}

fn commit_remember(lua: &Lua, shared: &SharedRef, table: mlua::Table) -> LuaResult<mlua::Table> {
    let (remember, table) = parse_table("remember", lua, &table)?;
    *shared.remember.lock().unwrap_or_else(|e| e.into_inner()) = remember;
    changed(shared);
    Ok(table)
}

fn commit_directory_roots(_: &Lua, _: &SharedRef, table: mlua::Table) -> LuaResult<mlua::Table> {
    let mut entries = 0;
    for pair in table.clone().pairs::<mlua::Value, mlua::Value>() {
        let (_, value) = pair?;
        entries += 1;
        if entries > table.raw_len() || !value.is_string() {
            return Err(LuaError::external(
                "smelt.settings.directory_roots: expected a list of paths",
            ));
        }
    }
    Ok(table)
}

/// Parse `table` as `T`, and return it with the table it normalizes to:
/// every field present, defaults filled in.
fn parse_table<T: DeserializeOwned + Serialize>(
    key: &str,
    lua: &Lua,
    table: &mlua::Table,
) -> LuaResult<(T, mlua::Table)> {
    let json = smelt_core::lua::value::table_to_json(lua, table)?;
    let parsed: T = serde_json::from_value(json)
        .map_err(|error| LuaError::external(format!("smelt.settings.{key}: {error}")))?;
    let normalized = serde_json::to_value(&parsed).map_err(LuaError::external)?;
    match smelt_core::lua::value::from_json(lua, &normalized)? {
        mlua::Value::Table(normalized) => Ok((parsed, normalized)),
        other => Err(LuaError::external(format!(
            "smelt.settings.{key}: expected a table, got {}",
            other.type_name()
        ))),
    }
}

/// Let a live runtime pick up a changed setting.
fn changed(shared: &SharedRef) {
    if shared.is_live() {
        crate::lua::try_with_app(|app| app.schedule_runtime_reconcile());
    }
}

/// `smelt.settings.<path>: unknown setting`, naming the closest of `known`.
fn unknown_setting(path: &str, key: &str, known: &[&str]) -> LuaError {
    LuaError::external(
        match smelt_buffer::text::closest(key, known.iter().copied()) {
            Some(name) => format!("smelt.settings.{path}: unknown setting, did you mean {name}?"),
            None => format!("smelt.settings.{path}: unknown setting"),
        },
    )
}

impl TableSettingDecl {
    fn check_field(&self, field: &str) -> LuaResult<()> {
        match self.fields {
            Some(fields) if !fields.contains(&field) => Err(unknown_setting(
                &format!("{}.{field}", self.key),
                field,
                fields,
            )),
            _ => Ok(()),
        }
    }

    /// Validate a whole table assigned to this setting and return the
    /// guarded table to keep.
    fn assign(
        &'static self,
        lua: &Lua,
        shared: &SharedRef,
        table: mlua::Table,
    ) -> LuaResult<mlua::Table> {
        if self.fields.is_some() {
            for pair in table.clone().pairs::<mlua::Value, mlua::Value>() {
                let (field, _) = pair?;
                let mlua::Value::String(field) = field else {
                    return Err(LuaError::external(format!(
                        "smelt.settings.{}: expected string keys, got {}",
                        self.key,
                        field.type_name()
                    )));
                };
                self.check_field(&field.to_string_lossy())?;
            }
        }
        let table = match self.commit {
            Some(commit) => commit(lua, shared, table)?,
            None => table,
        };
        self.guard(lua, shared, table)
    }

    /// Guard `table` so reads and writes of unknown fields raise. An open
    /// table is guarded in place, where only new keys reach `__newindex`. A
    /// typed table sits behind a proxy, so every write parses before it
    /// lands.
    fn guard(
        &'static self,
        lua: &Lua,
        shared: &SharedRef,
        table: mlua::Table,
    ) -> LuaResult<mlua::Table> {
        let Some(fields) = self.fields else {
            return Ok(table);
        };
        let mt = lua.create_table()?;
        let Some(commit) = self.commit else {
            mt.set(
                "__index",
                lua.create_function(move |_, (_, field): (mlua::Table, String)| {
                    self.check_field(&field)?;
                    Ok(mlua::Value::Nil)
                })?,
            )?;
            mt.set(
                "__newindex",
                lua.create_function(
                    move |_, (table, field, value): (mlua::Table, String, mlua::Value)| {
                        self.check_field(&field)?;
                        table.raw_set(field, value)
                    },
                )?,
            )?;
            table.set_metatable(Some(mt))?;
            return Ok(table);
        };
        let values = table.clone();
        mt.set(
            "__index",
            lua.create_function(move |_, (_, field): (mlua::Table, String)| {
                self.check_field(&field)?;
                values.raw_get::<mlua::Value>(field)
            })?,
        )?;
        let values = table.clone();
        let shared = Arc::clone(shared);
        mt.set(
            "__newindex",
            lua.create_function(
                move |lua, (_, field, value): (mlua::Table, String, mlua::Value)| {
                    self.check_field(&field)?;
                    let candidate = lua.create_table()?;
                    for pair in values.clone().pairs::<mlua::Value, mlua::Value>() {
                        let (key, value) = pair?;
                        candidate.raw_set(key, value)?;
                    }
                    candidate.raw_set(field, value)?;
                    let normalized = commit(lua, &shared, candidate)?;
                    for field in fields {
                        values.raw_set(*field, normalized.raw_get::<mlua::Value>(*field)?)?;
                    }
                    Ok(())
                },
            )?,
        )?;
        mt.set(
            "__pairs",
            lua.create_function(move |lua, _: mlua::Table| {
                let next: mlua::Function = lua.globals().get("next")?;
                Ok((next, table.clone(), mlua::Value::Nil))
            })?,
        )?;
        let proxy = lua.create_table()?;
        proxy.set_metatable(Some(mt))?;
        Ok(proxy)
    }
}

/// Every settings key, in `pairs` order: scalar settings, then table settings.
fn setting_keys() -> impl Iterator<Item = &'static str> {
    SETTINGS
        .iter()
        .map(|decl| decl.key)
        .chain(TABLE_SETTINGS.iter().map(|decl| decl.key))
}

fn unknown_key_err(key: &str) -> LuaError {
    let names: Vec<&str> = setting_keys().collect();
    unknown_setting(key, key, &names)
}

fn apply_setting(shared: &SharedRef, key: String, parsed: SettingValue) -> LuaResult<()> {
    if matches!(key.as_str(), "control" | "control_approver") {
        smelt_core::lua::require_local()?;
    }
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
        .or_else(|| crate::lua::try_with_app(|app| (decl.read)(&app.core.config.settings)))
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
    let settings_tbl = LuaMod::public(
        lua,
        smelt,
        "settings",
        "Metatable-backed proxy table for preferences. Read and write scalar keys directly (`settings.foo = true`, `settings.compact_threshold = 0.65`) or iterate with `pairs`. Values are typed per the schema; type mismatches raise. Every scalar key publishes its value as the `settings_<key>` signal, such as `settings_vim`. Vertical wheel speed ranges from `settings.wheel.lines` visual rows per tick (default 1) to `settings.wheel.max_lines` (default `max(3, lines)`). Equal positive integers disable acceleration. `settings.wheel.smooth_ms` sets animation time (0-1000 ms, default 0). `settings.defaults` and `settings.remember` hold startup choices with fields `model`, `mode` and `reasoning_effort`: `defaults` sets the strings a fresh session starts from, and `remember` takes `false` for a field that should start from `defaults` instead of the last-used pick (every field defaults to `true`). CLI flags and resumed sessions still win. `settings.editor.default` selects `internal` or `external` for file links and pickers. `settings.notifications`, `settings.splits` and `settings.transcript` are Lua tables for plugin preferences. `settings.directory_roots` lists the directories that the `/workspace` and `/access` pickers search, `{ '~' }` by default; entries may start with `~` or use `$VAR`. `settings.splits` maps a split key such as `diff` or `file_finder` to its default size (cells, a percentage such as 30%, or ratio:N/M); a size the user dragged wins. Transcript keys are `preset` (`'condensed'`, `'default'` or `'full'`), `show_timestamps`, `view`, and `limits`. Unknown keys raise in `defaults`, `remember` and `transcript`, including on table replacement; replacing `defaults` or `remember` resets the fields it omits. Nested `view` and `limits` tables remain extensible. Available during configuration loading and in headless mode.",
        Tier::Host,
    )?;
    // Keep table settings behind the proxy so replacing an existing table is validated too.
    let table_values = lua.create_table()?;
    for decl in TABLE_SETTINGS {
        let table = (decl.init)(lua, shared)?;
        table_values.raw_set(decl.key, decl.guard(lua, shared, table)?)?;
    }
    let mt_tbl = lua.create_table()?;
    let mt = LuaMod::extend(lua, mt_tbl.clone(), "smelt.settings", Tier::Host);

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
                let decl = table_setting_decl(&key).ok_or_else(|| unknown_key_err(&key))?;
                let mlua::Value::Table(table) = value else {
                    return Err(LuaError::external(format!(
                        "smelt.settings.{key}: expected table, got {}",
                        value.type_name()
                    )));
                };
                let table = decl.assign(lua, &shared, table)?;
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
