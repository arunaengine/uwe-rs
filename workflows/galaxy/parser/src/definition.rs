//! Converts a Galaxy tool into a tool definition: data ports, parameter schema, outputs, tests.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::BTreeMap;

use serde_json::{Map, Value as Json, json};
use tool_definition::{
    Cardinality, Citation, Curation, Definition, Image, InputPort, OutputFormat, OutputPort,
    PortKind, Source, TestValue, ToolTest,
};

use crate::tool::{Input, Param, ParamKind, Test, Tool, truthy};

/// The definition of `tool`; `formats` maps Galaxy datatypes to EDAM formats, others take any.
/// `tool_definition::formats::datatypes()` is a table of common datatypes. Galaxy expectations stay in `tool.tests`, in the same order: `Expected` cannot hold them yet,
/// so these tests carry inputs only and are never evaluated without the tool.
pub fn convert(
    tool: &Tool,
    formats: &BTreeMap<String, String>,
    source: Option<Source>,
) -> Definition {
    let profile = tool.profile.as_deref();
    let mut inputs = Vec::new();
    ports(&tool.inputs, "", &[], formats, profile, &mut inputs);
    let parameters = match object(&tool.inputs, profile, false) {
        schema if schema["properties"].as_object().is_some_and(Map::is_empty) => Json::Null,
        schema => schema,
    };
    Definition {
        id: tool.id.clone(),
        version: tool.version.clone(),
        title: tool.name.clone(),
        description: tool.description.clone(),
        source,
        image: image(tool),
        command: None,
        license: tool.license.clone(),
        authors: Vec::new(),
        citations: (tool.dois.iter())
            .map(|doi| Citation {
                text: format!("doi:{doi}"),
                doi: Some(doi.clone()),
            })
            .collect(),
        biotools: tool.biotools.clone(),
        operations: Vec::new(),
        topics: Vec::new(),
        keywords: Vec::new(),
        inputs,
        parameters,
        outputs: tool
            .outputs
            .iter()
            .map(|output| {
                let format = match (&output.format_source, &output.format) {
                    (Some(input), _) => OutputFormat::Follows(input.clone()),
                    (None, Some(format)) => {
                        OutputFormat::Terms(terms(std::slice::from_ref(format), formats))
                    }
                    (None, None) => OutputFormat::default(),
                };
                OutputPort {
                    name: output.name.clone(),
                    title: None,
                    description: None,
                    kind: PortKind::File,
                    cardinality: match output.kind.as_str() {
                        "collection" => Cardinality::List,
                        _ => Cardinality::One,
                    },
                    format,
                    guarantees: Vec::new(),
                    created_when: match output.filters.as_slice() {
                        [] => None,
                        [one] => Some(one.clone()),
                        many => Some(
                            many.iter()
                                .map(|f| format!("({f})"))
                                .collect::<Vec<_>>()
                                .join(" and "),
                        ),
                    },
                    optional: false,
                    schema: Json::Null,
                    capture: None,
                }
            })
            .collect(),
        resources: Default::default(),
        tests: (tool.tests.iter().enumerate())
            .map(|(at, test)| ToolTest {
                name: format!("test {}", at + 1),
                inputs: test_inputs(tool, test),
                outputs: BTreeMap::new(),
                results: BTreeMap::new(),
            })
            .collect(),
        curation: Curation::Unchecked,
    }
}

/// The container image of the tool: its first Docker container, with the digest it pins.
pub fn image(tool: &Tool) -> Option<Image> {
    let container = (tool.containers.iter())
        .find(|container| container.kind == "docker" && !container.image.is_empty())?;
    let digest = (container.image.split_once('@')).map(|(_, digest)| digest.to_owned());
    Some(Image {
        name: container.image.clone(),
        digest,
    })
}

/// The JSON Schema (draft 2020-12) of the inputs of a job of `tool`: the parameters nested as
/// in the tool, and each data input as a path, or an array of paths for several files.
pub fn inputs_schema(tool: &Tool) -> Json {
    object(&tool.inputs, tool.profile.as_deref(), true)
}

/// One branch test on the way to an input: the path of the conditional, its test param, the
/// case value as JSON, and whether it is the default case.
#[derive(Clone)]
struct Branch {
    path: Vec<String>,
    test: String,
    value: Json,
    default: bool,
}

