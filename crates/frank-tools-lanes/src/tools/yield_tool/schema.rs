use super::*;

/// Every keyword RFC 8927 defines. A member outside this list proves the document is JSON Schema.
const JTD_KEYWORDS: [&str; 13] = [
    "definitions",
    "metadata",
    "nullable",
    "ref",
    "type",
    "enum",
    "elements",
    "properties",
    "optionalProperties",
    "additionalProperties",
    "values",
    "discriminator",
    "mapping",
];

/// The JTD primitives and the JSON Schema type each one converts to.
const JTD_PRIMITIVES: [(&str, &str); 11] = [
    ("boolean", "boolean"),
    ("string", "string"),
    ("timestamp", "string"),
    ("float32", "number"),
    ("float64", "number"),
    ("int8", "integer"),
    ("uint8", "integer"),
    ("int16", "integer"),
    ("uint16", "integer"),
    ("int32", "integer"),
    ("uint32", "integer"),
];

const TYPE_NAMES: [&str; 7] = [
    "object", "array", "string", "number", "integer", "boolean", "null",
];

/// The JSON pointer segment for `segment`, with `~` and `/` escaped as RFC 6901 says.
fn child(path: &str, segment: &str) -> String {
    format!("{path}/{}", segment.replace('~', "~0").replace('/', "~1"))
}

/// Names the schema at `at` in an error: the whole document, or the sub-schema at a JSON pointer.
fn schema_subject(at: &str) -> String {
    if at.is_empty() {
        "output schema".to_owned()
    } else {
        format!("output schema at {at}")
    }
}

/// Checks `schema` as a schema document. `at` is the JSON pointer of this schema inside the
/// document, empty at the root, so every message names where the bad keyword sits.
pub(super) fn parse_schema(schema: &Value, at: &str) -> Result<(), String> {
    let subject = schema_subject(at);
    let Some(map) = schema.as_object() else {
        return Err(format!("{subject}: must be a JSON object"));
    };
    if let Some(declared) = map.get("type") {
        parse_type(declared, &subject)?;
        if at.is_empty() && !type_allows(declared, &Value::Object(Map::new())) {
            return Err(format!(
                "{subject}: type must allow object, since a yield payload is always a JSON object"
            ));
        }
    }
    if let Some(values) = map.get("enum")
        && !values.as_array().is_some_and(|list| !list.is_empty())
    {
        return Err(format!("{subject}: `enum` must be a non-empty array"));
    }
    if let Some(required) = map.get("required")
        && !required
            .as_array()
            .is_some_and(|names| names.iter().all(Value::is_string))
    {
        return Err(format!("{subject}: `required` must be an array of strings"));
    }
    if let Some(properties) = map.get("properties") {
        let properties = properties
            .as_object()
            .ok_or_else(|| format!("{subject}: `properties` must be an object of schemas"))?;
        for (name, sub) in properties {
            parse_schema(sub, &child(&child(at, "properties"), name))?;
        }
    }
    if let Some(patterns) = map.get("patternProperties") {
        let patterns = patterns.as_object().ok_or_else(|| {
            format!("{subject}: `patternProperties` must be an object of schemas")
        })?;
        for (pattern, sub) in patterns {
            if Regex::new(pattern).is_err() {
                return Err(format!(
                    "{subject}: `patternProperties` key `{pattern}` is not a valid regex"
                ));
            }
            parse_schema(sub, &child(&child(at, "patternProperties"), pattern))?;
        }
    }
    match map.get("additionalProperties") {
        None | Some(Value::Bool(_)) => {}
        Some(sub) if sub.is_object() => {
            parse_schema(sub, &child(at, "additionalProperties"))?;
        }
        Some(_) => {
            return Err(format!(
                "{subject}: `additionalProperties` must be a boolean or a schema object"
            ));
        }
    }
    if let Some(items) = map.get("items") {
        if !items.is_object() {
            return Err(format!("{subject}: `items` must be a schema object"));
        }
        parse_schema(items, &child(at, "items"))?;
    }
    for keyword in ["anyOf", "oneOf"] {
        let Some(branches) = map.get(keyword) else {
            continue;
        };
        let branches = branches
            .as_array()
            .filter(|list| !list.is_empty())
            .ok_or_else(|| {
                format!("{subject}: `{keyword}` must be a non-empty array of schemas")
            })?;
        for (index, branch) in branches.iter().enumerate() {
            parse_schema(branch, &child(&child(at, keyword), &index.to_string()))?;
        }
    }
    Ok(())
}

