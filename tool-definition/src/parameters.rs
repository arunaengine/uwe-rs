//! The check of parameter values against the JSON Schema of a tool, with its conditions.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::BTreeSet;

use jsonschema::Draft;
use serde_json::Value as Json;

use crate::finding::{Aspect, Finding, Fit};

/// Fills schema property `default` values into `values` for keys neither present nor dynamic.
pub fn apply_defaults(schema: &Json, values: &mut Json, dynamic: &BTreeSet<String>) {
    let Some(properties) = schema.get("properties").and_then(Json::as_object) else {
        return;
    };
    let Some(target) = values.as_object_mut() else {
        return;
    };
    for (key, property) in properties {
        if target.contains_key(key) || dynamic.contains(key) {
            continue;
        }
        if let Some(default) = property.get("default") {
            target.insert(key.clone(), default.clone());
        }
    }
}

/// Checks `values` against `schema`, a JSON Schema of draft 2020-12: one finding per problem,
/// none when they fit or the schema is null. A schema that does not compile gives unknown.
pub fn check(schema: &Json, values: &Json) -> Vec<Finding> {
    check_with_dynamic(schema, values, &BTreeSet::new())
}

/// Like [`check`], deferring conditional and cross-property rules to runtime when any key in
/// `dynamic` is absent from `values`.
pub fn check_with_dynamic(
    schema: &Json,
    values: &Json,
    dynamic: &BTreeSet<String>,
) -> Vec<Finding> {
    if schema.is_null() {
        return Vec::new();
    }
    let full = match jsonschema::options()
        .with_draft(Draft::Draft202012)
        .build(schema)
    {
        Ok(validator) => validator,
        Err(error) => {
            let reason = format!("the parameter schema of the tool is not valid: {error}");
            return vec![Finding::new(Aspect::Parameter, Fit::Unknown, reason)];
        }
    };
    let present = |key: &str| values.as_object().is_some_and(|map| map.contains_key(key));
    let absent: BTreeSet<&str> = dynamic
        .iter()
        .map(String::as_str)
        .filter(|key| !present(key))
        .collect();
    if absent.is_empty() {
        return errors_of(&full, values);
    }
    let Some(projected) = project_static(schema, values, &absent) else {
        return Vec::new();
    };
    match jsonschema::options()
        .with_draft(Draft::Draft202012)
        .build(&projected)
    {
        Ok(validator) => errors_of(&validator, values),
        Err(error) => {
            let reason = format!("the parameter schema of the tool is not valid: {error}");
            vec![Finding::new(Aspect::Parameter, Fit::Unknown, reason)]
        }
    }
}

fn errors_of(validator: &jsonschema::Validator, values: &Json) -> Vec<Finding> {
    validator
        .iter_errors(values)
        .map(|error| {
            let reason = match error.instance_path().as_str() {
                "" => error.to_string(),
                at => format!("{error} (at {at})"),
            };
            Finding::new(Aspect::Parameter, Fit::DoesNotFit, reason)
        })
        .collect()
}

fn project_static(schema: &Json, values: &Json, absent: &BTreeSet<&str>) -> Option<Json> {
    let source = schema.as_object()?;
    let mut projected = serde_json::Map::new();
    for key in [
        "type",
        "properties",
        "patternProperties",
        "additionalProperties",
        "propertyNames",
        "$defs",
        "definitions",
    ] {
        if let Some(value) = source.get(key) {
            projected.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(required) = source.get("required").and_then(Json::as_array) {
        let kept: Vec<Json> = required
            .iter()
            .filter(|item| item.as_str().is_none_or(|key| !absent.contains(key)))
            .cloned()
            .collect();
        if !kept.is_empty() {
            projected.insert("required".into(), Json::Array(kept));
        }
    }
    if let Some(dependencies) = source.get("dependentRequired").and_then(Json::as_object) {
        let mut kept_map = serde_json::Map::new();
        for (trigger, required) in dependencies {
            if values
                .as_object()
                .is_none_or(|map| !map.contains_key(trigger))
            {
                continue;
            }
            if let Some(list) = required.as_array() {
                let kept: Vec<Json> = list
                    .iter()
                    .filter(|item| item.as_str().is_none_or(|key| !absent.contains(key)))
                    .cloned()
                    .collect();
                if !kept.is_empty() {
                    kept_map.insert(trigger.clone(), Json::Array(kept));
                }
            }
        }
        if !kept_map.is_empty() {
            projected.insert("dependentRequired".into(), Json::Object(kept_map));
        }
    }
    Some(Json::Object(projected))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn conditional_required() {
        let schema = json!({
            "type": "object",
            "properties": {
                "mode": {"enum": ["single", "paired"]},
                "fragment": {"type": "integer", "minimum": 1}
            },
            "if": {"properties": {"mode": {"const": "single"}}},
            "then": {"required": ["fragment"]},
            "dependentRequired": {"fragment": ["mode"]}
        });
        assert!(check(&schema, &json!({"mode": "paired"})).is_empty());
        let single = check(&schema, &json!({"mode": "single"}));
        assert_eq!(single.len(), 1, "{single:?}");
        assert!(single[0].reason.contains("fragment"), "{single:?}");
        let alone = check(&schema, &json!({"fragment": 0}));
        assert_eq!(alone.len(), 2, "{alone:?}");
        assert!(alone.iter().all(|finding| finding.fit == Fit::DoesNotFit));
        let dynamic = BTreeSet::from(["mode".to_owned()]);
        assert!(
            check_with_dynamic(&schema, &json!({}), &dynamic).is_empty(),
            "dynamic mode defers conditional if/then to runtime"
        );
    }

    #[test]
    fn broken_schema_unknown() {
        let findings = check(&json!({"type": "text"}), &json!({}));
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].fit, Fit::Unknown);
        assert!(check(&Json::Null, &json!({"any": 1})).is_empty());
    }
}