fn ports(
    inputs: &[Input],
    prefix: &str,
    branches: &[Branch],
    formats: &BTreeMap<String, String>,
    profile: Option<&str>,
    found: &mut Vec<InputPort>,
) {
    for input in inputs {
        match input {
            Input::Param(param)
                if matches!(param.kind, ParamKind::Data | ParamKind::Collection) =>
            {
                let list = param.multiple || param.kind == ParamKind::Collection;
                found.push(InputPort {
                    name: format!("{prefix}{}", param.name),
                    title: param.label.clone(),
                    description: param.help.clone(),
                    kind: PortKind::File,
                    cardinality: if list {
                        Cardinality::List
                    } else {
                        Cardinality::One
                    },
                    formats: terms(&param.formats, formats),
                    unit: None,
                    required: !param.optional,
                    default: None,
                    examples: Vec::new(),
                    conditions: Vec::new(),
                    active_when: condition(branches),
                    binding: None,
                });
            }
            Input::Param(_) => {}
            Input::Section(section) => {
                let inner = format!("{prefix}{}|", section.name);
                ports(&section.inputs, &inner, branches, formats, profile, found);
            }
            Input::Repeat(repeat) => {
                let start = found.len();
                let inner = format!("{prefix}{}|", repeat.name);
                ports(&repeat.inputs, &inner, branches, formats, profile, found);
                for port in &mut found[start..] {
                    port.cardinality = Cardinality::List;
                    port.required = false;
                }
            }
            Input::Conditional(conditional) => {
                let path: Vec<String> = (prefix.split('|'))
                    .filter(|part| !part.is_empty())
                    .map(str::to_owned)
                    .chain([conditional.name.clone()])
                    .collect();
                let default = case_value(&conditional.test, &conditional.test.initial(profile));
                for case in &conditional.cases {
                    let mut inner = branches.to_vec();
                    inner.push(Branch {
                        path: path.clone(),
                        test: conditional.test.name.clone(),
                        value: when_value(&conditional.test, &case.value),
                        default: default.as_deref() == Some(case.value.as_str()),
                    });
                    let nested = format!("{prefix}{}|", conditional.name);
                    ports(&case.inputs, &nested, &inner, formats, profile, found);
                }
            }
        }
    }
}

/// The JSON Schema that the parameters meet when every branch is chosen. A default case also
/// holds while its conditional is not given.
fn condition(branches: &[Branch]) -> Option<Json> {
    let mut all: Vec<Json> = branches
        .iter()
        .map(|branch| {
            let mut schema = json!({"properties": {&branch.test: {"const": branch.value}}});
            if !branch.default {
                schema["required"] = json!([branch.test]);
            }
            for part in branch.path.iter().rev() {
                let mut outer = json!({"properties": {part: schema}});
                if !branch.default {
                    outer["required"] = json!([part]);
                }
                schema = outer;
            }
            schema
        })
        .collect();
    match all.len() {
        0 => None,
        1 => all.pop(),
        _ => Some(json!({"allOf": all})),
    }
}

/// The JSON value of a `<when value>` for the test param: booleans for a boolean test.
fn when_value(test: &Param, value: &str) -> Json {
    match test.kind {
        ParamKind::Boolean if value == test.truevalue => Json::Bool(true),
        ParamKind::Boolean if value == test.falsevalue => Json::Bool(false),
        _ => Json::String(value.to_owned()),
    }
}

/// The `<when value>` that a raw test param value chooses.
pub fn case_value(test: &Param, value: &Json) -> Option<String> {
    match (&test.kind, value) {
        (ParamKind::Boolean, Json::Bool(true)) => Some(test.truevalue.clone()),
        (ParamKind::Boolean, _) => Some(test.falsevalue.clone()),
        (_, Json::String(text)) => Some(text.clone()),
        (_, Json::Null) => None,
        (_, other) => Some(other.to_string()),
    }
}

fn terms(datatypes: &[String], formats: &BTreeMap<String, String>) -> Vec<String> {
    let mapped: Option<Vec<String>> = datatypes
        .iter()
        .map(|datatype| formats.get(datatype).cloned())
        .collect();
    let mut mapped = mapped.unwrap_or_default();
    mapped.sort();
    mapped.dedup();
    mapped
}

