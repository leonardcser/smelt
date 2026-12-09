//! `smelt.state` carried from a retiring generation's VM into its
//! replacement.
//!
//! Only plain data crosses: `nil`, booleans, numbers and strings, and tables
//! of them without metatables, keyed by booleans, numbers or strings. Values
//! keep their exact Lua type, so integers stay integers and number keys stay
//! numbers. Each table must be reachable once: a table shared between two
//! places, or one that contains itself, would come back as separate copies.
//! Anything else stays behind, and [`CarriedState::problems`] names its key
//! path.

use mlua::prelude::*;
use std::cmp::Ordering;
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq)]
enum Key {
    Boolean(bool),
    Integer(i64),
    Number(f64),
    String(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq)]
enum Value {
    Boolean(bool),
    Integer(i64),
    Number(f64),
    String(Vec<u8>),
    Table(Vec<(Key, Value)>),
}

/// The `smelt.state` slots of one generation, ready to install in another VM.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CarriedState {
    slots: Vec<(Key, Value)>,
    problems: Vec<String>,
}

impl CarriedState {
    /// Copy the slots of `root`, the table `smelt.state.get` hands out.
    pub fn capture(root: &LuaTable) -> LuaResult<Self> {
        let mut capture = Capture::default();
        let slots = capture.table(root, &mut Vec::new())?;
        Ok(Self {
            slots,
            problems: capture.problems,
        })
    }

    /// One line per value that stayed behind, naming its key path.
    pub fn problems(&self) -> &[String] {
        &self.problems
    }

    /// Build the carried slots as a fresh table in `lua`.
    pub fn install(&self, lua: &Lua) -> LuaResult<LuaTable> {
        build_table(lua, &self.slots)
    }
}

#[derive(Default)]
struct Capture {
    /// Every table copied so far, by identity, with its key path.
    seen: HashMap<usize, String>,
    problems: Vec<String>,
}

impl Capture {
    fn table(&mut self, table: &LuaTable, path: &mut Vec<Key>) -> LuaResult<Vec<(Key, Value)>> {
        let mut entries = Vec::new();
        for pair in table.pairs::<LuaValue, LuaValue>() {
            let (key, value) = pair?;
            entries.push((key, value));
        }
        let mut copied = Vec::with_capacity(entries.len());
        let mut keyed = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            match key_of(&key) {
                Some(key) => keyed.push((key, value)),
                None => self.problem(
                    path,
                    format!("has a {} key, which cannot be carried", key.type_name()),
                ),
            }
        }
        keyed.sort_by(|(a, _), (b, _)| key_order(a, b));
        for (key, value) in keyed {
            path.push(key);
            if let Some(value) = self.value(value, path)? {
                copied.push((path.last().cloned().expect("pushed key"), value));
            }
            path.pop();
        }
        Ok(copied)
    }

    fn value(&mut self, value: LuaValue, path: &mut Vec<Key>) -> LuaResult<Option<Value>> {
        Ok(Some(match value {
            LuaValue::Boolean(value) => Value::Boolean(value),
            LuaValue::Integer(value) => Value::Integer(value),
            LuaValue::Number(value) => Value::Number(value),
            LuaValue::String(value) => Value::String(value.as_bytes().to_vec()),
            LuaValue::Table(table) => {
                if table.metatable().is_some() {
                    self.problem(path, "is a table with a metatable".to_string());
                    return Ok(None);
                }
                let identity = table.to_pointer() as usize;
                if let Some(first) = self.seen.get(&identity) {
                    let message = format!("is the same table as {first}");
                    self.problem(path, message);
                    return Ok(None);
                }
                self.seen.insert(identity, display_path(path));
                Value::Table(self.table(&table, path)?)
            }
            other => {
                self.problem(path, format!("is a {}", other.type_name()));
                return Ok(None);
            }
        }))
    }

    fn problem(&mut self, path: &[Key], what: String) {
        self.problems.push(format!("{} {what}", display_path(path)));
    }
}

fn key_of(value: &LuaValue) -> Option<Key> {
    match value {
        LuaValue::Boolean(key) => Some(Key::Boolean(*key)),
        LuaValue::Integer(key) => Some(Key::Integer(*key)),
        LuaValue::Number(key) => Some(Key::Number(*key)),
        LuaValue::String(key) => Some(Key::String(key.as_bytes().to_vec())),
        _ => None,
    }
}

/// A stable order, so problems read the same on every reload.
fn key_order(a: &Key, b: &Key) -> Ordering {
    fn rank(key: &Key) -> u8 {
        match key {
            Key::Boolean(_) => 0,
            Key::Integer(_) | Key::Number(_) => 1,
            Key::String(_) => 2,
        }
    }
    fn number(key: &Key) -> f64 {
        match key {
            Key::Integer(value) => *value as f64,
            Key::Number(value) => *value,
            _ => 0.0,
        }
    }
    rank(a).cmp(&rank(b)).then_with(|| match (a, b) {
        (Key::Boolean(a), Key::Boolean(b)) => a.cmp(b),
        (Key::String(a), Key::String(b)) => a.cmp(b),
        _ => number(a).total_cmp(&number(b)),
    })
}

