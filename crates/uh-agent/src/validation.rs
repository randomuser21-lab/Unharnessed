//! Tool-argument validation, the TS `validateToolArguments` contract
//! (`packages/ai/src/utils/validation.ts`).
//!
//! The TS reference validates against `TypeBox` schemas with `Value.Convert`
//! (primitive coercion) plus a compiled validator. This port implements the
//! JSON Schema subset that the product's tool schemas use: `type` (including
//! type arrays), `properties`, `required`, `items`, `enum`, `const`,
//! `additionalProperties` (both `false` and a schema), numeric bounds,
//! string lengths, array/object sizes, `multipleOf`, `uniqueItems`, and the
//! `allOf`/`anyOf`/`oneOf`/`not` combinators, with the same primitive
//! coercion behavior (`"42"` -> `42` for `type: "number"`, etc.). The error
//! message format matches the TS reference exactly so surfaced text is
//! identical for the checks it shares.
//!
//! Validation is fail-closed: an unknown `type`, an unsupported keyword
//! (e.g. `pattern`, `$ref`), or a non-object/non-boolean schema rejects the
//! arguments instead of silently accepting them. Annotation keywords
//! (`title`, `description`, `default`, `format`, ...) carry no assertion and
//! are ignored, as in JSON Schema.

use serde_json::Value;

/// Validates tool call arguments against the tool's JSON Schema, returning
/// the validated (and potentially coerced) arguments.
///
/// Mirrors TS `validateToolArguments(tool, toolCall)`: on failure it returns
/// the preformatted error message (TS throws `Error(message)`); the caller
/// wraps it into an error tool result.
///
/// # Errors
///
/// Returns the preformatted validation error message when the arguments fail
/// the tool's schema checks (after coercion).
pub fn validate_tool_arguments(
    tool_name: &str,
    schema: &Value,
    arguments: &Value,
) -> Result<Value, String> {
    let mut args = arguments.clone();
    coerce(schema, &mut args);
    let mut errors = Vec::new();
    check(schema, &args, "", &mut errors);
    if errors.is_empty() {
        return Ok(args);
    }
    let error_lines = errors
        .iter()
        .map(|(path, message)| format!("  - {path}: {message}"))
        .collect::<Vec<_>>()
        .join("\n");
    let error_lines = if error_lines.is_empty() {
        "Unknown validation error".to_string()
    } else {
        error_lines
    };
    let received =
        serde_json::to_string_pretty(arguments).unwrap_or_else(|_| arguments.to_string());
    Err(format!(
        "Validation failed for tool \"{tool_name}\":\n{error_lines}\n\nReceived arguments:\n{received}"
    ))
}