/// `type` is a type name or a non-empty array of them, each one of `TYPE_NAMES`.
fn parse_type(declared: &Value, subject: &str) -> Result<(), String> {
    let invalid =
        || format!("{subject}: `type` must be a type name or a non-empty array of type names");
    let names: Vec<&str> = match declared {
        Value::String(name) => vec![name.as_str()],
        Value::Array(list) if !list.is_empty() => list
            .iter()
            .map(Value::as_str)
            .collect::<Option<Vec<&str>>>()
            .ok_or_else(invalid)?,
        _ => return Err(invalid()),
    };
    for name in names {
        if !TYPE_NAMES.contains(&name) {
            return Err(format!("{subject}: `type` names an unknown type `{name}`"));
        }
    }
    Ok(())
}

/// Whether `value` is a JSON Type Definition schema rather than JSON Schema, as the reference implementation's
/// `isJTDSchema` decides it, except that a root whose `type` is `object` or `array` is always JSON
/// Schema.
pub(super) fn is_jtd_schema(value: &Value) -> bool {
    let Some(root) = value.as_object() else {
        return false;
    };
    let declared = root.get("type").and_then(Value::as_str);
    if matches!(declared, Some("object" | "array")) {
        return false;
    }
    if discriminator_parts(root).is_some()
        || ["elements", "values", "optionalProperties", "ref"]
            .iter()
            .any(|keyword| root.contains_key(*keyword))
    {
        return true;
    }
    // `boolean` and `string` are shared with JSON Schema, so only the other primitives decide it.
    if declared
        .is_some_and(|name| jtd_primitive(name).is_some() && !matches!(name, "boolean" | "string"))
    {
        return true;
    }
    // JSON Schema also uses `properties`, so only the whole document can tell the formats apart.
    root.contains_key("properties") && !root.contains_key("type") && is_jtd_document(value)
}

/// Whether `value` stays inside the JTD grammar (RFC 8927) at every sub-schema: known keywords only,
/// `type` a JTD primitive, and each scalar keyword of its declared type. JSON Schema reaches here
/// through a keyword JTD lacks or a `type` JTD does not allow, so one such node rules it out.
fn is_jtd_document(value: &Value) -> bool {
    let Some(node) = value.as_object() else {
        return false;
    };
    if node.keys().any(|key| !JTD_KEYWORDS.contains(&key.as_str())) {
        return false;
    }
    let scalars_ok = node.get("type").is_none_or(|declared| {
        declared
            .as_str()
            .is_some_and(|name| jtd_primitive(name).is_some())
    }) && node.get("enum").is_none_or(|values| {
        values
            .as_array()
            .is_some_and(|list| list.iter().all(Value::is_string))
    }) && node.get("ref").is_none_or(Value::is_string)
        && (!node.contains_key("discriminator") || discriminator_parts(node).is_some())
        && node.get("nullable").is_none_or(Value::is_boolean)
        && node
            .get("additionalProperties")
            .is_none_or(Value::is_boolean);
    if !scalars_ok {
        return false;
    }
    ["elements", "values"]
        .iter()
        .all(|keyword| node.get(*keyword).is_none_or(is_jtd_document))
        && ["properties", "optionalProperties", "definitions", "mapping"]
            .iter()
            .all(|keyword| {
                node.get(*keyword).is_none_or(|members| {
                    members
                        .as_object()
                        .is_some_and(|members| members.values().all(is_jtd_document))
                })
            })
}

/// The JSON Schema type a JTD primitive converts to, or `None` if `name` is not a JTD primitive.
fn jtd_primitive(name: &str) -> Option<&'static str> {
    JTD_PRIMITIVES
        .iter()
        .find(|(jtd, _)| *jtd == name)
        .map(|(_, json_type)| *json_type)
}

/// The tag key and the mapping of a discriminator form, which needs a string `discriminator` and a
/// `mapping` object (the reference implementation's `isJTDDiscriminator`). Any other `discriminator` is not one.
fn discriminator_parts(node: &Map<String, Value>) -> Option<(&str, &Map<String, Value>)> {
    let key = node.get("discriminator")?.as_str()?;
    let mapping = node.get("mapping")?.as_object()?;
    Some((key, mapping))
}

/// Converts a JTD schema to the JSON Schema `check` walks. `nullable` wraps the converted form in
/// `anyOf` with `null`. `ref` is not resolved and converts to the empty schema; `definitions` is
/// dropped.
fn jtd_node(schema: &Value, at: &str) -> Result<Value, String> {
    let Some(node) = schema.as_object() else {
        return Err(format!(
            "{}: a JTD schema must be an object",
            schema_subject(at)
        ));
    };
    let converted = jtd_form(node, at)?;
    if node.get("nullable") == Some(&Value::Bool(true)) {
        return Ok(json!({ "anyOf": [converted, { "type": "null" }] }));
    }
    Ok(converted)
}

