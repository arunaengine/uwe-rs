//! `snakemake.utils.validate`: checks a config or a sample table against a JSON schema,
//! and fills in the defaults that the schema gives, as Snakemake does with `set_default`.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use python_evaluator::modules::data::{load_yaml, parse_json};
use python_evaluator::{Dict, Error, Interpreter, Key, Value};
use serde_json::Value as Json;

use crate::workflow::workflow_error;

/// A Python value as JSON, for validation.
pub fn to_json(interpreter: &mut Interpreter, value: &Value) -> Result<Json, Error> {
    Ok(match value.plain() {
        Value::None => Json::Null,
        Value::Bool(value) => Json::Bool(*value),
        Value::Int(value) => Json::from(*value),
        Value::BigInt(value) => Json::from(value.to_string().parse::<f64>().unwrap_or(0.0)),
        Value::Float(value) => {
            serde_json::Number::from_f64(*value).map_or(Json::Null, Json::Number)
        }
        Value::Str(text) => Json::String(text.to_string()),
        Value::List(_) | Value::Tuple(_) | Value::Set(_) | Value::FrozenSet(_) => {
            let items = interpreter.iterate(value)?;
            Json::Array(
                items
                    .iter()
                    .map(|item| to_json(interpreter, item))
                    .collect::<Result<_, _>>()?,
            )
        }
        Value::Dict(_) => {
            let mut object = serde_json::Map::new();
            for (key, item) in interpreter.mapping_items(value)? {
                let key = match key.plain() {
                    Value::Str(text) => text.to_string(),
                    other => python_evaluator::format::plain_str(other),
                };
                object.insert(key, to_json(interpreter, &item)?);
            }
            Json::Object(object)
        }
        other => Json::String(interpreter.to_str(other)?),
    })
}

/// JSON as a Python value.
pub fn from_json(json: &Json) -> Value {
    match json {
        Json::Null => Value::None,
        Json::Bool(value) => Value::Bool(*value),
        Json::Number(number) => match number.as_i64() {
            Some(value) => Value::Int(value),
            None => Value::Float(number.as_f64().unwrap_or(0.0)),
        },
        Json::String(text) => Value::str(text.as_str()),
        Json::Array(items) => Value::list(items.iter().map(from_json).collect()),
        Json::Object(object) => {
            let mut dict = Dict::default();
            for (key, item) in object {
                dict.entries
                    .insert(Key(Value::str(key.as_str())), from_json(item));
            }
            Value::dict(dict)
        }
    }
}

/// Reads a schema file, YAML or JSON, as JSON.
pub(crate) fn read_schema(path: &Path) -> Result<Json, String> {
    let text =
        std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let value = match parse_json(&text) {
        Ok(value) => value,
        Err(_) => load_yaml(&text).map_err(|error| error.message())?,
    };
    plain_json(&value)
}

/// JSON of values read from YAML, without an interpreter.
fn plain_json(value: &Value) -> Result<Json, String> {
    Ok(match value.plain() {
        Value::None => Json::Null,
        Value::Bool(value) => Json::Bool(*value),
        Value::Int(value) => Json::from(*value),
        Value::Float(value) => {
            serde_json::Number::from_f64(*value).map_or(Json::Null, Json::Number)
        }
        Value::Str(text) => Json::String(text.to_string()),
        Value::List(items) => Json::Array(
            items
                .borrow()
                .iter()
                .map(plain_json)
                .collect::<Result<_, _>>()?,
        ),
        Value::Dict(dict) => {
            let mut object = serde_json::Map::new();
            for (key, item) in dict.borrow().entries.iter() {
                object.insert(
                    python_evaluator::format::plain_str(&key.0),
                    plain_json(item)?,
                );
            }
            Json::Object(object)
        }
        other => Json::String(python_evaluator::format::plain_str(other)),
    })
}

/// Finds files that relative `$ref`s of a schema name.
#[derive(Clone, Default)]
struct FileRetriever {
    schemas: Arc<Mutex<std::collections::HashMap<PathBuf, Json>>>,
    #[cfg(test)]
    loads: Arc<std::sync::atomic::AtomicUsize>,
}

