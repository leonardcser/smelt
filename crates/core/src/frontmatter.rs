//! `---`-delimited YAML frontmatter in markdown documents.

/// Split frontmatter from `content`: the flat key/value and list fields as a
/// JSON object, and the body after the closing `---`. Blank lines before the
/// opening `---` are allowed. `None` when `content` does not start with
/// frontmatter.
pub fn split(content: &str) -> Option<(serde_json::Value, &str)> {
    let content = smelt_buffer::text::trim_start_whitespace(content);
    let rest = content.strip_prefix("---")?;
    let end = rest.find("\n---")?;
    let body = content.get(3 + end + 4..).unwrap_or("");
    Some((yaml_to_json(&rest[..end]), body))
}

/// Flat YAML: `key: value` scalars, `key:` followed by `- item` lists, and
/// scalars that continue on indented lines, folded with spaces.
fn yaml_to_json(yaml: &str) -> serde_json::Value {
    use serde_json::Value;
    let mut map = serde_json::Map::new();
    // The key the following lines may continue.
    let mut open: Option<String> = None;

    for line in yaml.lines() {
        let trimmed = smelt_buffer::text::trim_whitespace(line);
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(value) = open.as_ref().and_then(|key| map.get_mut(key)) {
            if let Some(item) = trimmed.strip_prefix('-') {
                if let Value::Array(items) = value {
                    let item = smelt_buffer::text::trim_whitespace(item);
                    items.push(Value::String(unquote(item)));
                }
                continue;
            }
            if line.starts_with(char::is_whitespace) {
                let folded = match value {
                    Value::String(text) if !text.is_empty() => format!("{text} {trimmed}"),
                    _ => trimmed.to_owned(),
                };
                *value = Value::String(folded);
                continue;
            }
        }
        open = None;
        if let Some((key, val)) = trimmed.split_once(':') {
            let key = smelt_buffer::text::trim_whitespace(key).to_owned();
            let val = smelt_buffer::text::trim_whitespace(val);
            let value = if val.is_empty() {
                Value::Array(Vec::new())
            } else {
                Value::String(unquote(val))
            };
            map.insert(key.clone(), value);
            open = Some(key);
        }
    }
    Value::Object(map)
}

fn unquote(s: &str) -> String {
    let mut graphemes = smelt_buffer::cell_width::grapheme_indices(s);
    let Some((_, first)) = graphemes.next() else {
        return String::new();
    };
    let Some((last_start, last)) = graphemes.next_back() else {
        return s.to_string();
    };
    let quote = first.chars().next().unwrap();
    if matches!(quote, '"' | '\'') && last.ends_with(quote) {
        return s[first.len()..last_start].to_string();
    }
    s.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_reads_scalars_lists_and_folded_lines() {
        let (fields, body) = split(
            "\n---\nname: \"demo\"\ntags:\n  - a\n  - 'b'\ndescription: first\n  second\nempty:\n---\nbody",
        )
        .unwrap();
        assert_eq!(
            fields,
            serde_json::json!({
                "name": "demo",
                "tags": ["a", "b"],
                "description": "first second",
                "empty": [],
            })
        );
        assert_eq!(body, "\nbody");
        assert!(split("no frontmatter").is_none());
        assert!(split("---\nname: x\nno closer").is_none());
    }

    #[test]
    fn frontmatter_values_keep_graphemes_atomic() {
        let parsed = yaml_to_json("key:  \u{301}value\u{600} ");
        assert_eq!(parsed["key"], " \u{301}value\u{600} ");
        assert_eq!(unquote("\"\u{301}value\u{600}\""), "value");
    }
}