/// The schema of the params of a group: sections as objects, repeats as arrays, and each case
/// of a conditional as an `if` and `then`. Data params are paths when `data` holds.
fn object(inputs: &[Input], profile: Option<&str>, data: bool) -> Json {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for input in inputs {
        match input {
            Input::Param(param) => {
                if let Some(schema) = param_schema(param, profile, data) {
                    let kinds = [ParamKind::Text, ParamKind::Integer, ParamKind::Float];
                    let files = [ParamKind::Data, ParamKind::Collection];
                    let needed = (kinds.contains(&param.kind) || files.contains(&param.kind))
                        && !param.optional
                        && param.initial(profile).is_null();
                    if needed {
                        required.push(Json::String(param.name.clone()));
                    }
                    properties.insert(param.name.clone(), schema);
                }
            }
            Input::Section(section) => {
                let schema = object(&section.inputs, profile, data);
                if schema.get("required").is_some() {
                    required.push(Json::String(section.name.clone()));
                }
                properties.insert(section.name.clone(), schema);
            }
            Input::Repeat(repeat) => {
                let items = object(&repeat.inputs, profile, data);
                properties.insert(
                    repeat.name.clone(),
                    json!({"type": "array", "items": items}),
                );
            }
            Input::Conditional(conditional) => {
                let test = &conditional.test;
                let mut schema = json!({"type": "object", "properties": {}});
                if let Some(test_schema) = param_schema(test, profile, data) {
                    schema["properties"][&test.name] = test_schema;
                }
                let default = case_value(test, &test.initial(profile));
                let cases: Vec<Json> = (conditional.cases.iter())
                    .map(|case| {
                        let mut when = json!({"properties": {&test.name: {"const": when_value(test, &case.value)}}});
                        let then = object(&case.inputs, profile, data);
                        if default.as_deref() != Some(case.value.as_str()) {
                            when["required"] = json!([test.name]);
                        } else if then.get("required").is_some() {
                            // The default case applies when the conditional is not given.
                            required.push(Json::String(conditional.name.clone()));
                        }
                        json!({"if": when, "then": then})
                    })
                    .collect();
                if !cases.is_empty() {
                    schema["allOf"] = Json::Array(cases);
                }
                properties.insert(conditional.name.clone(), schema);
            }
        }
    }
    let mut schema = json!({"type": "object", "properties": properties});
    if !required.is_empty() {
        schema["required"] = Json::Array(required);
    }
    schema
}

fn param_schema(param: &Param, profile: Option<&str>, data: bool) -> Option<Json> {
    let values = || -> Vec<Json> {
        (param.options.iter())
            .map(|option| Json::String(option.value.clone()))
            .collect()
    };
    let path = json!({"type": "string", "format": "file-path"});
    let mut schema = match param.kind {
        ParamKind::Data | ParamKind::Collection if !data => return None,
        ParamKind::Data if !param.multiple => path,
        ParamKind::Data | ParamKind::Collection => json!({"type": "array", "items": path}),
        ParamKind::Text | ParamKind::Hidden => json!({"type": "string"}),
        ParamKind::Color => json!({"type": "string", "pattern": "^#([0-9a-fA-F]{3}){1,2}$"}),
        ParamKind::Integer => json!({"type": "integer"}),
        ParamKind::Float => json!({"type": "number"}),
        ParamKind::Boolean => json!({"type": "boolean"}),
        ParamKind::Select if param.dynamic => json!({"type": "string"}),
        ParamKind::Select => json!({"enum": values()}),
        ParamKind::Other(_) => json!({}),
    };
    if param.kind == ParamKind::Select && param.multiple {
        schema = json!({"type": "array", "items": schema});
    }
    if param.optional {
        if let Some(kind) = schema["type"].as_str() {
            schema["type"] = json!([kind, "null"]);
        } else if let Some(values) = schema["enum"].as_array_mut() {
            values.push(Json::Null);
        }
    }
    for (key, bound) in [("minimum", &param.min), ("maximum", &param.max)] {
        let number = bound
            .as_deref()
            .and_then(|text| text.trim().parse::<f64>().ok());
        if let Some(number) =
            number.filter(|_| matches!(param.kind, ParamKind::Integer | ParamKind::Float))
        {
            schema[key] = json!(number);
        }
    }
    if let Some(label) = &param.label {
        schema["title"] = json!(label);
    }
    if let Some(help) = &param.help {
        schema["description"] = json!(help);
    }
    match param.initial(profile) {
        Json::Null => {}
        default => schema["default"] = default,
    }
    Some(schema)
}

