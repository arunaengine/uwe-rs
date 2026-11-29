//! The check of parameter values against the JSON Schema of a tool, with its conditions.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::BTreeSet;

use jsonschema::Draft;
use serde_json::{Map, Value as Json};

use crate::finding::{Aspect, Finding, Fit};

/// Follows local JSON-pointer `$ref` chains, respecting nested `$id` schema resource roots.
pub fn resolve_ref<'a>(root: &'a Json, schema: &'a Json) -> &'a Json {
    let mut base = root;
    let mut current = schema;
    let mut seen = BTreeSet::new();
    while seen.insert(std::ptr::from_ref(current) as usize) {
        if current.get("$id").and_then(Json::as_str).is_some() {
            base = current;
        }
        let Some(pointer) = current.get("$ref").and_then(Json::as_str) else {
            break;
        };
        let Some(fragment) = pointer.strip_prefix('#') else {
            break;
        };
        let Some(target) = base.pointer(fragment) else {
            break;
        };
        current = target;
    }
    current
}

/// Collects declared `properties` from `schema`, including root `$ref` targets and `allOf` items.
pub fn properties(schema: &Json) -> Map<String, Json> {
    let mut found = Map::new();
    let mut stack = BTreeSet::new();
    collect_properties(schema, schema, &mut stack, &mut found);
    found
}

/// Collects `required` property names from `schema`, including root `$ref` targets and `allOf`.
pub fn required(schema: &Json) -> Vec<String> {
    let mut found = Vec::new();
    let mut stack = BTreeSet::new();
    collect_required(schema, schema, &mut stack, &mut found);
    found
}

fn collect_required(
    root: &Json,
    node: &Json,
    stack: &mut BTreeSet<usize>,
    found: &mut Vec<String>,
) {
    let Some(source) = node.as_object() else {
        return;
    };
    let base = match source.get("$id").and_then(Json::as_str) {
        Some(_) => node,
        None => root,
    };
    if let Some(names) = source.get("required").and_then(Json::as_array) {
        for name in names.iter().filter_map(Json::as_str) {
            if !found.iter().any(|known| known == name) {
                found.push(name.to_owned());
            }
        }
    }
    if let Some(pointer) = source.get("$ref").and_then(Json::as_str)
        && let Some(fragment) = pointer.strip_prefix('#')
        && let Some(target) = base.pointer(fragment)
    {
        let key = std::ptr::from_ref(target) as usize;
        if stack.insert(key) {
            collect_required(base, target, stack, found);
            stack.remove(&key);
        }
    }
    if let Some(all_of) = source.get("allOf").and_then(Json::as_array) {
        for branch in all_of {
            collect_required(base, branch, stack, found);
        }
    }
}

fn collect_properties(
    root: &Json,
    node: &Json,
    stack: &mut BTreeSet<usize>,
    found: &mut Map<String, Json>,
) {
    let Some(source) = node.as_object() else {
        return;
    };
    let base = match source.get("$id").and_then(Json::as_str) {
        Some(_) => node,
        None => root,
    };
    if let Some(map) = source.get("properties").and_then(Json::as_object) {
        for (key, value) in map {
            found
                .entry(key.clone())
                .or_insert_with(|| scoped_property(root, base, value));
        }
    }
    if let Some(pointer) = source.get("$ref").and_then(Json::as_str)
        && let Some(fragment) = pointer.strip_prefix('#')
        && let Some(target) = base.pointer(fragment)
    {
        let key = std::ptr::from_ref(target) as usize;
        if stack.insert(key) {
            collect_properties(base, target, stack, found);
            stack.remove(&key);
        }
    }
    if let Some(all_of) = source.get("allOf").and_then(Json::as_array) {
        for branch in all_of {
            collect_properties(base, branch, stack, found);
        }
    }
}

fn scoped_property(root: &Json, base: &Json, property: &Json) -> Json {
    if std::ptr::eq(base, root)
        || property.get("$id").and_then(Json::as_str).is_some()
        || !has_local_ref(property, true)
    {
        return property.clone();
    }
    let mut wrapped = property.clone();
    embed_resource(base, &mut wrapped);
    if let (Some(id), Some(map)) = (base.get("$id").cloned(), wrapped.as_object_mut()) {
        map.insert("$id".into(), id);
    }
    wrapped
}

