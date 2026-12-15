//! Function calling expects an object, not a top-level union. Keep the
//! argument shape unchanged and let serde enforce variant-specific constraints.
use schemars::{generate::SchemaSettings, JsonSchema};
use serde_json::{json, Map, Value};

#[derive(Debug)]
pub struct ToolSchemaError;

impl std::fmt::Display for ToolSchemaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "tool arguments must be an object or a union of objects; wrap other types in a struct",
        )
    }
}

impl std::error::Error for ToolSchemaError {}

pub(super) fn parameters<A: JsonSchema>() -> Result<Value, ToolSchemaError> {
    let mut schema = SchemaSettings::default()
        .with(|settings| {
            settings.meta_schema = None;
            settings.inline_subschemas = true;
        })
        .into_generator()
        .into_root_schema_for::<A>()
        .to_value();
    let root = schema.as_object_mut().ok_or(ToolSchemaError)?;
    if root.contains_key("allOf") {
        return Err(ToolSchemaError);
    }
    if let Some(union) = root.remove("oneOf").or_else(|| root.remove("anyOf")) {
        if root.contains_key("properties") || root.contains_key("anyOf") {
            return Err(ToolSchemaError);
        }
        merge_objects(root, union.as_array().ok_or(ToolSchemaError)?)?;
    }
    if root.get("type").is_none_or(|kind| kind != "object") {
        return Err(ToolSchemaError);
    }
    Ok(schema)
}

fn merge_objects(root: &mut Map<String, Value>, variants: &[Value]) -> Result<(), ToolSchemaError> {
    let first = variants.first().ok_or(ToolSchemaError)?;
    let mut required = first["required"].as_array().cloned().unwrap_or_default();
    let mut fields = std::collections::BTreeMap::<_, Vec<&Value>>::new();
    for variant in variants {
        if variant["type"] != "object" {
            return Err(ToolSchemaError);
        }
        required.retain(|key| {
            variant["required"]
                .as_array()
                .is_some_and(|keys| keys.contains(key))
        });
        for (name, field) in variant["properties"].as_object().ok_or(ToolSchemaError)? {
            let alternatives = fields.entry(name).or_default();
            if !alternatives.contains(&field) {
                alternatives.push(field);
            }
        }
    }
    let properties: Map<_, _> = fields
        .into_iter()
        .map(|(name, choices)| {
            let field = match choices.as_slice() {
                [only] => (*only).clone(),
                tags if tags.iter().all(|v| v["const"].is_string()) => {
                    let values: Vec<_> = tags.iter().map(|v| &v["const"]).collect();
                    json!({"type":"string", "enum":values})
                }
                _ => json!({"anyOf": choices}),
            };
            (name.clone(), field)
        })
        .collect();
    if variants.iter().all(|v| v["additionalProperties"] == false) {
        root.insert("additionalProperties".into(), Value::Bool(false));
    }
    root.insert("type".into(), json!("object"));
    root.insert("properties".into(), properties.into());
    root.insert("required".into(), required.into());
    Ok(())
}
