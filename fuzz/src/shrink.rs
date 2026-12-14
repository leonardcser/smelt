//! Generic structural shrinker over a JSON input.
//!
//! Byte-level minimizers make libFuzzer inputs shorter but say nothing about
//! which parts of the decoded input matter. This works on the JSON form of
//! any target's input instead: delta debugging removes elements from every
//! array in the tree, then scalars shrink (strings to empty or shorter
//! prefixes, integers toward 0, booleans to false). Passes repeat until
//! neither changes anything.
//!
//! The `fails` predicate decides whether a candidate still reproduces the
//! failure. Candidates that no longer deserialize as the target's input
//! simply fail the predicate. Object members whose key starts with `_` are
//! annotations (`_about`, `_fix`) and are left alone.

use serde_json::Value;

/// Shrink `value` while `fails` keeps returning true.
pub fn shrink(mut value: Value, fails: impl Fn(&Value) -> bool) -> Value {
    loop {
        let before = value.clone();
        value = ddmin_arrays(value, &fails);
        value = shrink_scalars(value, &fails);
        if value == before {
            return value;
        }
    }
}

/// Delta debugging on every array, outermost first, so dropping whole
/// operations happens before their payloads are examined.
pub fn ddmin_arrays(mut value: Value, fails: impl Fn(&Value) -> bool) -> Value {
    // Shrinking the array at pre-order index `i` only changes its own
    // descendants, which come later, so indices up to `i` stay valid.
    let mut index = 0;
    while let Some(pointer) = paths(&value, |v| v.is_array()).into_iter().nth(index) {
        value = ddmin_array(value, &pointer, &fails);
        index += 1;
    }
    value
}

/// Pass A: drop one element at a time (back to front, so removals don't
/// shift untried indices) until a full sweep finds no reduction. Pass B:
/// drop chunks of descending power-of-two size.
fn ddmin_array(mut value: Value, pointer: &str, fails: impl Fn(&Value) -> bool) -> Value {
    let len = |value: &Value| {
        value
            .pointer(pointer)
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
    };
    let mut changed = true;
    while changed {
        changed = false;
        for i in (0..len(&value)).rev() {
            let candidate = without_range(&value, pointer, i, i + 1);
            if fails(&candidate) {
                value = candidate;
                changed = true;
            }
        }
    }
    let mut group = len(&value).max(2) / 2;
    while group >= 1 {
        let mut i = 0;
        while i + group <= len(&value) {
            let candidate = without_range(&value, pointer, i, i + group);
            if fails(&candidate) {
                value = candidate;
            } else {
                i += 1;
            }
        }
        group /= 2;
    }
    value
}

fn without_range(value: &Value, pointer: &str, start: usize, end: usize) -> Value {
    let mut candidate = value.clone();
    if let Some(array) = candidate.pointer_mut(pointer).and_then(Value::as_array_mut) {
        array.drain(start..end);
    }
    candidate
}

/// Shrink every string, integer and boolean independently. Strings try
/// empty first, then halve their prefix; integers try 0, then halve toward
/// 0; booleans try false.
pub fn shrink_scalars(mut value: Value, fails: impl Fn(&Value) -> bool) -> Value {
    // Scalar replacements never change the tree's shape, so the paths
    // collected up front stay valid for the whole pass.
    let scalars = paths(&value, |v| {
        v.is_string() || v.is_i64() || v.is_u64() || v.is_boolean()
    });
    for pointer in scalars {
        match value.pointer(&pointer).cloned() {
            Some(Value::Bool(true)) => {
                try_replace(&mut value, &pointer, Value::Bool(false), &fails);
            }
            Some(Value::String(original)) if !original.is_empty() => {
                if try_replace(&mut value, &pointer, Value::from(""), &fails) {
                    continue;
                }
                let mut len = original.chars().count();
                while len > 1 {
                    let prefix: String = original.chars().take(len / 2).collect();
                    if !try_replace(&mut value, &pointer, Value::from(prefix), &fails) {
                        break;
                    }
                    len /= 2;
                }
            }
            Some(Value::Number(number)) => {
                if let Some(n) = number.as_u64() {
                    shrink_integer(&mut value, &pointer, n, |n| n / 2, Value::from, &fails);
                } else if let Some(n) = number.as_i64() {
                    shrink_integer(&mut value, &pointer, n, |n| n / 2, Value::from, &fails);
                }
            }
            _ => {}
        }
    }
    value
}

fn shrink_integer<N: Copy + Default + PartialEq>(
    value: &mut Value,
    pointer: &str,
    mut current: N,
    halve: impl Fn(N) -> N,
    to_value: impl Fn(N) -> Value,
    fails: impl Fn(&Value) -> bool,
) {
    let zero = N::default();
    if current == zero || try_replace(value, pointer, to_value(zero), &fails) {
        return;
    }
    loop {
        let next = halve(current);
        if next == zero || !try_replace(value, pointer, to_value(next), &fails) {
            return;
        }
        current = next;
    }
}

/// Swap in `replacement` and keep it if the candidate still fails.
fn try_replace(
    value: &mut Value,
    pointer: &str,
    replacement: Value,
    fails: impl Fn(&Value) -> bool,
) -> bool {
    let Some(slot) = value.pointer_mut(pointer) else {
        return false;
    };
    let original = std::mem::replace(slot, replacement);
    if fails(value) {
        return true;
    }
    if let Some(slot) = value.pointer_mut(pointer) {
        *slot = original;
    }
    false
}

