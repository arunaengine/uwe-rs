//! The host of the build phase: factory and operator calls in workflow bodies become nodes.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::PathBuf;
use std::rc::Rc;

use nextflow_config::Config;
use nextflow_evaluator::exception::Exception;
use nextflow_evaluator::interpreter::glob::{FileType, GlobOptions, glob, is_glob, no_match};
use nextflow_evaluator::interpreter::{Error, FileMetadata, Host, OutputOptions, RemoteState};
use nextflow_evaluator::lowered::{Expression, ExpressionKind, Input, Module, Process};
use nextflow_evaluator::split::{Splitter, positive};
use nextflow_evaluator::value::{ChannelId, ChannelOut, ListKind, PathValue, Value};

use crate::files::CollectFile;
use crate::keyed::{Combine, Cross, GroupTuple, Join};
use crate::network::Network;
use crate::operator::{
    Buffer, Closing, Collate, Each, Factory, Gather, Gathering, Invoke, Mix, Opening, Single, Sort,
};
use crate::process::{Binding, ProcessNode, singleton};
use crate::route::{Concat, Merge, Route};
use crate::split::{Split, SplitFiles, Subscribe};

/// The channel operators of Nextflow (`OperatorImpl` and `ChannelEx`). Another method of a
/// value channel is a method of its value.
const OPERATORS: &[&str] = &[
    "branch",
    "buffer",
    "chain",
    "collate",
    "collect",
    "collectFile",
    "combine",
    "concat",
    "count",
    "countFasta",
    "countFastq",
    "countJson",
    "countLines",
    "cross",
    "distinct",
    "dump",
    "filter",
    "first",
    "flatMap",
    "flatten",
    "groupBy",
    "groupTuple",
    "ifEmpty",
    "join",
    "last",
    "map",
    "max",
    "mean",
    "merge",
    "min",
    "mix",
    "multiMap",
    "randomSample",
    "reduce",
    "scan",
    "set",
    "splitCsv",
    "splitFasta",
    "splitFastq",
    "splitJson",
    "splitText",
    "subscribe",
    "sum",
    "take",
    "tap",
    "toDouble",
    "toFloat",
    "toInteger",
    "toList",
    "toLong",
    "toSortedList",
    "transpose",
    "typedCombine",
    "typedReduce",
    "unique",
    "until",
    "view",
];

/// The plugin functions that check the run, which a compiled run checks at its entry.
const RUN_CHECKS: &[&str] = &["validateParameters"];

pub(crate) struct Builder<'a> {
    pub network: &'a mut Network,
    /// Whether the build is for the compiler into wir: factories stay calls, and files that the
    /// build reads, as Nextflow reads them eagerly, are kept with their digests.
    pub defer: bool,
    /// The files that the build for the compiler wrote, by location, which it keeps instead.
    pub written: Vec<(String, Vec<u8>)>,
    /// The files that the build for the compiler read, by location, with their digests.
    pub reads: Vec<(String, String)>,
    pub options: &'a crate::Options,
    pub base: &'a mut dyn Host,
    /// Whether tasks run their `stub:` section.
    pub stub: bool,
    /// Whether the main script turns on the strict mode of Nextflow.
    pub strict: bool,
    pub config: &'a Config,
    /// The output directory of the workflow outputs from `-output-dir`, over `outputDir`.
    pub output_dir: Option<String>,
    /// Where `exec:` sections run, if they may (`Options::exec_folder`).
    pub exec_folder: Option<Rc<std::path::Path>>,
}