/// The inputs of a test by path, typed by their params. A conditional whose test param is not
/// given gets the first case with a given param, as Galaxy's test runner chooses.
fn test_inputs(tool: &Tool, test: &Test) -> BTreeMap<String, TestValue> {
    let mut inputs = BTreeMap::new();
    let mut params = BTreeMap::new();
    collect(&tool.inputs, "", &mut params);
    for given in &test.params {
        let found = params
            .get(given.path.as_str())
            .map(|param| (given.path.clone(), *param))
            .or_else(|| {
                let leaf = format!("|{}", given.path);
                let mut matching = params
                    .iter()
                    .filter(|(path, _)| path.ends_with(&leaf) || **path == given.path);
                match (matching.next(), matching.next()) {
                    (Some((path, param)), None) => Some((path.clone(), *param)),
                    _ => None,
                }
            });
        let value = given.value.clone().unwrap_or_default();
        let (path, typed) = match found {
            Some((path, param)) => (path, typed_value(param, &value)),
            None => (given.path.clone(), TestValue::Value(Json::String(value))),
        };
        inputs.insert(path, typed);
    }
    infer_cases(&tool.inputs, "", &mut inputs);
    inputs
}

fn collect<'a>(inputs: &'a [Input], prefix: &str, found: &mut BTreeMap<String, &'a Param>) {
    for input in inputs {
        match input {
            Input::Param(param) => {
                found.insert(format!("{prefix}{}", param.name), param);
            }
            Input::Section(section) => collect(
                &section.inputs,
                &format!("{prefix}{}|", section.name),
                found,
            ),
            Input::Repeat(repeat) => collect(
                &repeat.inputs,
                &format!("{prefix}{}_0|", repeat.name),
                found,
            ),
            Input::Conditional(conditional) => {
                let inner = format!("{prefix}{}|", conditional.name);
                found.insert(
                    format!("{inner}{}", conditional.test.name),
                    &conditional.test,
                );
                for case in &conditional.cases {
                    collect(&case.inputs, &inner, found);
                }
            }
        }
    }
}

fn infer_cases(inputs: &[Input], prefix: &str, given: &mut BTreeMap<String, TestValue>) {
    for input in inputs {
        match input {
            Input::Param(_) => {}
            Input::Section(section) => infer_cases(
                &section.inputs,
                &format!("{prefix}{}|", section.name),
                given,
            ),
            Input::Repeat(_) => {}
            Input::Conditional(conditional) => {
                let inner = format!("{prefix}{}|", conditional.name);
                let test = format!("{inner}{}", conditional.test.name);
                if !given.contains_key(&test) {
                    let mut names = BTreeMap::new();
                    let chosen = conditional.cases.iter().find(|case| {
                        names.clear();
                        collect(&case.inputs, &inner, &mut names);
                        names.keys().any(|name| given.contains_key(name))
                    });
                    if let Some(case) = chosen {
                        given.insert(test, typed_value(&conditional.test, &case.value));
                    }
                }
                for case in &conditional.cases {
                    infer_cases(&case.inputs, &inner, given);
                }
            }
        }
    }
}

/// A test value as the raw value of its param.
fn typed_value(param: &Param, value: &str) -> TestValue {
    let split = || -> Vec<String> {
        value
            .split(',')
            .map(|part| part.trim().to_owned())
            .collect()
    };
    match param.kind {
        ParamKind::Data | ParamKind::Collection if param.multiple && value.contains(',') => {
            TestValue::Files(split())
        }
        ParamKind::Data | ParamKind::Collection => TestValue::File(value.to_owned()),
        ParamKind::Integer => TestValue::Value(
            value
                .trim()
                .parse::<i64>()
                .map_or(Json::String(value.to_owned()), Json::from),
        ),
        ParamKind::Float => TestValue::Value(
            value
                .trim()
                .parse::<f64>()
                .map_or(Json::String(value.to_owned()), Json::from),
        ),
        ParamKind::Boolean if value == param.truevalue => TestValue::Value(Json::Bool(true)),
        ParamKind::Boolean if value == param.falsevalue => TestValue::Value(Json::Bool(false)),
        ParamKind::Boolean => TestValue::Value(Json::Bool(truthy(value))),
        ParamKind::Select if param.multiple => TestValue::Value(Json::from(split())),
        _ => TestValue::Value(Json::String(value.to_owned())),
    }
}
