//! Lowers a container or command-template tool node directly into a wir task op, binding
//! inputs, parameters, extra arguments, output captures and resource hints.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Map, Value as Json};
use tool_definition::{
    Cardinality, Command, CommandPart, Definition, InputBinding, Node, NodeReport, OutputCapture,
    PortKind, Supply, ValueType,
};
use wir::{
    Argument, Attributes, Capture, CaptureRule, FileName, Kind, Op, ParameterSchema, Port,
    Resources, Task, Type,
};

use super::composed::ComposedWorkflow;
use super::lowering::{
    EDAM, array, input_accepts_null, input_wir_type, json_type, name, port_type, set_format,
    task_value_type,
};
use super::validate::{
    inside_glob, resolve_image, validate_bindings, validate_parameters, validate_streams,
    validate_words,
};

/// A lowered container task op with its input ports, output ports and scattered input names.
pub(crate) struct LoweredTask {
    pub(crate) op: Op,
    pub(crate) inputs: Vec<Port>,
    pub(crate) outputs: Vec<Port>,
    pub(crate) over: Vec<String>,
}

#[derive(Default)]
struct CollectedInputs {
    inputs: Vec<Port>,
    over: Vec<String>,
    bound: BTreeMap<String, String>,
    parameters: BTreeMap<String, String>,
    constants: BTreeMap<String, Json>,
}