impl Host for Builder<'_> {
    /// Prints, or for the compiler keeps the text, which the compiled run prints when it starts.
    fn print(&mut self, text: &str) {
        if self.defer {
            let print = crate::export::Kind::Print(text.into());
            self.network.add("print", &[], Box::new(Deferred(print)));
            return;
        }
        self.base.print(text);
    }

    fn simulated(&self) -> bool {
        self.base.simulated()
    }

    fn replaces_saved(&self) -> bool {
        self.base.replaces_saved()
    }

    fn launch_dir(&self) -> String {
        self.base.launch_dir()
    }

    fn operator_directory(&mut self) -> Result<PathValue, Error> {
        self.base.operator_directory()
    }

    fn download(&mut self, path: &PathValue) -> Result<PathBuf, Error> {
        let local = self.base.download(path)?;
        if self.defer {
            let bytes = std::fs::read(&local).unwrap_or_default();
            self.keep_read(path, &bytes);
        }
        Ok(local)
    }

    fn read(&mut self, path: &PathValue) -> Result<Vec<u8>, Error> {
        if let Some(index) = self.kept_file(path) {
            return Ok(self.written[index].1.clone());
        }
        let bytes = self.base.read(path)?;
        if self.defer {
            self.keep_read(path, &bytes);
        }
        Ok(bytes)
    }

    /// Opens, or for the compiler reads the whole file, to keep its digest.
    fn open(&mut self, path: &PathValue) -> Result<Box<dyn std::io::Read>, Error> {
        match self.defer {
            true => Ok(Box::new(std::io::Cursor::new(self.read(path)?))),
            false => self.base.open(path),
        }
    }

    fn metadata(&mut self, path: &PathValue) -> Result<Option<FileMetadata>, Error> {
        if let Some(index) = self.kept_file(path) {
            return Ok(Some(FileMetadata {
                directory: false,
                size: self.written[index].1.len() as u64,
                modified: 0,
                mode: 0o644,
            }));
        }
        self.refuse_written(path)?;
        let metadata = self.base.metadata(path)?;
        // What the build learns of a file, like `exists()`, pins the document too.
        if self.defer {
            let known = metadata.as_ref().map(|found| (found.directory, found.size));
            let location = format!("{}#metadata", path.uri());
            self.keep_digest(location, format!("{known:?}").as_bytes());
        }
        Ok(metadata)
    }

    fn remote_state(&mut self, path: &PathValue) -> Result<Option<RemoteState>, Error> {
        self.base.remote_state(path)
    }

    /// Writes, or for the compiler keeps the file, which the compiled run writes when it starts.
    fn write(&mut self, path: &PathValue, bytes: &[u8]) -> Result<(), Error> {
        if self.defer {
            self.keep_file(path, bytes.to_vec());
            return Ok(());
        }
        self.base.write(path, bytes)
    }

    /// Copies, or for the compiler copies a file that the build wrote.
    fn copy_file(&mut self, source: &PathValue, target: &PathValue) -> Result<(), Error> {
        if let Some(index) = self.kept_file(source) {
            let bytes = self.written[index].1.clone();
            self.keep_file(target, bytes);
            return Ok(());
        }
        self.refuse_change("copying files")?;
        self.base.copy_file(source, target)
    }

    fn delete(&mut self, path: &PathValue) -> Result<bool, Error> {
        if let Some(index) = self.kept_file(path) {
            self.written.remove(index);
            return Ok(true);
        }
        self.refuse_change("deleting files")?;
        self.base.delete(path)
    }

    fn spread(&mut self, path: &PathValue) {
        self.base.spread(path);
    }

    fn validate_json(&mut self, schema: &str, instance: &str) -> Result<Option<String>, Error> {
        self.base.validate_json(schema, instance)
    }

    fn bound_channel(&mut self, value: Value) -> Option<Value> {
        let output = self.network.channel(true);
        self.network.bind(output, value);
        Some(Value::Channel(output))
    }

    /// A property of the value of a value channel is a value channel of that property, as a
    /// GPars `DataflowVariable` gives it.
    fn channel_property(&mut self, channel: &Value, name: &str) -> Result<Option<Value>, Error> {
        let Value::Channel(source) = channel else {
            return Ok(None);
        };
        if !self.network.is_value(*source) {
            return Ok(None);
        }
        // `getVal()` of a value channel that is bound already gives its value, as Nextflow's
        // `DataflowVariable` does while the workflow is built.
        if matches!(name, "val" | "value")
            && let Some(value) = self.network.bound(*source)
        {
            return Ok(Some(value));
        }
        let output = self.network.channel(true);
        let node = Invoke {
            output,
            name: name.into(),
            arguments: Vec::new(),
            property: true,
        };
        self.network.add(name, &[*source], Box::new(node));
        Ok(Some(Value::Channel(output)))
    }

    fn create_directories(&mut self, path: &PathValue) -> Result<(), Error> {
        match self.defer {
            true => Ok(()),
            false => self.base.create_directories(path),
        }
    }

    fn secret(&mut self, name: &str) -> Result<Option<String>, Error> {
        self.base.secret(name)
    }

    fn environment(&self, name: &str) -> Option<String> {
        self.base.environment(name)
    }

    fn list(&mut self, directory: &PathValue) -> Result<Vec<(String, bool)>, Error> {
        self.refuse_written(directory)?;
        let listed = self.base.list(directory)?;
        if self.defer {
            let mut names: Vec<&(String, bool)> = listed.iter().collect();
            names.sort();
            let location = format!("{}#listing", directory.uri());
            self.keep_digest(location, format!("{names:?}").as_bytes());
        }
        Ok(listed)
    }

    fn plugin_function(
        &mut self,
        plugin: &str,
        name: &str,
        arguments: Vec<Value>,
    ) -> Result<Value, Error> {
        if self.defer && RUN_CHECKS.contains(&name) {
            let arguments: Result<_, _> = arguments.iter().map(crate::bridge::to_json).collect();
            let arguments = arguments.map_err(thrown)?;
            let check = crate::export::Kind::Check {
                plugin: plugin.into(),
                function: name.into(),
                arguments,
            };
            self.network.add(name, &[], Box::new(Deferred(check)));
            return Ok(Value::Null);
        }
        if !self.defer {
            return self.base.plugin_function(plugin, name, arguments);
        }
        // A compile calls no service: the pipeline stays one native op, which the run runs.
        if nextflow_plugins::calls_service(plugin, name) {
            let message = format!("the function `{name}` of `{plugin}`, which calls a service");
            return Err(Error::Unsupported {
                message,
                span: Default::default(),
            });
        }
        // The build for the compiler reads the files of plugin functions itself, to keep them.
        let options = self.options;
        let workflow = crate::workflow::metadata(options, &self.base.launch_dir());
        let mut context = nextflow_plugins::Context {
            host: self,
            config: &options.config,
            params: options.config.params(),
            project_dir: &options.project_dir,
            cli_params: &options.cli_params,
            workflow,
            containers: options.containers.clone(),
        };
        nextflow_plugins::call(plugin, name, arguments, &mut context)
    }

    fn enter_workflow(&mut self, name: &str, arguments: &[Value]) {
        let takes = arguments.iter().filter_map(channels).flatten();
        let takes = takes.map(|channel| channel.0 as usize).collect();
        self.network.enter(name, takes);
    }

    fn leave_workflow(&mut self, emitted: Option<&Value>) {
        let emits = match emitted {
            Some(Value::ChannelOut(out)) => (out.values.iter().zip(&out.names))
                .filter_map(|(value, name)| match value {
                    Value::Channel(channel) => {
                        Some((name.as_deref().map(str::to_owned), channel.0 as usize))
                    }
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        self.network.leave(emits);
    }

    fn plugin_method(
        &mut self,
        object: &Value,
        name: &str,
        arguments: Vec<Value>,
    ) -> Result<Option<Value>, Error> {
        self.base.plugin_method(object, name, arguments)
    }

    /// A workflow output publishes the files of the values of its channel, with the options
    /// of the `output { }` block over those of the config's `workflow.output` scope.
    fn publish(&mut self, name: &str, channel: Value, options: OutputOptions) -> Result<(), Error> {
        let Value::Channel(channel) = channel else {
            return Err(thrown(format!("Invalid workflow output `{name}`")));
        };
        let setting = |option: &str| {
            (options.get(option).cloned())
                .or_else(|| self.config.get(&["workflow", "output", option]))
        };
        let label = format!("output {name}");
        if setting("enabled").is_some_and(|enabled| !enabled.truth()) {
            let node = Subscribe {
                on_error: None,
                on_next: None,
                on_complete: None,
            };
            self.network.add(&label, &[channel], Box::new(node));
            return Ok(());
        }
        let mode = match setting("mode") {
            Some(mode) => crate::publish::mode_of(&mode.to_string())?,
            None => workflow_graph::DeliveryMode::Link,
        };
        let overwrite = setting("overwrite").is_none_or(|overwrite| overwrite.truth());
        let configured = (self.output_dir.clone()).or_else(|| {
            self.config
                .get(&["outputDir"])
                .map(|folder| folder.to_string())
        });
        let launch = std::path::PathBuf::from(self.base.launch_dir());
        let node = crate::outputs::Publish {
            name: name.into(),
            options,
            directory: crate::outputs::output_directory(configured.as_deref(), &launch),
            mode,
            overwrite,
            published: Vec::new(),
            targets: Vec::new(),
        };
        self.network.add(&label, &[channel], Box::new(node));
        Ok(())
    }

    fn namespace_method(
        &mut self,
        namespace: &str,
        name: &str,
        arguments: Vec<Value>,
    ) -> Result<Option<Value>, Error> {
        if let Some(text) = crate::session::printed(namespace, name, &arguments)
            && self.defer
        {
            if !text.is_empty() {
                self.print(&text);
            }
            return Ok(Some(Value::Null));
        }
        if namespace == "channel" && name != "fromList" && arguments.iter().any(is_channel) {
            let message = format!("Argument of `channel.{name}` cannot be a channel object");
            return Err(thrown(message));
        }
        let plugin = nextflow_plugins::factory_plugin(name);
        if self.defer && namespace == "channel" && plugin.is_some() {
            let name = format!("{}:{name}", plugin.unwrap_or_default());
            return Ok(Some(self.deferred_factory(&name, arguments, false)));
        }
        if self.defer && namespace == "channel" && matches!(name, "fromPath" | "fromFilePairs") {
            return Ok(Some(self.deferred_factory(name, arguments, false)));
        }
        // The items of a list that a data source of the compiled run gives when the run starts.
        if let ("channel", "fromList", [Value::Channel(list)]) = (namespace, name, &arguments[..])
            && self.defer
            && self.network.is_value(*list)
        {
            let output = self.network.channel(false);
            let spread = Deferred(crate::export::Kind::Spread);
            self.network.add(name, &[*list], Box::new(spread));
            return Ok(Some(Value::Channel(output)));
        }
        // A factory of a plugin, like `Channel.fromSamplesheet`, gives the list of its values.
        if namespace == "channel"
            && let Some(plugin) = nextflow_plugins::factory_plugin(name)
        {
            let values = self.base.plugin_function(plugin, name, arguments)?;
            return Ok(Some(self.factory(name, elements(&values), false, true)));
        }
        let (values, value, close) = match (namespace, name, arguments.as_slice()) {
            ("channel", "topic", [topic]) => {
                return Ok(Some(Value::Channel(self.network.topic(&topic.to_string()))));
            }
            // A pattern that is null or empty fails at once, as Nextflow checks it first.
            ("channel", "fromPath", [.., pattern]) if !pattern.truth() => {
                let message = "Missing `fromPath` parameter";
                return Err(Error::Thrown {
                    exception: Rc::new(Exception::new("AbortOperationException", message)),
                    span: Default::default(),
                });
            }
            // A missing file fails the run when the factory starts, as in Nextflow, so that
            // errors of the workflow body come first.
            ("channel", "fromPath", [.., _]) => match self.path_values(&arguments) {
                Ok(values) => (values, false, true),
                Err(failure @ Error::Thrown { .. }) => {
                    return Ok(Some(self.failing_factory(name, failure)));
                }
                Err(error) => return Err(error),
            },
            ("channel", "fromFilePairs", [.., _]) => match self.file_pair_values(&arguments) {
                Ok(values) => (values, false, true),
                Err(failure @ Error::Thrown { .. }) => {
                    return Ok(Some(self.failing_factory(name, failure)));
                }
                Err(error) => return Err(error),
            },
            ("channel", "from", [single @ (Value::List(_) | Value::Set(_))]) => {
                (elements(single), false, true)
            }
            ("channel", "from", _) => (arguments, false, true),
            // A Java array as the only argument is the list of values, as Groovy passes it.
            ("channel", "of", [Value::List(list)]) if list.borrow().kind == ListKind::Array => {
                (list.borrow().items.clone(), false, true)
            }
            ("channel", "of", _) => (expand_ranges(arguments), false, true),
            ("channel", "fromList", [list]) => (elements(list), false, true),
            ("channel", "empty", []) => (Vec::new(), false, true),
            // `channel.value()` and `channel.value(null)` are never bound.
            ("channel", "value", [] | [Value::Null]) => (Vec::new(), true, false),
            ("channel", "value", [value]) => (vec![value.clone()], true, true),
            _ => return self.base.namespace_method(namespace, name, arguments),
        };
        Ok(Some(self.factory(name, values, value, close)))
    }

    /// A process call: each input reads its channel; a plain value becomes a bound value
    /// channel. A process without queue inputs runs one task and emits value channels.
    fn call_process(
        &mut self,
        module: &Rc<Module>,
        process: &Rc<Process>,
        name: &str,
        arguments: Vec<Value>,
    ) -> Result<Value, Error> {
        let arguments: Vec<Value> = arguments
            .into_iter()
            .flat_map(|argument| match argument {
                Value::ChannelOut(out) => out.values.clone(),
                other => vec![other],
            })
            .collect();
        let (declared, given) = (process.inputs.len(), arguments.len());
        if declared != given {
            let message = match process.agent {
                Some(_) => format!(
                    "Agent `{name}` expects {declared} input channel(s) but received {given}"
                ),
                None => format!(
                    "Process `{name}` declares {declared} input channels but {given} were given"
                ),
            };
            return Err(thrown(message));
        }
        if process.agent.is_some() {
            crate::agent::refuse(process, self.config)?;
        }
        let mut inputs = Vec::new();
        let mut queue_inputs = false;
        for (argument, input) in arguments.into_iter().zip(&process.inputs) {
            let argument = match (input, argument) {
                // An `each` input takes all values of a queue channel as one list, as
                // Nextflow's `EachInParam` does.
                (Input::Each(_), Value::Channel(channel)) if !self.network.is_value(channel) => {
                    let source = Value::Channel(channel);
                    self.operator(&source, "toList", Vec::new())?
                        .unwrap_or(source)
                }
                (_, argument) => argument,
            };
            let channel = match argument {
                Value::Channel(channel) => channel,
                // A typed process takes null as a value, which its input type may refuse.
                Value::Null if !module.types => {
                    return Err(thrown("A process input channel evaluates to null".into()));
                }
                plain => {
                    let channel = self.network.channel(true);
                    self.network.bind(channel, plain);
                    channel
                }
            };
            queue_inputs |= !self.network.is_value(channel);
            inputs.push(channel);
        }
        let singleton = singleton(process, queue_inputs);
        let exec_folder = self.exec_folder.clone();
        let call = (module, process, name);
        let binding = binding(self.config, call, singleton, self.stub, exec_folder)?;
        let outputs: Vec<ChannelId> = process
            .outputs
            .iter()
            .map(|_| self.network.channel(singleton))
            .collect();
        let node = ProcessNode {
            binding,
            outputs: outputs.clone(),
            one_round: !queue_inputs,
            rounds: 0,
            tasks: 0,
            limits: Default::default(),
            held: Default::default(),
            next_emission: 1,
            poisoned: false,
            pending: Default::default(),
            each_round: None,
        };
        self.network.add(name, &inputs, Box::new(node));
        for (output, channel) in process.outputs.iter().zip(&outputs) {
            if let Some(topic) = &output.topic {
                self.network.add_topic_source(topic, *channel);
            }
        }
        // The entries of a `topic:` section only feed their topics.
        let shown = || {
            process
                .outputs
                .iter()
                .zip(&outputs)
                .filter(|(output, _)| !output.hidden)
        };
        let values = shown()
            .map(|(_, channel)| Value::Channel(*channel))
            .collect();
        let names = shown().map(|(output, _)| output.emit.clone()).collect();
        Ok(Value::ChannelOut(Rc::new(ChannelOut { values, names })))
    }

    fn operator(
        &mut self,
        source: &Value,
        name: &str,
        arguments: Vec<Value>,
    ) -> Result<Option<Value>, Error> {
        let (source, arguments) = match source {
            Value::Channel(channel) => (*channel, arguments),
            Value::ChannelOut(out) => match (out.values.as_slice(), arguments.is_empty()) {
                ([], _) => {
                    return Err(thrown(format!(
                        "Operator `{name}` cannot be applied to an undefined output"
                    )));
                }
                ([Value::Channel(channel)], _) => (*channel, arguments),
                ([Value::Channel(first), rest @ ..], true) => (*first, rest.to_vec()),
                _ => {
                    let message = format!(
                        "Multi-channel output cannot be applied to operator {name} for which argument is already provided"
                    );
                    return Err(thrown(message));
                }
            },
            _ => return Ok(None),
        };
        let same_kind = self.network.is_value(source);
        // The GPars class of a channel; typed workflows name their wrappers instead.
        if name == "getClass" && arguments.is_empty() {
            let class = match same_kind {
                true => "groovyx.gpars.dataflow.DataflowVariable",
                false => "groovyx.gpars.dataflow.DataflowBroadcast",
            };
            return Ok(Some(Value::Class(class.into())));
        }
        // The text of a GPars channel, as Nextflow 26.04.6 prints it.
        if name == "toString" && arguments.is_empty() {
            let text = match same_kind {
                true => {
                    let value = self.network.bound(source).unwrap_or(Value::Null);
                    format!("DataflowVariable(value={value})")
                }
                false => "DataflowBroadcast around DataflowStream[?]".into(),
            };
            return Ok(Some(Value::string(text)));
        }
        let own = matches!(name, "getClass" | "toString" | "hashCode" | "equals");
        if same_kind && !own && !OPERATORS.contains(&name) {
            let output = self.network.channel(true);
            let mut inputs = vec![source];
            let arguments = arguments
                .into_iter()
                .map(|argument| match argument {
                    Value::Channel(channel) if self.network.is_value(channel) => {
                        inputs.push(channel);
                        None
                    }
                    other => Some(other),
                })
                .collect();
            let node = Invoke {
                output,
                name: name.into(),
                arguments,
                property: false,
            };
            self.network.add(name, &inputs, Box::new(node));
            return Ok(Some(Value::Channel(output)));
        }
        let (kind, value) = match (name, arguments.as_slice()) {
            ("map", [Value::Closure(closure)]) => {
                (Kind::Each(Each::Map(closure.clone())), same_kind)
            }
            ("filter", [criteria]) => (Kind::Each(Each::Filter(criteria.clone())), same_kind),
            ("flatMap", []) => (Kind::Each(Each::FlatMap(None)), false),
            ("flatMap", [Value::Closure(closure)]) => {
                (Kind::Each(Each::FlatMap(Some(closure.clone()))), false)
            }
            ("flatten", []) => (Kind::Each(Each::Flatten), false),
            ("toInteger" | "toLong" | "toFloat" | "toDouble", []) => {
                let class = match name {
                    "toInteger" => "Integer",
                    "toLong" => "Long",
                    "toFloat" => "Float",
                    _ => "Double",
                };
                (Kind::Each(Each::Cast(class)), same_kind)
            }
            ("view", rest) => {
                let (options, closure) = options_and_closure(rest);
                let new_line = option(&options, "newLine").is_none_or(|value| value.truth());
                (Kind::Each(Each::View { closure, new_line }), same_kind)
            }
            ("collect", rest) => {
                let (options, closure) = options_and_closure(rest);
                let flat = option(&options, "flat").is_none_or(|value| value.truth());
                // `sort: true` sorts in the natural order; a closure is a key or a comparator.
                let (sort, sort_by) = match option(&options, "sort") {
                    Some(Value::Closure(by)) => (true, Some(by)),
                    Some(sort) => (sort.truth(), None),
                    None => (false, None),
                };
                let collect = Gather::Collect {
                    closure,
                    flat,
                    sort,
                    sort_by,
                };
                (Kind::Gather(collect), true)
            }
            ("toList", []) => (Kind::Gather(Gather::ToList), true),
            ("ifEmpty", [default]) => (Kind::Gather(Gather::IfEmpty(default.clone())), same_kind),
            ("first", []) => (Kind::Gather(Gather::First(None)), true),
            ("first", [criteria]) => (Kind::Gather(Gather::First(Some(criteria.clone()))), true),
            ("mix", others) if !others.is_empty() => {
                let mut inputs = vec![source];
                for other in others {
                    inputs.extend(
                        channels(other)
                            .ok_or_else(|| thrown(format!("Invalid `mix` operand: {other}")))?,
                    );
                }
                let output = self.network.channel(false);
                let closed = vec![false; inputs.len()];
                self.network
                    .add(name, &inputs, Box::new(Mix { output, closed }));
                return Ok(Some(Value::Channel(output)));
            }
            ("mix", []) => {
                return Err(thrown(
                    "Operator 'mix' should have at least one right operand".into(),
                ));
            }
            ("unique", rest) => {
                let (_, closure) = options_and_closure(rest);
                let seen = Vec::new();
                (Kind::Each(Each::Unique { closure, seen }), same_kind)
            }
            ("distinct", rest) => {
                let (_, closure) = options_and_closure(rest);
                let previous = Value::Null;
                (Kind::Each(Each::Distinct { closure, previous }), same_kind)
            }
            ("take", [Value::Number(count)]) => {
                let count = count.to_i64();
                (
                    Kind::Each(Each::Take(if count < 0 { -1 } else { count })),
                    false,
                )
            }
            ("scan", [Value::Closure(closure)]) => {
                let running = Value::Null;
                let closure = closure.clone();
                (Kind::Each(Each::Scan { closure, running }), same_kind)
            }
            ("scan", [seed, Value::Closure(closure)]) => {
                let (closure, running) = (closure.clone(), seed.clone());
                (Kind::Each(Each::Scan { closure, running }), same_kind)
            }
            ("until", [Value::Closure(closure)]) => {
                (Kind::Each(Each::Until(closure.clone())), same_kind)
            }
            ("transpose", rest) => {
                let (options, _) = options_and_closure(rest);
                let by = indexes(&options, "by");
                let remainder = option(&options, "remainder").is_some_and(|value| value.truth());
                (Kind::Each(Each::Transpose { by, remainder }), false)
            }
            ("collate", [Value::Number(size), rest @ ..]) if size.to_i64() > 0 => {
                let size = size.to_i64() as usize;
                let (step, remainder) = match rest {
                    [] => (size, true),
                    [Value::Boolean(remainder)] => (size, *remainder),
                    [Value::Number(step)] => (step.to_i64().max(1) as usize, true),
                    [Value::Number(step), Value::Boolean(remainder)] => {
                        (step.to_i64().max(1) as usize, *remainder)
                    }
                    _ => return Ok(None),
                };
                let output = self.network.channel(false);
                let node = Collate {
                    output,
                    size,
                    step,
                    remainder,
                    windows: Vec::new(),
                    count: 0,
                };
                self.network.add(name, &[source], Box::new(node));
                return Ok(Some(Value::Channel(output)));
            }
            ("buffer", rest) => {
                let (options, criteria) = match rest {
                    [options @ Value::Map(_)] => (Some(options.clone()), Vec::new()),
                    [options @ Value::Map(_), closing] => {
                        (Some(options.clone()), vec![closing.clone()])
                    }
                    criteria => (None, criteria.to_vec()),
                };
                let count = |name: &str| match option(&options, name) {
                    Some(Value::Number(number)) => number.to_i64().max(0) as usize,
                    _ => 0,
                };
                let (size, skip) = (count("size"), count("skip"));
                let (opening, closing) = match criteria.as_slice() {
                    [] if size > 0 || skip > 0 => (
                        Opening::Skip { skip, count: 0 },
                        Closing::Size {
                            size,
                            skip,
                            count: 0,
                        },
                    ),
                    [closing] => (Opening::Always, Closing::Criteria(closing.clone())),
                    [opening, closing] => (
                        Opening::Criteria(opening.clone()),
                        Closing::Criteria(closing.clone()),
                    ),
                    _ => return Err(thrown("Invalid arguments for operator `buffer`".into())),
                };
                let output = self.network.channel(false);
                let node = Buffer {
                    output,
                    open: matches!(opening, Opening::Always),
                    opening,
                    closing,
                    remainder: option(&options, "remainder").is_some_and(|value| value.truth()),
                    buffer: Vec::new(),
                };
                self.network.add(name, &[source], Box::new(node));
                return Ok(Some(Value::Channel(output)));
            }
            // `dump` prints only with `-dump-channels`, which uwe does not have, so it is
            // the source itself.
            ("dump", _) => return Ok(Some(Value::Channel(source))),
            ("toSortedList", rest) => {
                let (_, closure) = options_and_closure(rest);
                (Kind::Gather(Gather::ToSortedList(closure)), true)
            }
            ("count", []) => (Kind::Gather(Gather::Count(None)), true),
            ("count", [criteria]) => (Kind::Gather(Gather::Count(Some(criteria.clone()))), true),
            ("sum" | "min" | "max", rest) => {
                let (_, closure) = options_and_closure(rest);
                let kind = match name {
                    "sum" => Gather::Sum(closure),
                    "min" => Gather::Min(closure),
                    _ => Gather::Max(closure),
                };
                (Kind::Gather(kind), true)
            }
            ("reduce", [Value::Closure(closure)]) => {
                (Kind::Gather(Gather::Reduce(closure.clone())), true)
            }
            ("typedReduce", [Value::Closure(closure)]) => {
                (Kind::Gather(Gather::TypedReduce(closure.clone())), true)
            }
            ("reduce", [seed, Value::Closure(closure)]) => {
                let output = self.network.channel(true);
                let gathering = Gathering {
                    kind: Gather::Reduce(closure.clone()),
                    output,
                    items: vec![seed.clone()],
                    done: false,
                };
                self.network.add(name, &[source], Box::new(gathering));
                return Ok(Some(Value::Channel(output)));
            }
            ("last", []) => (Kind::Gather(Gather::Last), true),
            _ => return self.keyed_operator(source, name, &arguments),
        };
        let output = self.network.channel(value);
        match kind {
            Kind::Each(kind) => {
                self.network
                    .add(name, &[source], Box::new(Single { kind, output }))
            }
            Kind::Gather(kind) => {
                let gathering = Gathering {
                    kind,
                    output,
                    items: Vec::new(),
                    done: false,
                };
                self.network.add(name, &[source], Box::new(gathering));
            }
        }
        Ok(Some(Value::Channel(output)))
    }
}

impl Builder<'_> {
    /// A channel factory node that emits `values`, into a value channel when `value`, and
    /// closes its channel when `close`.
    fn factory(&mut self, name: &str, values: Vec<Value>, value: bool, close: bool) -> Value {
        let output = self.network.channel(value);
        let factory = Factory {
            values,
            output,
            close,
            failure: None,
            call: None,
        };
        self.network.add(name, &[], Box::new(factory));
        Value::Channel(output)
    }

    /// The index of a file that the build for the compiler wrote.
    fn kept_file(&self, path: &PathValue) -> Option<usize> {
        let location = path.uri();
        (self.defer).then(|| {
            self.written
                .iter()
                .position(|(known, _)| *known == location)
        })?
    }

    fn keep_file(&mut self, path: &PathValue, bytes: Vec<u8>) {
        match self.kept_file(path) {
            Some(index) => self.written[index].1 = bytes,
            None => self.written.push((path.uri(), bytes)),
        }
    }

    /// Keeps the digest of a file that the build for the compiler read.
    fn keep_read(&mut self, path: &PathValue, bytes: &[u8]) {
        self.keep_digest(path.uri(), bytes);
    }

    /// Keeps the digest of what the build for the compiler learned at a location: the bytes of
    /// a file, or the metadata or listing of one, at `#metadata` or `#listing` after it.
    fn keep_digest(&mut self, location: String, bytes: &[u8]) {
        if !self.reads.iter().any(|(known, _)| *known == location) {
            self.reads.push((location, crate::export::digest(bytes)));
        }
    }

    /// The files that the build for the compiler wrote, as nodes that write them when the
    /// compiled run starts.
    pub(crate) fn write_kept(&mut self) {
        for (path, bytes) in std::mem::take(&mut self.written) {
            // A file that is no text, like a copied gzip, keeps the pipeline native.
            let write = match String::from_utf8(bytes) {
                Ok(text) => crate::export::Kind::Write { path, text },
                Err(_) => crate::export::Kind::Opaque(format!("the build writes {path}, no text")),
            };
            self.network.add("write", &[], Box::new(Deferred(write)));
        }
    }

    /// The values of the channel factory `name`, like `fromPath`, as a run reads them when it
    /// starts, for a compiled run, which calls the factory then.
    pub(crate) fn factory_values(
        &mut self,
        name: &str,
        arguments: Vec<Value>,
    ) -> Result<Vec<Value>, Error> {
        match (name, arguments.last()) {
            ("fromPath", Some(pattern)) if !pattern.truth() => {
                Err(thrown("Missing `fromPath` parameter".into()))
            }
            ("fromPath", _) => self.path_values(&arguments),
            ("fromFilePairs", _) => self.file_pair_values(&arguments),
            _ => match nextflow_plugins::factory_plugin(name) {
                Some(plugin) => Ok(elements(
                    &self.base.plugin_function(plugin, name, arguments)?,
                )),
                None => Err(thrown(format!("No such channel factory `{name}`"))),
            },
        }
    }

    /// Fails for the compiler when the build looks at a folder that it wrote a file into, as the
    /// file is not there before the run starts.
    fn refuse_written(&self, folder: &PathValue) -> Result<(), Error> {
        let below = format!("{}/", folder.uri().trim_end_matches('/'));
        match (self.written.iter()).any(|(path, _)| path.starts_with(&below)) {
            true => self.refuse_change("listing a folder with new files"),
            false => Ok(()),
        }
    }

    /// Fails for the compiler, which changes no files while the workflow is built.
    fn refuse_change(&self, what: &str) -> Result<(), Error> {
        match self.defer {
            true => Err(Error::Unsupported {
                message: format!("{what} while the workflow is built, for the compiler"),
                span: Default::default(),
            }),
            false => Ok(()),
        }
    }

    /// A factory of the compiler that keeps its call, which reads its values when the run
    /// starts: one list into a value channel when `value`, else each value.
    fn deferred_factory(&mut self, name: &str, arguments: Vec<Value>, value: bool) -> Value {
        let output = self.network.channel(value);
        let factory = Factory {
            values: Vec::new(),
            output,
            close: true,
            failure: None,
            call: Some((name.into(), arguments)),
        };
        self.network.add(name, &[], Box::new(factory));
        Value::Channel(output)
    }

    /// A channel factory node that fails when it starts.
    fn failing_factory(&mut self, name: &str, failure: Error) -> Value {
        let output = self.network.channel(false);
        let factory = Factory {
            values: Vec::new(),
            output,
            close: true,
            failure: Some(failure),
            call: None,
        };
        self.network.add(name, &[], Box::new(factory));
        Value::Channel(output)
    }

    /// The tuples of `channel.fromFilePairs(pattern, [options])`: the files of each pattern,
    /// found as `fromPath` finds them, grouped by the start of their names.
    fn file_pair_values(&mut self, arguments: &[Value]) -> Result<Vec<Value>, Error> {
        let (options, patterns) = match arguments {
            [options @ Value::Map(_), patterns] => (Some(options.clone()), patterns),
            [patterns] => (None, patterns),
            _ => return Err(thrown("Missing `fromFilePairs` parameter".into())),
        };
        let mut found = Vec::new();
        for pattern in elements(patterns) {
            let text = match &pattern {
                Value::Path(path) => path.uri(),
                other => other.to_string(),
            };
            let mut arguments: Vec<Value> = options.iter().cloned().collect();
            arguments.push(pattern);
            found.push((text, self.path_values(&arguments)?));
        }
        let size = option(&options, "size").and_then(|size| match size {
            Value::Number(size) => Some(size.to_i64()),
            _ => None,
        });
        let flat = matches!(option(&options, "flat"), Some(Value::Boolean(true)));
        crate::pairs::file_pairs(found, size, flat)
    }

    /// The paths of `channel.fromPath(pattern, [options])`: each pattern in turn, a glob
    /// expanded to the matching files sorted by path.
    fn path_values(&mut self, arguments: &[Value]) -> Result<Vec<Value>, Error> {
        let (options, patterns) = match arguments {
            [options @ Value::Map(_), patterns] => (Some(options.clone()), patterns),
            [patterns] => (None, patterns),
            _ => return Err(thrown("Missing `fromPath` parameter".into())),
        };
        let file_type = match option(&options, "type")
            .map(|kind| kind.to_string())
            .as_deref()
        {
            None | Some("file") => FileType::File,
            Some("dir") => FileType::Directory,
            Some("any") => FileType::Any,
            Some(other) => return Err(thrown(format!("Not a valid type: {other}"))),
        };
        let glob_options = GlobOptions {
            file_type,
            hidden: option(&options, "hidden").map(|value| value.truth()),
            max_depth: option(&options, "maxDepth").and_then(|depth| match depth {
                Value::Number(depth) => Some(depth.to_i64() as usize),
                _ => None,
            }),
        };
        let check = option(&options, "checkIfExists").is_some_and(|value| value.truth());
        let globbing = option(&options, "glob").is_none_or(|value| value.truth());
        let mut paths = Vec::new();
        for pattern in elements(patterns) {
            let text = match &pattern {
                Value::Path(path) => path.uri(),
                other => other.to_string(),
            };
            if globbing && is_glob(&text) {
                let found = glob(&mut *self.base, &text, &glob_options)?;
                if found.is_empty() && check {
                    return Err(no_match(&text));
                }
                paths.extend(found);
                continue;
            }
            let path = PathValue::parse(&text, &self.base.launch_dir());
            if check && self.base.metadata(&path)?.is_none() {
                let message = format!("No such file or directory: {}", path.uri());
                return Err(Error::Thrown {
                    exception: Rc::new(Exception::new("NoSuchFileException", message)),
                    span: Default::default(),
                });
            }
            paths.push(path);
        }
        Ok(paths
            .into_iter()
            .map(|path| Value::Path(Rc::new(path)))
            .collect())
    }
}

/// A node that only the compiler builds, which never runs.
struct Deferred(crate::export::Kind);

impl crate::network::Behaviour for Deferred {
    fn run(&mut self, _: &mut crate::network::Context) -> Result<crate::network::State, Error> {
        Err(Error::Unsupported {
            message: "running a node of the compiler".into(),
            span: Default::default(),
        })
    }

    fn export(&self) -> Result<crate::export::Kind, String> {
        Ok(self.0.clone())
    }
}

/// The binding of a call of a process, with the config settings that its selectors choose.
pub(crate) fn binding(
    config: &Config,
    (module, process, name): (&Rc<Module>, &Rc<Process>, &str),
    singleton: bool,
    stub: bool,
    exec_folder: Option<Rc<std::path::Path>>,
) -> Result<Binding, Error> {
    // Selectors match the definition name, the alias and the fully qualified name.
    let alias = name.rsplit(':').next().unwrap_or(name);
    let names = [&*process.name, alias, name];
    // Agents take no settings from the `process` scope, only from the `agent` scope.
    let settings = match process.agent {
        Some(_) => config.agent_settings(&names, &labels(process)),
        None => config.process_settings(&names, &labels(process)),
    };
    let settings = settings.map_err(|exception| Error::Thrown {
        exception: Rc::new(exception),
        span: process.span,
    })?;
    let enabled = |scope: &str| (config.get(&[scope, "enabled"])).is_some_and(|v| v.truth());
    Ok(Binding {
        // Wave builds the `conda` packages of tasks as Conda does.
        conda_enabled: enabled("conda") || enabled("wave"),
        spack_enabled: enabled("spack"),
        module: module.clone(),
        process: process.clone(),
        name: name.into(),
        singleton,
        stub,
        exec_folder,
        settings: Rc::new(settings),
    })
}

/// The labels of a process, from its `label` directives, which must be plain strings.
fn labels(process: &Process) -> Vec<String> {
    process
        .directives
        .iter()
        .filter(|directive| &*directive.name == "label")
        .filter_map(|directive| match directive.arguments.positional.first() {
            Some(Expression {
                kind: ExpressionKind::Literal(label),
                ..
            }) => Some(label.to_string()),
            _ => None,
        })
        .collect()
}

impl Builder<'_> {
    /// The operators with several inputs or outputs: `groupTuple`, `join`, `combine`,
    /// `cross`, `concat`, `merge`, `branch` and `multiMap`.
    fn keyed_operator(
        &mut self,
        source: ChannelId,
        name: &str,
        arguments: &[Value],
    ) -> Result<Option<Value>, Error> {
        let (options, rest): (Option<Value>, &[Value]) = match arguments {
            [options @ Value::Map(_), rest @ ..] => (Some(options.clone()), rest),
            _ => (None, arguments),
        };
        let queue = |builder: &mut Self| builder.network.channel(false);
        let node: (Vec<ChannelId>, Box<dyn crate::network::Behaviour>, Value) = match (name, rest) {
            ("groupTuple", []) => {
                let output = queue(self);
                let size = option(&options, "size").and_then(|size| match size {
                    Value::Number(size) if size.to_i64() > 0 => Some(size.to_i64() as usize),
                    _ => None,
                });
                let node = GroupTuple {
                    output,
                    by: indexes(&options, "by").unwrap_or(vec![0]),
                    size,
                    remainder: option(&options, "remainder").is_some_and(|value| value.truth()),
                    sort: Sort::new(option(&options, "sort"), "groupTuple")?,
                    groups: Default::default(),
                };
                (vec![source], Box::new(node), Value::Channel(output))
            }
            // Typed workflows join records by a field.
            ("join", [right]) if matches!(option(&options, "by"), Some(Value::String(_))) => {
                let Some([right]) = channels(right)
                    .as_deref()
                    .map(<[ChannelId; 1]>::try_from)
                    .and_then(Result::ok)
                else {
                    return Err(thrown(format!("Invalid `join` operand: {right}")));
                };
                let output = queue(self);
                let node = crate::records::RecordJoin {
                    output,
                    by: option(&options, "by")
                        .map(|by| by.to_string())
                        .unwrap_or_default()
                        .into(),
                    remainder: option(&options, "remainder").is_some_and(|value| value.truth()),
                    seen: Default::default(),
                    emitted: Default::default(),
                    done: [false; 2],
                };
                (vec![source, right], Box::new(node), Value::Channel(output))
            }
            ("groupBy", []) => {
                let output = queue(self);
                let node = crate::records::GroupBy {
                    output,
                    groups: Default::default(),
                    sizes: Default::default(),
                    emitted: Default::default(),
                };
                (vec![source], Box::new(node), Value::Channel(output))
            }
            // `combine` of typed workflows, with a channel or with named fields for records.
            ("typedCombine", rest) if rest.len() <= 1 => {
                let output = queue(self);
                let fields = match (&options, rest) {
                    (Some(Value::Map(map)), []) => Some(
                        (map.borrow().entries.iter())
                            .map(|(key, value)| (key.0.clone(), value.clone()))
                            .collect::<Vec<_>>(),
                    ),
                    _ => None,
                };
                let inputs = match (rest, &fields) {
                    ([right], None) => match channels(right).as_deref() {
                        Some([right]) => vec![source, *right],
                        _ => {
                            let message = format!(
                                "Operator `combine` expected a channel, dataflow value, or named \
                                 arguments, but received: {right} [{}]",
                                right.class_name()
                            );
                            return Err(thrown(message));
                        }
                    },
                    _ => vec![source],
                };
                if fields
                    .iter()
                    .flatten()
                    .any(|(_, value)| matches!(value, Value::Channel(_)))
                {
                    return Err(Error::Unsupported {
                        message: "`combine` with a dataflow value as a named argument".into(),
                        span: Default::default(),
                    });
                }
                let node = crate::records::TypedCombine {
                    output,
                    fields,
                    seen: Default::default(),
                    done: [false; 2],
                };
                (inputs, Box::new(node), Value::Channel(output))
            }
            ("join", [right]) => {
                let Some([right]) = channels(right)
                    .as_deref()
                    .map(<[ChannelId; 1]>::try_from)
                    .and_then(Result::ok)
                else {
                    return Err(thrown(format!("Invalid `join` operand: {right}")));
                };
                let remainder = option(&options, "remainder").is_some_and(|value| value.truth());
                let fail_on_mismatch =
                    option(&options, "failOnMismatch").is_some_and(|value| value.truth());
                if remainder && fail_on_mismatch {
                    return Err(thrown(
                        "`join` cannot combine remainder with failOnMismatch".into(),
                    ));
                }
                let output = queue(self);
                let fail_on_duplicate =
                    option(&options, "failOnDuplicate").is_some_and(|value| value.truth());
                let node = Join {
                    output,
                    by: indexes(&options, "by").unwrap_or(vec![0]),
                    remainder,
                    fail_on_duplicate: fail_on_duplicate || self.strict,
                    fail_on_mismatch: fail_on_mismatch || (self.strict && !remainder),
                    matched: Default::default(),
                    pending: Default::default(),
                    keys: Default::default(),
                    done: [false; 2],
                    singleton: [None; 2],
                };
                (vec![source, right], Box::new(node), Value::Channel(output))
            }
            ("combine", [right]) => {
                let output = queue(self);
                let by = indexes(&options, "by");
                let (inputs, seen, done) = match channels(right).as_deref() {
                    Some([right]) => (vec![source, *right], Vec::new(), false),
                    _ => (vec![source], elements(right), true),
                };
                let node = Combine {
                    output,
                    by,
                    seen: [Vec::new(), seen],
                    done: [false, done],
                };
                (inputs, Box::new(node), Value::Channel(output))
            }
            ("cross", [right, ..]) => {
                let Some([right]) = channels(right)
                    .as_deref()
                    .map(<[ChannelId; 1]>::try_from)
                    .and_then(Result::ok)
                else {
                    return Err(thrown(format!("Invalid `cross` operand: {right}")));
                };
                let output = queue(self);
                let key = match rest {
                    [_, Value::Closure(closure)] => Some(closure.clone()),
                    _ => None,
                };
                let node = Cross {
                    output,
                    key,
                    left: Default::default(),
                    waiting: Default::default(),
                    done: [false; 2],
                };
                (vec![source, right], Box::new(node), Value::Channel(output))
            }
            ("concat", others) => {
                let mut inputs = vec![source];
                for other in others {
                    inputs.extend(
                        channels(other)
                            .ok_or_else(|| thrown(format!("Invalid `concat` operand: {other}")))?,
                    );
                }
                let output = queue(self);
                (
                    inputs,
                    Box::new(Concat { output, current: 0 }),
                    Value::Channel(output),
                )
            }
            ("merge", others) => {
                let mut inputs = vec![source];
                let mut closure = None;
                for other in others {
                    match other {
                        Value::Closure(value) => closure = Some(value.clone()),
                        other => {
                            inputs.extend(channels(other).ok_or_else(|| {
                                thrown(format!("Invalid `merge` operand: {other}"))
                            })?)
                        }
                    }
                }
                let output = self.network.channel(self.network.is_value(source));
                (
                    inputs,
                    Box::new(Merge { output, closure }),
                    Value::Channel(output),
                )
            }
            ("collectFile", rest) => {
                let sort = Sort::new(option(&options, "sort"), "collectFile")?;
                let output = queue(self);
                let closure = match rest {
                    [Value::Closure(closure)] => Some(closure.clone()),
                    _ => None,
                };
                let launch = self.base.launch_dir();
                let mut name = option(&options, "name").map(|name| match name {
                    Value::Path(path) => path.uri(),
                    other => other.to_string(),
                });
                let explicit_name = name.clone().filter(|text| text.contains('/'));
                let mut directory = match option(&options, "storeDir") {
                    Some(Value::Path(path)) => (*path).clone(),
                    Some(other) => PathValue::parse(&other.to_string(), &launch),
                    None if explicit_name.is_some() => PathValue::parse(&launch, "/"),
                    None => self
                        .base
                        .operator_directory()?
                        .resolve(&format!("collect-file/{}", output.0)),
                };
                let has_store = option(&options, "storeDir").is_some();
                let chosen = has_store || explicit_name.is_some();
                // A name with a directory chooses the folder only when `storeDir` is unset.
                if let Some(text) = explicit_name {
                    let path = PathValue::parse(&text, &launch);
                    if !has_store && let Some(parent) = path.parent() {
                        directory = parent;
                    }
                    name = Some(path.name().to_owned());
                }
                let keep_header = option(&options, "keepHeader").is_some_and(|value| value.truth());
                let skip = match option(&options, "skip") {
                    Some(Value::Number(skip)) => skip.to_i64() as usize,
                    _ => usize::from(keep_header),
                };
                let node = CollectFile {
                    output,
                    closure,
                    name,
                    directory,
                    chosen,
                    new_line: option(&options, "newLine").is_some_and(|value| value.truth()),
                    sort,
                    skip,
                    keep_header,
                    seed: option(&options, "seed").filter(|value| !matches!(value, Value::Null)),
                    files: Default::default(),
                };
                (vec![source], Box::new(node), Value::Channel(output))
            }
            (
                "splitCsv" | "splitText" | "splitFasta" | "splitFastq" | "splitJson" | "countLines"
                | "countFasta" | "countFastq",
                [] | [Value::Closure(_)],
            ) => {
                let paired = option(&options, "pe").is_some_and(|value| value.truth());
                let elems = match option(&options, "elem") {
                    Some(Value::List(_)) => indexes(&options, "elem").unwrap_or_default(),
                    _ => positive(options.as_ref(), "elem").into_iter().collect(),
                };
                if paired && name != "splitFastq" {
                    let message = format!("Unknown argument 'pe' for operator '{name}'");
                    return Err(thrown(message));
                }
                if paired && !elems.is_empty() {
                    return Err(thrown("Parameter `pe` and `elem` conflicts".into()));
                }
                if elems.iter().any(|elem| *elem > u32::MAX as usize) {
                    return Err(thrown("Parameter `elem` has a negative index".into()));
                }
                // The count operators give the number of records in a value channel.
                let counting = name.starts_with("count");
                let output = self.network.channel(counting);
                let mut splitter = Splitter::new(name, options.as_ref());
                splitter.simulated = self.base.simulated();
                let files = match option(&options, "file").filter(|value| value.truth()) {
                    Some(Value::Path(path)) => {
                        let directory = self
                            .base
                            .metadata(&path)?
                            .is_some_and(|metadata| metadata.directory);
                        let (directory, name) = match path.parent() {
                            Some(parent) if !directory => (parent, Some(path.name().to_owned())),
                            _ => ((*path).clone(), None),
                        };
                        Some(SplitFiles::Named(directory, name))
                    }
                    Some(Value::String(name) | Value::GString(name)) => Some(SplitFiles::Implicit(
                        self.base
                            .operator_directory()?
                            .resolve(&format!("split/{}", output.0)),
                        Some(name.to_string()),
                    )),
                    Some(_) => Some(SplitFiles::Implicit(
                        self.base
                            .operator_directory()?
                            .resolve(&format!("split/{}", output.0)),
                        None,
                    )),
                    None => None,
                };
                let node = Split {
                    output,
                    splitter,
                    elems,
                    paired,
                    each: match (rest, option(&options, "each")) {
                        ([Value::Closure(closure)], _) => Some(closure.clone()),
                        ([], Some(Value::Closure(closure))) => Some(closure),
                        _ => None,
                    },
                    files,
                    compress: option(&options, "compress").is_some_and(|value| value.truth()),
                    decompress: option(&options, "decompress").is_none_or(|value| value.truth()),
                    count: 0,
                    total: counting.then_some(0),
                    pending: None,
                };
                (vec![source], Box::new(node), Value::Channel(output))
            }
            ("subscribe", rest) => {
                let on_error = match option(&options, "onError") {
                    Some(Value::Closure(closure)) => Some(closure),
                    None | Some(Value::Null) => None,
                    Some(_) => return Err(thrown("subscribe `onError` must be a closure".into())),
                };
                let closure = |value: Option<Value>| match value {
                    Some(Value::Closure(closure)) => Some(closure),
                    _ => None,
                };
                let node = Subscribe {
                    on_error,
                    on_next: closure(rest.first().cloned().or_else(|| option(&options, "onNext"))),
                    on_complete: closure(option(&options, "onComplete")),
                };
                // Nextflow 26.04 gives nothing, but up to 25.10 `subscribe` gave its source,
                // which pipelines written for those releases read further.
                (vec![source], Box::new(node), Value::Channel(source))
            }
            ("branch" | "multiMap", criteria) => {
                let (labels, closure) = match criteria {
                    [Value::List(labels), Value::Closure(closure)] => {
                        (labels.clone(), closure.clone())
                    }
                    [Value::List(pair)] => match pair.borrow().items.as_slice() {
                        [Value::List(labels), Value::Closure(closure)] => {
                            (labels.clone(), closure.clone())
                        }
                        _ => return Ok(None),
                    },
                    _ => return Ok(None),
                };
                let labels = labels.borrow().items.clone();
                let value = self.network.is_value(source);
                let outputs: Vec<ChannelId> =
                    labels.iter().map(|_| self.network.channel(value)).collect();
                let node = Route {
                    criteria: closure,
                    labels: labels.clone(),
                    outputs: outputs.clone(),
                    all: name == "multiMap",
                };
                let names = labels
                    .iter()
                    .map(|label| Some(label.to_string().into()))
                    .collect();
                let values = outputs.into_iter().map(Value::Channel).collect();
                let out = Value::ChannelOut(Rc::new(ChannelOut { values, names }));
                (vec![source], Box::new(node), out)
            }
            _ => return Ok(None),
        };
        let (inputs, behaviour, result) = node;
        self.network.add(name, &inputs, behaviour);
        Ok(Some(result))
    }
}

