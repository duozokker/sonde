//! Checks tool and event arguments against the published JSON Schema, so the schema a
//! client sees is the one enforced. Covers the keywords our static schemas use.
//!
//! Messages name fields, never their values: a value may be a password.

use serde_json::{Map, Value};
use sonde_proto::{SondeError, SondeResult};

pub(crate) fn check(schema: &Value, args: &Map<String, Value>) -> SondeResult<()> {
    check_object(schema, args, "")
}

fn check_object(schema: &Value, args: &Map<String, Value>, at: &str) -> SondeResult<()> {
    let empty = Map::new();
    let props = schema["properties"].as_object().unwrap_or(&empty);
    let names = || {
        props
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    };
    for (key, value) in args {
        let path = format!("{at}{}", crate::protocol::clip(key));
        let Some(prop) = props.get(key) else {
            return Err(SondeError::invalid(format!("unknown argument `{path}`"))
                .with_fix(format!("Use only: {}.", names())));
        };
        check_value(prop, value, &path)?;
    }
    for name in schema["required"].as_array().into_iter().flatten() {
        let name = name.as_str().unwrap_or_default();
        if !args.contains_key(name) {
            return Err(
                SondeError::invalid(format!("missing argument `{at}{name}`")).with_fix(format!(
                    "Pass `{at}{name}`. Accepted arguments: {}.",
                    names()
                )),
            );
        }
    }
    Ok(())
}

fn check_value(schema: &Value, value: &Value, path: &str) -> SondeResult<()> {
    let kind = schema["type"].as_str().unwrap_or_default();
    let ok = match kind {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => true,
    };
    if !ok {
        return Err(SondeError::invalid(format!("`{path}` has the wrong type"))
            .with_fix(format!("Pass `{path}` as {kind}.")));
    }
    if let Some(allowed) = schema["enum"].as_array()
        && !allowed.contains(value)
    {
        let list: Vec<_> = allowed.iter().filter_map(Value::as_str).collect();
        return Err(
            SondeError::invalid(format!("`{path}` has an unknown value"))
                .with_fix(format!("Use one of: {}.", list.join(", "))),
        );
    }
    if let Some(n) = value.as_f64() {
        let (min, max) = (schema["minimum"].as_f64(), schema["maximum"].as_f64());
        if min.is_some_and(|m| n < m) || max.is_some_and(|m| n > m) {
            let bound = |b: Option<f64>| b.map_or("any".into(), |b| b.to_string());
            return Err(SondeError::invalid(format!("`{path}` is out of range"))
                .with_fix(format!("Use {} to {}.", bound(min), bound(max))));
        }
    }
    match value {
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                check_value(&schema["items"], item, &format!("{path}[{i}]"))?;
            }
        }
        Value::Object(o) if schema["properties"].is_object() => {
            check_object(schema, o, &format!("{path}."))?;
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(args: Value) -> SondeResult<()> {
        let schema = json!({
            "type": "object",
            "properties": {
                "n": { "type": "integer", "minimum": 1, "maximum": 5 },
                "mode": { "type": "string", "enum": ["a", "b"] },
                "tags": { "type": "array", "items": { "type": "string" } },
                "box": { "type": "object", "properties": { "w": { "type": "integer" } }, "required": ["w"] },
                "text": { "type": "string" },
            },
            "required": ["n"],
        });
        check(&schema, args.as_object().unwrap())
    }

    #[test]
    fn accepts_valid_and_rejects_each_violation_with_a_fix() {
        run(json!({ "n": 5, "mode": "a", "tags": ["x"], "box": { "w": 1 } })).unwrap();
        for bad in [
            json!({}),
            json!({ "n": 6 }),
            json!({ "n": 0 }),
            json!({ "n": 1.5 }),
            json!({ "n": 1, "zzz": 1 }),
            json!({ "n": 1, "mode": "c" }),
            json!({ "n": 1, "tags": [1] }),
            json!({ "n": 1, "box": {} }),
            json!({ "n": 1, "box": { "w": "1" } }),
        ] {
            let e = run(bad.clone()).unwrap_err();
            assert!(e.fix.is_some_and(|f| !f.is_empty()), "{bad}");
        }
    }

    #[test]
    fn errors_never_echo_values() {
        let e = run(json!({ "n": 1, "text": ["hunter2"] })).unwrap_err();
        assert!(!format!("{e:?}").contains("hunter2"));
    }
}