fn has_local_ref(value: &Json, is_root: bool) -> bool {
    match value {
        Json::Array(items) => items.iter().any(|item| has_local_ref(item, false)),
        Json::Object(map) => {
            if !is_root && map.get("$id").and_then(Json::as_str).is_some() {
                return false;
            }
            if map
                .get("$ref")
                .and_then(Json::as_str)
                .is_some_and(|pointer| pointer.starts_with('#'))
            {
                return true;
            }
            map.iter().any(|(key, child)| {
                !matches!(key.as_str(), "const" | "enum" | "default" | "examples")
                    && has_local_ref(child, false)
            })
        }
        _ => false,
    }
}

/// Returns the first `default` along `schema` and any local JSON-pointer `$ref` chain, tracking
/// nested `$id` resource roots and stopping on cycles.
pub fn property_default<'a>(root: &'a Json, schema: &'a Json) -> Option<&'a Json> {
    let mut base = root;
    let mut current = schema;
    let mut seen = BTreeSet::new();
    while seen.insert(std::ptr::from_ref(current) as usize) {
        if let Some(default) = current.get("default") {
            return Some(default);
        }
        if current.get("$id").and_then(Json::as_str).is_some() {
            base = current;
        }
        let Some(pointer) = current.get("$ref").and_then(Json::as_str) else {
            break;
        };
        let Some(fragment) = pointer.strip_prefix('#') else {
            break;
        };
        let Some(target) = base.pointer(fragment) else {
            break;
        };
        current = target;
    }
    None
}