/// An option that holds an index or a list of indexes, like `by: [0, 1]`.
fn indexes(options: &Option<Value>, name: &str) -> Option<Vec<usize>> {
    match option(options, name)? {
        Value::Number(index) => Some(vec![index.to_i64() as usize]),
        Value::List(list) => Some(
            list.borrow()
                .items
                .iter()
                .filter_map(|item| match item {
                    Value::Number(index) => Some(index.to_i64() as usize),
                    _ => None,
                })
                .collect(),
        ),
        _ => None,
    }
}

enum Kind {
    Each(Each),
    Gather(Gather),
}

/// The channels of a channel or of the outputs of a call.
fn channels(value: &Value) -> Option<Vec<ChannelId>> {
    match value {
        Value::Channel(channel) => Some(vec![*channel]),
        Value::ChannelOut(out) => out
            .values
            .iter()
            .map(|value| match value {
                Value::Channel(channel) => Some(*channel),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

fn is_channel(value: &Value) -> bool {
    matches!(value, Value::Channel(_) | Value::ChannelOut(_))
}

/// The arguments of `channel.of`: a range gives its elements, a list stays one value.
fn expand_ranges(arguments: Vec<Value>) -> Vec<Value> {
    let mut values = Vec::new();
    for argument in arguments {
        match &argument {
            Value::List(list) if list.borrow().kind == ListKind::Range => {
                values.extend(list.borrow().items.clone());
            }
            _ => values.push(argument),
        }
    }
    values
}

fn elements(value: &Value) -> Vec<Value> {
    match value {
        Value::List(list) => list.borrow().items.clone(),
        Value::Set(set) => set
            .borrow()
            .items
            .iter()
            .map(|item| item.0.clone())
            .collect(),
        other => vec![other.clone()],
    }
}

/// Named arguments, which come first as a map, and a trailing closure.
fn options_and_closure(
    arguments: &[Value],
) -> (
    Option<Value>,
    Option<Rc<nextflow_evaluator::value::Closure>>,
) {
    let mut options = None;
    let mut closure = None;
    for argument in arguments {
        match argument {
            Value::Map(_) => options = Some(argument.clone()),
            Value::Closure(value) => closure = Some(value.clone()),
            _ => {}
        }
    }
    (options, closure)
}

fn option(options: &Option<Value>, name: &str) -> Option<Value> {
    match options {
        Some(Value::Map(map)) => map
            .borrow()
            .entries
            .get(&nextflow_evaluator::value::Key(Value::string(name)))
            .cloned(),
        _ => None,
    }
}

fn thrown(message: String) -> Error {
    Error::Thrown {
        exception: Rc::new(Exception::illegal_argument(message)),
        span: Default::default(),
    }
}
