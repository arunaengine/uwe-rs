//! The tool definition of a recorded tool: file inputs and outputs as ports with the EDAM
//! formats of their endings, and the other inputs as parameters.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::BTreeMap;

use serde_json::{Map, Value as Json, json};
use tool_definition::{
    Command, Curation, Definition, Image, InputBinding, InputPort, OutputCapture, OutputFormat,
    OutputPort, PortKind,
};

use crate::command::name;
use crate::tool::{Binding, Kind, Tool};

impl Tool {
    /// Whether this recorded tool can be represented faithfully as a standalone `Command`
    /// without a CWL source (no shell pipeline, staged local scripts, or dynamic expressions).
    pub fn can_represent_command(&self) -> bool {
        !self.lossy
            && !self.base_command.is_empty()
            && self.arguments.is_empty()
            && self.staged.is_empty()
            && !self
                .stdout
                .as_deref()
                .is_some_and(|path| path.contains("$("))
            && !self
                .stderr
                .as_deref()
                .is_some_and(|path| path.contains("$("))
            && !self.outputs.iter().any(|output| output.glob.contains("$("))
    }

    /// The definition of the tool, named like the file `record` writes. It names no source;
    /// `record` names the CWL file it writes beside it.
    pub fn to_definition(&self) -> Definition {
        let id = name(&self.base_command);
        let representable = self.can_represent_command();
        let mut inputs = Vec::new();
        let mut properties = Map::new();
        let mut required = Vec::new();
        let mut bindings = BTreeMap::new();
        for (order, input) in self.inputs.iter().enumerate() {
            let binding = representable.then(|| {
                let position = i32::try_from(order).ok();
                match &input.binding {
                    Binding::Position(_) => InputBinding {
                        position,
                        ..InputBinding::default()
                    },
                    Binding::Prefix(flag) => InputBinding {
                        position,
                        prefix: Some(flag.clone()),
                        ..InputBinding::default()
                    },
                    Binding::Attached(flag) => InputBinding {
                        position,
                        prefix: Some(flag.clone()),
                        separate: false,
                        ..InputBinding::default()
                    },
                }
            });
            match port_kind(input.kind) {
                Some(kind) => inputs.push(InputPort {
                    name: input.id.clone(),
                    title: None,
                    description: None,
                    kind,
                    cardinality: Default::default(),
                    formats: (input.default.as_ref())
                        .and_then(|value| value["location"].as_str())
                        .and_then(tool_definition::formats::ending)
                        .map(str::to_owned)
                        .into_iter()
                        .collect(),
                    unit: None,
                    required: true,
                    default: input.default.clone(),
                    examples: Vec::new(),
                    conditions: Vec::new(),
                    active_when: None,
                    binding,
                }),
                None => {
                    let mut schema = json!({"type": json_type(input.kind)});
                    if let Some(default) = &input.default {
                        schema["default"] = default.clone();
                    } else {
                        required.push(Json::String(input.id.clone()));
                    }
                    properties.insert(input.id.clone(), schema);
                    if let Some(binding) = binding {
                        bindings.insert(input.id.clone(), binding);
                    }
                }
            }
        }
        let outputs = (self.outputs.iter())
            .filter_map(|output| {
                let kind = port_kind(output.kind)?;
                // A glob that names an input, like `$(inputs.out)`, ends as its value does.
                let named = (output.glob.strip_prefix("$(inputs."))
                    .and_then(|rest| rest.strip_suffix(')'))
                    .and_then(|id| self.inputs.iter().find(|input| input.id == id))
                    .and_then(|input| input.default.as_ref()?.as_str());
                let glob = named.unwrap_or(&output.glob);
                let format = (output.format.as_deref())
                    .map(|format| format.trim_start_matches("edam:").to_owned())
                    .or_else(|| tool_definition::formats::ending(glob).map(str::to_owned));
                let capture = representable.then(|| {
                    if self.stdout.as_deref() == Some(output.glob.as_str()) {
                        Some(OutputCapture::Stdout)
                    } else if self.stderr.as_deref() == Some(output.glob.as_str()) {
                        Some(OutputCapture::Stderr)
                    } else if !output.glob.is_empty() {
                        Some(OutputCapture::Glob(output.glob.clone()))
                    } else {
                        None
                    }
                });
                let capture = capture.flatten();
                Some(OutputPort {
                    name: output.id.clone(),
                    title: None,
                    description: None,
                    kind,
                    cardinality: Default::default(),
                    format: OutputFormat::Terms(format.into_iter().collect()),
                    guarantees: Vec::new(),
                    created_when: None,
                    optional: false,
                    schema: Json::Null,
                    capture,
                })
            })
            .collect();
        let parameters = match properties.is_empty() {
            true => Json::Null,
            false => {
                let mut schema = json!({"type": "object", "properties": properties});
                if !required.is_empty() {
                    schema["required"] = Json::Array(required);
                }
                schema
            }
        };
        let command = representable.then(|| Command {
            base: self.base_command.clone(),
            arguments: Vec::new(),
            bindings,
            stdout: self.stdout.clone(),
            stderr: self.stderr.clone(),
        });
        Definition {
            title: id.clone(),
            id,
            version: "1.0".to_owned(),
            description: Some(format!("Recorded from `{}`", self.base_command.join(" "))),
            source: None,
            image: (self.image.clone()).map(|name| Image { name, digest: None }),
            command,
            license: None,
            authors: Vec::new(),
            citations: Vec::new(),
            biotools: None,
            operations: Vec::new(),
            topics: Vec::new(),
            keywords: Vec::new(),
            inputs,
            parameters,
            outputs,
            resources: Default::default(),
            tests: Vec::new(),
            curation: Curation::Unchecked,
        }
    }
}

fn port_kind(kind: Kind) -> Option<PortKind> {
    match kind {
        Kind::File => Some(PortKind::File),
        Kind::Directory => Some(PortKind::Directory),
        _ => None,
    }
}

fn json_type(kind: Kind) -> &'static str {
    match kind {
        Kind::Int | Kind::Long => "integer",
        Kind::Float => "number",
        Kind::Boolean => "boolean",
        _ => "string",
    }
}