/// The one form a JTD node takes, tried in the donor's order: enum, elements, type, values,
/// properties, discriminator, ref, and otherwise the empty schema that accepts anything.
pub(super) fn jtd_form(node: &Map<String, Value>, at: &str) -> Result<Value, String> {
    if let Some(values) = node.get("enum") {
        return Ok(json!({ "enum": values }));
    }
    if let Some(elements) = node.get("elements") {
        let items = jtd_node(elements, &child(at, "elements"))?;
        return Ok(json!({ "type": "array", "items": items }));
    }
    if let Some(declared) = node.get("type") {
        let json_type = declared
            .as_str()
            .and_then(jtd_primitive)
            .map_or_else(|| declared.clone(), Value::from);
        return Ok(json!({ "type": json_type }));
    }
    if let Some(values) = node.get("values") {
        let additional = jtd_node(values, &child(at, "values"))?;
        return Ok(json!({ "type": "object", "additionalProperties": additional }));
    }
    if node.contains_key("properties") || node.contains_key("optionalProperties") {
        return jtd_properties(node, at).map(Value::Object);
    }
    if let Some((key, mapping)) = discriminator_parts(node) {
        return jtd_discriminator(key, mapping, at);
    }
    Ok(json!({}))
}

/// The properties form. Each `properties` member is required, each `optionalProperties` member is
/// not, and the object rejects other members unless the JTD sets `additionalProperties: true`.
fn jtd_properties(node: &Map<String, Value>, at: &str) -> Result<Map<String, Value>, String> {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for (keyword, is_required) in [("properties", true), ("optionalProperties", false)] {
        let Some(members) = node.get(keyword) else {
            continue;
        };
        let members = members.as_object().ok_or_else(|| {
            format!(
                "{}: `{keyword}` must be an object of schemas",
                schema_subject(at)
            )
        })?;
        for (name, sub) in members {
            let path = child(&child(at, keyword), name);
            properties.insert(name.clone(), jtd_node(sub, &path)?);
            if is_required {
                required.push(Value::from(name.as_str()));
            }
        }
    }
    let mut converted = Map::new();
    converted.insert("type".to_owned(), json!("object"));
    converted.insert("properties".to_owned(), Value::Object(properties));
    if node.get("additionalProperties") != Some(&Value::Bool(true)) {
        converted.insert("additionalProperties".to_owned(), json!(false));
    }
    if !required.is_empty() {
        converted.insert("required".to_owned(), Value::Array(required));
    }
    Ok(converted)
}

/// The discriminator form: a `oneOf` with one branch per `mapping` tag. Each branch pins the
/// discriminator property to its tag and requires it.
fn jtd_discriminator(key: &str, mapping: &Map<String, Value>, at: &str) -> Result<Value, String> {
    let mut branches = Vec::new();
    for (tag, entry) in mapping {
        let path = child(&child(at, "mapping"), tag);
        let members = entry.as_object().filter(|node| {
            (node.contains_key("properties") || node.contains_key("optionalProperties"))
                && node.get("nullable") != Some(&Value::Bool(true))
        });
        let Some(members) = members else {
            return Err(format!(
                "{}: a discriminator mapping entry must be a properties form that is not nullable",
                schema_subject(&path)
            ));
        };
        let mut branch = jtd_properties(members, &path)?;
        let mut properties = match branch.remove("properties") {
            Some(Value::Object(members)) => members,
            _ => Map::new(),
        };
        properties.insert(key.to_owned(), json!({ "const": tag }));
        let mut required = match branch.remove("required") {
            Some(Value::Array(names)) => names,
            _ => Vec::new(),
        };
        if !required.iter().any(|name| name.as_str() == Some(key)) {
            required.push(Value::from(key));
        }
        branch.insert("properties".to_owned(), Value::Object(properties));
        branch.insert("required".to_owned(), Value::Array(required));
        branches.push(Value::Object(branch));
    }
    Ok(json!({ "oneOf": branches }))
}

