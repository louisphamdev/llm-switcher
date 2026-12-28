//! JSON Schema as each upstream accepts it.

use serde_json::{Map, Value, json};

use crate::js;

/// A lookahead or lookbehind. An upstream that uses RE2 refuses the whole request for one.
fn has_lookaround(pattern: &str) -> bool {
    pattern.match_indices("(?").any(|(i, _)| {
        let rest = &pattern[i + 2..];
        rest.strip_prefix('<').unwrap_or(rest).starts_with(['=', '!'])
    })
}

/// A tool schema that strict upstreams accept. A missing one becomes an object without properties.
pub fn sanitize(schema: &Value) -> Value {
    if schema.is_null() { json!({ "type": "object", "properties": {} }) } else { sanitize_node(schema) }
}

fn sanitize_node(schema: &Value) -> Value {
    let node = match schema {
        Value::Array(items) => return items.iter().map(sanitize_node).collect(),
        Value::Object(node) => node,
        other => return other.clone(),
    };
    let mut clean = Map::new();
    for (key, value) in node {
        let cleaned = match key.as_str() {
            "$schema" | "cache_control" | "encrypted" => continue,
            "format" if matches!(js::text(value), "uri" | "uri-reference") => continue,
            // Instance data: null is a value here, and nothing inside may change.
            "default" | "const" | "enum" | "examples" | "example" => value.clone(),
            // Strict upstreams answer "null is not of type array".
            _ if value.is_null() => continue,
            "pattern" if has_lookaround(js::text(value)) => continue,
            // A map of names. A parameter can have the name "properties".
            "properties" if value.is_object() => map_values(value, |p| match p.as_str() {
                // Shorthand of some MCP servers: the bare name of a type.
                Some(name) => sanitize_node(&json!({ "type": name })),
                None => sanitize_node(p),
            }),
            "patternProperties" | "$defs" | "definitions" if value.is_object() => map_values(value, sanitize_node),
            _ => sanitize_node(value),
        };
        clean.insert(key.clone(), cleaned);
    }
    // Vertex reads an empty schema as one without a type. A schema with `anyOf` or `$ref` gets no type.
    let typed = clean.get("type").is_some_and(js::truthy);
    let shaped = clean.get("properties").is_some_and(js::truthy);
    if !typed && (shaped || clean.is_empty()) {
        clean.insert("type".into(), "object".into());
    }
    if clean.get("type").is_some_and(|t| t == "object") && !shaped {
        clean.insert("properties".into(), json!({}));
    }
    clean.into()
}

fn map_values(object: &Value, f: impl Fn(&Value) -> Value) -> Value {
    object.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), f(v))).collect::<Map<_, _>>().into()
}