/// JSON pointers of every node matching `select`, in pre-order, skipping
/// `_`-prefixed annotation members.
fn paths(value: &Value, select: impl Fn(&Value) -> bool + Copy) -> Vec<String> {
    fn walk(
        v: &Value,
        pointer: String,
        select: impl Fn(&Value) -> bool + Copy,
        out: &mut Vec<String>,
    ) {
        if select(v) {
            out.push(pointer.clone());
        }
        match v {
            Value::Array(items) => {
                for (i, child) in items.iter().enumerate() {
                    walk(child, format!("{pointer}/{i}"), select, out);
                }
            }
            Value::Object(members) => {
                for (key, child) in members.iter().filter(|(key, _)| !key.starts_with('_')) {
                    let escaped = key.replace('~', "~0").replace('/', "~1");
                    walk(child, format!("{pointer}/{escaped}"), select, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(value, String::new(), select, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Build a scenario with `n` ops; op `i` is `{ "id": i }`.
    fn scenario_of_ids(n: usize) -> Value {
        let ops: Vec<Value> = (0..n).map(|i| json!({ "id": i })).collect();
        json!({ "vim": false, "mode": "read", "ops": ops })
    }

    fn ids_of(v: &Value) -> Vec<u64> {
        v.get("ops")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|o| o.get("id").and_then(|x| x.as_u64()))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn ddmin_minimizes_to_required_singletons() {
        let fails = |v: &Value| {
            let ids = ids_of(v);
            ids.contains(&3) && ids.contains(&7)
        };
        let initial = scenario_of_ids(20);
        assert!(fails(&initial), "initial scenario should fail");

        let shrunk = ddmin_arrays(initial, fails);
        assert_eq!(ids_of(&shrunk), vec![3, 7]);
    }

    #[test]
    fn ddmin_minimizes_to_first_required_when_only_one_needed() {
        let fails = |v: &Value| ids_of(v).contains(&5);
        let shrunk = ddmin_arrays(scenario_of_ids(10), fails);
        assert_eq!(ids_of(&shrunk), vec![5]);
    }

    #[test]
    fn ddmin_preserves_order_of_required_ops() {
        let fails = |v: &Value| {
            let ids = ids_of(v);
            let p2 = ids.iter().position(|i| *i == 2);
            let p8 = ids.iter().position(|i| *i == 8);
            matches!((p2, p8), (Some(a), Some(b)) if a < b)
        };
        let shrunk = ddmin_arrays(scenario_of_ids(15), fails);
        assert_eq!(ids_of(&shrunk), vec![2, 8]);
    }

    #[test]
    fn ddmin_reaches_nested_arrays() {
        let fails = |v: &Value| {
            v.pointer("/outer/0/inner")
                .and_then(Value::as_array)
                .is_some_and(|inner| inner.contains(&json!(9)))
        };
        let initial = json!({
            "outer": [
                { "inner": [1, 9, 3, [4, 5]] },
                { "inner": [6] }
            ]
        });
        let shrunk = ddmin_arrays(initial, fails);
        assert_eq!(shrunk, json!({ "outer": [{ "inner": [9] }] }));
    }

    #[test]
    fn scalars_shrink_unless_load_bearing() {
        let initial = json!({
            "ops": [
                { "id": 0, "payload": "aaaaaaaaaa", "flag": true },
                { "id": 1, "payload": "abcdefghij", "flag": true }
            ]
        });
        // Fails while op 1 keeps id 1 and a payload starting with "ab".
        let fails = |v: &Value| {
            v.pointer("/ops/1/payload")
                .and_then(Value::as_str)
                .is_some_and(|s| s.starts_with("ab"))
                && v.pointer("/ops/1/id").and_then(Value::as_u64) == Some(1)
        };
        let shrunk = shrink_scalars(initial, fails);
        assert_eq!(
            shrunk,
            json!({
                "ops": [
                    { "id": 0, "payload": "", "flag": false },
                    { "id": 1, "payload": "ab", "flag": false }
                ]
            })
        );
    }

    #[test]
    fn integers_halve_toward_zero() {
        let fails = |v: &Value| {
            v.get("count")
                .and_then(Value::as_i64)
                .is_some_and(|n| n.abs() >= 5)
        };
        assert_eq!(
            shrink_scalars(json!({ "count": 100 }), fails),
            json!({ "count": 6 })
        );
        assert_eq!(
            shrink_scalars(json!({ "count": -100 }), fails),
            json!({ "count": -6 })
        );
    }

    #[test]
    fn annotations_are_left_alone() {
        let initial = json!({ "_about": "keep me", "_fix": ["a", "b"], "ops": [1, 2] });
        let shrunk = shrink(initial, |_| true);
        assert_eq!(
            shrunk,
            json!({ "_about": "keep me", "_fix": ["a", "b"], "ops": [] })
        );
    }

    #[test]
    fn full_shrink_combines_arrays_and_scalars() {
        let fails = |v: &Value| {
            let ops = v.get("ops").and_then(|x| x.as_array());
            let Some(ops) = ops else { return false };
            ops.iter()
                .any(|op| op.get("payload").and_then(|x| x.as_str()) == Some("KEY"))
        };
        let scenario = json!({
            "vim": true,
            "mode": "read",
            "ops": [
                { "id": 0, "payload": "noise-a" },
                { "id": 1, "payload": "noise-b" },
                { "id": 2, "payload": "KEY" },
                { "id": 3, "payload": "noise-c" }
            ]
        });
        let shrunk = shrink(scenario, fails);
        assert_eq!(
            shrunk,
            json!({ "vim": false, "mode": "", "ops": [{ "id": 0, "payload": "KEY" }] })
        );
    }
}