impl CollectedInputs {
    fn register(
        &mut self,
        raw: &str,
        r#type: Type,
        default: Option<Json>,
        is_parameter: bool,
    ) -> Result<(), String> {
        let port = port_entry(raw, r#type, default);
        if self.bound.contains_key(raw) {
            return Err(format!("duplicate input or parameter {raw}"));
        }
        if self.bound.values().any(|existing| existing == &port.name) {
            return Err(format!(
                "input or parameter {raw} collides with another port named {}",
                port.name
            ));
        }
        if is_parameter {
            self.parameters.insert(raw.to_owned(), port.name.clone());
        }
        self.bound.insert(raw.to_owned(), port.name.clone());
        self.inputs.push(port);
        Ok(())
    }
}

/// Lowers `node` of `definition` into a `wir::Kind::Task` op.
pub(crate) fn lower_task(
    (workflow, node, verdict, definition): (&ComposedWorkflow, &Node, &NodeReport, &Definition),
    (fed, supplies, origin): (&BTreeSet<&str>, &BTreeMap<String, Supply>, Option<&Path>),
) -> Result<LoweredTask, String> {
    let command = definition
        .command
        .as_ref()
        .ok_or_else(|| format!("the tool {} has no command to run", definition.id))?;
    if !command.has_executable() {
        return Err(format!(
            "the tool {} must declare a non-empty command.base executable",
            definition.id
        ));
    }
    validate_words(command, node)?;
    let image = resolve_image(definition)?;
    validate_streams(command)?;
    let declared_properties = tool_definition::parameters::properties(&definition.parameters);
    let properties = (!declared_properties.is_empty()).then_some(&declared_properties);
    validate_bindings(command, definition, properties)?;
    validate_parameters(workflow, node, definition)?;

    let collected = collect_inputs(
        (workflow, node, verdict, definition, command),
        (properties, fed, origin),
    )?;
    let (inputs, over, bound, parameters, constants) = (
        collected.inputs,
        collected.over,
        collected.bound,
        collected.parameters,
        collected.constants,
    );
    let mut arguments = build_arguments(definition, command, properties, &bound)?;
    arguments.extend(node.extra_args.iter().cloned().map(Argument::Text));

    let (outputs, captures, (stdout, stderr)) = build_outputs(definition, command, supplies)?;
    let parameter_schema = (!definition.parameters.is_null()
        || !parameters.is_empty()
        || !constants.is_empty())
    .then(|| ParameterSchema {
        schema: definition.parameters.clone(),
        inputs: parameters,
        constants,
    });
    let task = Task {
        image,
        command: arguments,
        replaces_entrypoint: true,
        parameter_schema,
        captures,
        stdout: stdout.map(FileName::Text),
        stderr: stderr.map(FileName::Text),
        ..Task::default()
    };
    let op = Op {
        path: name(&node.id),
        kind: Kind::Task(task),
        inputs: inputs.clone(),
        outputs: outputs.clone(),
        after: Vec::new(),
        depends: None,
        handles: Vec::new(),
        effects: Vec::new(),
        attributes: build_attributes(definition),
        origin: None,
        values: Default::default(),
    };
    Ok(LoweredTask {
        op,
        inputs,
        outputs,
        over,
    })
}

fn port_entry(raw: &str, r#type: Type, default: Option<Json>) -> Port {
    Port {
        name: name(raw),
        r#type,
        flow: Default::default(),
        default,
    }
}

/// Maps a definition input port kind and cardinality to its wir input type; `List` accepts
/// single items and pairs in addition to arrays, matching `tool_definition::connection`.
fn input_port_type(kind: PortKind, cardinality: Cardinality) -> Type {
    let element = match kind {
        PortKind::Value(ValueType::Array | ValueType::Object) => {
            task_value_type(kind, Cardinality::One, true)
        }
        _ => port_type(kind, Cardinality::One, true),
    };
    match cardinality {
        Cardinality::One => element,
        Cardinality::Pair => Type::Tuple(vec![element.clone(), element]),
        Cardinality::List => Type::Union(vec![
            array(element.clone()),
            element.clone(),
            Type::Tuple(vec![element.clone(), element]),
        ]),
    }
}

/// Resolves relative `File` and `Directory` default locations against the definition's folder.
fn resolve_default(value: &Json, origin: Option<&Path>) -> Json {
    let folder = origin.and_then(|path| match path.is_dir() {
        true => Some(path),
        false => path.parent(),
    });
    match value {
        Json::Array(items) => Json::Array(
            items
                .iter()
                .map(|item| resolve_default(item, origin))
                .collect(),
        ),
        Json::Object(fields) => {
            let mut copy: Map<String, Json> = fields
                .iter()
                .map(|(key, item)| (key.clone(), resolve_default(item, origin)))
                .collect();
            let is_file = matches!(
                copy.get("class").and_then(Json::as_str),
                Some("File" | "Directory")
            );
            if is_file && let Some(folder) = folder {
                let raw = copy
                    .get("location")
                    .or_else(|| copy.get("path"))
                    .and_then(Json::as_str)
                    .map(str::to_owned);
                if let Some(text) = raw
                    && !text.contains("://")
                    && !text.starts_with('/')
                    && !text.starts_with("_:")
                {
                    let joined = folder.join(&text);
                    let resolved = std::path::absolute(&joined).unwrap_or(joined);
                    copy.remove("path");
                    copy.insert(
                        "location".into(),
                        Json::String(resolved.to_string_lossy().into_owned()),
                    );
                }
            }
            Json::Object(copy)
        }
        other => other.clone(),
    }
}

fn collect_inputs(
    (workflow, node, verdict, definition, command): (
        &ComposedWorkflow,
        &Node,
        &NodeReport,
        &Definition,
        &Command,
    ),
    (properties, fed, origin): (Option<&Map<String, Json>>, &BTreeSet<&str>, Option<&Path>),
) -> Result<CollectedInputs, String> {
    let mut collected = CollectedInputs::default();
    let mut seen_inputs = BTreeSet::new();
    for port in &definition.inputs {
        if !seen_inputs.insert(port.name.as_str()) {
            return Err(format!("duplicate input port {}", port.name));
        }
        let default = port
            .default
            .as_ref()
            .filter(|value| !value.is_null())
            .map(|value| resolve_default(value, origin));
        let base = input_port_type(port.kind, port.cardinality);
        if fed.contains(port.name.as_str()) {
            let (r#type, port_default) = match verdict.over.contains(&port.name) {
                true => {
                    collected.over.push(name(&port.name));
                    let item = match port.required && default.is_none() {
                        true => base,
                        false => Type::Optional(Box::new(base)),
                    };
                    (array(item), None)
                }
                false => {
                    let typed = match port.required && default.is_none() {
                        true => base,
                        false => Type::Optional(Box::new(base)),
                    };
                    (typed, default)
                }
            };
            collected.register(&port.name, r#type, port_default, false)?;
        } else if let Some(default) = default {
            collected.register(&port.name, base, Some(default), false)?;
        }
    }
    let values = match &node.parameters {
        Json::Object(values) => values.clone(),
        _ => Map::new(),
    };
    for input in &workflow.inputs {
        for end in input.to.iter().filter(|end| end.node == node.id) {
            if definition.input(&end.port).is_some() || collected.bound.contains_key(&end.port) {
                continue;
            }
            let schema_default = properties
                .and_then(|map| map.get(&end.port))
                .and_then(|schema| {
                    let resolved =
                        tool_definition::parameters::resolve_ref(&definition.parameters, schema);
                    schema.get("default").or_else(|| resolved.get("default"))
                })
                .cloned();
            // Store parameter fallbacks in `constants` so task build applies them only on omission.
            if let Some(fallback) = values.get(&end.port).cloned().or(schema_default) {
                collected.constants.insert(end.port.clone(), fallback);
            }
            let required = !input_accepts_null(input);
            let r#type = input_wir_type(input, required);
            collected.register(&end.port, r#type, None, true)?;
        }
    }
    for (key, value) in &values {
        if collected.bound.contains_key(key) {
            continue;
        }
        if value.is_null() {
            if definition.input(key).is_some() {
                return Err(format!("parameter {key} collides with an input port"));
            }
            collected.constants.insert(key.clone(), Json::Null);
            continue;
        }
        if definition.input(key).is_some() {
            return Err(format!("parameter {key} collides with an input port"));
        }
        collected.register(key, json_type(value), Some(value.clone()), true)?;
    }
    // Apply schema defaults for parameters not explicitly set; bound defaults also emit argv.
    for (key, schema) in properties.into_iter().flatten() {
        if values.contains_key(key) || collected.bound.contains_key(key) {
            continue;
        }
        let used = command.bindings.contains_key(key)
            || command
                .arguments
                .iter()
                .any(|part| matches!(part, CommandPart::Input { input, .. } if input == key));
        let resolved = tool_definition::parameters::resolve_ref(&definition.parameters, schema);
        if let Some(default) = schema.get("default").or_else(|| resolved.get("default")) {
            if default.is_null() {
                collected.constants.insert(key.clone(), Json::Null);
            } else if used {
                collected.register(key, json_type(default), Some(default.clone()), true)?;
            } else {
                collected.constants.insert(key.clone(), default.clone());
            }
        }
    }
    Ok(collected)
}

fn build_arguments(
    definition: &Definition,
    command: &Command,
    properties: Option<&Map<String, Json>>,
    bound: &BTreeMap<String, String>,
) -> Result<Vec<Argument>, String> {
    let mut arguments: Vec<Argument> = command.base.iter().cloned().map(Argument::Text).collect();
    let declared = |key: &str| {
        definition.input(key).is_some()
            || properties.is_some_and(|map| map.contains_key(key))
            || command.bindings.contains_key(key)
    };
    let fallback_of = |key: &str| -> Option<&InputBinding> {
        definition
            .input(key)
            .and_then(|port| port.binding.as_ref())
            .or_else(|| command.bindings.get(key))
    };
    if !command.arguments.is_empty() {
        let mut referenced = BTreeSet::new();
        for part in &command.arguments {
            match part {
                CommandPart::Text(text) => arguments.push(Argument::Text(text.clone())),
                CommandPart::Input {
                    input,
                    prefix,
                    separate,
                    separator,
                } => {
                    if !declared(input) {
                        return Err(format!(
                            "command argument references unknown input or parameter {input}"
                        ));
                    }
                    referenced.insert(input.as_str());
                    if let Some(port_name) = bound.get(input) {
                        let base = fallback_of(input);
                        let resolved_prefix = prefix
                            .clone()
                            .or_else(|| base.and_then(|b| b.prefix.clone()));
                        let resolved_separate =
                            separate.unwrap_or_else(|| base.is_none_or(|b| b.separate));
                        let resolved_separator = separator
                            .clone()
                            .or_else(|| base.and_then(|b| b.separator.clone()));
                        let each = !resolved_separate
                            && resolved_prefix.is_some()
                            && resolved_separator.is_none();
                        arguments.push(Argument::Input {
                            input: port_name.clone(),
                            prefix: resolved_prefix,
                            separate: resolved_separate,
                            separator: resolved_separator,
                            quote: true,
                            each,
                        });
                    }
                }
            }
        }
        if let Some(missed) = bound.keys().find(|key| !referenced.contains(key.as_str())) {
            return Err(format!(
                "bound input or parameter {missed} is not referenced in command.arguments"
            ));
        }
        return Ok(arguments);
    }
    let mut ordered: Vec<(i32, usize, String, InputBinding)> = Vec::new();
    let mut handled = BTreeSet::new();
    for port in &definition.inputs {
        if let Some(port_name) = bound.get(&port.name) {
            let binding = port
                .binding
                .clone()
                .ok_or_else(|| format!("input {} has no command line binding", port.name))?;
            ordered.push((
                binding.position.unwrap_or(0),
                ordered.len(),
                port_name.clone(),
                binding,
            ));
            handled.insert(port.name.as_str());
        }
    }
    for (raw, port_name) in bound {
        if handled.contains(raw.as_str()) {
            continue;
        }
        let binding = command
            .bindings
            .get(raw)
            .cloned()
            .ok_or_else(|| format!("parameter {raw} has no command line binding"))?;
        ordered.push((
            binding.position.unwrap_or(0),
            ordered.len(),
            port_name.clone(),
            binding,
        ));
    }
    ordered.sort_by_key(|entry| (entry.0, entry.1));
    for (_, _, input, binding) in ordered {
        let each = !binding.separate && binding.prefix.is_some() && binding.separator.is_none();
        arguments.push(Argument::Input {
            input,
            prefix: binding.prefix,
            separate: binding.separate,
            separator: binding.separator,
            quote: true,
            each,
        });
    }
    Ok(arguments)
}

type BuiltOutputs = (Vec<Port>, Vec<Capture>, (Option<String>, Option<String>));

fn build_outputs(
    definition: &Definition,
    command: &Command,
    supplies: &BTreeMap<String, Supply>,
) -> Result<BuiltOutputs, String> {
    let (mut outputs, mut captures, mut seen) = (Vec::new(), Vec::new(), BTreeSet::new());
    let mut stdout = command.stdout.clone();
    let mut stderr = command.stderr.clone();
    for output in &definition.outputs {
        let port_name = name(&output.name);
        if !seen.insert(port_name.clone()) {
            return Err(format!("duplicate output port name {port_name}"));
        }
        if !matches!(output.kind, PortKind::File | PortKind::Directory) {
            return Err(format!(
                "output {} of container tool {} must be a file or directory",
                output.name, definition.id
            ));
        }
        if output.cardinality == Cardinality::Pair {
            return Err(format!(
                "output {} of container tool {} cannot have pair cardinality",
                output.name, definition.id
            ));
        }
        let capture = output.capture.as_ref().ok_or_else(|| {
            format!(
                "output {} of tool {} has no capture",
                output.name, definition.id
            )
        })?;
        let rule = match capture {
            OutputCapture::Glob(pattern) => {
                if !inside_glob(pattern) {
                    return Err(format!(
                        "output {} glob {pattern} must stay inside the working folder",
                        output.name
                    ));
                }
                CaptureRule::Glob(pattern.clone())
            }
            OutputCapture::Stdout | OutputCapture::Stderr => {
                if output.kind != PortKind::File || output.cardinality != Cardinality::One {
                    return Err(format!(
                        "stream output {} of tool {} must be a single file",
                        output.name, definition.id
                    ));
                }
                match capture {
                    OutputCapture::Stdout => {
                        if stdout.is_none() {
                            stdout = Some(format!("{port_name}.stdout"));
                        }
                        CaptureRule::Stdout
                    }
                    _ => {
                        if stderr.is_none() {
                            stderr = Some(format!("{port_name}.stderr"));
                        }
                        CaptureRule::Stderr
                    }
                }
            }
        };
        let required = output.created_when.is_none() && !output.optional;
        let mut r#type = port_type(output.kind, output.cardinality, required);
        if let Some(supply) = Supply::output(definition, &output.name, supplies, false)
            && let [format] = supply.formats.as_slice()
        {
            let iri = format!("{EDAM}{}", tool_definition::edam::term_id(format));
            set_format(&mut r#type, &iri);
        }
        outputs.push(port_entry(&output.name, r#type, None));
        captures.push(Capture {
            output: port_name,
            from: rule,
            load_contents: false,
            optional: false,
            arity: None,
            listing: None,
            code: None,
            format: None,
        });
    }
    if let (Some(out), Some(err)) = (&stdout, &stderr)
        && out == err
    {
        return Err(format!(
            "stdout and stderr cannot write to the same file {out}"
        ));
    }
    Ok((outputs, captures, (stdout, stderr)))
}

fn build_attributes(definition: &Definition) -> Attributes {
    let resources = &definition.resources;
    let limits =
        (resources.cpus.is_some() || resources.memory.is_some() || resources.gpus.is_some())
            .then_some(Resources {
                cpus: resources.cpus,
                memory: resources.memory,
                disk: None,
                gpus: resources.gpus,
            });
    Attributes {
        resources: limits,
        time: resources.time,
        ..Attributes::default()
    }
}