/// The Antigravity CLI writes `OBJECT` and `STRING`; JSON Schema has lower case.
pub fn lower_types(schema: &Value) -> Value {
    match schema {
        Value::Array(items) => items.iter().map(lower_types).collect(),
        Value::Object(node) => node
            .iter()
            .map(|(k, v)| {
                let lowered = match k.as_str() {
                    "type" if v.is_string() => js::text(v).to_lowercase().into(),
                    "properties" if v.is_object() => map_values(v, lower_types),
                    "items" | "anyOf" | "oneOf" | "allOf" => lower_types(v),
                    _ => v.clone(),
                };
                (k.clone(), lowered)
            })
            .collect::<Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

/// Gemini refuses a nested object without properties, such as a free-form `env` map. One optional key
/// keeps the type an object. The key leaves the arguments again in [`strip_placeholders`].
const PLACEHOLDER: &str = "_placeholder";

fn placeholder_properties() -> Value {
    json!({ PLACEHOLDER: { "type": "boolean", "description": "Unused. Leave unset." } })
}

fn is_padded(schema: &Value) -> bool {
    schema["properties"] == placeholder_properties()
}

/// Removes the placeholder key wherever the schema that went upstream was padded, and only there.
pub fn strip_placeholders(value: &mut Value, schema: &Value) -> bool {
    if !schema.is_object() {
        return false;
    }
    let mut changed = false;
    match value {
        Value::Array(items) => {
            if js::truthy(&schema["items"]) {
                items.iter_mut().for_each(|v| changed |= strip_placeholders(v, &schema["items"]));
            }
            return changed;
        }
        Value::Object(object) => {
            if is_padded(schema) {
                return object.shift_remove(PLACEHOLDER).is_some();
            }
            for (key, item) in object.iter_mut() {
                if let Some(sub) = schema["properties"].get(key) {
                    changed |= strip_placeholders(item, sub);
                }
            }
        }
        _ => return false,
    }
    // A branch that declares a real `_placeholder` makes the key the client's own.
    let branches = schema["anyOf"].as_array().map_or(&[][..], Vec::as_slice);
    let declared = branches.iter().any(|b| !is_padded(b) && b["properties"].get(PLACEHOLDER).is_some());
    for branch in branches.iter().filter(|b| !(declared && is_padded(b))) {
        changed |= strip_placeholders(value, branch);
    }
    changed
}

fn has_padding(schema: &Value) -> bool {
    schema.is_object()
        && (is_padded(schema)
            || schema["properties"].as_object().is_some_and(|p| p.values().any(has_padding))
            || has_padding(&schema["items"])
            || schema["anyOf"].as_array().is_some_and(|b| b.iter().any(has_padding)))
}

/// The upstream name and the sent schema of each tool with a padded schema, for a Vertex or a chat body.
pub fn padded_tools(body: &Value) -> Vec<(String, Value)> {
    let mut padded: Vec<(String, Value)> = Vec::new();
    for tool in body["tools"].as_array().into_iter().flatten() {
        let declarations = match &tool["functionDeclarations"] {
            Value::Array(list) => list.as_slice(),
            _ => std::slice::from_ref(&tool["function"]),
        };
        for d in declarations {
            if let Some(name) = js::non_empty(&d["name"]).filter(|_| has_padding(&d["parameters"])) {
                padded.retain(|(n, _)| *n != name);
                padded.push((name, d["parameters"].clone()));
            }
        }
    }
    padded
}

/// JSON Schema to the OpenAPI subset of Gemini.
pub fn to_gemini(schema: &Value) -> Value {
    gemini_node(schema, None, &mut Expansion::default())
}

/// A `$ref` is replaced by its target, so a small schema whose definitions name each other can grow without
/// end. What is left out past these limits takes any value.
const MAX_DEPTH: usize = 200;
const MAX_NODES: usize = 20_000;

#[derive(Default)]
struct Expansion {
    /// The references that are being replaced now.
    refs: Vec<*const Value>,
    depth: usize,
    nodes: usize,
}

fn is_gemini_key(key: &str) -> bool {
    matches!(
        key,
        "type" | "format" | "title" | "description" | "nullable" | "enum" | "items" | "properties" | "required" | "minItems" | "maxItems"
            | "minProperties" | "maxProperties" | "minLength" | "maxLength" | "pattern" | "minimum" | "maximum" | "anyOf" | "propertyOrdering"
            | "default" | "example"
    )
}

/// The target of `#/$defs/X` inside the parameters of the tool.
fn resolve_local_ref<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let mut node = root;
    for part in reference.strip_prefix("#/")?.split('/') {
        let part = part.replace("~1", "/").replace("~0", "~");
        node = match node {
            Value::Array(items) => items.get(part.parse::<usize>().ok()?)?,
            other => other.get(&part)?,
        };
    }
    node.is_object().then_some(node)
}

/// One real schema plus an optional null branch is that schema, nullable. Any other union is `None`.
fn collapse_nullable(branches: &[Value]) -> Option<(&Value, bool)> {
    let is_null = |s: &Value| {
        s.is_object()
            && match &s["type"] {
                Value::Array(types) => types.len() == 1 && types[0] == "null",
                t if t == "null" => true,
                _ => s["enum"].as_array().is_some_and(|e| e.len() == 1 && e[0].is_null()) || s.get("const").is_some_and(Value::is_null),
            }
    };
    let mut rest = branches.iter().filter(|s| !is_null(s));
    let only = rest.next()?;
    rest.next().is_none().then_some((only, branches.len() > 1))
}

fn enum_strings(values: &Value) -> Value {
    values.as_array().into_iter().flatten().filter(|v| !v.is_null()).map(js::to_string).collect()
}

fn gemini_node(schema: &Value, root: Option<&Value>, seen: &mut Expansion) -> Value {
    if seen.depth == MAX_DEPTH || seen.nodes == MAX_NODES {
        return json!({});
    }
    seen.depth += 1;
    seen.nodes += 1;
    let node = expand_node(schema, root, seen);
    seen.depth -= 1;
    node
}

fn expand_node(schema: &Value, root: Option<&Value>, seen: &mut Expansion) -> Value {
    let empty = || if root.is_some() { placeholder_properties() } else { json!({}) };
    let node = match schema {
        // Some MCP servers leave a bare "object" or "string" where a schema belongs.
        Value::String(name) if name == "object" => return json!({ "type": "object", "properties": empty() }),
        Value::String(name) => return json!({ "type": name }),
        Value::Object(node) if node.is_empty() => return json!({ "type": "object", "properties": empty() }),
        Value::Object(node) => node,
        other => return other.clone(),
    };
    let tree = root.unwrap_or(schema);
    if seen.refs.contains(&std::ptr::from_ref(schema)) {
        return json!({});
    }
    if let Some(reference) = schema["$ref"].as_str() {
        let Some(target) = resolve_local_ref(tree, reference) else { return json!({}) };
        seen.refs.push(schema);
        let mut merged = gemini_node(target, Some(tree), seen);
        seen.refs.pop();
        for key in ["description", "title", "default", "example"] {
            if let (Some(value), Some(out)) = (node.get(key), merged.as_object_mut()) {
                out.insert(key.into(), value.clone());
            }
        }
        return merged;
    }
    let mut out = Map::new();
    let mut sub = |s: &Value| gemini_node(s, Some(tree), seen);
    for (key, value) in node {
        let converted = match (key.as_str(), value) {
            ("$ref" | "$defs" | "definitions", _) => continue,
            ("const", _) => {
                out.insert("enum".into(), json!([value]));
                continue;
            }
            ("oneOf" | "anyOf", Value::Array(branches)) => {
                if let Some((only, nullable)) = collapse_nullable(branches) {
                    if let Value::Object(inner) = sub(only) {
                        out.extend(inner);
                    }
                    if nullable {
                        out.insert("nullable".into(), true.into());
                    }
                } else {
                    out.insert("anyOf".into(), branches.iter().map(&mut sub).collect());
                }
                continue;
            }
            (k, _) if !is_gemini_key(k) => continue,
            ("properties", Value::Object(properties)) => {
                properties.iter().map(|(name, s)| (name.clone(), sub(s))).collect::<Map<_, _>>().into()
            }
            ("items", Value::Array(items)) => match items.first().filter(|s| js::truthy(s)) {
                Some(s) => sub(s),
                None => sub(&json!({})),
            },
            ("items", _) => sub(value),
            ("type", Value::Array(types)) => {
                let real: Vec<&Value> = types.iter().filter(|t| *t != "null").collect();
                if real.len() != types.len() {
                    out.insert("nullable".into(), true.into());
                }
                real.first().copied().filter(|t| js::truthy(t)).cloned().unwrap_or_else(|| "string".into())
            }
            ("format", _) if !matches!(js::text(value), "enum" | "date-time" | "int32" | "int64" | "float" | "double") => continue,
            ("enum", Value::Array(_)) => enum_strings(value),
            _ => value.clone(),
        };
        out.insert(key.clone(), converted);
    }
    let has = |out: &Map<String, Value>, key: &str| out.get(key).is_some_and(js::truthy);
    let is_type = |out: &Map<String, Value>, name: &str| out.get("type").is_some_and(|t| t == name);
    if !has(&out, "type") && has(&out, "properties") {
        out.insert("type".into(), "object".into());
    }
    if is_type(&out, "object") && !out.get("properties").and_then(Value::as_object).is_some_and(|p| !p.is_empty()) {
        out.insert("properties".into(), empty());
    }
    if has(&out, "enum") && !has(&out, "type") {
        // An untyped `const: true` would otherwise stay a boolean.
        out.insert("type".into(), "string".into());
        let values = enum_strings(&out["enum"]);
        if values.as_array().is_some_and(Vec::is_empty) {
            out.shift_remove("enum");
        } else {
            out.insert("enum".into(), values);
        }
    }
    if has(&out, "enum") && !is_type(&out, "string") {
        // Gemini has an enum for strings only. The model still reads the constraint as text.
        let own = match (&schema["enum"], node.get("const")) {
            (Value::Array(values), _) => values.iter().filter(|v| !v.is_null()).map(js::to_string).collect(),
            (_, Some(value)) if !value.is_null() => vec![js::to_string(value)],
            _ => Vec::new(),
        };
        if !own.is_empty() {
            let before = out.get("description").map(js::text).filter(|d| !d.is_empty()).map(|d| format!("{d} ")).unwrap_or_default();
            out.insert("description".into(), format!("{before}Allowed values: {}.", own.join(", ")).into());
        }
        out.shift_remove("enum");
    }
    if let Some(Value::Array(required)) = out.get("required") {
        let known = out.get("properties").and_then(Value::as_object).filter(|_| is_type(&out, "object"));
        let kept: Vec<Value> = required.iter().filter(|r| known.is_some_and(|p| p.contains_key(js::text(r)))).cloned().collect();
        if kept.is_empty() {
            out.shift_remove("required");
        } else {
            out.insert("required".into(), kept.into());
        }
    }
    out.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(v: &Value) -> usize {
        1 + match v {
            Value::Array(items) => items.iter().map(count).sum(),
            Value::Object(fields) => fields.values().map(count).sum(),
            _ => 0,
        }
    }

    #[test]
    fn definitions_that_name_each_other_end_at_a_limit() {
        let fields: Map<_, _> = (0..10).map(|i| (format!("p{i}"), json!({ "$ref": "#/$defs/N" }))).collect();
        let wide = json!({ "$ref": "#/$defs/N", "$defs": { "N": { "type": "object", "properties": fields } } });
        assert!(count(&to_gemini(&wide)) < 100_000);
        let links: Map<_, _> = (0..50_000).map(|i| (i.to_string(), json!({ "$ref": format!("#/$defs/{}", i + 1) }))).collect();
        assert_eq!(to_gemini(&json!({ "$ref": "#/$defs/0", "$defs": links })), json!({}));
    }
}