/// `name.field[1]["two words"]`, as Lua code would reach the value from
/// `smelt.state.get("name")`.
fn display_path(path: &[Key]) -> String {
    let mut out = String::new();
    for (index, key) in path.iter().enumerate() {
        match key {
            Key::String(bytes) => {
                let text = String::from_utf8_lossy(bytes);
                let identifier = !text.is_empty()
                    && !text.starts_with(|c: char| c.is_ascii_digit())
                    && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                if index == 0 {
                    out.push_str(&format!("smelt.state.get({text:?})"));
                } else if identifier {
                    out.push('.');
                    out.push_str(&text);
                } else {
                    out.push_str(&format!("[{text:?}]"));
                }
            }
            Key::Boolean(value) => out.push_str(&format!("[{value}]")),
            Key::Integer(value) => out.push_str(&format!("[{value}]")),
            Key::Number(value) => out.push_str(&format!("[{value}]")),
        }
    }
    if out.is_empty() {
        out.push_str("smelt.state");
    }
    out
}

fn build_table(lua: &Lua, entries: &[(Key, Value)]) -> LuaResult<LuaTable> {
    let table = lua.create_table()?;
    for (key, value) in entries {
        table.raw_set(build_key(lua, key)?, build_value(lua, value)?)?;
    }
    Ok(table)
}

fn build_key(lua: &Lua, key: &Key) -> LuaResult<LuaValue> {
    Ok(match key {
        Key::Boolean(value) => LuaValue::Boolean(*value),
        Key::Integer(value) => LuaValue::Integer(*value),
        Key::Number(value) => LuaValue::Number(*value),
        Key::String(value) => LuaValue::String(lua.create_string(value)?),
    })
}

fn build_value(lua: &Lua, value: &Value) -> LuaResult<LuaValue> {
    Ok(match value {
        Value::Boolean(value) => LuaValue::Boolean(*value),
        Value::Integer(value) => LuaValue::Integer(*value),
        Value::Number(value) => LuaValue::Number(*value),
        Value::String(value) => LuaValue::String(lua.create_string(value)?),
        Value::Table(entries) => LuaValue::Table(build_table(lua, entries)?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn carry(source: &str) -> (Lua, LuaTable, Vec<String>) {
        let from = Lua::new();
        let root: LuaTable = from.load(source).eval().unwrap();
        let carried = CarriedState::capture(&root).unwrap();
        let to = Lua::new();
        let table = carried.install(&to).unwrap();
        let problems = carried.problems().to_vec();
        (to, table, problems)
    }

    #[test]
    fn plain_data_keeps_exact_types() {
        let (lua, root, problems) = carry(
            r#"return { plugin = { n = 3, f = 1.5, s = "x", off = false,
                list = { "a", "b" }, [2] = "two", [true] = "yes", nested = {} } }"#,
        );
        assert!(problems.is_empty(), "{problems:?}");
        lua.globals().set("root", root).unwrap();
        let ok: bool = lua
            .load(
                r#"local p = root.plugin
                return math.type(p.n) == "integer" and math.type(p.f) == "float"
                    and p.s == "x" and p.off == false and #p.list == 2
                    and p[2] == "two" and p["2"] == nil and p[true] == "yes"
                    and next(p.nested) == nil"#,
            )
            .eval()
            .unwrap();
        assert!(ok);
    }

    #[test]
    fn values_that_cannot_cross_are_named_by_path() {
        let (lua, root, problems) = carry(
            r#"local shared = {}
            local cycle = {}
            cycle.self = cycle
            return { panel = { open = true, timer = function() end, a = shared, b = shared,
                cycle = cycle, proxy = setmetatable({}, {}), [{}] = 1,
                ["two words"] = { coroutine.create(function() end) } } }"#,
        );
        assert_eq!(
            problems,
            [
                r#"smelt.state.get("panel") has a table key, which cannot be carried"#,
                r#"smelt.state.get("panel").b is the same table as smelt.state.get("panel").a"#,
                r#"smelt.state.get("panel").cycle.self is the same table as smelt.state.get("panel").cycle"#,
                r#"smelt.state.get("panel").proxy is a table with a metatable"#,
                r#"smelt.state.get("panel").timer is a function"#,
                r#"smelt.state.get("panel")["two words"][1] is a thread"#,
            ]
        );
        lua.globals().set("root", root).unwrap();
        let ok: bool = lua
            .load(
                r#"local p = root.panel
                return p.open == true and p.timer == nil and type(p.a) == "table"
                    and p.b == nil and p.cycle.self == nil and p.proxy == nil"#,
            )
            .eval()
            .unwrap();
        assert!(ok);
    }
}