/// Walks `value` against `schema`, the schema at `path` inside the payload, and returns the first
/// break in the order `type`, `enum`, `const`, `anyOf`, `oneOf`, array `items`, `required`,
/// `properties`, `patternProperties`, `additionalProperties`. A schema that `parse` did not allow to
/// be an object imposes nothing.
pub(super) fn check_node(schema: &Value, value: &Value, path: &str) -> Result<(), SchemaIssue> {
    let Some(schema) = schema.as_object() else {
        return Ok(());
    };
    if schema
        .get("type")
        .is_some_and(|declared| !type_allows(declared, value))
    {
        return Err(SchemaIssue::new(path, "type"));
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array)
        && !values.iter().any(|candidate| json_equal(candidate, value))
    {
        return Err(SchemaIssue::new(path, "enum"));
    }
    if let Some(expected) = schema.get("const")
        && !json_equal(expected, value)
    {
        return Err(SchemaIssue::new(path, "const"));
    }
    if let Some(branches) = schema.get("anyOf").and_then(Value::as_array)
        && !branches
            .iter()
            .any(|branch| check_node(branch, value, path).is_ok())
    {
        return Err(SchemaIssue::new(path, "anyOf"));
    }
    if let Some(branches) = schema.get("oneOf").and_then(Value::as_array) {
        let passing = branches
            .iter()
            .filter(|branch| check_node(branch, value, path).is_ok())
            .count();
        if passing != 1 {
            return Err(SchemaIssue::new(path, "oneOf"));
        }
    }
    if let (Some(items), Some(elements)) = (schema.get("items"), value.as_array()) {
        for (index, element) in elements.iter().enumerate() {
            check_node(items, element, &child(path, &index.to_string()))?;
        }
    }
    let Some(object) = value.as_object() else {
        return Ok(());
    };
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for name in required.iter().filter_map(Value::as_str) {
            if !object.contains_key(name) {
                return Err(SchemaIssue::new(&child(path, name), "required"));
            }
        }
    }
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        for (name, sub) in props {
            if let Some(prop) = object.get(name) {
                check_node(sub, prop, &child(path, name))?;
            }
        }
    }
    if let Some(patterns) = schema.get("patternProperties").and_then(Value::as_object) {
        for (pattern, sub) in patterns {
            let Ok(regex) = Regex::new(pattern) else {
                continue;
            };
            for (name, prop) in object {
                if regex.is_match(name) {
                    check_node(sub, prop, &child(path, name))?;
                }
            }
        }
    }
    match schema.get("additionalProperties") {
        Some(Value::Bool(false)) => {
            if let Some(name) = object.keys().find(|name| !is_declared(schema, name)) {
                return Err(SchemaIssue::new(&child(path, name), "additionalProperties"));
            }
        }
        Some(sub) if sub.is_object() => {
            for (name, prop) in object {
                if !is_declared(schema, name) {
                    check_node(sub, prop, &child(path, name))?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Whether `name` is named by `properties` or matched by a `patternProperties` regex.
/// Whether one of the `anyOf`, `oneOf` or `allOf` branches of `schema` names `name`, up to `levels` levels of
/// branches: by `properties`, or by `required` on a branch that admits an object.
pub(super) fn branch_declares(schema: &Map<String, Value>, name: &str, levels: u32) -> bool {
    ["anyOf", "oneOf", "allOf"]
        .iter()
        .filter_map(|key| schema.get(*key).and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_object)
        .any(|branch| {
            is_declared(branch, name)
                || (admits_object(branch.get("type"))
                    && branch
                        .get("required")
                        .and_then(Value::as_array)
                        .is_some_and(|names| names.iter().any(|n| n.as_str() == Some(name))))
                || (levels > 1 && branch_declares(branch, name, levels - 1))
        })
}

/// Whether a schema's `type` admits an object: absent, `object`, or an array naming `object`.
fn admits_object(kind: Option<&Value>) -> bool {
    match kind {
        None => true,
        Some(Value::String(kind)) => kind.as_str() == "object",
        Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind.as_str() == Some("object")),
        Some(_) => false,
    }
}

pub(super) fn is_declared(schema: &Map<String, Value>, name: &str) -> bool {
    schema
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|props| props.contains_key(name))
        || schema
            .get("patternProperties")
            .and_then(Value::as_object)
            .is_some_and(|patterns| {
                patterns
                    .keys()
                    .any(|pattern| Regex::new(pattern).is_ok_and(|regex| regex.is_match(name)))
            })
}

/// Whether `value` has one of the type names `declared` lists (a string or an array of strings).
fn type_allows(declared: &Value, value: &Value) -> bool {
    match declared {
        Value::String(name) => type_matches(name, value),
        Value::Array(names) => names
            .iter()
            .filter_map(Value::as_str)
            .any(|name| type_matches(name, value)),
        _ => false,
    }
}

/// `number` admits an integer too, and `integer` admits a whole-valued float, as JSON Schema does.
fn type_matches(expected: &str, value: &Value) -> bool {
    let actual = json_type(value);
    expected == actual
        || (expected == "number" && actual == "integer")
        || (expected == "integer" && value.as_f64().is_some_and(|n| n.fract() == 0.0))
}

pub(super) fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// JSON equality that compares every pair of numbers by value, so `1` and `1.0` are equal, nested
/// numbers included. Other values compare as `Value` does.
fn json_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| json_equal(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, x)| b.get(key).is_some_and(|y| json_equal(x, y)))
        }
        _ => left == right,
    }
}
