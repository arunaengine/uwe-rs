//! Tracks workflow file reads for graph dependencies, excluding versions.yml report reads.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::PathBuf;
use std::rc::Rc;

use nextflow_evaluator::interpreter::{Error, FileMetadata, Host, OutputOptions, RemoteState};
use nextflow_evaluator::lowered::{Module, Process};
use nextflow_evaluator::value::{PathValue, Value};
use workflow_graph::Note;

/// The file in which nf-core modules give the versions of their tools.
const VERSIONS: &str = "versions.yml";

/// The host of the driver, with the notes of local files that the workflow reads, lists or
/// spreads.
pub(crate) struct Noting<'a> {
    pub host: &'a mut dyn Host,
    pub notes: &'a mut Vec<Note>,
}

impl Noting<'_> {
    fn note(&mut self, path: &PathValue, note: fn(PathBuf) -> Note) {
        if path.prefix.is_none() {
            self.notes.push(note(PathBuf::from(&path.path)));
        }
    }
}

impl Host for Noting<'_> {
    fn print(&mut self, text: &str) {
        self.host.print(text);
    }

    fn simulated(&self) -> bool {
        self.host.simulated()
    }

    fn replaces_saved(&self) -> bool {
        self.host.replaces_saved()
    }

    fn launch_dir(&self) -> String {
        self.host.launch_dir()
    }

    fn operator_directory(&mut self) -> Result<PathValue, Error> {
        self.host.operator_directory()
    }

    fn download(&mut self, path: &PathValue) -> Result<PathBuf, Error> {
        self.host.download(path)
    }

    fn read(&mut self, path: &PathValue) -> Result<Vec<u8>, Error> {
        if path.name() != VERSIONS {
            self.note(path, Note::Read);
        }
        self.host.read(path)
    }

    fn open(&mut self, path: &PathValue) -> Result<Box<dyn std::io::Read>, Error> {
        if path.name() != VERSIONS {
            self.note(path, Note::Read);
        }
        self.host.open(path)
    }

    fn metadata(&mut self, path: &PathValue) -> Result<Option<FileMetadata>, Error> {
        self.host.metadata(path)
    }

    fn remote_state(&mut self, path: &PathValue) -> Result<Option<RemoteState>, Error> {
        self.host.remote_state(path)
    }

    fn list(&mut self, directory: &PathValue) -> Result<Vec<(String, bool)>, Error> {
        self.note(directory, Note::Read);
        self.host.list(directory)
    }

    fn spread(&mut self, path: &PathValue) {
        self.note(path, Note::Spread);
        self.host.spread(path);
    }

    fn write(&mut self, path: &PathValue, bytes: &[u8]) -> Result<(), Error> {
        self.host.write(path, bytes)
    }

    fn copy_file(&mut self, source: &PathValue, target: &PathValue) -> Result<(), Error> {
        self.note(source, Note::Read);
        self.host.copy_file(source, target)
    }

    fn delete(&mut self, path: &PathValue) -> Result<bool, Error> {
        self.host.delete(path)
    }

    fn create_directories(&mut self, path: &PathValue) -> Result<(), Error> {
        self.host.create_directories(path)
    }

    fn secret(&mut self, name: &str) -> Result<Option<String>, Error> {
        self.host.secret(name)
    }

    fn environment(&self, name: &str) -> Option<String> {
        self.host.environment(name)
    }

    fn bound_channel(&mut self, value: Value) -> Option<Value> {
        self.host.bound_channel(value)
    }

    fn namespace_method(
        &mut self,
        namespace: &str,
        name: &str,
        arguments: Vec<Value>,
    ) -> Result<Option<Value>, Error> {
        self.host.namespace_method(namespace, name, arguments)
    }

    fn operator(
        &mut self,
        source: &Value,
        name: &str,
        arguments: Vec<Value>,
    ) -> Result<Option<Value>, Error> {
        self.host.operator(source, name, arguments)
    }

    fn publish(&mut self, name: &str, channel: Value, options: OutputOptions) -> Result<(), Error> {
        self.host.publish(name, channel, options)
    }

    fn plugin_function(
        &mut self,
        plugin: &str,
        name: &str,
        arguments: Vec<Value>,
    ) -> Result<Value, Error> {
        self.host.plugin_function(plugin, name, arguments)
    }

    fn plugin_method(
        &mut self,
        object: &Value,
        name: &str,
        arguments: Vec<Value>,
    ) -> Result<Option<Value>, Error> {
        self.host.plugin_method(object, name, arguments)
    }

    fn channel_property(&mut self, channel: &Value, name: &str) -> Result<Option<Value>, Error> {
        self.host.channel_property(channel, name)
    }

    fn validate_json(&mut self, schema: &str, instance: &str) -> Result<Option<String>, Error> {
        self.host.validate_json(schema, instance)
    }

    fn call_process(
        &mut self,
        module: &Rc<Module>,
        process: &Rc<Process>,
        name: &str,
        arguments: Vec<Value>,
    ) -> Result<Value, Error> {
        self.host.call_process(module, process, name, arguments)
    }
}

/// Tells the host of each file in a value, also inside lists and tuples, that it becomes an
/// item of its own.
pub(crate) fn spread(host: &mut dyn Host, value: &Value) {
    match value {
        Value::Path(path) => host.spread(path),
        Value::List(list) => {
            for item in &list.borrow().items {
                spread(host, item);
            }
        }
        _ => {}
    }
}