impl FileRetriever {
    fn read(&self, path: &Path) -> Result<Json, String> {
        let path = python_evaluator::host::normalize(path);
        let mut schemas = self
            .schemas
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(schema) = schemas.get(&path) {
            return Ok(schema.clone());
        }
        let schema = read_schema(&path)?;
        #[cfg(test)]
        self.loads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        schemas.insert(path, schema.clone());
        Ok(schema)
    }
}

impl jsonschema::Retrieve for FileRetriever {
    fn retrieve(
        &self,
        uri: &jsonschema::Uri<String>,
    ) -> Result<Json, Box<dyn std::error::Error + Send + Sync>> {
        if uri.scheme().as_str() != "file" {
            return Err(format!("cannot fetch {uri}").into());
        }
        let path = percent_decode(uri.path().as_str());
        self.read(Path::new(&path)).map_err(Into::into)
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&text[index + 1..index + 3], 16)
        {
            decoded.push(byte);
            index += 3;
            continue;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn file_uri(path: &Path) -> String {
    format!("file://{}", path.display()).replace(' ', "%20")
}

/// A schema node with the file and root it belongs to, for resolving `$ref`s.
struct Context {
    file: PathBuf,
    root: Json,
    files: FileRetriever,
}

fn resolve_pointer<'a>(root: &'a Json, pointer: &str) -> Option<&'a Json> {
    if pointer.is_empty() || pointer == "/" {
        return Some(root);
    }
    root.pointer(pointer)
}

/// Follows a `$ref` to its schema, reading other files as needed.
fn resolve_ref(context: &Context, reference: &str) -> Option<(Json, Context)> {
    let (file_part, pointer) = reference.split_once('#').unwrap_or((reference, ""));
    if file_part.is_empty() {
        let node = resolve_pointer(&context.root, pointer)?.clone();
        return Some((
            node,
            Context {
                file: context.file.clone(),
                root: context.root.clone(),
                files: context.files.clone(),
            },
        ));
    }
    if file_part.contains("://") {
        return None;
    }
    let file = context
        .file
        .parent()
        .unwrap_or(Path::new("."))
        .join(file_part);
    let root = context.files.read(&file).ok()?;
    let node = resolve_pointer(&root, pointer)?.clone();
    Some((
        node,
        Context {
            file,
            root,
            files: context.files.clone(),
        },
    ))
}

fn json_type_matches(interpreter: &mut Interpreter, schema: &Json, instance: &Value) -> bool {
    if !schema.is_object() {
        return matches!(schema, Json::Bool(true));
    }
    let Some(kind) = schema.get("type") else {
        return true;
    };
    let kinds: Vec<&str> = match kind {
        Json::String(kind) => vec![kind.as_str()],
        Json::Array(kinds) => kinds.iter().filter_map(Json::as_str).collect(),
        _ => return true,
    };
    let _ = interpreter;
    kinds.iter().any(|kind| {
        matches!(
            (*kind, instance.plain()),
            ("object", Value::Dict(_))
                | ("array", Value::List(_) | Value::Tuple(_))
                | ("string", Value::Str(_))
                | ("integer", Value::Int(_) | Value::BigInt(_))
                | ("number", Value::Int(_) | Value::BigInt(_) | Value::Float(_))
                | ("boolean", Value::Bool(_))
                | ("null", Value::None)
        )
    })
}

