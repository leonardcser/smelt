//! `smelt.state` - per-plugin state. `smelt.state.get(name)` lives in
//! bundled Lua, and the host carries its tables across reloads
//! ([`crate::lua::carried_state`]); this module supplies the file I/O
//! primitives that `smelt.state.persistent(name)` builds on.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::value;
use mlua::prelude::*;
use std::path::{Path, PathBuf};

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, state_root: &Path) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "state",
        "Per-plugin state. `smelt.state.get(name)` returns a table of plain data that survives `/reload` but not restart; `smelt.state.persistent(name)` returns a JSON-backed wrapper that survives restarts too.",
        Tier::Host,
    )?;
    let plugin_state_dir = state_root.join("plugins");
    let prediction_dir = plugin_state_dir.clone();
    m.private_live_only_fn(
        "__compact_sample",
        &["key", "sample"],
        move |_, (key, sample): (String, f64)| {
            record_sample(&prediction_dir, key, sample).map_err(LuaError::external)
        },
    )?;
    let load_state_dir = plugin_state_dir.clone();
    m.private_fn(
        "__load",
        &["name"],
        move |lua, name: String| -> LuaResult<mlua::Table> {
            let path = state_path(&load_state_dir, &name);
            let Ok(raw) = std::fs::read_to_string(&path) else {
                return lua.create_table();
            };
            let json: serde_json::Value =
                serde_json::from_str(&raw).unwrap_or(serde_json::Value::Object(Default::default()));
            match value::from_json(lua, &json)? {
                mlua::Value::Table(t) => Ok(t),
                _ => lua.create_table(),
            }
        },
    )?;
    m.private_live_only_fn(
        "__save",
        &["name", "value"],
        move |lua, (name, state): (String, mlua::Value)| -> LuaResult<()> {
            let json = value::to_json(lua, &state)?;
            let serialized = serde_json::to_string(&json)
                .map_err(|e| LuaError::RuntimeError(format!("smelt.state.__save: {e}")))?;
            let path = state_path(&plugin_state_dir, &name);
            save_state_json(&path, &serialized)
                .map_err(|e| LuaError::RuntimeError(format!("smelt.state.__save: {e}")))?;
            Ok(())
        },
    )?;
    Ok(())
}

type Samples = std::collections::BTreeMap<String, Vec<f64>>;

// Lock a stable sibling, not the JSON file replaced by the atomic rename.
fn record_sample(dir: &Path, key: String, sample: f64) -> std::io::Result<Samples> {
    std::fs::create_dir_all(dir)?;
    let path = state_path(dir, "compact_prediction");
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    let mut history: Samples = match std::fs::read(&path) {
        Ok(raw) => serde_json::from_slice(&raw)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Samples::new(),
        Err(err) => return Err(err),
    };
    let samples = history.entry(key).or_default();
    samples.push(sample);
    samples.drain(..samples.len().saturating_sub(32));
    save_state_json(&path, &serde_json::to_string(&history)?)?;
    Ok(history)
}

fn state_path(plugin_state_dir: &Path, name: &str) -> PathBuf {
    plugin_state_dir.join(format!("{name}.json"))
}

fn save_state_json(path: &Path, serialized: &str) -> std::io::Result<()> {
    smelt_tools::fs::write_atomic(path, serialized.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_compaction_samples_survive_independent_writers() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for i in 0..8 {
                let path = dir.path();
                scope.spawn(move || record_sample(path, "model".into(), f64::from(i)).unwrap());
            }
        });
        let history = record_sample(dir.path(), "other".into(), 1.0).unwrap();
        assert_eq!(history["model"].len(), 8);
    }

    #[test]
    fn save_state_json_replaces_target_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugins").join("upgrade.json");

        save_state_json(&path, "{\"version\":1}").unwrap();
        save_state_json(&path, "{\"version\":2}").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"version\":2}");
        assert!(!path.with_extension("json.tmp").exists());
    }
}