fn schema_type(schema: &Value) -> Vec<&str> {
    match schema.get("type") {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

/// Primitive coercion mirroring `TypeBox` `Value.Convert`: string values are
/// parsed into number/boolean when the schema requests it, and number/boolean
/// values are stringified when the schema requests a string.
fn coerce(schema: &Value, value: &mut Value) {
    if !schema.is_object() {
        // Boolean (or invalid) schemas coerce nothing.
        return;
    }
    let types = schema_type(schema);
    if types.is_empty() {
        coerce_children(schema, value);
        return;
    }
    for ty in types {
        match (ty, &*value) {
            ("number", Value::String(s)) => {
                if let Ok(n) = s.trim().parse::<f64>() {
                    *value = number_value(n);
                    return coerce_children(schema, value);
                }
            }
            ("integer", Value::String(s)) => {
                if let Ok(n) = s.trim().parse::<i64>() {
                    *value = Value::from(n);
                    return coerce_children(schema, value);
                }
            }
            ("integer", Value::Number(n)) => {
                // Integral floats (`100.0`, `1e2`) satisfy an integer schema
                // in the TS reference; normalize to an integer Value so the
                // tool executes with an integer argument.
                if let Some(normalized) = integral_number_value(n) {
                    *value = normalized;
                    return coerce_children(schema, value);
                }
            }
            ("boolean", Value::String(s)) => {
                let lower = s.trim().to_ascii_lowercase();
                if lower == "true" {
                    *value = Value::Bool(true);
                    return coerce_children(schema, value);
                }
                if lower == "false" {
                    *value = Value::Bool(false);
                    return coerce_children(schema, value);
                }
            }
            ("string", Value::Number(n)) => {
                *value = Value::String(n.to_string());
                return coerce_children(schema, value);
            }
            ("string", Value::Bool(b)) => {
                *value = Value::String(b.to_string());
                return coerce_children(schema, value);
            }
            _ => {}
        }
    }
    coerce_children(schema, value);
}

fn coerce_children(schema: &Value, value: &mut Value) {
    // Combinators. `allOf` branches all apply, so coerce against each in
    // turn. `anyOf`/`oneOf` branches are alternatives: coercing against
    // every branch in sequence would let an earlier branch rewrite the
    // value into its own type (a boolean becoming the string "true" to
    // satisfy a string branch) and then pass a later check it should
    // fail. Trial-coerce a clone per branch and keep the first branch
    // the coerced value actually matches.
    if let Some(Value::Array(sub_schemas)) = schema.get("allOf") {
        for sub_schema in sub_schemas {
            coerce(sub_schema, value);
        }
    }
    for keyword in ["anyOf", "oneOf"] {
        if let Some(Value::Array(sub_schemas)) = schema.get(keyword) {
            // Phase 1: a branch the value already matches needs no
            // coercion - never rewrite a well-typed value into another
            // branch's type (integer 3 must not become the string "3"
            // just because a string branch trial-converts it).
            if sub_schemas.iter().any(|sub| matches(sub, value, "")) {
                continue;
            }
            // Phase 2: trial-coerce a clone per branch; keep the first
            // branch the coerced value actually matches.
            for sub_schema in sub_schemas {
                let mut trial = value.clone();
                coerce(sub_schema, &mut trial);
                if matches(sub_schema, &trial, "") {
                    *value = trial;
                    break;
                }
            }
        }
    }
    match value {
        Value::Object(map) => {
            if let Some(Value::Object(properties)) = schema.get("properties") {
                for (key, sub_schema) in properties {
                    if let Some(v) = map.get_mut(key) {
                        coerce(sub_schema, v);
                    }
                }
            }
            // Coerce entries under an `additionalProperties` schema too,
            // whether or not the schema declares named properties.
            if let Some(additional_schema) = schema.get("additionalProperties") {
                if additional_schema.is_object() {
                    let declared: Option<&serde_json::Map<String, Value>> =
                        match schema.get("properties") {
                            Some(Value::Object(properties)) => Some(properties),
                            _ => None,
                        };
                    for (key, v) in map.iter_mut() {
                        let is_declared =
                            declared.is_some_and(|props| props.contains_key(key));
                        if !is_declared {
                            coerce(additional_schema, v);
                        }
                    }
                }
            }
        }
        Value::Array(items) => {
            // Array coercion must not depend on a `properties` table: a
            // bare `{type: "array", items: {...}}` schema coerces its items.
            if let Some(Value::Array(item_schemas)) = schema.get("items") {
                // Positional tuple validation; coerce each pair.
                for (i, item) in items.iter_mut().enumerate() {
                    if let Some(s) = item_schemas.get(i) {
                        coerce(s, item);
                    }
                }
            } else if let Some(item_schema) = schema.get("items") {
                for item in items.iter_mut() {
                    coerce(item_schema, item);
                }
            }
        }
        _ => {}
    }
}

/// The integer `Value` for a finite integral float within the exact
/// range `number_value` converts losslessly (|n| < 2^53), or `None` when
/// n is not an integral number in that range.
fn integral_number_value(n: &serde_json::Number) -> Option<Value> {
    if n.is_i64() || n.is_u64() {
        return Some(Value::Number(n.clone()));
    }
    let f = n.as_f64()?;
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 {
        Some(number_value(f))
    } else {
        None
    }
}

fn number_value(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15 {
        // The guard proves the conversion exact: whole value, |n| < 2^53.
        #[allow(clippy::cast_possible_truncation)]
        let whole = n as i64;
        Value::from(whole)
    } else {
        serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number)
    }
}

/// Instance path formatting mirroring TS `formatValidationPath`:
/// JSON pointer paths (`/a/b`) become dotted paths (`a.b`), and the empty
/// path reads as `root`.
fn format_path(path: &str) -> String {
    if path.is_empty() {
        "root".to_string()
    } else {
        path.to_string()
    }
}

fn child_path(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

/// The JSON Schema type names this validator implements. Any other `type`
/// value is an invalid schema and fails closed (previously it matched
/// everything).
const KNOWN_TYPES: [&str; 7] = [
    "null", "boolean", "object", "array", "number", "string", "integer",
];

/// Keywords carrying an assertion this validator implements (see the module
/// docs). A schema key outside this set and [`ANNOTATION_KEYWORDS`] is
/// rejected instead of being silently ignored.
const SUPPORTED_KEYWORDS: &[&str] = &[
    "type",
    "enum",
    "const",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "uniqueItems",
    "minProperties",
    "maxProperties",
    "allOf",
    "anyOf",
    "oneOf",
    "not",
];

/// Keywords with no assertion: present in real tool schemas, ignored by
/// every JSON Schema validator that does not opt into format assertion.
const ANNOTATION_KEYWORDS: &[&str] = &[
    "title",
    "description",
    "default",
    "examples",
    "deprecated",
    "readOnly",
    "writeOnly",
    "format",
    "$schema",
    "$id",
    "$comment",
    "$anchor",
    "$vocabulary",
    "$defs",
    "definitions",
];

/// Whether `errors` stays empty after checking `value` against a subschema
/// (used by the combinators, which report one generic error themselves).
fn matches(schema: &Value, value: &Value, path: &str) -> bool {
    let mut nested = Vec::new();
    check(schema, value, path, &mut nested);
    nested.is_empty()
}

/// Check `value` against `schema`, appending `(path, message)` errors.
#[allow(clippy::too_many_lines)]
fn check(schema: &Value, value: &Value, path: &str, errors: &mut Vec<(String, String)>) {
    // Boolean schemas: `true` accepts everything, `false` nothing.
    match schema {
        Value::Bool(true) => return,
        Value::Bool(false) => {
            errors.push((
                format_path(path),
                "Value is not allowed by the false schema".to_string(),
            ));
            return;
        }
        Value::Object(_) => {}
        _ => {
            errors.push((
                format_path(path),
                "Unsupported schema: expected an object or boolean schema".to_string(),
            ));
            return;
        }
    }

    // Fail closed on keywords this validator does not implement (e.g.
    // `pattern`, `$ref`): accepting them would silently skip the assertion
    // the schema author asked for.
    let unsupported: Vec<&str> = schema
        .as_object()
        .map_or_else(Vec::new, |obj| {
            obj.keys()
                .map(String::as_str)
                .filter(|key| {
                    !SUPPORTED_KEYWORDS.contains(key)
                        && !ANNOTATION_KEYWORDS.contains(key)
                })
                .collect()
        });
    if !unsupported.is_empty() {
        for key in unsupported {
            errors.push((
                format_path(path),
                format!("Unsupported schema keyword '{key}'"),
            ));
        }
        return;
    }

    let types = schema_type(schema);
    let unknown_types: Vec<&str> = types
        .iter()
        .copied()
        .filter(|ty| !KNOWN_TYPES.contains(ty))
        .collect();
    if !unknown_types.is_empty() {
        for ty in unknown_types {
            errors.push((
                format_path(path),
                format!("Unknown type '{ty}' in schema"),
            ));
        }
        return;
    }
    if !types.is_empty() && !types.iter().any(|ty| type_matches(ty, value)) {
        let expected = types.join("/");
        let found = type_name(value);
        let base = format_path(path);
        errors.push((base, format!("Expected {expected}, received {found}")));
        // Type mismatch: deeper checks would only add noise.
        return;
    }

    if let Some(Value::Array(enum_values)) = schema.get("enum") {
        if !enum_values.iter().any(|allowed| allowed == value) {
            let base = format_path(path);
            errors.push((
                base,
                "Value did not match any of the expected enum values".to_string(),
            ));
        }
    }
    if let Some(expected_const) = schema.get("const") {
        if expected_const != value {
            let base = format_path(path);
            errors.push((
                base,
                "Value did not match the expected const value".to_string(),
            ));
        }
    }

    check_combinators(schema, value, path, errors);

    // The keyword checks below key off the keywords themselves, not off a
    // declared `type`/`properties`: `{required: [...]}` without either must
    // still be enforced against an object value.
    match value {
        Value::Object(map) => {
            check_object(schema, map, path, errors);
        }
        Value::Array(items) => {
            check_array(schema, items, path, errors);
        }
        Value::String(text) => {
            check_string(schema, text, path, errors);
        }
        Value::Number(n) => {
            check_number(schema, n, path, errors);
        }
        _ => {}
    }
}

fn check_combinators(
    schema: &Value,
    value: &Value,
    path: &str,
    errors: &mut Vec<(String, String)>,
) {
    if let Some(Value::Array(sub_schemas)) = schema.get("allOf") {
        for sub_schema in sub_schemas {
            if !matches(sub_schema, value, path) {
                errors.push((
                    format_path(path),
                    "Value did not match allOf schema".to_string(),
                ));
            }
        }
    }
    if let Some(Value::Array(sub_schemas)) = schema.get("anyOf") {
        if !sub_schemas.is_empty()
            && !sub_schemas.iter().any(|sub| matches(sub, value, path))
        {
            errors.push((
                format_path(path),
                "Value did not match any of the expected schemas".to_string(),
            ));
        }
    }
    if let Some(Value::Array(sub_schemas)) = schema.get("oneOf") {
        let matching = sub_schemas
            .iter()
            .filter(|sub| matches(sub, value, path))
            .count();
        if matching != 1 {
            errors.push((
                format_path(path),
                "Value did not match exactly one schema".to_string(),
            ));
        }
    }
    if let Some(not_schema) = schema.get("not") {
        if matches(not_schema, value, path) {
            errors.push((
                format_path(path),
                "Value matched the schema in 'not'".to_string(),
            ));
        }
    }
}

fn check_object(
    schema: &Value,
    map: &serde_json::Map<String, Value>,
    path: &str,
    errors: &mut Vec<(String, String)>,
) {
    let properties = match schema.get("properties") {
        Some(Value::Object(properties)) => Some(properties),
        _ => None,
    };
    if let Some(properties) = properties {
        for (key, sub_schema) in properties {
            if let Some(v) = map.get(key) {
                let sub_path = child_path(path, key);
                check(sub_schema, v, &sub_path, errors);
            }
            // Optional properties are skipped, mirroring standard JSON
            // Schema (`required` below is the presence check).
        }
    }
    if let Some(Value::Array(required)) = schema.get("required") {
        for req in required.iter().filter_map(Value::as_str) {
            if !map.contains_key(req) {
                let base = format_path(path);
                errors.push((base, format!("Required property '{req}' is missing")));
            }
        }
    }
    if let Some(min) = schema.get("minProperties").and_then(Value::as_u64) {
        if (map.len() as u64) < min {
            errors.push((
                format_path(path),
                format!("Expected at least {min} properties, received {}", map.len()),
            ));
        }
    }
    if let Some(max) = schema.get("maxProperties").and_then(Value::as_u64) {
        if (map.len() as u64) > max {
            errors.push((
                format_path(path),
                format!("Expected at most {max} properties, received {}", map.len()),
            ));
        }
    }
    // additionalProperties: `false` rejects every undeclared key (with or
    // without a `properties` table); a schema validates every undeclared
    // value against it. `true` (or absence) allows them.
    match schema.get("additionalProperties") {
        Some(Value::Bool(false)) => {
            for key in map.keys() {
                let declared = properties.is_some_and(|props| props.contains_key(key));
                if !declared {
                    let sub_path = child_path(path, key);
                    errors.push((
                        sub_path,
                        "Property is not allowed by additionalProperties".to_string(),
                    ));
                }
            }
        }
        Some(additional_schema @ (Value::Object(_) | Value::Bool(true))) => {
            for (key, v) in map {
                let declared = properties.is_some_and(|props| props.contains_key(key));
                if !declared {
                    let sub_path = child_path(path, key);
                    check(additional_schema, v, &sub_path, errors);
                }
            }
        }
        _ => {}
    }
}

fn check_array(
    schema: &Value,
    items: &[Value],
    path: &str,
    errors: &mut Vec<(String, String)>,
) {
    if let Some(Value::Array(item_schemas)) = schema.get("items") {
        for (index, item) in items.iter().enumerate() {
            let sub_path = child_path(path, &index.to_string());
            if let Some(sub_schema) = item_schemas.get(index) {
                check(sub_schema, item, &sub_path, errors);
            }
        }
    } else if let Some(item_schema) = schema.get("items") {
        for (index, item) in items.iter().enumerate() {
            let sub_path = child_path(path, &index.to_string());
            check(item_schema, item, &sub_path, errors);
        }
    }
    if let Some(min) = schema.get("minItems").and_then(Value::as_u64) {
        if (items.len() as u64) < min {
            errors.push((
                format_path(path),
                format!("Expected at least {min} items, received {}", items.len()),
            ));
        }
    }
    if let Some(max) = schema.get("maxItems").and_then(Value::as_u64) {
        if (items.len() as u64) > max {
            errors.push((
                format_path(path),
                format!("Expected at most {max} items, received {}", items.len()),
            ));
        }
    }
    if schema.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
        let mut seen: Vec<&Value> = Vec::with_capacity(items.len());
        for item in items {
            if seen.contains(&item) {
                errors.push((
                    format_path(path),
                    "Array items are not unique".to_string(),
                ));
                break;
            }
            seen.push(item);
        }
    }
}

fn check_string(
    schema: &Value,
    text: &str,
    path: &str,
    errors: &mut Vec<(String, String)>,
) {
    // JSON Schema counts Unicode code points.
    let length = text.chars().count() as u64;
    if let Some(min) = schema.get("minLength").and_then(Value::as_u64) {
        if length < min {
            errors.push((
                format_path(path),
                format!("Expected string of at least {min} characters, received {length}"),
            ));
        }
    }
    if let Some(max) = schema.get("maxLength").and_then(Value::as_u64) {
        if length > max {
            errors.push((
                format_path(path),
                format!("Expected string of at most {max} characters, received {length}"),
            ));
        }
    }
}

fn check_number(
    schema: &Value,
    n: &serde_json::Number,
    path: &str,
    errors: &mut Vec<(String, String)>,
) {
    let Some(value) = n.as_f64() else {
        return;
    };
    // Numeric exclusive bounds are their own assertion; the boolean form
    // tightens minimum/maximum (draft-4 style) when it is `true`.
    if let Some(exclusive_min) = schema.get("exclusiveMinimum").and_then(Value::as_f64) {
        if value <= exclusive_min {
            errors.push((
                format_path(path),
                format!("Expected value to be greater than {exclusive_min}"),
            ));
        }
    }
    if let Some(exclusive_max) = schema.get("exclusiveMaximum").and_then(Value::as_f64) {
        if value >= exclusive_max {
            errors.push((
                format_path(path),
                format!("Expected value to be less than {exclusive_max}"),
            ));
        }
    }
    let strict_min = schema.get("exclusiveMinimum").and_then(Value::as_bool) == Some(true);
    let strict_max = schema.get("exclusiveMaximum").and_then(Value::as_bool) == Some(true);
    if let Some(min) = schema.get("minimum").and_then(Value::as_f64) {
        if value < min || (strict_min && value == min) {
            let message = if strict_min {
                format!("Expected value to be greater than {min}")
            } else {
                format!("Expected value to be greater than or equal to {min}")
            };
            errors.push((format_path(path), message));
        }
    }
    if let Some(max) = schema.get("maximum").and_then(Value::as_f64) {
        if value > max || (strict_max && value == max) {
            let message = if strict_max {
                format!("Expected value to be less than {max}")
            } else {
                format!("Expected value to be less than or equal to {max}")
            };
            errors.push((format_path(path), message));
        }
    }
    if let Some(multiple) = schema.get("multipleOf").and_then(Value::as_f64) {
        if !(multiple > 0.0) {
            errors.push((
                format_path(path),
                "Invalid schema: multipleOf must be greater than zero".to_string(),
            ));
        } else {
            let quotient = value / multiple;
            if (quotient - quotient.round()).abs() > 1e-9 {
                errors.push((
                    format_path(path),
                    format!("Expected value to be a multiple of {multiple}"),
                ));
            }
        }
    }
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() || integral_number_value(n).is_some() {
                "integer"
            } else {
                "number"
            }
        }
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn type_matches(ty: &str, value: &Value) -> bool {
    match ty {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "integer" => {
            value.is_i64()
                || value.is_u64()
                || matches!(value, Value::Number(n) if integral_number_value(n).is_some())
        }
        "number" => value.is_number(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        // Unknown types are rejected in `check` before this is consulted;
        // keep the fallback closed rather than matching everything.
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ok(schema: &Value, args: &Value) -> Value {
        validate_tool_arguments("tool", schema, args).expect("arguments should validate")
    }

    fn err(schema: &Value, args: &Value) -> String {
        match validate_tool_arguments("tool", schema, args) {
            Ok(value) => panic!("arguments should be rejected, got {value}"),
            Err(message) => message,
        }
    }

    #[test]
    fn additional_properties_schema_validates_undeclared_values() {
        // Failure list: additionalProperties as a schema was never checked,
        // so a wrongly-typed undeclared value reached the tool.
        let schema = json!({
            "type": "object",
            "properties": { "name": { "type": "string" } },
            "additionalProperties": { "type": "integer" }
        });
        assert_eq!(ok(&schema, &json!({"name": "x", "count": 3}))["count"], 3);
        let message = err(&schema, &json!({"name": "x", "count": "three"}));
        assert!(message.contains("count"), "{message}");
        // additionalProperties values still get primitive coercion.
        assert_eq!(ok(&schema, &json!({"count": "42"}))["count"], 42);
    }

    #[test]
    fn additional_properties_false_without_properties_rejects_every_key() {
        // Failure list: additionalProperties:false with no properties table
        // used to pass every object.
        let schema = json!({ "type": "object", "additionalProperties": false });
        ok(&schema, &json!({}));
        let message = err(&schema, &json!({"anything": 1}));
        assert!(message.contains("anything"), "{message}");
        assert!(message.contains("additionalProperties"), "{message}");
    }

    #[test]
    fn unknown_type_fails_closed() {
        // Failure list: an unrecognized type name matched every value.
        let schema = json!({ "type": "funky" });
        let message = err(&schema, &json!("hello"));
        assert!(message.contains("funky"), "{message}");
        let schema = json!({ "type": ["string", "funky"] });
        let message = err(&schema, &json!("hello"));
        assert!(message.contains("funky"), "{message}");
    }

    #[test]
    fn unsupported_keywords_fail_closed() {
        // Failure list: pattern/$ref and friends were silently ignored.
        for schema in [
            json!({ "type": "string", "pattern": "^a+$" }),
            json!({ "$ref": "#/$defs/thing" }),
            json!({ "type": "array", "contains": { "type": "integer" } }),
        ] {
            let message = err(&schema, &json!("aaa"));
            assert!(message.contains("Unsupported schema keyword"), "{message}");
        }
        // Annotation keywords carry no assertion and stay accepted.
        ok(
            &json!({"type": "string", "title": "T", "description": "d", "format": "date-time"}),
            &json!("2026-01-01"),
        );
    }

    #[test]
    fn required_without_type_or_properties_is_enforced() {
        // Failure list: object checks were gated on declared type/properties.
        let schema = json!({ "required": ["x"] });
        ok(&schema, &json!({"x": 1}));
        let message = err(&schema, &json!({}));
        assert!(message.contains("Required property 'x'"), "{message}");
    }

    #[test]
    fn string_number_and_array_bounds_are_enforced() {
        // Failure list: minLength/multipleOf/exclusive bounds/minItems were
        // ignored.
        assert!(err(&json!({"type": "string", "minLength": 3}), &json!("ab"))
            .contains("minLength") || err(&json!({"type": "string", "minLength": 3}), &json!("ab")).contains("at least 3"));
        ok(&json!({"type": "string", "minLength": 2, "maxLength": 3}), &json!("ab"));
        assert!(err(&json!({"type": "string", "maxLength": 1}), &json!("ab"))
            .contains("at most 1"));
        ok(&json!({"type": "number", "multipleOf": 3}), &json!(9));
        assert!(err(&json!({"type": "number", "multipleOf": 3}), &json!(10))
            .contains("multiple of 3"));
        ok(&json!({"type": "number", "exclusiveMinimum": 5}), &json!(6));
        assert!(err(&json!({"type": "number", "exclusiveMinimum": 5}), &json!(5))
            .contains("greater than 5"));
        ok(&json!({"type": "number", "exclusiveMaximum": 5}), &json!(4));
        assert!(err(&json!({"type": "number", "exclusiveMaximum": 5}), &json!(5))
            .contains("less than 5"));
        assert!(err(&json!({"type": "array", "minItems": 2}), &json!([1]))
            .contains("at least 2 items"));
        assert!(err(&json!({"type": "array", "maxItems": 1}), &json!([1, 2]))
            .contains("at most 1 items"));
        assert!(err(&json!({"type": "array", "uniqueItems": true}), &json!([1, 1]))
            .contains("not unique"));
        ok(&json!({"type": "array", "uniqueItems": true}), &json!([1, 2]));
        assert!(err(&json!({"type": "object", "minProperties": 1}), &json!({}))
            .contains("at least 1 properties"));
        assert!(err(&json!({"type": "object", "maxProperties": 1}), &json!({"a": 1, "b": 2}))
            .contains("at most 1 properties"));
    }

    #[test]
    fn combinators_are_enforced() {
        // Failure list: allOf/anyOf/not were ignored.
        let all = json!({ "allOf": [{ "type": "integer" }, { "minimum": 10 }] });
        ok(&all, &json!(12));
        assert!(err(&all, &json!(5)).contains("allOf"));
        let any = json!({ "anyOf": [{ "type": "string" }, { "type": "integer" }] });
        ok(&any, &json!("x"));
        ok(&any, &json!(3));
        // An array matches neither branch as-is and cannot be coerced
        // into either, so it is rejected (a boolean would legitimately
        // coerce to the string branch under the primitive rules).
        assert!(err(&any, &json!([1, 2])).contains("any of the expected schemas"));
        assert_eq!(ok(&any, &json!(3)), 3, "a matching branch keeps its type");
        let one = json!({ "oneOf": [{ "type": "number" }, { "type": "integer" }] });
        ok(&one, &json!(1.5));
        assert!(err(&one, &json!(3)).contains("exactly one"));
        let not = json!({ "not": { "type": "string" } });
        ok(&not, &json!(3));
        assert!(err(&not, &json!("x")).contains("'not'"));
    }

    #[test]
    fn array_items_coerce_without_a_properties_table() {
        // Failure list: array coercion lived behind the properties guard
        // and was unreachable for a bare array schema.
        let schema = json!({ "type": "array", "items": { "type": "integer" } });
        assert_eq!(ok(&schema, &json!(["42", 7])), json!([42, 7]));
        // The shared baseline behaviors keep working.
        let schema = json!({
            "type": "object",
            "required": ["n"],
            "properties": { "n": { "type": "number", "minimum": 1 } }
        });
        assert_eq!(ok(&schema, &json!({"n": "2.5"})), json!({"n": 2.5}));
        assert!(err(&schema, &json!({"n": 0})).contains("greater than or equal to 1"));
    }

    #[test]
    fn boolean_false_schema_rejects_the_value() {
        let schema = json!({
            "type": "object",
            "properties": { "x": false }
        });
        ok(&schema, &json!({}));
        assert!(err(&schema, &json!({"x": 1})).contains("false schema"));
    }
}