/// Sets the defaults of a schema into an instance, as the `properties` validator that
/// Snakemake installs does, following references and combinations of schemas.
fn set_defaults(
    interpreter: &mut Interpreter,
    schema: &Json,
    context: &Context,
    instance: &Value,
    depth: usize,
) -> Result<(), Error> {
    if depth > 64 {
        return Ok(());
    }
    if let Some(reference) = schema.get("$ref").and_then(Json::as_str)
        && let Some((target, target_context)) = resolve_ref(context, reference)
    {
        set_defaults(interpreter, &target, &target_context, instance, depth + 1)?;
    }
    for key in ["allOf"] {
        if let Some(Json::Array(schemas)) = schema.get(key) {
            for sub in schemas {
                set_defaults(interpreter, sub, context, instance, depth + 1)?;
            }
        }
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(Json::Array(schemas)) = schema.get(key)
            && let Some(sub) = schemas
                .iter()
                .find(|sub| json_type_matches(interpreter, sub, instance))
        {
            set_defaults(interpreter, sub, context, instance, depth + 1)?;
        }
    }
    match instance.plain() {
        Value::Dict(dict) => {
            if let Some(Json::Object(properties)) = schema.get("properties") {
                for (name, sub) in properties {
                    let key = Key(Value::str(name.as_str()));
                    if let Some(default) = sub.get("default") {
                        let mut dict = dict.borrow_mut();
                        dict.entries
                            .entry(key.clone())
                            .or_insert_with(|| from_json(default));
                    }
                    let child = dict.borrow().entries.get(&key).cloned();
                    if let Some(child) = child {
                        set_defaults(interpreter, sub, context, &child, depth + 1)?;
                    }
                }
            }
            if let Some(Json::Object(patterns)) = schema.get("patternProperties") {
                let entries: Vec<(Value, Value)> = dict
                    .borrow()
                    .entries
                    .iter()
                    .map(|(key, value)| (key.0.clone(), value.clone()))
                    .collect();
                for (pattern, sub) in patterns {
                    let Ok(regex) = fancy_regex::Regex::new(
                        &python_evaluator::modules::translate_regex(pattern),
                    ) else {
                        continue;
                    };
                    for (key, child) in &entries {
                        if key
                            .as_str()
                            .is_some_and(|key| regex.is_match(key).unwrap_or(false))
                        {
                            set_defaults(interpreter, sub, context, child, depth + 1)?;
                        }
                    }
                }
            }
            if let Some(sub @ Json::Object(_)) = schema.get("additionalProperties") {
                let named: Vec<String> = schema
                    .get("properties")
                    .and_then(Json::as_object)
                    .map(|properties| properties.keys().cloned().collect())
                    .unwrap_or_default();
                let entries: Vec<(Value, Value)> = dict
                    .borrow()
                    .entries
                    .iter()
                    .map(|(key, value)| (key.0.clone(), value.clone()))
                    .collect();
                for (key, child) in entries {
                    if key
                        .as_str()
                        .is_some_and(|key| !named.iter().any(|name| name == key))
                    {
                        set_defaults(interpreter, sub, context, &child, depth + 1)?;
                    }
                }
            }
        }
        Value::List(items) => {
            let items = items.borrow().clone();
            if let Some(sub @ Json::Object(_)) = schema.get("items") {
                for item in &items {
                    set_defaults(interpreter, sub, context, item, depth + 1)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Builds a validator for a schema, as Draft 2020-12 like Snakemake, else by its `$schema`.
fn validator(schema: &Json, files: FileRetriever) -> Result<jsonschema::Validator, String> {
    match build_validator(schema, files.clone()) {
        Ok(validator) => Ok(validator),
        Err(first) => {
            let mut repaired = schema.clone();
            if replace_non_schemas(&mut repaired) {
                build_validator(&repaired, files)
            } else {
                Err(first)
            }
        }
    }
}

fn build_validator(schema: &Json, files: FileRetriever) -> Result<jsonschema::Validator, String> {
    let strict = jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .with_retriever(files.clone())
        .build(schema);
    match strict {
        Ok(validator) => Ok(validator),
        Err(_) => jsonschema::options()
            .with_retriever(files)
            .build(schema)
            .map_err(|error| format!("SchemaError: {error}")),
    }
}

/// Replaces non-schema values at schema positions with `false` (or `true` under `not`),
/// so broken parts fail only when a value reaches them, as in Python's `jsonschema`.
fn replace_non_schemas(node: &mut Json) -> bool {
    let Json::Object(map) = node else {
        return false;
    };
    let mut changed = false;
    for key in [
        "properties",
        "patternProperties",
        "$defs",
        "definitions",
        "dependentSchemas",
    ] {
        if let Some(Json::Object(entries)) = map.get_mut(key) {
            for sub in entries.values_mut() {
                changed |= repair_schema(sub, false);
            }
        }
    }
    for key in [
        "additionalProperties",
        "additionalItems",
        "contains",
        "propertyNames",
        "if",
        "then",
        "else",
        "unevaluatedProperties",
        "unevaluatedItems",
    ] {
        if let Some(sub) = map.get_mut(key) {
            changed |= repair_schema(sub, false);
        }
    }
    if let Some(sub) = map.get_mut("not") {
        changed |= repair_schema(sub, true);
    }
    if let Some(sub) = map.get_mut("items") {
        match sub {
            Json::Array(list) => {
                for item in list {
                    changed |= repair_schema(item, false);
                }
            }
            other => changed |= repair_schema(other, false),
        }
    }
    for key in ["prefixItems", "allOf", "anyOf", "oneOf"] {
        if let Some(Json::Array(list)) = map.get_mut(key) {
            for item in list {
                changed |= repair_schema(item, false);
            }
        }
    }
    if let Some(Json::Object(entries)) = map.get_mut("dependencies") {
        for sub in entries.values_mut() {
            if !sub.is_array() {
                changed |= repair_schema(sub, false);
            }
        }
    }
    changed
}

fn repair_schema(value: &mut Json, fallback: bool) -> bool {
    match value {
        Json::Object(_) => replace_non_schemas(value),
        Json::Bool(_) => false,
        _ => {
            *value = Json::Bool(fallback);
            true
        }
    }
}

/// Loads a schema file relative to a folder.
pub fn load_schema(
    interpreter: &mut Interpreter,
    path: &str,
    base: &Path,
) -> Result<(Json, PathBuf), Error> {
    let file = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        base.join(path)
    };
    let file = python_evaluator::host::normalize(&file);
    let data = interpreter
        .host
        .read(&file)
        .map_err(|_| workflow_error(format!("Schema file {path} not found.")))?;
    let text = String::from_utf8_lossy(&data);
    let value = match parse_json(&text) {
        Ok(value) => value,
        Err(_) => load_yaml(&text).map_err(|error| {
            workflow_error(format!(
                "Schema file is not valid JSON or YAML: {}",
                error.message()
            ))
        })?,
    };
    let mut json = plain_json(&value).map_err(workflow_error)?;
    if let Json::Object(object) = &mut json {
        object.insert("$id".into(), Json::String(file_uri(&file)));
    }
    Ok((json, file))
}

pub struct Validation {
    compiled: jsonschema::Validator,
    context: Context,
}

impl Validation {
    pub fn new(schema: &Json, file: &Path) -> Result<Self, String> {
        let files = FileRetriever::default();
        let compiled = validator(schema, files.clone())?;
        Ok(Self {
            compiled,
            context: Context {
                file: file.to_owned(),
                root: schema.clone(),
                files,
            },
        })
    }

    /// Validates one config or row using the schema and references loaded for this call.
    pub fn record(
        &self,
        interpreter: &mut Interpreter,
        record: &Value,
        set_default: bool,
    ) -> Result<Result<(), String>, Error> {
        if set_default {
            set_defaults(interpreter, &self.context.root, &self.context, record, 0)?;
        }
        let instance = to_json(interpreter, record)?;
        let first = self
            .compiled
            .iter_errors(&instance)
            .next()
            .map(|error| python_message(&error));
        Ok(match first {
            Some(message) => Err(format!("ValidationError: {message}")),
            None => Ok(()),
        })
    }
}

/// The message of a validation error in the words of Python's `jsonschema`, with values as
/// Python writes them, like `'x' is a required property`.
fn python_message(error: &jsonschema::ValidationError<'_>) -> String {
    use jsonschema::error::{TypeKind, ValidationErrorKind as Kind};
    let instance = python_repr(error.instance());
    match error.kind() {
        Kind::Required { property } => format!("{} is a required property", python_repr(property)),
        Kind::Type { kind } => {
            let names: Vec<String> = match kind {
                TypeKind::Single(kind) => vec![format!("'{kind}'")],
                TypeKind::Multiple(kinds) => kinds.iter().map(|kind| format!("'{kind}'")).collect(),
            };
            format!("{instance} is not of type {}", names.join(", "))
        }
        Kind::Enum { options } => format!("{instance} is not one of {}", python_repr(options)),
        Kind::Constant { expected_value } => {
            format!("{} was expected", python_repr(expected_value))
        }
        Kind::Minimum { limit } => {
            format!(
                "{instance} is less than the minimum of {}",
                python_repr(limit)
            )
        }
        Kind::Maximum { limit } => {
            format!(
                "{instance} is greater than the maximum of {}",
                python_repr(limit)
            )
        }
        Kind::ExclusiveMinimum { limit } => format!(
            "{instance} is less than or equal to the minimum of {}",
            python_repr(limit)
        ),
        Kind::ExclusiveMaximum { limit } => format!(
            "{instance} is greater than or equal to the maximum of {}",
            python_repr(limit)
        ),
        Kind::Pattern { pattern } => {
            format!(
                "{instance} does not match {}",
                python_repr(&Json::from(pattern.as_str()))
            )
        }
        Kind::MinLength { limit } | Kind::MinItems { limit } => match limit {
            1 => format!("{instance} should be non-empty"),
            _ => format!("{instance} is too short"),
        },
        Kind::MaxLength { limit } | Kind::MaxItems { limit } => match limit {
            0 => format!("{instance} is expected to be empty"),
            _ => format!("{instance} is too long"),
        },
        Kind::UniqueItems => format!("{instance} has non-unique elements"),
        Kind::AdditionalProperties { unexpected } => {
            let mut names: Vec<String> = (unexpected.iter())
                .map(|name| python_repr(&Json::from(name.as_str())))
                .collect();
            names.sort();
            let verb = if names.len() == 1 { "was" } else { "were" };
            format!(
                "Additional properties are not allowed ({} {verb} unexpected)",
                names.join(", ")
            )
        }
        _ => error.to_string(),
    }
}

/// `repr()` of the Python value of a JSON value.
pub(crate) fn python_repr(value: &Json) -> String {
    match value {
        Json::Null => "None".to_owned(),
        Json::Bool(true) => "True".to_owned(),
        Json::Bool(false) => "False".to_owned(),
        Json::Number(number) => match (number.as_i64(), number.as_u64(), number.as_f64()) {
            (Some(whole), ..) => whole.to_string(),
            (_, Some(whole), _) => whole.to_string(),
            (.., Some(float)) => python_evaluator::format::plain_repr(&Value::Float(float)),
            _ => number.to_string(),
        },
        Json::String(text) => python_evaluator::format::quote(text),
        Json::Array(items) => {
            let items: Vec<String> = items.iter().map(python_repr).collect();
            format!("[{}]", items.join(", "))
        }
        Json::Object(entries) => {
            let entries: Vec<String> = (entries.iter())
                .map(|(key, value)| {
                    let key = python_evaluator::format::quote(key);
                    format!("{key}: {}", python_repr(value))
                })
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuses_compiled_references() {
        let folder = tempfile::tempdir().unwrap();
        let reference = folder.path().join("record.json");
        std::fs::write(
            &reference,
            r#"{"type":"object","properties":{"n":{"type":"integer","default":3}}}"#,
        )
        .unwrap();
        let schema = serde_json::json!({"$id": file_uri(&folder.path().join("schema.json")), "$ref": "record.json"});
        let validation = Validation::new(&schema, &folder.path().join("schema.json")).unwrap();
        assert_eq!(
            validation
                .context
                .files
                .loads
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        // Removing the reference proves rows and defaults use the already loaded document.
        std::fs::remove_file(reference).unwrap();
        let mut interpreter = Interpreter::new(std::rc::Rc::new(python_evaluator::LocalHost::new(
            folder.path(),
        )));
        for _ in 0..3 {
            let record = from_json(&serde_json::json!({}));
            assert_eq!(
                validation.record(&mut interpreter, &record, true).unwrap(),
                Ok(())
            );
            assert_eq!(
                to_json(&mut interpreter, &record).unwrap(),
                serde_json::json!({"n":3})
            );
        }
        let record = from_json(&serde_json::json!({"n":"wrong"}));
        assert!(
            validation
                .record(&mut interpreter, &record, true)
                .unwrap()
                .unwrap_err()
                .contains("not of type 'integer'")
        );
        let record = from_json(&serde_json::json!({}));
        assert_eq!(
            validation.record(&mut interpreter, &record, false).unwrap(),
            Ok(())
        );
        assert_eq!(
            to_json(&mut interpreter, &record).unwrap(),
            serde_json::json!({})
        );
        assert_eq!(
            validation
                .context
                .files
                .loads
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }
}