/// Fills schema property `default` values into `values` for keys neither present nor dynamic.
pub fn apply_defaults(schema: &Json, values: &mut Json, dynamic: &BTreeSet<String>) {
    let Some(target) = values.as_object_mut() else {
        return;
    };
    for (key, property) in properties(schema) {
        if target.contains_key(&key) || dynamic.contains(&key) {
            continue;
        }
        if let Some(default) = property_default(schema, &property) {
            target.insert(key, default.clone());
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
    let projected = project_static(schema, values, &absent);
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

fn project_static(schema: &Json, values: &Json, absent: &BTreeSet<&str>) -> Json {
    let mut stack = BTreeSet::new();
    let mut counter = 0usize;
    let mut out = project_node(
        (schema, schema, true),
        (values, absent),
        (&mut stack, &mut counter),
    );
    embed_resource(schema, &mut out);
    out
}

fn embed_resource(source: &Json, target: &mut Json) {
    if !target.is_object() {
        return;
    }
    let mut defs = target
        .get("$defs")
        .and_then(Json::as_object)
        .cloned()
        .unwrap_or_default();
    let mut root_key = "__uwe_root".to_owned();
    while defs.contains_key(&root_key) {
        root_key.push('_');
    }
    let prefix = format!("#/$defs/{root_key}");
    rewrite_refs(target, &prefix, true, true);
    let mut embedded = source.clone();
    if let Some(map) = embedded.as_object_mut() {
        map.remove("$id");
    }
    rewrite_refs(&mut embedded, &prefix, true, true);
    defs.insert(root_key, embedded);
    if let Some(object) = target.as_object_mut() {
        object.insert("$defs".into(), Json::Object(defs));
    }
}

fn projected_id(base: &str, counter: &mut usize) -> String {
    let index = *counter;
    *counter += 1;
    let suffix = format!("__uwe_projected_{index}");
    let clean = base.split('#').next().unwrap_or(base);
    if clean.contains("://")
        && let Some((head, _)) = clean.rsplit_once('/')
        && !head.ends_with('/')
    {
        return format!("{head}/{suffix}");
    }
    format!("urn:uwe:projected:{index}")
}

fn rewrite_refs(value: &mut Json, prefix: &str, in_schema: bool, is_root: bool) {
    match value {
        Json::Array(items) => {
            for item in items {
                rewrite_refs(item, prefix, in_schema, false);
            }
        }
        Json::Object(map) => {
            // Preserve nested `$id` schema resource boundaries so their local pointers stay valid.
            if !is_root && in_schema && map.get("$id").and_then(Json::as_str).is_some() {
                return;
            }
            if in_schema && let Some(Json::String(target)) = map.get_mut("$ref") {
                if target == "#" {
                    *target = prefix.to_owned();
                } else if let Some(rest) = target.strip_prefix("#/") {
                    *target = format!("{prefix}/{rest}");
                }
            }
            for (key, child) in map.iter_mut() {
                if matches!(key.as_str(), "const" | "enum" | "default" | "examples") {
                    continue;
                }
                if in_schema
                    && matches!(
                        key.as_str(),
                        "properties"
                            | "patternProperties"
                            | "$defs"
                            | "definitions"
                            | "dependentSchemas"
                    )
                {
                    if let Json::Object(entries) = child {
                        for entry in entries.values_mut() {
                            rewrite_refs(entry, prefix, true, false);
                        }
                    }
                    continue;
                }
                rewrite_refs(child, prefix, true, false);
            }
        }
        _ => {}
    }
}

fn project_node(
    (root, node, is_root): (&Json, &Json, bool),
    (values, absent): (&Json, &BTreeSet<&str>),
    (stack, counter): (&mut BTreeSet<usize>, &mut usize),
) -> Json {
    if let Some(flag) = node.as_bool() {
        return Json::Bool(flag);
    }
    let Some(source) = node.as_object() else {
        return Json::Object(Map::new());
    };
    let nested_id = (!is_root)
        .then(|| source.get("$id").and_then(Json::as_str))
        .flatten();
    let branch_root = match nested_id {
        Some(_) => node,
        None => root,
    };
    let mut own = Map::new();
    for key in [
        "type",
        "properties",
        "patternProperties",
        "additionalProperties",
        "propertyNames",
    ] {
        if let Some(value) = source.get(key) {
            own.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(required) = source.get("required").and_then(Json::as_array) {
        let kept: Vec<Json> = required
            .iter()
            .filter(|item| item.as_str().is_none_or(|key| !absent.contains(key)))
            .cloned()
            .collect();
        if !kept.is_empty() {
            own.insert("required".into(), Json::Array(kept));
        }
    }
    if let Some(dependencies) = source.get("dependentRequired").and_then(Json::as_object) {
        let mut kept_map = Map::new();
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
            own.insert("dependentRequired".into(), Json::Object(kept_map));
        }
    }
    let mut branches = Vec::new();
    if let Some(pointer) = source.get("$ref").and_then(Json::as_str)
        && let Some(fragment) = pointer.strip_prefix('#')
        && let Some(target) = branch_root.pointer(fragment)
    {
        let key = std::ptr::from_ref(target) as usize;
        if stack.insert(key) {
            branches.push(project_node(
                (branch_root, target, false),
                (values, absent),
                (stack, counter),
            ));
            stack.remove(&key);
        }
    }
    if let Some(all_of) = source.get("allOf").and_then(Json::as_array) {
        for branch in all_of {
            branches.push(project_node(
                (branch_root, branch, false),
                (values, absent),
                (stack, counter),
            ));
        }
    }
    if !branches.is_empty() {
        own.insert("allOf".into(), Json::Array(branches));
    }
    let mut projected = Json::Object(own);
    if let Some(id) = nested_id {
        embed_resource(node, &mut projected);
        if let Some(map) = projected.as_object_mut() {
            map.insert("$id".into(), Json::String(projected_id(id, counter)));
        }
    }
    projected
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
        // Root $ref preserves constraints on present static keys while deferring conditionals.
        let referenced = json!({
            "$defs": {
                "base": {
                    "type": "object",
                    "properties": {
                        "count": {"type": "integer", "minimum": 2},
                        "mode": {"type": "string"}
                    },
                    "required": ["count"],
                    "if": {"properties": {"mode": {"const": "fast"}}},
                    "then": {"required": ["extra"]}
                }
            },
            "$ref": "#/$defs/base",
            "properties": {"extra": {"type": "string"}}
        });
        let bad = check_with_dynamic(&referenced, &json!({"count": 1}), &dynamic);
        assert_eq!(bad.len(), 1, "{bad:?}");
        assert_eq!(bad[0].fit, Fit::DoesNotFit);
        assert!(check_with_dynamic(&referenced, &json!({"count": 3}), &dynamic).is_empty());
        assert!(
            !check_with_dynamic(&json!(false), &json!({}), &dynamic).is_empty(),
            "boolean false schema still rejects with dynamic keys"
        );
        // Root `allOf` keeps local `#/properties/...` references working during projection.
        let local_ref = json!({
            "type": "object",
            "properties": {
                "count": {"type": "integer", "minimum": 2},
                "limit": {"$ref": "#/properties/count"},
                "mode": {"type": "string"}
            },
            "allOf": [
                {
                    "if": {"properties": {"mode": {"const": "fast"}}},
                    "then": {"required": ["limit"]}
                }
            ]
        });
        assert!(
            check_with_dynamic(&local_ref, &json!({"count": 3, "limit": 4}), &dynamic).is_empty(),
            "valid #/properties/count reference must pass"
        );
        let bad_limit = check_with_dynamic(&local_ref, &json!({"count": 3, "limit": 1}), &dynamic);
        assert_eq!(bad_limit.len(), 1, "{bad_limit:?}");
        assert_eq!(bad_limit[0].fit, Fit::DoesNotFit);
        // Nested `$id` keeps its own local pointers and chained `$ref` defaults stay visible.
        let nested_id = json!({
            "$defs": {
                "base_int": {"type": "integer", "minimum": 1},
                "defaulted_int": {"$ref": "#/$defs/base_int", "default": 4}
            },
            "type": "object",
            "properties": {
                "threads": {"$ref": "#/$defs/defaulted_int"},
                "boxed": {
                    "$id": "https://example.com/boxed",
                    "$defs": {"min_five": {"type": "integer", "minimum": 5}},
                    "$ref": "#/$defs/min_five"
                },
                "mode": {"type": "string"}
            },
            "allOf": [
                {
                    "if": {"properties": {"mode": {"const": "fast"}}},
                    "then": {"required": ["boxed"]}
                }
            ]
        });
        assert_eq!(
            property_default(&nested_id, &nested_id["properties"]["threads"]),
            Some(&json!(4))
        );
        assert!(check_with_dynamic(&nested_id, &json!({"boxed": 6}), &dynamic).is_empty());
        let bad_box = check_with_dynamic(&nested_id, &json!({"boxed": 2}), &dynamic);
        assert_eq!(bad_box.len(), 1, "{bad_box:?}");
        assert_eq!(bad_box[0].fit, Fit::DoesNotFit);

        // Nested `$id` under `allOf` keeps its own `$defs` during static projection and defaults.
        let nested_branch = json!({
            "$defs": {"limit": {"type": "integer", "minimum": 100, "default": 999}},
            "type": "object",
            "properties": {
                "mode": {"type": "string"},
                "scoped": {
                    "$id": "https://example.com/scoped",
                    "$defs": {"limit": {"type": "integer", "default": 7}},
                    "$ref": "#/$defs/limit"
                }
            },
            "allOf": [
                {
                    "$id": "https://example.com/sub",
                    "$defs": {"limit": {"type": "integer", "minimum": 1, "default": 5}},
                    "properties": {"count": {"$ref": "#/$defs/limit"}},
                    "if": {"properties": {"mode": {"const": "fast"}}},
                    "then": {"required": ["extra"]}
                }
            ]
        });
        assert!(
            check_with_dynamic(&nested_branch, &json!({"count": 5}), &dynamic).is_empty(),
            "allOf nested $id resolves #/$defs/limit against branch resource, not outer root"
        );
        assert!(
            !check_with_dynamic(&nested_branch, &json!({"count": 0}), &dynamic).is_empty(),
            "allOf nested $id still enforces branch minimum"
        );
        let declared = properties(&nested_branch);
        assert_eq!(
            property_default(&nested_branch, &declared["scoped"]),
            Some(&json!(7))
        );
        assert_eq!(
            property_default(&nested_branch, &declared["count"]),
            Some(&json!(5))
        );

        // Deep `$ref` chains beyond 16 hops resolve defaults; cycles terminate cleanly.
        let mut defs = Map::new();
        defs.insert("h20".into(), json!({"type": "integer", "default": 42}));
        for hop in (1..20).rev() {
            defs.insert(
                format!("h{hop}"),
                json!({"$ref": format!("#/$defs/h{}", hop + 1)}),
            );
        }
        defs.insert("loop_a".into(), json!({"$ref": "#/$defs/loop_b"}));
        defs.insert("loop_b".into(), json!({"$ref": "#/$defs/loop_a"}));
        let deep = json!({
            "$defs": defs,
            "type": "object",
            "properties": {
                "deep": {"$ref": "#/$defs/h1"},
                "cyclic": {"$ref": "#/$defs/loop_a"}
            }
        });
        assert_eq!(
            property_default(&deep, &deep["properties"]["deep"]),
            Some(&json!(42))
        );
        assert_eq!(property_default(&deep, &deep["properties"]["cyclic"]), None);
    }

    #[test]
    fn broken_schema_unknown() {
        let findings = check(&json!({"type": "text"}), &json!({}));
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].fit, Fit::Unknown);
        assert!(check(&Json::Null, &json!({"any": 1})).is_empty());
    }
}
