//! Lowers a container or command-template tool node directly into a wir task op, binding
//! inputs, parameters, extra arguments, output captures and resource hints.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value as Json};
use tool_definition::{
    Cardinality, Command, CommandPart, Definition, InputBinding, Node, NodeReport, OutputCapture,
    PortKind, SourceKind,
};
use wir::{Argument, Attributes, Capture, CaptureRule, FileName, Kind, Op, Port, Resources, Task};

use super::composed::ComposedWorkflow;
use super::lowering::{array, json_type, name, port_type};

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
}

impl CollectedInputs {
    fn register(
        &mut self,
        raw: &str,
        r#type: wir::Type,
        default: Option<Json>,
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
        self.bound.insert(raw.to_owned(), port.name.clone());
        self.inputs.push(port);
        Ok(())
    }
}

/// Lowers `node` of `definition` into a `wir::Kind::Task` op.
pub(crate) fn lower_task(
    workflow: &ComposedWorkflow,
    node: &Node,
    verdict: &NodeReport,
    definition: &Definition,
    fed: &BTreeSet<&str>,
) -> Result<LoweredTask, String> {
    let command = definition
        .command
        .as_ref()
        .ok_or_else(|| format!("the tool {} has no command to run", definition.id))?;
    let image = resolve_image(definition)?;
    validate_streams(command)?;
    let props = definition
        .parameters
        .get("properties")
        .and_then(Json::as_object);
    validate_bindings(command, definition, props)?;

    let collected = collect_inputs((workflow, node, verdict, definition, command), (props, fed))?;
    let (inputs, over, bound) = (collected.inputs, collected.over, collected.bound);
    let mut arguments = build_arguments(definition, command, props, &bound)?;
    arguments.extend(node.extra_args.iter().cloned().map(Argument::Text));
    if arguments.is_empty() {
        return Err(format!(
            "the tool {} produces an empty command",
            definition.id
        ));
    }

    let (outputs, captures) = build_outputs(definition)?;
    let task = Task {
        image,
        command: arguments,
        captures,
        stdout: command.stdout.clone().map(FileName::Text),
        stderr: command.stderr.clone().map(FileName::Text),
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

fn resolve_image(definition: &Definition) -> Result<Option<String>, String> {
    let container = definition
        .source
        .as_ref()
        .is_some_and(|source| source.kind == SourceKind::Container);
    let Some(image) = &definition.image else {
        return match container {
            true => Err(format!(
                "the container tool {} names no image",
                definition.id
            )),
            false => Ok(None),
        };
    };
    let reference = image.name.trim();
    if reference.is_empty() {
        return Err(format!(
            "the tool {} has an empty image name",
            definition.id
        ));
    }
    let Some(raw_digest) = &image.digest else {
        return Ok(Some(reference.to_owned()));
    };
    let digest = raw_digest.trim();
    if digest.is_empty() {
        return Err(format!(
            "the tool {} has an empty image digest",
            definition.id
        ));
    }
    if reference.contains('@') {
        return match reference.ends_with(&format!("@{digest}")) {
            true => Ok(Some(reference.to_owned())),
            false => Err(format!(
                "image {} conflicts with digest {digest}",
                image.name
            )),
        };
    }
    Ok(Some(format!("{reference}@{digest}")))
}

fn inside(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains(['\\', '\0'])
        && !path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
}

fn validate_streams(command: &Command) -> Result<(), String> {
    for (label, value) in [("stdout", &command.stdout), ("stderr", &command.stderr)] {
        if let Some(path) = value
            && !inside(path)
        {
            return Err(format!(
                "{label} path {path} must stay inside the working folder"
            ));
        }
    }
    Ok(())
}

fn validate_bindings(
    command: &Command,
    definition: &Definition,
    props: Option<&Map<String, Json>>,
) -> Result<(), String> {
    for key in command.bindings.keys() {
        if definition.input(key).is_some() {
            return Err(format!(
                "binding {key} names an input port; set binding on the input port"
            ));
        }
        if props.is_some_and(|map| !map.contains_key(key)) {
            return Err(format!("binding {key} names no declared parameter"));
        }
    }
    Ok(())
}

fn port_entry(raw: &str, r#type: wir::Type, default: Option<Json>) -> Port {
    Port {
        name: name(raw),
        r#type,
        flow: Default::default(),
        default,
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
    (props, fed): (Option<&Map<String, Json>>, &BTreeSet<&str>),
) -> Result<CollectedInputs, String> {
    let mut collected = CollectedInputs::default();
    for port in &definition.inputs {
        if collected.bound.contains_key(&port.name) {
            continue;
        }
        if fed.contains(port.name.as_str()) {
            let item = port_type(port.kind, port.cardinality, true);
            let r#type = match verdict.over.contains(&port.name) {
                true => {
                    collected.over.push(name(&port.name));
                    array(item)
                }
                false => item,
            };
            collected.register(&port.name, r#type, None)?;
        } else if let Some(default) = port.default.as_ref().filter(|value| !value.is_null()) {
            let r#type = port_type(port.kind, port.cardinality, true);
            collected.register(&port.name, r#type, Some(default.clone()))?;
        }
    }
    let values = match &node.parameters {
        Json::Object(values) => values.clone(),
        _ => Map::new(),
    };
    for (key, value) in &values {
        if value.is_null() {
            continue;
        }
        if definition.input(key).is_some() {
            return Err(format!("parameter {key} collides with an input port"));
        }
        collected.register(key, json_type(value), Some(value.clone()))?;
    }
    for input in &workflow.inputs {
        for end in input.to.iter().filter(|end| end.node == node.id) {
            if definition.input(&end.port).is_none() && !collected.bound.contains_key(&end.port) {
                let r#type = port_type(input.supply.kind, input.supply.shape.cardinality, true);
                collected.register(&end.port, r#type, None)?;
            }
        }
    }
    // Apply non-null schema defaults for bound parameters not explicitly given or set to null.
    for (key, schema) in props.into_iter().flatten() {
        if values.contains_key(key) || collected.bound.contains_key(key) {
            continue;
        }
        let used = command.bindings.contains_key(key)
            || command
                .arguments
                .iter()
                .any(|part| matches!(part, CommandPart::Input { input, .. } if input == key));
        if used && let Some(default) = schema.get("default").filter(|value| !value.is_null()) {
            collected.register(key, json_type(default), Some(default.clone()))?;
        }
    }
    Ok(collected)
}

fn build_arguments(
    definition: &Definition,
    command: &Command,
    props: Option<&Map<String, Json>>,
    bound: &BTreeMap<String, String>,
) -> Result<Vec<Argument>, String> {
    let mut args: Vec<Argument> = command.base.iter().cloned().map(Argument::Text).collect();
    let declared = |key: &str| {
        definition.input(key).is_some()
            || props.is_some_and(|map| map.contains_key(key))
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
                CommandPart::Text(text) => args.push(Argument::Text(text.clone())),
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
                        args.push(Argument::Input {
                            input: port_name.clone(),
                            prefix: prefix
                                .clone()
                                .or_else(|| base.and_then(|b| b.prefix.clone())),
                            separate: separate.unwrap_or_else(|| base.is_none_or(|b| b.separate)),
                            separator: separator
                                .clone()
                                .or_else(|| base.and_then(|b| b.separator.clone())),
                            quote: true,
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
        return Ok(args);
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
        args.push(Argument::Input {
            input,
            prefix: binding.prefix,
            separate: binding.separate,
            separator: binding.separator,
            quote: true,
        });
    }
    Ok(args)
}

fn build_outputs(definition: &Definition) -> Result<(Vec<Port>, Vec<Capture>), String> {
    let (mut outputs, mut captures, mut seen) = (Vec::new(), Vec::new(), BTreeSet::new());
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
                if !inside(pattern) {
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
                    OutputCapture::Stdout => CaptureRule::Stdout,
                    _ => CaptureRule::Stderr,
                }
            }
        };
        let required = output.created_when.is_none() && !output.optional;
        outputs.push(port_entry(
            &output.name,
            port_type(output.kind, output.cardinality, required),
            None,
        ));
        captures.push(Capture {
            output: port_name,
            from: rule,
            load_contents: false,
            optional: output.optional,
            arity: None,
            listing: None,
            code: None,
            format: None,
        });
    }
    Ok((outputs, captures))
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
