//! The driver of a wir document: it starts each op of the entry graph once its inputs are
//! bound and its dependencies hold, and binds the outputs of the ops that succeed.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{Map, Value as Json, json};
use wdl_runtime::places::Places;
use wir::{Document, Effect, Kind, Language as Dialect, Native, Status};
use workflow_graph::{
    CancellationToken, Delivery, DeliveryMode, Driver, DriverError, ExecuteError, Files, Inputs,
    Language, Launch, Note, Outcome, Reuse, Task, TaskId,
};

use crate::adapter::{self, Adapters, Changes, Ending, TaskCall};
use crate::argo;
use crate::callback::Callbacks;
use crate::child::Child;
use crate::cwl;
use crate::engine;
use crate::inputs::{self, SecretInputs};
use crate::looping;
use crate::nextflow;
use crate::operator;
use crate::plan::{Node, plan};
use crate::processes;
use crate::regions;
use crate::snakemake;
use crate::state::{Progress, State, widen};
use crate::task;
use crate::wdl;

/// How a run makes the drivers of native blocks, and what it shows.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The services of Argo blocks, like the S3 providers of the config file.
    pub argo: argo_runtime::Services,
    /// The options of CWL blocks. A block never prints its output object, and the launch
    /// says whether it is simulated.
    pub cwl: cwl_runtime::Options,
    /// How the drivers of Nextflow blocks get their settings, with a launch folder each.
    pub nextflow: nextflow::Options,
    /// What the drivers of Snakemake blocks use; each starts in a folder of its own.
    pub snakemake: snakemake::Options,
    /// The options of WDL blocks. A block never prints its outputs.
    pub wdl: wdl_runtime::Options,
    /// The options of Galaxy blocks, like the folders of the tools of workflow steps.
    pub galaxy: galaxy_runtime::Options,
    /// More JSON Schema keywords of the inputs and outputs of the entry graph, by port name,
    /// like the descriptions and EDAM formats of a composed workflow.
    pub annotations: BTreeMap<String, Map<String, Json>>,
    /// The folder that relative locations of the document start from, when uwe wrote the
    /// document elsewhere, like the JSON of a composed workflow; else the folder of the file.
    pub base: Option<PathBuf>,
    /// Whether a real run prints the outputs of its graph, as JSON.
    pub print: bool,
    /// How the run fetches the repository of a source with a `git:` digest.
    pub repositories: Repositories,
    /// Where `view` ops print.
    pub print_sink: Printer,
    /// The adapters that run dialect tasks, by builder name.
    pub adapters: Adapters,
    /// Values of entry graph inputs that no file may hold; they win over the inputs file.
    pub secret_inputs: SecretInputs,
    /// The folders that the file ops of an isolated run reach, as its workflow code does.
    pub roots: Option<workflow_graph::Roots>,
}

/// A function of the host that takes printed text.
type Printing = dyn Fn(&str) + Send + Sync;

/// Where the ops of a run print: a function of the host, else standard output.
#[derive(Clone, Default)]
pub struct Printer(Option<Arc<Printing>>);

impl Printer {
    pub fn new(sink: impl Fn(&str) + Send + Sync + 'static) -> Printer {
        Printer(Some(Arc::new(sink)))
    }

    pub fn print(&self, text: &str) {
        match &self.0 {
            Some(sink) => sink(text),
            None => print!("{text}"),
        }
    }
}

impl std::fmt::Debug for Printer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Printer { .. }")
    }
}

/// Fetches a repository at a commit and gives the folder of its checkout.
type Fetching = dyn Fn(&str, &str) -> Result<PathBuf, DriverError> + Send + Sync;

/// How a run fetches the repository at the address of a source whose digest names a commit,
/// like `git:<commit>`. By default it cannot.
#[derive(Clone, Default)]
pub struct Repositories {
    fetch: Option<Arc<Fetching>>,
}

impl Repositories {
    pub fn new(
        fetch: impl Fn(&str, &str) -> Result<PathBuf, DriverError> + Send + Sync + 'static,
    ) -> Repositories {
        Repositories {
            fetch: Some(Arc::new(fetch)),
        }
    }

    fn fetch(&self, location: &str, commit: &str) -> Result<PathBuf, DriverError> {
        match &self.fetch {
            Some(fetch) => fetch(location, commit),
            None => Err(DriverError::new(format!(
                "{location}: this run cannot fetch repositories"
            ))),
        }
    }
}

impl std::fmt::Debug for Repositories {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Repositories { .. }")
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            argo: argo_runtime::Services::default(),
            cwl: cwl_runtime::Options::default(),
            nextflow: nextflow::Options::default(),
            snakemake: snakemake::Options::default(),
            wdl: wdl_runtime::Options::default(),
            galaxy: galaxy_runtime::Options::default(),
            annotations: BTreeMap::new(),
            base: None,
            print: true,
            repositories: Repositories::default(),
            print_sink: Printer::default(),
            adapters: Adapters::default(),
            secret_inputs: SecretInputs::default(),
            roots: None,
        }
    }
}

impl Settings {
    /// Reads CWL documents and files at addresses through `storage`, which keeps what it
    /// downloads in `downloads`.
    pub fn with_storage(mut self, storage: &storage::Storage, downloads: PathBuf) -> Self {
        self.cwl.remote = cwl_parser::source::Remote::new(storage, downloads);
        self
    }
}

/// Entry graph inputs whose edges all target data-only parameter or non-file container ports.
fn data_only_inputs(document: &Document) -> HashSet<String> {
    let Some(entry) = document
        .graphs
        .iter()
        .find(|graph| graph.name == document.entry)
    else {
        return HashSet::new();
    };
    let mut active = HashSet::new();
    let mut memo = HashMap::new();
    let mut found = HashSet::new();
    for input in &entry.inputs {
        if port_data_only(document, &entry.name, &input.name, &mut active, &mut memo) {
            found.insert(input.name.clone());
        }
    }
    found
}

fn port_data_only(
    document: &Document,
    graph_name: &str,
    port: &str,
    active: &mut HashSet<(String, String)>,
    memo: &mut HashMap<(String, String), bool>,
) -> bool {
    let key = (graph_name.to_owned(), port.to_owned());
    if let Some(&cached) = memo.get(&key) {
        return cached;
    }
    if !active.insert(key.clone()) {
        return false;
    }
    let result = document
        .graphs
        .iter()
        .find(|graph| graph.name == graph_name)
        .is_some_and(|graph| {
            let outgoing: Vec<_> = graph
                .edges
                .iter()
                .filter(|edge| edge.from.op.is_none() && edge.from.port == port)
                .collect();
            !outgoing.is_empty()
                && outgoing.iter().all(|edge| {
                    let Some(op_name) = edge.to.op.as_deref() else {
                        return false;
                    };
                    let Some(op) = graph.ops.iter().find(|op| op.path == op_name) else {
                        return false;
                    };
                    op_data_only(document, op, &edge.to.port, active, memo)
                })
        });
    active.remove(&key);
    memo.insert(key, result);
    result
}

fn op_data_only(
    document: &Document,
    op: &wir::Op,
    port: &str,
    active: &mut HashSet<(String, String)>,
    memo: &mut HashMap<(String, String), bool>,
) -> bool {
    match &op.kind {
        Kind::Task(task) => {
            let staged_file = task.files.iter().any(
                |staged| matches!(&staged.value, wir::Content::Input { input } if input == port),
            );
            if staged_file {
                return false;
            }
            let is_param = task
                .parameter_schema
                .as_ref()
                .is_some_and(|schema| schema.inputs.values().any(|name| name == port));
            let plain_container = task.replaces_entrypoint
                && op
                    .inputs
                    .iter()
                    .find(|item| item.name == port)
                    .is_some_and(|item| !inputs::has_file_type(&item.r#type, &document.types));
            is_param || plain_container
        }
        Kind::Map(map) => port_data_only(document, &map.body, port, active, memo),
        Kind::Call(call) => port_data_only(document, &call.graph, port, active, memo),
        Kind::Branch(branch) => {
            port != branch.condition && port_data_only(document, &branch.body, port, active, memo)
        }
        _ => false,
    }
}

/// The driver of a wir launch: parses the document, verifies it, then runs it.
pub fn driver(launch: &Launch, settings: Settings) -> Result<Box<dyn Driver>, DriverError> {
    Ok(Box::new(WirDriver::new(launch, settings)?))
}

/// Runs the entry graph of one wir document.
pub struct WirDriver {
    launch: Launch,
    settings: Settings,
    document: Document,
    /// The folder of the document, which relative source locations start from.
    base: PathBuf,
    progress: Progress,
    /// The native blocks that started, with the node of each.
    children: Vec<(usize, Child)>,
    /// The child of each task, by its id in this run.
    owners: HashMap<TaskId, usize>,
    /// The adapters of dialect tasks that started, with their tasks.
    dialects: adapter::Dialects,
    /// Counts the calls of the engine, so that a planner hears of an instance after the call
    /// it ended in, once its files were delivered.
    turn: u64,
    /// Whether the `complete` hooks, and the `error` hooks, of the document ran.
    hooked: (bool, bool),
    /// When the run started, in milliseconds since the epoch, and how many tasks succeeded.
    started: Option<i64>,
    succeeded: u64,
    texts: crate::argo::Texts,
    /// The launch folder and the input values of each Nextflow block, by node.
    launched: HashMap<usize, (PathBuf, Map<String, Json>)>,
    /// The tasks of task ops, by id, with the node of each.
    tasks: HashMap<TaskId, (usize, Task, Map<String, Json>)>,
    /// The attempts of task ops that their captures accepted.
    accepted: HashSet<(TaskId, u32)>,
    /// The tasks of cancelled ops whose attempts were asked to stop.
    stopping: HashSet<TaskId>,
    /// The callbacks of task ops, like their acceptance checks.
    callbacks: Callbacks,
    /// The patch of the attempt of each task op that runs.
    patches: HashMap<TaskId, wir::TaskPatch>,
    last: u64,
    files: Option<Arc<dyn Files>>,
    cancel: Option<CancellationToken>,
    /// Where the job files of native blocks are written.
    folder: Option<tempfile::TempDir>,
    results: Option<Json>,
    /// The files of the graph outputs that task ops made, to deliver to the output folder.
    delivering: Vec<Delivery>,
    /// A native block ended in this call. Its results name the files it delivers, which the
    /// engine delivers after the call, so the ops after it start on the next wake.
    ended: bool,
    /// The stream ops that run, by node.
    operators: operator::Running,
    /// Stream ops have steps left to take on the next wake.
    stepping: bool,
    /// The processes that run, by node.
    processes: processes::Processes,
    /// The loops that run, by node.
    loops: looping::Loops,
    /// The dynamic regions that run, by node.
    regions: regions::Regions,
    /// The text of each source that a scope names, by source id.
    scopes: HashMap<String, String>,
    /// The input values that the run was given, for the callbacks of Nextflow scopes.
    given: Map<String, Json>,
    /// The interpreters and scripts of the Groovy callbacks of Nextflow scopes of the run.
    scope_run: crate::nextflow_scope::ScopeRun,
    /// The file area of the run, made when an op of the document writes files.
    file_area: PathBuf,
    /// The deliveries of the file effects of stream ops.
    published: crate::publishing::Deliveries,
    /// The native blocks that failed and run again on the next advance, by node.
    retrying: Vec<usize>,
    /// How often each native block ran again after it failed, by node.
    retried: HashMap<usize, u32>,
    /// The inputs file as the last check of the inputs read it.
    checked: Option<Json>,
    /// The inputs file that admission took, which the run starts from without reading it again.
    admitted: Option<Json>,
}

impl WirDriver {
    pub fn new(launch: &Launch, mut settings: Settings) -> Result<Self, DriverError> {
        let shown = launch.target.display();
        let text = std::fs::read_to_string(&launch.target)
            .map_err(|error| DriverError::new(format!("cannot read {shown}: {error}")))?;
        let document =
            wir::parse(&text).map_err(|error| DriverError::new(format!("{shown}: {error}")))?;
        if let Err(problems) = wir::verify(&document) {
            let problems: Vec<String> = problems.iter().map(ToString::to_string).collect();
            return Err(DriverError::new(format!(
                "{shown}: {}",
                problems.join("; ")
            )));
        }
        let target = std::path::absolute(&launch.target).unwrap_or(launch.target.clone());
        let folder = target.parent().unwrap_or(Path::new("/")).to_owned();
        let base = settings.base.clone().unwrap_or(folder);
        let mut document = document;
        let types = document.types.clone();
        let mut active = HashSet::new();
        let mut memo = HashMap::new();
        let mut graph_ports: HashSet<(String, String)> = HashSet::new();
        let mut op_ports: HashSet<(String, String, String)> = HashSet::new();
        for graph in &document.graphs {
            for port in &graph.inputs {
                if port_data_only(&document, &graph.name, &port.name, &mut active, &mut memo) {
                    graph_ports.insert((graph.name.clone(), port.name.clone()));
                }
            }
            for op in &graph.ops {
                for port in &op.inputs {
                    if op_data_only(&document, op, &port.name, &mut active, &mut memo) {
                        op_ports.insert((graph.name.clone(), op.path.clone(), port.name.clone()));
                    }
                }
            }
        }
        let data_only: HashSet<String> = graph_ports
            .iter()
            .filter(|(graph, _)| graph == &document.entry)
            .map(|(_, port)| port.clone())
            .collect();
        for graph in &mut document.graphs {
            for port in &mut graph.inputs {
                if !graph_ports.contains(&(graph.name.clone(), port.name.clone()))
                    && inputs::holds_files(&port.r#type, &types)
                    && let Some(default) = port.default.as_mut()
                {
                    inputs::absolute(default, &base);
                    inputs::filled(default, launch.simulated);
                }
            }
            for op in &mut graph.ops {
                for port in &mut op.inputs {
                    if !op_ports.contains(&(graph.name.clone(), op.path.clone(), port.name.clone()))
                        && inputs::holds_files(&port.r#type, &types)
                        && let Some(default) = port.default.as_mut()
                    {
                        inputs::absolute(default, &base);
                        inputs::filled(default, launch.simulated);
                    }
                }
            }
        }
        let entry_ports: HashMap<&str, &wir::Port> = document
            .graphs
            .iter()
            .find(|graph| graph.name == document.entry)
            .map(|graph| {
                graph
                    .inputs
                    .iter()
                    .map(|port| (port.name.as_str(), port))
                    .collect()
            })
            .unwrap_or_default();
        for (name, default) in &mut settings.secret_inputs.0 {
            let allow = !data_only.contains(name)
                && entry_ports
                    .get(name.as_str())
                    .is_some_and(|port| inputs::holds_files(&port.r#type, &types));
            if allow {
                inputs::absolute(default, &base);
                inputs::filled(default, launch.simulated);
            }
        }
        let mut progress =
            Progress::new(plan(&document, &settings.adapters)?, document.types.clone());
        if !document.formats.is_empty() {
            let remote = settings.cwl.remote.clone();
            let check = crate::formats::FormatCheck::new(&document.formats, &base, remote);
            progress.formats = Some(Arc::new(check));
        }
        let scope_run = crate::nextflow_scope::ScopeRun::new(settings.nextflow.clone());
        WirDriver {
            launch: launch.clone(),
            settings,
            base,
            document,
            progress,
            children: Vec::new(),
            owners: HashMap::new(),
            dialects: adapter::Dialects::default(),
            turn: 0,
            hooked: (false, false),
            started: None,
            succeeded: 0,
            texts: crate::argo::Texts::default(),
            launched: HashMap::new(),
            tasks: HashMap::new(),
            accepted: HashSet::new(),
            stopping: HashSet::new(),
            callbacks: Callbacks::default(),
            patches: HashMap::new(),
            last: 0,
            files: None,
            cancel: None,
            folder: None,
            results: None,
            delivering: Vec::new(),
            ended: false,
            operators: operator::Running::new(),
            stepping: false,
            processes: processes::Processes::new(),
            loops: looping::Loops::new(),
            regions: regions::Regions::new(),
            scopes: HashMap::new(),
            given: Map::new(),
            scope_run,
            file_area: PathBuf::new(),
            published: Default::default(),
            retrying: Vec::new(),
            retried: HashMap::new(),
            checked: None,
            admitted: None,
        }
        .checked()
    }

    fn checked(mut self) -> Result<Self, DriverError> {
        self.scopes = self.read_scopes()?;
        let ops = self.document.graphs.iter().flat_map(|graph| &graph.ops);
        let writes = |op: &wir::Op| match &op.kind {
            Kind::Split(split) => split.files.is_some(),
            Kind::CollectFile(_) => true,
            _ => false,
        };
        if ops.into_iter().any(writes) {
            self.file_area = self.job_folder()?.join("files");
        }
        Ok(self)
    }

    /// The values of the outputs of the entry graph once the run ended, also of a simulated
    /// run, whose results stay unset.
    pub fn outputs(&self) -> Option<Json> {
        let entry = (self.document.graphs.iter()).find(|graph| graph.name == self.document.entry);
        let ports = entry.map_or(&[][..], |graph| &graph.outputs);
        self.progress.outputs(ports).ok().map(Json::Object)
    }

    /// Starts every node that can start, until a native block ends; the tasks they ask for.
    /// Steps of stream ops run in passes; after this many, the driver wakes again later.
    fn advance(&mut self) -> Result<Vec<Task>, DriverError> {
        const PASSES: usize = 64;
        self.turn += 1;
        let mut tasks = Vec::new();
        let mut passes = 0;
        self.stepping = false;
        // A block runs again with the values it started with; tasks that succeeded before
        // answer from the cache, as a resumed run of the block would.
        for at in std::mem::take(&mut self.retrying) {
            let node = self.progress.node(at);
            if let (State::Running(bound), Kind::Native(native)) =
                (&self.progress.states[at], &node.op.kind)
            {
                let (bound, native) = (bound.clone(), native.clone());
                tasks.extend(self.start_native(at, &native, bound)?);
            }
        }
        while !self.ended {
            let draining = self.draining();
            if let Some((at, bound)) = self.progress.next(draining) {
                tasks.extend(self.begin(at, bound)?);
                continue;
            }
            if passes == PASSES {
                self.stepping = !self.operators.is_empty()
                    || !self.processes.is_empty()
                    || !self.loops.is_empty()
                    || !self.regions.is_empty();
                break;
            }
            passes += 1;
            let context = engine::Context {
                document: &self.document,
                base: &self.base,
                javascript: &self.settings.cwl.javascript,
                scopes: &self.scopes,
                files: &self.file_area,
                printer: &self.settings.print_sink,
                simulated: self.launch.simulated,
                provider: self.files.as_deref(),
                remote: Some(&self.settings.cwl.remote),
                roots: self.settings.roots.as_ref(),
                environment: self.settings.snakemake.settings.environment.as_deref(),
                deliveries: &self.published,
                inputs: &self.given,
                nextflow: &self.scope_run,
            };
            let stepped = operator::step_all(&mut self.progress, &mut self.operators, &context);
            let rounds =
                processes::step_all(&mut self.progress, &self.document, &mut self.processes);
            let runs = looping::step_all(&mut self.progress, &self.document, &mut self.loops);
            let plans = self.step_regions();
            if !stepped && !rounds && !runs && !plans {
                break;
            }
        }
        // A planner hears of ended instances on a later wake.
        let progress = &self.progress;
        let unheard =
            |region: &regions::Region| region.spec.planner.is_some() && region.unheard(progress);
        self.stepping |= self.regions.values().any(unheard);
        Ok(tasks)
    }

    /// Starts a node with its input values; the tasks it asks for.
    fn begin(&mut self, at: usize, bound: Map<String, Json>) -> Result<Vec<Task>, DriverError> {
        if let Kind::Dynamic(spec) = &self.progress.node(at).op.kind {
            self.regions
                .insert(at, regions::Region::new(spec.clone(), bound));
            return Ok(Vec::new());
        }
        if let Kind::Loop(spec) = &self.progress.node(at).op.kind {
            self.loops
                .insert(at, looping::Looping::new(spec.clone(), bound));
            return Ok(Vec::new());
        }
        if let Kind::Process(spec) = &self.progress.node(at).op.kind {
            let rounding = processes::Rounding::new(spec.clone(), self.progress.node(at), &bound);
            self.processes.insert(at, rounding);
            return Ok(Vec::new());
        }
        let defs = &self.document.types;
        if let Some(stepped) = operator::make_typed(self.progress.node(at), defs) {
            self.operators.insert(at, stepped);
            return Ok(Vec::new());
        }
        let context = engine::Context {
            document: &self.document,
            base: &self.base,
            javascript: &self.settings.cwl.javascript,
            scopes: &self.scopes,
            files: &self.file_area,
            printer: &self.settings.print_sink,
            simulated: self.launch.simulated,
            provider: self.files.as_deref(),
            remote: Some(&self.settings.cwl.remote),
            roots: self.settings.roots.as_ref(),
            environment: self.settings.snakemake.settings.environment.as_deref(),
            deliveries: &self.published,
            inputs: &self.given,
            nextflow: &self.scope_run,
        };
        if engine::begin(&mut self.progress, at, &bound, &context)? {
            return Ok(Vec::new());
        }
        match self.progress.node(at).op.kind.clone() {
            Kind::Native(native) => match self.start_native(at, &native, bound) {
                Ok(tasks) => Ok(tasks),
                Err(error) if error.unsupported => Err(error),
                Err(error) => {
                    let message = format!("op {}: {}", self.progress.node(at).path, error.message);
                    self.progress
                        .end(at, Status::Errored, Map::new(), Some(message));
                    Ok(Vec::new())
                }
            },
            Kind::Task(wir::Task {
                builder: Some(builder),
                ..
            }) => self.start_dialect(at, &builder, &bound),
            Kind::Expr(spec) => self.argo_text(at, &spec, &bound),
            Kind::Task(_) => {
                self.last += 1;
                match self.attempt_task(at, TaskId(self.last), &bound, (1, Json::Null)) {
                    Ok(task) => {
                        self.tasks.insert(task.id, (at, task.clone(), bound));
                        Ok(vec![task])
                    }
                    Err(why) => {
                        let message = format!("op {}: {why}", self.progress.node(at).path);
                        (self.progress).end(at, Status::Errored, Map::new(), Some(message));
                        Ok(Vec::new())
                    }
                }
            }
            Kind::Load(spec) => {
                let node = self.progress.node(at);
                let mut access = self.settings.cwl.access();
                access.assume_present = self.launch.simulated;
                match crate::load::load(&spec, &node.op, &bound, &access) {
                    Ok(values) => self.progress.end(at, Status::Succeeded, values, None),
                    Err(why) => {
                        let message = Some(format!("op {}: {why}", node.path));
                        self.progress.end(at, Status::Failed, Map::new(), message);
                    }
                }
                Ok(Vec::new())
            }
            _ => {
                let path = &self.progress.node(at).path;
                Err(DriverError::unsupported(format!(
                    "op {path}: uwe does not run this op kind yet"
                )))
            }
        }
    }

    /// Whether the entry graph has outputs, which a run delivers as its results.
    fn entry_outputs(&self) -> bool {
        let entry = (self.document.graphs.iter()).find(|graph| graph.name == self.document.entry);
        entry.is_some_and(|graph| !graph.outputs.is_empty())
    }

    /// The text of the source of a scope, once its byte range is checked against it.
    fn scope_text(&self, scope: &wir::Scope) -> Result<String, DriverError> {
        let path = self.locate(&scope.source)?;
        let plugin = crate::nextflow_scope::plugin_text(&self.document, &scope.source);
        let text = match plugin {
            Some(text) => text.to_owned(),
            None => std::fs::read_to_string(&path).map_err(|error| {
                DriverError::new(format!("cannot read {}: {error}", path.display()))
            })?,
        };
        let (start, end) = (scope.start as usize, scope.end as usize);
        if end > text.len() || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            let message = format!(
                "the scope {start}..{end} is no range of characters of {}",
                scope.source
            );
            return Err(DriverError::unsupported(message));
        }
        Ok(text)
    }

    /// Reads the source of every scope of the document and checks each scope against it,
    /// before anything runs.
    fn read_scopes(&self) -> Result<HashMap<String, String>, DriverError> {
        let mut scopes = Vec::new();
        for op in self.document.graphs.iter().flat_map(|graph| &graph.ops) {
            scopes_in(
                &serde_json::to_value(&op.kind).unwrap_or_default(),
                &mut scopes,
            );
        }
        // Hook closures may name a scope that no op names.
        let hooks = serde_json::to_value(&self.document.hooks).unwrap_or_default();
        scopes_in(&hooks, &mut scopes);
        let mut texts = HashMap::new();
        for scope in scopes {
            let text = self.scope_text(&scope)?;
            texts.insert(scope.source, text);
        }
        Ok(texts)
    }

    /// The task of an attempt of a task op, from 1, built from the base settings and the patch
    /// that its `directives` give for the attempt, with how the attempt before was rejected.
    fn attempt_task(
        &mut self,
        at: usize,
        id: TaskId,
        bound: &Map<String, Json>,
        (attempt, previous): (u32, Json),
    ) -> Result<Task, String> {
        let node = self.progress.node(at);
        let Kind::Task(spec) = &node.op.kind else {
            return Err("the op is no task".into());
        };
        let directives = spec
            .retry
            .as_ref()
            .and_then(|retry| retry.directives.as_ref());
        let patch = match directives {
            None => wir::TaskPatch::default(),
            Some(directives) => {
                let index = self.progress.round_index(at);
                let argument = task::attempt_context(bound, index, attempt, previous);
                let context = engine::Context {
                    document: &self.document,
                    base: &self.base,
                    javascript: &self.settings.cwl.javascript,
                    scopes: &self.scopes,
                    files: &self.file_area,
                    printer: &self.settings.print_sink,
                    simulated: self.launch.simulated,
                    provider: self.files.as_deref(),
                    remote: Some(&self.settings.cwl.remote),
                    roots: self.settings.roots.as_ref(),
                    environment: self.settings.snakemake.settings.environment.as_deref(),
                    deliveries: &self.published,
                    inputs: &self.given,
                    nextflow: &self.scope_run,
                };
                let callbacks = &mut self.callbacks;
                let given = task::callback(callbacks, &context, directives, argument, bound)
                    .map_err(|why| format!("the retry directives: {why}"))?;
                serde_json::from_value(given)
                    .map_err(|error| format!("the retry directives give no task patch: {error}"))?
            }
        };
        let (spec, op) = task::patched(spec, &node.op, &patch);
        let script = (&self.settings.cwl.javascript, self.launch.simulated);
        let name = node.task_name();
        let omitted = self.progress.omitted(at);
        let mut task = task::build(
            id,
            (&name, &node.step),
            (&op, &spec, &self.document.types),
            (bound, omitted),
            script,
            crate::wdl::source(&self.document, &op).map(|_| Places::default()),
        )?;
        task.site = op.attributes.place.clone();
        // A task of a CWL tool keeps its output streams as files, as uwe's CWL driver does.
        let source = op.origin.as_ref().map(|origin| origin.source.as_str());
        task.defer_logs = (self.document.sources.iter())
            .any(|known| Some(known.id.as_str()) == source && known.language == Dialect::Cwl);
        self.patches.insert(id, patch);
        Ok(task)
    }

    /// The next attempt of a rejected task, when the retry limit and `retry_if` allow it, or
    /// why its retry rules failed.
    fn retry_task(
        &mut self,
        at: usize,
        outcome: &Outcome,
        previous: Json,
    ) -> Result<Option<Task>, String> {
        let node = self.progress.node(at);
        let Kind::Task(spec) = &node.op.kind else {
            return Ok(None);
        };
        let retry = spec.retry.as_ref();
        let limit = (node.op.attributes.retry).unwrap_or(retry.map_or(0, |retry| retry.limit));
        let cancelled = outcome.error == Some(workflow_graph::TaskError::Cancelled);
        if cancelled || outcome.attempt > limit {
            return Ok(None);
        }
        let bound = self.tasks[&outcome.id].2.clone();
        let attempt = outcome.attempt + 1;
        if let Some(test) = retry.and_then(|retry| retry.retry_if.as_ref()) {
            let index = self.progress.round_index(at);
            let argument = task::attempt_context(&bound, index, attempt, previous.clone());
            let context = engine::Context {
                document: &self.document,
                base: &self.base,
                javascript: &self.settings.cwl.javascript,
                scopes: &self.scopes,
                files: &self.file_area,
                printer: &self.settings.print_sink,
                simulated: self.launch.simulated,
                provider: self.files.as_deref(),
                remote: Some(&self.settings.cwl.remote),
                roots: self.settings.roots.as_ref(),
                environment: self.settings.snakemake.settings.environment.as_deref(),
                deliveries: &self.published,
                inputs: &self.given,
                nextflow: &self.scope_run,
            };
            match task::callback(&mut self.callbacks, &context, test, argument, &bound) {
                Ok(Json::Bool(true)) => {}
                Ok(Json::Bool(false)) => return Ok(None),
                Ok(other) => return Err(format!("retry_if gave {other}, not a bool")),
                Err(why) => return Err(format!("retry_if: {why}")),
            }
        }
        let task = self.attempt_task(at, outcome.id, &bound, (attempt, previous))?;
        if let Some(entry) = self.tasks.get_mut(&outcome.id) {
            entry.1 = task.clone();
        }
        Ok(Some(task))
    }

    /// Reads the outputs of a task op from its outcome. An attempt that is not accepted runs
    /// again while the op's `retry` allows it; then the op fails, or errors when the task
    /// could not run.
    fn complete_task(&mut self, outcome: &Outcome) -> Vec<Task> {
        let (at, task, bound) = &self.tasks[&outcome.id];
        let (at, node) = (*at, self.progress.node(*at));
        // The op of a stopped attempt was cancelled already.
        if matches!(self.progress.states[at], State::Ended(..)) {
            return Vec::new();
        }
        let Kind::Task(spec) = &node.op.kind else {
            return Vec::new();
        };
        let files = self.files.as_deref();
        let mut access = self.settings.cwl.access();
        access.assume_present = self.launch.simulated;
        let ended = task::Ended {
            outcome,
            files,
            bound,
            inputs: &task.inputs,
            simulated: self.launch.simulated,
            settings: &self.settings.cwl.javascript,
            access: &access,
        };
        // An attempt is judged by its own patch, like its success codes.
        let patch = self.patches.get(&outcome.id).cloned().unwrap_or_default();
        let (spec, _) = task::patched(spec, &node.op, &patch);
        let spec = &spec;
        let captured = task::capture(spec, &node.op.outputs, ended, &self.document.types);
        let context = engine::Context {
            document: &self.document,
            base: &self.base,
            javascript: &self.settings.cwl.javascript,
            scopes: &self.scopes,
            files: &self.file_area,
            printer: &self.settings.print_sink,
            simulated: self.launch.simulated,
            provider: self.files.as_deref(),
            remote: Some(&self.settings.cwl.remote),
            roots: self.settings.roots.as_ref(),
            environment: self.settings.snakemake.settings.environment.as_deref(),
            deliveries: &self.published,
            inputs: &self.given,
            nextflow: &self.scope_run,
        };
        let index = self.progress.round_index(at);
        let accepted = captured.and_then(|(values, empty)| match &spec.accept {
            None => Ok((values, empty)),
            Some(accept) => {
                let attempt = (bound, &values, index);
                let callbacks = &mut self.callbacks;
                match task::accepts(callbacks, &context, accept, attempt, outcome) {
                    Ok(true) => Ok((values, empty)),
                    Ok(false) => Err("the acceptance check does not hold".to_owned()),
                    Err(why) => Err(format!("the acceptance check: {why}")),
                }
            }
        });
        match accepted {
            Ok((values, empty)) => {
                self.accepted.insert((outcome.id, outcome.attempt));
                (self.progress).end_with(at, Status::Succeeded, values, empty);
                Vec::new()
            }
            Err(why) => {
                // A task that could not run says why in the last line of its error output.
                let said = outcome.stderr.trim().lines().last();
                let (status, mut why) = match (&outcome.error, said) {
                    (Some(_), Some(said)) => (Status::Errored, said.to_owned()),
                    (Some(_), None) => (Status::Errored, why),
                    (None, _) => (Status::Failed, why),
                };
                let ignore = (spec.retry.as_ref())
                    .is_some_and(|retry| retry.failure == wir::FailureRule::Ignore);
                let previous = json!({"status": status, "exit_code": outcome.exit_code,
                    "capture_error": why});
                match self.retry_task(at, outcome, previous) {
                    Ok(Some(task)) => return vec![task],
                    Ok(None) if ignore => {
                        let node = self.progress.node(at);
                        let empty = node.op.outputs.iter().map(|port| port.name.clone());
                        let empty = empty.collect();
                        (self.progress).end_with(at, Status::Succeeded, Map::new(), empty);
                        return Vec::new();
                    }
                    Ok(None) => {}
                    Err(problem) => why = problem,
                }
                let node = self.progress.node(at);
                let message = format!("op {}: {why}", node.path);
                self.progress.end(at, status, Map::new(), Some(message));
                Vec::new()
            }
        }
    }

    /// Starts the language driver of a native block as a child, with a job of the node's
    /// input values and a working folder of its own.
    fn start_native(
        &mut self,
        at: usize,
        native: &Native,
        bound: Map<String, Json>,
    ) -> Result<Vec<Task>, DriverError> {
        let path = self.progress.node(at).path.clone();
        let target = self.locate(&native.source)?;
        let configs = (native.configs.iter())
            .map(|id| self.locate(id))
            .collect::<Result<Vec<_>, _>>()?;
        // The job and output folders of the op stay below their roots, also through links that
        // are there, before any file of the op is written.
        let segments: Vec<&str> = path.split('/').collect();
        let confined = |root: &Path| -> Result<PathBuf, DriverError> {
            let failed = |error: std::io::Error| DriverError::new(format!("op {path}: {error}"));
            let place = workflow_graph::files::place(root, &segments).map_err(failed)?;
            if !root.to_string_lossy().contains("://") {
                let roots = workflow_graph::Roots::new([root.to_owned()]);
                roots.check(&place).map_err(failed)?;
            }
            Ok(place)
        };
        let folder = confined(&self.job_folder()?)?;
        let (job, values) = match native.language {
            Dialect::Nextflow => (folder.join("params.json"), nextflow::params(&bound)),
            // A Snakemake config file and an Argo parameter file take the values of params.
            Dialect::Snakemake => (folder.join("config.json"), nextflow::params(&bound)),
            Dialect::Argo => (folder.join("parameters.json"), nextflow::params(&bound)),
            Dialect::Wdl => {
                let ports = &self.progress.node(at).op.inputs;
                let values = wdl::pairs(bound.clone(), ports, &self.document.types);
                (folder.join("inputs.json"), wdl::job(values))
            }
            _ => (
                folder.join("job.json"),
                cwl::to_cwl(Json::Object(bound.clone())),
            ),
        };
        // No job file holds a secret: the params of a run with secret inputs reach a Nextflow
        // block in memory, as a job with a secret reaches a Galaxy block. Others refuse it.
        let secrets = &self.settings.secret_inputs;
        let held = match native.language {
            Dialect::Nextflow => !secrets.0.is_empty(),
            Dialect::Galaxy => secrets.found_in(&values),
            _ if secrets.found_in(&values) => {
                let message = format!("op {path}: this block cannot take secret inputs yet");
                return Err(DriverError::unsupported(message));
            }
            _ => false,
        };
        let written = std::fs::create_dir_all(&folder).and_then(|()| match held {
            true => Ok(()),
            false => std::fs::write(&job, values.to_string()),
        });
        written.map_err(|error| {
            DriverError::new(format!("cannot write {}: {error}", job.display()))
        })?;
        let output = confined(&self.output_root())?;
        let mut launch = Launch {
            target,
            inputs: (!held).then_some(job),
            profiles: native.profiles.clone(),
            configs,
            targets: native.entry.iter().cloned().collect(),
            scratch: self.launch.scratch.clone(),
            output_dir: Some(output.clone()),
            stub: self.launch.stub,
            simulated: self.launch.simulated,
            keep_going: self.launch.keep_going,
            ..Launch::default()
        };
        // A Snakefile block plans the jobs that the run it holds picks.
        let picks = !native.targets.is_empty() || native.config_values.is_some();
        let picks = picks || !native.until.is_empty() || !native.omit_from.is_empty();
        if (picks || !native.forcerun.is_empty() || native.forceall)
            && native.language != Dialect::Snakemake
        {
            let message = format!("op {path}: only Snakefile blocks take targets or job options");
            return Err(DriverError::unsupported(message));
        }
        if !native.targets.is_empty() {
            launch.targets = native.targets.clone();
        }
        if let Some(id) = &native.config_values {
            let values = snakemake_compiler::source_values(&self.document, id, &self.base);
            launch.params =
                values.map_err(|error| DriverError::new(format!("op {path}: {error}")))?;
        }
        launch.until = native.until.clone();
        launch.omit_from = native.omit_from.clone();
        launch.forcerun = native.forcerun.clone();
        launch.forceall = native.forceall;
        let mut child = Child::new(match native.language {
            Dialect::Cwl if !launch.profiles.is_empty() || !launch.configs.is_empty() => {
                let message = format!("op {path}: CWL blocks take no profiles or configs");
                return Err(DriverError::unsupported(message));
            }
            // Where the entry graph has outputs, as a compiled CWL workflow has, a CWL block
            // delivers into its job folder, and only the outputs reach the output folder.
            Dialect::Cwl => {
                if self.entry_outputs() {
                    launch.output_dir = Some(folder.join("results"));
                }
                cwl::block(&launch, &self.settings.cwl)?
            }
            // A Nextflow block runs as if launched in its output folder; a whole pipeline
            // that stayed native keeps the launch folder and output folder of the run.
            Dialect::Nextflow => {
                let node = self.progress.node(at);
                let entry =
                    (self.document.graphs.iter()).find(|graph| graph.name == self.document.entry);
                let whole = node.parent.is_none()
                    && node.op.origin.is_some()
                    && entry.is_some_and(|graph| graph.ops.len() == 1);
                let (launched, out) = match whole {
                    true => (
                        self.settings.nextflow.launch_folder()?,
                        self.launch.output_dir.clone(),
                    ),
                    false => (output, None),
                };
                (launch.output_dir, launch.scratch) = (out, folder);
                let mut driver = nextflow::block(&launch, &launched, &self.settings.nextflow)?;
                if held {
                    driver.use_inputs(values)?;
                }
                self.launched.insert(at, (launched, bound));
                driver
            }
            // A Snakefile block starts in its output folder, a project folder in itself.
            Dialect::Snakemake => {
                std::fs::create_dir_all(&output).map_err(|error| {
                    DriverError::new(format!("cannot make {}: {error}", output.display()))
                })?;
                snakemake::block(&launch, &output, &self.settings.snakemake)?
            }
            Dialect::Argo if !launch.profiles.is_empty() => {
                let message = format!("op {path}: Argo blocks take no profiles");
                return Err(DriverError::unsupported(message));
            }
            Dialect::Argo => {
                // A block that is the whole run hears `uwe resume`, as the run does; another
                // does not, since the requests name the steps of the run.
                let node = self.progress.node(at);
                let entry =
                    (self.document.graphs.iter()).find(|graph| graph.name == self.document.entry);
                let whole =
                    node.parent.is_none() && entry.is_some_and(|graph| graph.ops.len() == 1);
                let mut services = self.settings.argo.clone();
                if !whole {
                    services.resume = None;
                }
                argo::block(&launch, &services)?
            }
            Dialect::Wdl if !launch.profiles.is_empty() || !launch.configs.is_empty() => {
                let message = format!("op {path}: WDL blocks take no profiles or configs");
                return Err(DriverError::unsupported(message));
            }
            // A WDL block of an isolated run reads files where the run may.
            Dialect::Wdl => {
                let mut options = self.settings.wdl.clone();
                options.roots = options.roots.or_else(|| self.settings.roots.clone());
                wdl::block(&launch, &options)?
            }
            Dialect::Galaxy if !launch.profiles.is_empty() => {
                let message = format!("op {path}: Galaxy blocks take no profiles");
                return Err(DriverError::unsupported(message));
            }
            // Configs of a Galaxy block name folders of the tools of its workflow steps.
            Dialect::Galaxy => {
                let mut driver = crate::galaxy::block(&launch, &self.settings.galaxy)?;
                if held {
                    driver.use_inputs(values)?;
                }
                driver
            }
        });
        child.prepare(
            self.files.clone(),
            self.cancel.clone(),
            self.launch.simulated,
        )?;
        let last = &mut self.last;
        let tasks = child.start(&mut || {
            *last += 1;
            TaskId(*last)
        })?;
        self.children.push((at, child));
        Ok(self.adopt(self.children.len() - 1, tasks))
    }

    /// Records the owner of tasks a child asked for, under the op path, and ends the child
    /// once it has no work left.
    fn adopt(&mut self, index: usize, mut tasks: Vec<Task>) -> Vec<Task> {
        let (at, child) = &mut self.children[index];
        let node = self.progress.node(*at);
        for task in &mut tasks {
            self.owners.insert(task.id, index);
            mark(task, node, true);
        }
        if !child.busy() && !child.finished() {
            self.end_child(index);
        }
        tasks
    }

    /// Finishes a child, once, and binds its results to the node's outputs.
    fn end_child(&mut self, index: usize) {
        let (at, child) = &mut self.children[index];
        let at = *at;
        // A block whose op was cancelled already gives no results.
        if matches!(self.progress.states[at], State::Ended(..)) {
            child.stop();
            return;
        }
        self.ended = true;
        let finished = child.finish();
        let node = self.progress.node(at);
        let (path, defs) = (&node.path, &self.document.types);
        let finished = match (finished, self.launched.get(&at)) {
            (Ok(Some(emitted)), Some((folder, bound))) => {
                let targets = child.targets();
                let outputs = &node.op.outputs;
                let values = nextflow::outputs(emitted, targets, outputs, bound, folder, defs);
                values
                    .map(|values| Some(Json::Object(values)))
                    .map_err(DriverError::new)
            }
            (finished, _) => finished,
        };
        // A simulated CWL block reads made-up files, which can leave an output null.
        let lenient = self.launch.simulated
            && matches!(&node.op.kind, Kind::Native(native) if native.language == Dialect::Cwl);
        let formats = self.progress.formats.as_deref();
        let result = match finished {
            Ok(Some(Json::Object(results))) => {
                typed(&results, &node.op.outputs, (defs, formats), lenient)
                    .map_err(|port| format!("op {path}: output {port} does not fit its type"))
            }
            Ok(_) => Err(format!("op {path}: the block gave no results")),
            Err(error) => Err(format!("op {path}: {}", error.message)),
        };
        let retries = node.op.attributes.retry.unwrap_or(0);
        let retried = self.retried.get(&at).copied().unwrap_or(0);
        match result {
            Ok(values) => self.progress.end(at, Status::Succeeded, values, None),
            Err(message) if retried < retries => {
                tracing::warn!("uwe: {message}; the block runs again");
                self.retried.insert(at, retried + 1);
                self.retrying.push(at);
            }
            Err(message) => self
                .progress
                .end(at, Status::Failed, Map::new(), Some(message)),
        }
    }

    /// Starts a dialect task op through the adapter of its source context. An adapter that
    /// cannot start the op errors it.
    fn start_dialect(
        &mut self,
        at: usize,
        builder: &wir::TaskBuilder,
        bound: &Map<String, Json>,
    ) -> Result<Vec<Task>, DriverError> {
        let index = self.open_dialect(builder);
        let node = self.progress.node(at);
        let call = TaskCall {
            call: adapter::CallId(at),
            frame: adapter::frame(&self.progress, at),
            builder,
            op: &node.op,
            inputs: bound,
        };
        let last = &mut self.last;
        let started = index.and_then(|index| {
            let next = &mut || {
                *last += 1;
                TaskId(*last)
            };
            self.dialects.start(index, &call, next)
        });
        match started {
            Ok(changes) => Ok(self.take_changes(changes)),
            Err(error) if error.unsupported => Err(error),
            Err(error) => {
                let message = format!("op {}: {}", self.progress.node(at).path, error.message);
                (self.progress).end(at, Status::Errored, Map::new(), Some(message));
                Ok(Vec::new())
            }
        }
    }

    /// Ends an argo expr op with the text that the Argo adapter of its origin substitutes.
    fn argo_text(
        &mut self,
        at: usize,
        spec: &wir::Expr,
        bound: &Map<String, Json>,
    ) -> Result<Vec<Task>, DriverError> {
        let node = self.progress.node(at);
        let (path, output) = (node.path.clone(), node.op.outputs[0].clone());
        let source = node.op.origin.as_ref().map(|origin| origin.source.clone());
        let source = source.ok_or_else(|| DriverError::new(format!("op {path}: no origin")))?;
        if !self.texts.0.contains_key(&source) {
            let folder = self.job_folder()?.join(format!("argo-texts-{source}"));
            let (target, output) = (self.locate(&source)?, self.output_root());
            let configs = crate::argo::configs_of(&self.document, &source).into_iter();
            let configs = configs
                .map(|id| self.locate(&id))
                .collect::<Result<Vec<_>, _>>()?;
            let place = crate::argo::Place {
                source: &target,
                configs: &configs,
                folder: &folder,
                output: &output,
            };
            let (inputs, argo) = (&self.progress.inputs, &self.settings.argo);
            let adapter = crate::argo::load(&place, inputs, &self.launch, argo)?;
            self.texts.0.insert(source.clone(), adapter);
        }
        let Some(adapter) = self.texts.0.get_mut(&source) else {
            return Err(DriverError::new(format!("op {path}: no Argo adapter")));
        };
        let defs = &self.document.types;
        match crate::argo::evaluate(adapter, spec, bound, &output, defs) {
            Ok(value) => {
                let values = Map::from_iter([(output.name, value)]);
                self.progress.end(at, Status::Succeeded, values, None);
            }
            Err(why) => {
                let message = Some(format!("op {path}: {why}"));
                self.progress.end(at, Status::Failed, Map::new(), message);
            }
        }
        Ok(Vec::new())
    }

    /// The adapter of the source context of a builder, opened the first time.
    fn open_dialect(&mut self, builder: &wir::TaskBuilder) -> Result<usize, DriverError> {
        let task = builder.task();
        let name = adapter::builder_name(builder);
        let key = (
            name,
            task.source.clone(),
            task.profiles.clone(),
            task.configs.clone(),
        );
        if let Some(index) = self.dialects.find(&key) {
            return Ok(index);
        }
        let folder = self.job_folder()?.join(format!("{name}-{}", task.source));
        let configs = task.configs.iter().map(|id| self.locate(id));
        let opening = adapter::Opening {
            builder,
            sources: &self.document.sources,
            observers: (self.document.hooks.iter())
                .filter_map(|hook| match hook {
                    wir::Hook::Observe(observers) if observers.source == task.source => {
                        Some(observers)
                    }
                    _ => None,
                })
                .collect(),
            source: self.locate(&task.source)?,
            configs: configs.collect::<Result<_, _>>()?,
            inputs: &self.progress.inputs,
            launch: &self.launch,
            folder,
            output: self.output_root(),
            files: self.files.clone(),
            cancel: self.cancel.clone(),
        };
        let opened = self.settings.adapters.open(&opening)?;
        Ok(self.dialects.add(key, opened))
    }

    /// Ends the op instances that an adapter ended; the tasks it asks for, under their op.
    fn take_changes(&mut self, changes: Changes) -> Vec<Task> {
        let mut tasks = Vec::with_capacity(changes.tasks.len());
        let ended = |progress: &Progress, call: adapter::CallId| {
            matches!(progress.states[call.0], State::Ended(..))
        };
        let changes = Changes {
            tasks: (changes.tasks.into_iter())
                .filter(|(call, _)| !ended(&self.progress, *call))
                .collect(),
            ended: (changes.ended.into_iter())
                .filter(|(call, _)| !ended(&self.progress, *call))
                .collect(),
            ready: changes.ready,
        };
        // A ready daemon has its control result before it ends.
        for call in &changes.ready {
            self.progress.ready_daemon(call.0);
        }
        for (call, mut task) in changes.tasks {
            let prefixed = self.dialects.prefixed(task.id);
            mark(&mut task, self.progress.node(call.0), prefixed);
            tasks.push(task);
        }
        for (call, ending) in changes.ended {
            let node = self.progress.node(call.0);
            let (path, at) = (node.path.clone(), call.0);
            let failed = |why| Some(format!("op {path}: {why}"));
            match ending {
                Ending::Succeeded { values, empty } => {
                    let ports: Vec<wir::Port> = (node.op.outputs.iter())
                        .filter(|port| !empty.contains(&port.name))
                        .cloned()
                        .collect();
                    let formats = self.progress.formats.clone();
                    let defs = (&self.document.types[..], formats.as_deref());
                    match typed(&values, &ports, defs, false) {
                        Ok(values) => {
                            (self.progress).end_with(at, Status::Succeeded, values, empty);
                        }
                        Err(port) => {
                            let why = failed(format!("output {port} does not fit its type"));
                            self.progress.end(at, Status::Failed, Map::new(), why);
                        }
                    }
                }
                Ending::Skipped(values) => {
                    let (given, empty): (Vec<wir::Port>, Vec<wir::Port>) = (node.op.outputs)
                        .iter()
                        .cloned()
                        .partition(|port| values.contains_key(&port.name));
                    let empty = empty.into_iter().map(|port| port.name).collect();
                    let formats = self.progress.formats.clone();
                    let defs = (&self.document.types[..], formats.as_deref());
                    match typed(&values, &given, defs, false) {
                        Ok(values) => {
                            (self.progress).end_with(at, Status::Skipped, values, empty);
                        }
                        Err(port) => {
                            let why = failed(format!("output {port} does not fit its type"));
                            self.progress.end(at, Status::Failed, Map::new(), why);
                        }
                    }
                }
                Ending::Ignored(_) => {
                    let empty = node.op.outputs.iter().map(|port| port.name.clone());
                    let empty = empty.collect();
                    (self.progress).end_with(at, Status::Succeeded, Map::new(), empty);
                }
                Ending::Failed(why) => {
                    self.progress
                        .end(at, Status::Failed, Map::new(), failed(why))
                }
                Ending::Errored(why) => {
                    (self.progress).end(at, Status::Errored, Map::new(), failed(why));
                }
            }
        }
        tasks
    }

    /// Takes in the plan updates of every region, and ends the regions that settled; whether
    /// any moved. A region whose update cannot be adopted fails.
    fn step_regions(&mut self) -> bool {
        let mut moved = false;
        for at in self.regions.keys().copied().collect::<Vec<usize>>() {
            match self.step_region(at) {
                Ok(step) => moved |= step,
                Err(why) => {
                    regions::fail(&mut self.progress, &mut self.regions, at, why);
                    moved = true;
                }
            }
        }
        moved | regions::settle(&mut self.progress, &mut self.regions)
    }

    fn step_region(&mut self, at: usize) -> Result<bool, String> {
        let Some(mut region) = self.regions.remove(&at) else {
            return Ok(false);
        };
        let stepped = self.plan_region(&mut region, at);
        self.regions.insert(at, region);
        stepped
    }

    /// Adopts the plans of a region: those of its plan input, or those its planner gives
    /// first and after each instance ended, once no delivery of the run waits.
    fn plan_region(&mut self, region: &mut regions::Region, at: usize) -> Result<bool, String> {
        let mut updates = region.given(&mut self.progress, at)?;
        if let Some(planner) = region.spec.planner.clone() {
            let builder = adapter::planner_builder(&planner);
            let index = self.open_dialect(&builder).map_err(|error| error.message)?;
            let to_json = |update| serde_json::to_value(update).unwrap_or_default();
            if !std::mem::replace(&mut region.planned, true) {
                let call = adapter::RegionCall {
                    call: adapter::CallId(at),
                    frame: adapter::frame(&self.progress, at),
                    planner: &planner,
                    inputs: &region.bound,
                };
                let update = self.dialects.plan(index, &call);
                updates.push(to_json(update.map_err(|error| error.message)?));
            }
            let delivering = !self.delivering.is_empty() || self.dialects.delivering();
            for ended in region.ended(&self.progress, self.turn) {
                if delivering {
                    break;
                }
                let replanned =
                    self.dialects
                        .replan(index, adapter::CallId(at), (&ended.0, ended.1));
                updates.extend(replanned.map_err(|error| error.message)?.map(to_json));
            }
        }
        let moved = !updates.is_empty();
        let checks = (&self.document, &self.settings.adapters);
        for update in updates {
            region.adopt(&mut self.progress, checks, at, update)?;
        }
        let forwarded = region.forward(&mut self.progress, at)?;
        Ok(moved || forwarded)
    }

    /// Runs the hooks of the document at the end of the run, each kind once: the `complete`
    /// hooks, and the `error` hooks when it failed, also after `finish`; why hooks failed.
    fn run_hooks(&mut self, failure: Option<&str>) -> Vec<String> {
        let complete = !std::mem::replace(&mut self.hooked.0, true);
        let error = failure.is_some() && !std::mem::replace(&mut self.hooked.1, true);
        let context = engine::Context {
            document: &self.document,
            base: &self.base,
            javascript: &self.settings.cwl.javascript,
            scopes: &self.scopes,
            files: &self.file_area,
            printer: &self.settings.print_sink,
            simulated: self.launch.simulated,
            provider: self.files.as_deref(),
            remote: Some(&self.settings.cwl.remote),
            roots: self.settings.roots.as_ref(),
            environment: self.settings.snakemake.settings.environment.as_deref(),
            deliveries: &self.published,
            inputs: &self.given,
            nextflow: &self.scope_run,
        };
        let failed = (self.dialects.failed_task())
            .map(|(task, shown)| json!({"task": task.0, "shown": shown}));
        let argument = json!({"success": failure.is_none(), "error": failure,
            "start": self.started, "succeeded": self.succeeded + self.dialects.settled(),
            "failed": failed});
        // Hooks print, like a Nextflow `onComplete` that tells how the run ended.
        let mut hooks = Callbacks::printing();
        let mut problems = Vec::new();
        for (index, hook) in self.document.hooks.iter().enumerate() {
            let closure = match hook {
                wir::Hook::Complete(closure) if complete => closure,
                wir::Hook::Error(closure) if error => closure,
                _ => continue,
            };
            let mut closure = closure.clone();
            // A captured output of an op, also inside a call, takes the value it ended with.
            for binding in closure.captures.values_mut() {
                let wir::Binding::Output(end) = binding else {
                    continue;
                };
                let mut nodes = self.progress.plan.nodes.iter();
                let node = nodes.position(|node| end.op.as_deref() == Some(node.path.as_str()));
                let value = node.map(|at| self.progress.bound_output(at, &end.port));
                *binding = wir::Binding::Value(value.unwrap_or_default());
            }
            let body = wir::Body::Closure(closure);
            let arguments = (&["run"][..], std::slice::from_ref(&argument));
            let called = hooks.call(&context, &body, arguments, &self.progress.inputs);
            if let Err(why) = called {
                problems.push(format!("hook {index}: {why}"));
            }
        }
        problems
    }

    /// Where the document source `id` is: the checkout of a repository at the commit of a
    /// `git:` digest, a URL, or a path from the folder of the document.
    fn locate(&self, id: &str) -> Result<PathBuf, DriverError> {
        let source = (self.document.sources.iter())
            .find(|source| source.id == id)
            .ok_or_else(|| DriverError::new(format!("no source {id}")))?;
        let commit = (source.digest.as_deref()).and_then(|digest| digest.strip_prefix("git:"));
        Ok(match (source.location.contains("://"), commit) {
            (true, Some(commit)) => self.settings.repositories.fetch(&source.location, commit)?,
            (true, None) => PathBuf::from(&source.location),
            (false, _) => self.base.join(&source.location),
        })
    }

    /// Where the job files of the native blocks of this run are written.
    fn job_folder(&mut self) -> Result<PathBuf, DriverError> {
        if self.folder.is_none() {
            let scratch = &self.launch.scratch;
            let made = match scratch.as_os_str().is_empty() {
                true => tempfile::Builder::new().prefix("wir-").tempdir(),
                false => std::fs::create_dir_all(scratch)
                    .and_then(|()| tempfile::Builder::new().prefix("wir-").tempdir_in(scratch)),
            };
            let made = made.map_err(|error| DriverError::new(format!("no job folder: {error}")))?;
            self.folder = Some(made);
        }
        Ok(self
            .folder
            .as_ref()
            .map(|folder| folder.path().to_owned())
            .unwrap_or_default())
    }

    /// The folder of the results of the run; each native block delivers to its op path in it.
    fn output_root(&self) -> PathBuf {
        match &self.launch.output_dir {
            Some(folder) if folder.to_string_lossy().contains("://") => folder.clone(),
            Some(folder) => std::path::absolute(folder).unwrap_or(folder.clone()),
            None => std::env::current_dir().unwrap_or_default(),
        }
    }

    /// The input ports of the entry graph as a launch gives them: a stream input as the array
    /// of its items.
    fn given_ports(&self) -> Vec<wir::Port> {
        let entry = (self.document.graphs.iter()).find(|graph| graph.name == self.document.entry);
        let ports = entry.map_or(&[][..], |graph| graph.inputs.as_slice());
        (ports.iter())
            .map(|port| match port.flow.is_value() {
                true => port.clone(),
                false => wir::Port {
                    r#type: wir::Type::Array(wir::ArrayType {
                        items: Box::new(port.r#type.clone()),
                        nonempty: false,
                    }),
                    flow: wir::Flow::Value,
                    ..port.clone()
                },
            })
            .collect()
    }

    /// Hands an engine call that names a task to the child that owns the task.
    fn owner(&self, task: TaskId) -> Result<usize, DriverError> {
        (self.owners.get(&task).copied())
            .ok_or_else(|| DriverError::new(format!("task {task} is not a task of this run")))
    }
}

impl Driver for WirDriver {
    fn language(&self) -> Language {
        Language::Wir
    }

    fn start(&mut self) -> Result<Vec<Task>, DriverError> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        self.started = now.ok().and_then(|now| i64::try_from(now.as_millis()).ok());
        let entry = (self.document.graphs.iter()).find(|graph| graph.name == self.document.entry);
        let ports = entry
            .map(|graph| graph.inputs.as_slice())
            .unwrap_or_default();
        let given = self.given_ports();
        let remote = &self.settings.cwl.remote;
        let formats = self.progress.formats.clone();
        let file = match self.admitted.take() {
            Some(file) => Some(file),
            None => inputs::file(&self.launch)?,
        };
        let (secret, types) = (&self.settings.secret_inputs, &self.document.types);
        let data_only = data_only_inputs(&self.document);
        let (mut values, omitted) = inputs::read(
            (&self.launch, file),
            secret,
            (&given, &data_only),
            types,
            remote,
            formats.as_deref(),
        )?;
        let streams: Vec<String> = (ports.iter())
            .filter(|port| !port.flow.is_value())
            .map(|port| port.name.clone())
            .collect();
        self.progress.feed(&values, &streams)?;
        values.retain(|name, _| !streams.contains(name));
        self.given = values.clone();
        self.progress.inputs = values;
        self.progress.omitted_inputs = omitted;
        self.progress.activate(None)?;
        self.advance()
    }

    fn complete(&mut self, outcome: Outcome) -> Result<Vec<Task>, DriverError> {
        if self.tasks.contains_key(&outcome.id) {
            let mut tasks = self.complete_task(&outcome);
            tasks.extend(self.advance()?);
            return Ok(tasks);
        }
        if self.dialects.owns(outcome.id) {
            let last = &mut self.last;
            let changes = self.dialects.complete(outcome, &mut || {
                *last += 1;
                TaskId(*last)
            })?;
            let mut tasks = self.take_changes(changes);
            tasks.extend(self.advance()?);
            return Ok(tasks);
        }
        let index = self.owner(outcome.id)?;
        // A stopped child of a cancelled op takes no more outcomes.
        if self.children[index].1.finished() {
            return self.advance();
        }
        let last = &mut self.last;
        let tasks = self.children[index].1.complete(outcome, &mut || {
            *last += 1;
            TaskId(*last)
        })?;
        let mut tasks = self.adopt(index, tasks);
        tasks.extend(self.advance()?);
        Ok(tasks)
    }

    fn wake_at(&self) -> Option<Instant> {
        if self.ended || self.stepping {
            return Some(Instant::now());
        }
        let children = self
            .children
            .iter()
            .filter_map(|(_, child)| child.wake_at());
        children.chain(self.dialects.wake_at()).min()
    }

    fn wake(&mut self) -> Result<Vec<Task>, DriverError> {
        self.ended = false;
        let mut tasks = Vec::new();
        for index in 0..self.children.len() {
            if self.children[index]
                .1
                .wake_at()
                .is_some_and(|time| time <= Instant::now())
            {
                let last = &mut self.last;
                let woken = self.children[index].1.wake(&mut || {
                    *last += 1;
                    TaskId(*last)
                })?;
                tasks.extend(self.adopt(index, woken));
            }
        }
        let last = &mut self.last;
        let changes = self.dialects.wake(&mut || {
            *last += 1;
            TaskId(*last)
        })?;
        tasks.extend(self.take_changes(changes));
        tasks.extend(self.advance()?);
        Ok(tasks)
    }

    fn cancellations(&mut self) -> Vec<TaskId> {
        let mut tasks: Vec<TaskId> = (self.children.iter_mut())
            .flat_map(|(_, child)| child.cancellations())
            .collect();
        tasks.extend(self.dialects.cancellations());
        // The native blocks of cancelled ops stop with their tasks.
        for (at, child) in &mut self.children {
            let cancelled = matches!(
                self.progress.states[*at],
                State::Ended(Status::Cancelled, _)
            );
            if cancelled && !child.finished() {
                tasks.extend(child.stop());
            }
        }
        // The tasks of ops that a failed process cancelled stop too.
        let cancelled =
            |at: usize| matches!(self.progress.states[at], State::Ended(Status::Cancelled, _));
        let ops = (self.tasks.iter()).map(|(id, (at, ..))| (*id, *at));
        for (id, at) in ops.chain(self.dialects.tasks()) {
            if cancelled(at) && self.stopping.insert(id) {
                tasks.push(id);
            }
        }
        tasks
    }

    /// A task op hears of failures that no machine retry can mend, so that it errors and
    /// a dependency on `errored` can hold.
    fn handles_error(&self, task: TaskId, error: &ExecuteError) -> bool {
        if self.tasks.contains_key(&task) {
            return !error.retryable();
        }
        if self.dialects.owns(task) {
            return self.dialects.handles_error(task, error);
        }
        (self.owner(task)).is_ok_and(|index| {
            let child = &self.children[index].1;
            // A stopped block's cancelled attempt is no run error; its outcome is dropped.
            let stopped = child.finished() && matches!(error, ExecuteError::Cancelled);
            stopped || child.handles_error(task, error)
        })
    }

    fn started(&mut self, task: TaskId, attempt: u32) {
        self.dialects.started(task, attempt);
        if let Ok(index) = self.owner(task) {
            self.children[index].1.started(task, attempt);
        }
    }

    fn prepare_retry(&mut self, task: TaskId) -> Result<(), DriverError> {
        self.dialects.prepare_retry(task)?;
        if let Ok(index) = self.owner(task) {
            self.children[index].1.prepare_retry(task)?;
        }
        Ok(())
    }

    fn take_acceptance(&mut self, task: TaskId, attempt: u32) -> bool {
        let accepted = if self.tasks.contains_key(&task) {
            self.accepted.remove(&(task, attempt))
        } else if self.dialects.owns(task) {
            self.dialects.take_acceptance(task, attempt)
        } else {
            match self.owner(task) {
                Ok(index) => self.children[index].1.take_acceptance(task, attempt),
                Err(_) => false,
            }
        };
        // The run hooks hear how many tasks succeeded, like Nextflow's `workflow.stats`.
        self.succeeded += u64::from(accepted);
        accepted
    }

    fn finish(&mut self) -> Result<(), DriverError> {
        operator::cancel_all(&mut self.progress, &mut self.operators);
        for at in std::mem::take(&mut self.processes).into_keys() {
            let path = self.progress.node(at).path.clone();
            self.progress.end(at, Status::Cancelled, Map::new(), None);
            self.progress
                .failures
                .push(format!("op {path}: its rounds never ended"));
        }
        for at in self.regions.keys().copied().collect::<Vec<usize>>() {
            let why = "its plan never settled".to_owned();
            regions::fail(&mut self.progress, &mut self.regions, at, why);
        }
        for at in std::mem::take(&mut self.loops).into_keys() {
            let path = self.progress.node(at).path.clone();
            self.progress.end(at, Status::Cancelled, Map::new(), None);
            let failures = &mut self.progress.failures;
            failures.push(format!("op {path}: its runs never ended"));
        }
        for at in self.dialects.open_calls() {
            if matches!(self.progress.states[at], State::Ended(..)) {
                continue;
            }
            let path = self.progress.node(at).path.clone();
            self.progress.end(at, Status::Cancelled, Map::new(), None);
            let failures = &mut self.progress.failures;
            failures.push(format!("op {path}: its task never ended"));
        }
        let failure = self.progress.failures.first().cloned();
        if let Err(error) = self.dialects.end(failure.as_deref()) {
            self.progress.failures.push(error.message);
        }
        for index in 0..self.children.len() {
            if !self.children[index].1.finished() {
                self.end_child(index);
            }
        }
        // A run whose ops failed runs its hooks now; one that succeeded once its results stay.
        if let Some(failure) = self.progress.failures.first().cloned() {
            let problems = self.run_hooks(Some(&failure));
            self.progress.failures.extend(problems);
        }
        let failures = &self.progress.failures;
        if let Some(first) = failures.first() {
            return Err(DriverError::new(match failures.len() {
                1 => first.clone(),
                count => format!("{first}; and {} more ops failed", count - 1),
            }));
        }
        let entry = (self.document.graphs.iter()).find(|graph| graph.name == self.document.entry);
        let ports = entry.map_or(&[][..], |graph| &graph.outputs);
        let results = self.progress.outputs(ports).map_err(DriverError::new)?;
        if !self.launch.simulated {
            let mut results = Json::Object(results);
            let root = self.output_root();
            let mut planned = Vec::new();
            let mut places = BTreeMap::new();
            for target in (self.children.iter()).flat_map(|(_, child)| child.targets()) {
                let place = cwl_parser::iri::file_path(target).unwrap_or(PathBuf::from(target));
                places.insert(place.clone(), place);
            }
            // The files that adapters deliver at their end take their places first.
            for delivery in self.dialects.held() {
                let target = &delivery.target;
                let place = cwl_parser::iri::file_path(target).unwrap_or(PathBuf::from(target));
                places.insert(place, PathBuf::from(&delivery.location));
            }
            let sources = &self.document.sources;
            let wdl = !sources.is_empty() && sources.iter().all(|s| s.language == Dialect::Wdl);
            match (wdl, &mut results) {
                (true, Json::Object(outputs)) => {
                    for (name, value) in outputs.iter_mut() {
                        let folder = workflow_graph::files::place(&root, &[name])
                            .map_err(|error| DriverError::new(format!("output {name}: {error}")))?;
                        wdl_layout(value, (&root, &folder), &mut planned, &mut places)
                            .map_err(DriverError::new)?;
                    }
                }
                _ => deliver(&mut results, &root, &mut planned, &mut places)
                    .map_err(DriverError::new)?,
            }
            nested(&planned, &places).map_err(DriverError::new)?;
            self.delivering.extend(planned);
            if self.settings.print {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&results).unwrap_or_default()
                );
            }
            self.results = Some(results);
        }
        let problems = self.run_hooks(None);
        match problems.is_empty() {
            true => Ok(()),
            false => Err(DriverError::new(problems.join("; "))),
        }
    }

    fn failed(&mut self, error: &ExecuteError) -> Result<(), DriverError> {
        let mut problems = self.run_hooks(Some(&error.to_string()));
        if let Err(problem) = self.dialects.end(Some(&error.to_string())) {
            problems.push(problem.message);
        }
        for (_, child) in &mut self.children {
            if let Err(problem) = child.failed(error) {
                problems.push(problem.message);
            }
        }
        match problems.is_empty() {
            true => Ok(()),
            false => Err(DriverError::new(problems.join("; "))),
        }
    }

    fn deliveries(&mut self) -> Vec<Delivery> {
        let mut deliveries = std::mem::take(&mut self.delivering);
        let inner = self.folder.as_ref().map(|folder| folder.path().to_owned());
        for (_, child) in &mut self.children {
            for delivery in child.deliveries() {
                // A copy into the job folder is no result of the run, so the driver makes it.
                let internal = (inner.as_ref())
                    .is_some_and(|folder| Path::new(&delivery.target).starts_with(folder));
                let made = match (internal, &self.files) {
                    (true, Some(files)) => files.deliver(&delivery).is_ok(),
                    _ => false,
                };
                match made.then(|| child.delivered(&delivery)).flatten() {
                    Some(Ok(())) => {}
                    _ => deliveries.push(delivery),
                }
            }
        }
        deliveries.extend(self.dialects.deliveries());
        deliveries.extend(self.published.take());
        deliveries
    }

    fn delivered(&mut self, delivery: &Delivery) -> Result<(), DriverError> {
        // The stream op that waits for this delivery steps on the next wake.
        if self.published.acknowledge(delivery) {
            self.stepping = true;
            return Ok(());
        }
        if let Some(result) = self.dialects.delivered(delivery) {
            return result;
        }
        for (_, child) in &mut self.children {
            if let Some(result) = child.delivered(delivery) {
                return result;
            }
        }
        Ok(())
    }

    fn notes(&mut self) -> Vec<Note> {
        let mut notes: Vec<Note> = (self.children.iter_mut())
            .flat_map(|(_, child)| child.notes())
            .collect();
        notes.extend(self.dialects.notes());
        notes.extend(self.scope_run.notes());
        notes
    }

    fn use_files(&mut self, files: Arc<dyn Files>) {
        self.files = Some(files);
    }

    fn use_cancel(&mut self, cancel: CancellationToken) {
        // The CWL blocks share the local worker of the settings that have their token.
        if self.settings.cwl.javascript.worker.is_some() {
            self.settings.cwl.javascript.bind_cancel(cancel.clone());
        }
        self.cancel = Some(cancel);
    }

    fn results(&self) -> Option<Json> {
        self.results.clone()
    }

    /// The inputs of the entry graph from the types of its ports. Secret inputs count as
    /// given, and their values stay out.
    fn inputs(&mut self) -> Result<Option<Inputs>, DriverError> {
        let file = inputs::file(&self.launch)?;
        self.checked.clone_from(&file);
        self.shown(file).map(Some)
    }

    /// Keeps the inputs file that admission checked, with the File metadata that the checked
    /// values leave out, so that the run starts from it and never from a later version.
    fn use_inputs(&mut self, values: Json) -> Result<(), DriverError> {
        let file = match self.checked.take() {
            Some(file) => Some(file),
            None => inputs::file(&self.launch)?,
        };
        if self.shown(file.clone())?.values != values {
            return Err(DriverError::new(
                "the wir driver cannot apply normalized input values",
            ));
        }
        self.admitted = file;
        Ok(())
    }

    fn outputs(&mut self) -> Result<Option<Json>, DriverError> {
        let entry = (self.document.graphs.iter()).find(|graph| graph.name == self.document.entry);
        let ports = entry.map_or(&[][..], |graph| graph.outputs.as_slice());
        let (defs, annotations) = (&self.document.types, &self.settings.annotations);
        let schema = crate::schema::outputs(&self.document.entry, ports, defs, annotations);
        Ok(Some(schema))
    }

    /// A failure that no dependency waits for stops new ops unless the run keeps going; a
    /// block that drains stops new tasks of the whole run, as it would alone.
    fn draining(&self) -> bool {
        (!self.progress.failures.is_empty() && !self.launch.keep_going)
            || self.children.iter().any(|(_, child)| child.draining())
    }
}

impl WirDriver {
    /// The inputs of the entry graph with the values of an inputs file. A secret input that
    /// the host holds in memory is given and required by no schema, and no value shows it.
    fn shown(&self, file: Option<Json>) -> Result<Inputs, DriverError> {
        let ports = self.given_ports();
        let defs = &self.document.types;
        let data_only = data_only_inputs(&self.document);
        let given = inputs::given((&self.launch, file), (&ports, &data_only), defs)?;
        let secret = &self.settings.secret_inputs.0;
        let values: Map<String, Json> = (given.into_iter())
            .filter(|(name, _)| !secret.contains_key(name))
            .map(|(name, value)| {
                let port = ports.iter().find(|port| port.name == name);
                let keep_raw = data_only.contains(&name)
                    || port.is_some_and(|port| !inputs::holds_files(&port.r#type, defs));
                let shown = match keep_raw {
                    true => value,
                    false => crate::schema::plain(value),
                };
                (name, shown)
            })
            .collect();
        let title = &self.document.entry;
        let annotations = &self.settings.annotations;
        let mut schema = crate::schema::inputs(title, &ports, defs, annotations, &data_only);
        if let Some(Json::Array(required)) = schema.get_mut("required") {
            required.retain(|name| name.as_str().is_none_or(|name| !secret.contains_key(name)));
        }
        Ok(Inputs {
            schema,
            values: Json::Object(values),
            base: std::env::current_dir().unwrap_or_default(),
            read: None,
            // A simulated run without values makes up those of required inputs.
            assumes_values: self.launch.simulated && self.launch.inputs.is_none(),
            advisory: false,
            ignored: secret.keys().cloned().collect(),
        })
    }
}

/// Names a task under the name of its op when `prefixed`, and gives it the cache rule and place of
/// its op. A cache rule only makes reuse stricter, never overriding the native veto.
fn mark(task: &mut Task, node: &Node, prefixed: bool) {
    // A native task publishes as its language does, also for the tasks it reuses.
    let effects = &node.op.effects;
    let lineage = node.op.attributes.cache == Some(wir::Cache::Resume)
        || effects
            .iter()
            .any(|effect| !matches!(effect, Effect::Publish(_)));
    // A native op with a name runs one task, like a call of WDL, which takes its name and step.
    let named = matches!(node.op.kind, Kind::Native(_)) && node.op.attributes.name.is_some();
    if prefixed && named {
        (task.name, task.step) = (node.task_name(), node.step.clone());
    } else if prefixed {
        task.name = format!("{}: {}", node.name, task.name);
    }
    match node.op.attributes.cache {
        Some(wir::Cache::Never) => task.reuse = Reuse::Disabled,
        Some(wir::Cache::Rerun) if task.reuse != Reuse::Disabled => task.reuse = Reuse::Denied,
        _ if lineage && task.reuse == Reuse::Allowed => task.reuse = Reuse::Lineage,
        _ => {}
    }
    if let Some(place) = &node.op.attributes.place {
        task.site = Some(place.clone());
    }
    // The time of a native op caps each task of its block, below the limit of its language.
    if let (Kind::Native(_), Some(limit)) = (&node.op.kind, node.op.attributes.time) {
        let own = task.resources.time_seconds;
        task.resources.time_seconds = Some(own.map_or(limit, |own| own.min(limit)));
    }
}

/// The values of the output ports in `results`, widened to their types; else the name of a
/// port whose value does not fit, by the formats of the run as its inputs are. A `lenient` run
/// gives a null output a made-up value.
fn typed(
    results: &Map<String, Json>,
    ports: &[wir::Port],
    (defs, formats): (&[wir::TypeDef], Option<&crate::formats::FormatCheck>),
    lenient: bool,
) -> Result<Map<String, Json>, String> {
    (ports.iter())
        .map(|port| {
            let value = results.get(&port.name).cloned().unwrap_or_default();
            let value = widen(value, &port.r#type, defs);
            let fits = match formats {
                None => wir::fits(&value, &port.r#type, defs),
                Some(check) => {
                    let formats = |found: &str, wanted: &str| check.matches(found, wanted);
                    wir::fits_with(&value, &port.r#type, defs, &formats)
                }
            };
            match fits {
                true => Ok((port.name.clone(), value)),
                false if lenient && value.is_null() => {
                    let made = crate::expr::placeholder(&port.r#type, &port.name, defs);
                    Ok((port.name.clone(), made))
                }
                false => Err(port.name.clone()),
            }
        })
        .collect()
}

/// The scopes of the closures and expressions in the JSON form of an op kind.
fn scopes_in(value: &Json, found: &mut Vec<wir::Scope>) {
    match value {
        Json::Object(object) => {
            let scope = object
                .get("scope")
                .and_then(|scope| serde_json::from_value(scope.clone()).ok());
            found.extend(scope);
            object.values().for_each(|item| scopes_in(item, found));
        }
        Json::Array(items) => items.iter().for_each(|item| scopes_in(item, found)),
        _ => {}
    }
}

/// Delivers the files of one output of a lowered WDL document as the WDL driver does: to
/// `folder/`, or to `folder/<index>/` for many files. Files in `root` already stay there.
fn wdl_layout(
    value: &mut Json,
    (root, folder): (&Path, &Path),
    deliveries: &mut Vec<Delivery>,
    places: &mut BTreeMap<PathBuf, PathBuf>,
) -> Result<(), String> {
    let mut count = 0;
    each_file(value, &mut |_| count += 1);
    let mut index = 0;
    let mut result = Ok(());
    each_file(value, &mut |file| {
        let location = file
            .get("location")
            .and_then(Json::as_str)
            .unwrap_or_default();
        let local = cwl_parser::iri::file_path(location).unwrap_or(PathBuf::from(location));
        let place = match count {
            _ if local.starts_with(root) => root.to_owned(),
            1 => folder.to_owned(),
            _ => folder.join(index.to_string()),
        };
        index += 1;
        if result.is_ok() {
            result = deliver(file, &place, deliveries, places);
        }
    });
    result
}

/// Calls `visit` with each File and Directory object of a value, in order.
fn each_file(value: &mut Json, visit: &mut impl FnMut(&mut Json)) {
    match value {
        Json::Array(items) => items.iter_mut().for_each(|item| each_file(item, visit)),
        Json::Object(object) => match object.get("class").and_then(Json::as_str) {
            Some("File" | "Directory") => visit(value),
            _ => (object.values_mut()).for_each(|item| each_file(item, visit)),
        },
        _ => {}
    }
}

/// Delivers the files and folders of a result value that are not in the output folder yet,
/// like those of task ops, to `root` by their basenames, and names them there. `places` holds
/// the source path of each place in `root`; a later source of a taken name gets `<name>-<n>/`.
fn deliver(
    value: &mut Json,
    root: &Path,
    deliveries: &mut Vec<Delivery>,
    places: &mut BTreeMap<PathBuf, PathBuf>,
) -> Result<(), String> {
    match value {
        Json::Array(items) => {
            for item in items {
                deliver(item, root, deliveries, places)?;
            }
        }
        Json::Object(object) => {
            let class = object.get("class").and_then(Json::as_str);
            let location = object
                .get("location")
                .and_then(Json::as_str)
                .map(str::to_owned);
            let mut moved = None;
            if matches!(class, Some("File" | "Directory"))
                && let Some(location) = location
            {
                let local =
                    cwl_parser::iri::file_path(&location).unwrap_or(PathBuf::from(&location));
                let inferred = workflow_graph::files::basename(&local.to_string_lossy());
                let name = object.get("basename").and_then(Json::as_str);
                let name = name.unwrap_or(&inferred);
                let inside = local.starts_with(root);
                let place = match inside {
                    true => local.clone(),
                    false => numbered(root, name, &local, places)?,
                };
                if let Some(other) = places.insert(place.clone(), local.clone())
                    && other != local
                {
                    return Err(format!(
                        "two outputs go to {}; give their files different names",
                        place.display()
                    ));
                }
                if !inside {
                    let target = place.to_string_lossy().into_owned();
                    // A `file:` location, like a result of a CWL block, is delivered from its path.
                    let location = match cwl_parser::iri::file_path(&location) {
                        Some(_) => local.to_string_lossy().into_owned(),
                        None => location,
                    };
                    deliveries.push(Delivery {
                        location,
                        target: target.clone(),
                        mode: DeliveryMode::Merge,
                        overwrite: true,
                    });
                    object.insert("location".into(), Json::String(target));
                }
                moved = Some((local, place));
            } else if class == Some("Directory")
                && let Some(mut listing) = object.remove("listing")
            {
                // A folder without a location is made of what it lists.
                let name = object.get("basename").and_then(Json::as_str);
                let folder = numbered(root, name.unwrap_or("output"), Path::new(""), places)?;
                let shown = folder.display();
                if folder.is_symlink() {
                    return Err(format!("the output folder {shown} is a symbolic link"));
                }
                if !root.to_string_lossy().contains("://") {
                    std::fs::create_dir_all(&folder)
                        .map_err(|error| format!("cannot make {shown}: {error}"))?;
                }
                // Listed files take the place of their folder; an empty one takes it itself.
                if listing.as_array().is_some_and(Vec::is_empty) {
                    places.insert(folder.clone(), folder.clone());
                }
                deliver(&mut listing, &folder, deliveries, places)?;
                let location = Json::String(folder.to_string_lossy().into_owned());
                object.insert("location".into(), location);
                object.insert("listing".into(), listing);
                return Ok(());
            }
            for (key, item) in object.iter_mut() {
                match &moved {
                    // The listed files are delivered with their folder.
                    Some((source, place)) if key == "listing" => {
                        let remote_target = place.to_string_lossy().contains("://");
                        *item = crate::load::located(item.take(), &|location| {
                            let local_url = cwl_parser::iri::file_path(location);
                            let remote_source =
                                local_url.is_none() && storage::address::scheme(location).is_some();
                            let path = local_url.unwrap_or_else(|| PathBuf::from(location));
                            let inner = path.strip_prefix(source).ok()?;
                            let mut joined = place.clone();
                            for part in inner.components() {
                                let text = part.as_os_str().to_string_lossy();
                                let raw = match remote_source {
                                    true => storage::address::decode(&text),
                                    false => text.into_owned(),
                                };
                                match remote_target {
                                    true => joined.push(storage::address::encode(&raw)),
                                    false => joined.push(raw),
                                }
                            }
                            Some(joined.to_string_lossy().into_owned())
                        });
                    }
                    _ => deliver(item, root, deliveries, places)?,
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// The place of `name` in `root`. As the CWL driver does, a later file of a name that another
/// source has taken, or whose folder holds one, goes to a numbered folder.
fn numbered(
    root: &Path,
    name: &str,
    source: &Path,
    places: &BTreeMap<PathBuf, PathBuf>,
) -> Result<PathBuf, String> {
    // A basename like `../outside` never leads out of the output folder.
    let placed = |names: &[&str]| {
        workflow_graph::files::place(root, names)
            .map_err(|error| format!("the output file {name:?}: {error}"))
    };
    let taken = |place: &Path| {
        (places.range::<Path, _>((Bound::Included(place), Bound::Unbounded)))
            .take_while(|(other, _)| other.starts_with(place))
            .any(|(_, other)| other != source)
    };
    let mut place = placed(&[name])?;
    let mut number = 2;
    while taken(&place) {
        place = placed(&[&format!("{name}-{number}"), name])?;
        number += 1;
    }
    Ok(place)
}

/// Refuses a delivery to a place that holds, or lies in, another place of `places`: copying
/// it would replace the files below it, or the folder it lies in.
fn nested(deliveries: &[Delivery], places: &BTreeMap<PathBuf, PathBuf>) -> Result<(), String> {
    for delivery in deliveries {
        let place = Path::new(&delivery.target);
        let outer = (place.ancestors().skip(1)).find(|folder| places.contains_key(*folder));
        // Places below `place` follow it in the order of paths.
        let after = (Bound::Excluded(place), Bound::Unbounded);
        let inner = (places.range::<Path, _>(after).next())
            .map(|(path, _)| path.as_path())
            .filter(|path| path.starts_with(place));
        let pair = match (outer, inner) {
            (Some(outer), _) => Some((outer, place)),
            (None, Some(inner)) => Some((place, inner)),
            (None, None) => None,
        };
        if let Some((outer, inner)) = pair {
            return Err(format!(
                "outputs go to {} and to {} inside it; give their files different names",
                outer.display(),
                inner.display()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_escaping_basenames() {
        let folder = tempfile::tempdir().expect("a folder");
        let root = folder.path().join("out");
        let file =
            serde_json::json!({"class": "File", "location": "/store/a", "basename": "../outside"});
        let (mut value, mut deliveries, mut places) = (file, Vec::new(), BTreeMap::new());
        let error = deliver(&mut value, &root, &mut deliveries, &mut places).expect_err("escapes");
        assert!(error.contains("is not a plain file name"), "{error}");
        assert!(deliveries.is_empty() && places.is_empty());
        assert!(!folder.path().join("outside").exists());
    }

    #[test]
    fn delivers_address_names() {
        let folder = |name: &str| serde_json::json!({"class": "Directory", "location": name});
        let mut value = serde_json::json!([
            {"class": "File", "location": "aruna://bucket/dir/my%20input.txt?version=v7&node=a/b"},
            {"class": "File", "location": "https://host/input.txt?download=1#top"},
            folder("aruna://bucket/dir/?version=v7"),
            {"class": "File", "location": "/store/a?b#c%20d.txt"},
        ]);
        let (mut deliveries, mut places) = (Vec::new(), BTreeMap::new());
        deliver(&mut value, Path::new("/out"), &mut deliveries, &mut places).expect("delivers");
        let targets: Vec<&str> = deliveries.iter().map(|item| item.target.as_str()).collect();
        assert_eq!(
            targets,
            [
                "/out/my input.txt",
                "/out/input.txt",
                "/out/dir",
                "/out/a?b#c%20d.txt"
            ]
        );
    }

    #[test]
    fn names_listed_files() {
        let file = |path: &str| serde_json::json!({"class": "File", "location": path});
        let mut inner = file("file:///store/d/sub");
        inner["class"] = "Directory".into();
        inner["listing"] = serde_json::json!([file("/store/d/sub/c.txt")]);
        let mut value = file("/store/d");
        value["class"] = "Directory".into();
        value["listing"] = serde_json::json!([file("/store/d/b.txt"), inner]);
        let (mut deliveries, mut places) = (Vec::new(), BTreeMap::new());
        deliver(&mut value, Path::new("/out"), &mut deliveries, &mut places).expect("delivers");
        nested(&deliveries, &places).expect("one place");
        let targets: Vec<&str> = deliveries.iter().map(|item| item.target.as_str()).collect();
        assert_eq!(targets, ["/out/d"]);
        let listing = &value["listing"];
        assert_eq!(listing[0]["location"], "/out/d/b.txt");
        assert_eq!(listing[1]["location"], "/out/d/sub");
        assert_eq!(listing[1]["listing"][0]["location"], "/out/d/sub/c.txt");
    }

    #[test]
    fn delivers_literal_folders() {
        let root = tempfile::tempdir().expect("a folder");
        let file = |path: &str| serde_json::json!({"class": "File", "location": path});
        let folder = |name: &str, listing: Json| serde_json::json!({"class": "Directory", "basename": name, "listing": listing});
        let inner = folder("sub", Json::Array(vec![file("/store/c.txt")]));
        let mut value = folder("d", Json::Array(vec![file("/store/b.txt"), inner]));
        let (mut deliveries, mut places) = (Vec::new(), BTreeMap::new());
        deliver(&mut value, root.path(), &mut deliveries, &mut places).expect("delivers");
        let targets: Vec<&str> = deliveries.iter().map(|item| item.target.as_str()).collect();
        let place = |name: &str| root.path().join(name).to_string_lossy().into_owned();
        assert_eq!(targets, [place("d/b.txt"), place("d/sub/c.txt")]);
        assert_eq!(value["location"], place("d"));
        // Another folder of the name, listed or not, gets a numbered folder, as natively.
        let mut value = folder("d", Json::Array(vec![file("/store/other/b.txt")]));
        deliver(&mut value, root.path(), &mut deliveries, &mut places).expect("delivers");
        assert_eq!(value["listing"][0]["location"], place("d-2/d/b.txt"));
        let mut value = serde_json::json!({"class": "Directory", "location": "/store/d"});
        deliver(&mut value, root.path(), &mut deliveries, &mut places).expect("delivers");
        assert_eq!(value["location"], place("d-3/d"));
        nested(&deliveries, &places).expect("places of their own");
        let mut value = folder("empty", Json::Array(Vec::new()));
        deliver(&mut value, root.path(), &mut deliveries, &mut places).expect("delivers");
        assert!(root.path().join("empty").is_dir());
        let mut value = folder("empty", Json::Array(vec![file("/store/b.txt")]));
        deliver(&mut value, root.path(), &mut deliveries, &mut places).expect("delivers");
        assert_eq!(value["location"], place("empty-2/empty"));
        std::fs::remove_dir_all(root.path().join("d")).expect("removes the folder");
        places.clear();
        let away = tempfile::tempdir().expect("a folder");
        std::os::unix::fs::symlink(away.path(), root.path().join("d")).expect("links");
        let mut value = folder("d", Json::Array(vec![file("/store/b.txt")]));
        deliver(&mut value, root.path(), &mut deliveries, &mut places).expect_err("a link");
    }

    #[test]
    fn shared_data_only() {
        let folder = tempfile::tempdir().expect("a folder");
        let file_like = serde_json::json!({"class": "File", "path": "sample.txt"});
        let map_type = serde_json::json!({"map": {"key": "string", "value": "dynamic"}});
        let doc = serde_json::json!({
            "wir_version": "0.1",
            "entry": "main",
            "graphs": [
                {
                    "name": "body",
                    "inputs": [{"name": "cfg", "type": map_type, "default": file_like}],
                    "outputs": [],
                    "ops": [{
                        "path": "run",
                        "kind": {"task": {
                            "command": ["echo", {"input": "cfg"}],
                            "parameter_schema": {
                                "schema": {"type": "object", "properties": {"cfg": {"type": "object"}}},
                                "inputs": {"cfg": "cfg"}
                            }
                        }},
                        "inputs": [{"name": "cfg", "type": map_type}],
                        "outputs": []
                    }],
                    "edges": [{"from": {"port": "cfg"}, "to": {"op": "run", "port": "cfg"}}]
                },
                {
                    "name": "main",
                    "inputs": [
                        {"name": "cfg", "type": map_type},
                        {"name": "flag", "type": "bool"}
                    ],
                    "outputs": [],
                    "ops": [
                        {
                            "path": "first",
                            "kind": {"call": {"graph": "body"}},
                            "inputs": [{"name": "cfg", "type": map_type}],
                            "outputs": []
                        },
                        {
                            "path": "second",
                            "kind": {"call": {"graph": "body"}},
                            "inputs": [{"name": "cfg", "type": map_type}],
                            "outputs": []
                        },
                        {
                            "path": "third",
                            "kind": {"call": {"graph": "body"}},
                            "inputs": [{"name": "cfg", "type": map_type, "default": file_like}],
                            "outputs": []
                        },
                        {
                            "path": "guarded",
                            "kind": {"branch": {"body": "body", "condition": "flag"}},
                            "inputs": [
                                {"name": "flag", "type": "bool"},
                                {"name": "cfg", "type": map_type, "default": file_like}
                            ],
                            "outputs": []
                        },
                        {
                            "path": "mapped",
                            "kind": {"map": {"body": "body", "over": ["cfg"]}},
                            "inputs": [{
                                "name": "cfg",
                                "type": {"array": {"items": map_type}},
                                "default": [file_like]
                            }],
                            "outputs": []
                        }
                    ],
                    "edges": [
                        {"from": {"port": "cfg"}, "to": {"op": "first", "port": "cfg"}},
                        {"from": {"port": "cfg"}, "to": {"op": "second", "port": "cfg"}},
                        {"from": {"port": "flag"}, "to": {"op": "guarded", "port": "flag"}}
                    ]
                }
            ]
        });
        let path = folder.path().join("shared.wir.json");
        std::fs::write(&path, doc.to_string()).expect("writes wir");
        let parsed = wir::parse(&doc.to_string()).expect("parses wir");
        assert!(data_only_inputs(&parsed).contains("cfg"));
        let secret_file = serde_json::json!({"class": "File", "location": "/etc/passwd"});
        let mut secrets = Map::new();
        secrets.insert("cfg".into(), secret_file.clone());
        let launch = Launch {
            target: path,
            scratch: folder.path().join("scratch"),
            simulated: false,
            ..Launch::default()
        };
        let driver = WirDriver::new(
            &launch,
            Settings {
                secret_inputs: crate::inputs::SecretInputs(secrets),
                ..Settings::default()
            },
        )
        .expect("builds driver");
        assert_eq!(driver.settings.secret_inputs.0["cfg"], secret_file);
        let body = driver
            .document
            .graphs
            .iter()
            .find(|g| g.name == "body")
            .expect("body graph");
        assert_eq!(body.inputs[0].default, Some(file_like.clone()));
        let main = driver
            .document
            .graphs
            .iter()
            .find(|g| g.name == "main")
            .expect("main graph");
        for (op_name, want) in [
            ("third", file_like.clone()),
            ("guarded", file_like.clone()),
            ("mapped", serde_json::json!([file_like])),
        ] {
            let op = main.ops.iter().find(|o| o.path == op_name).expect("op");
            let port = op.inputs.iter().find(|p| p.name == "cfg").expect("cfg");
            assert_eq!(port.default, Some(want), "{op_name} default stayed raw");
        }
        let inputs_file = folder.path().join("in.json");
        std::fs::write(
            &inputs_file,
            serde_json::json!({"cfg": file_like, "flag": true}).to_string(),
        )
        .expect("writes inputs");
        let check_launch = Launch {
            target: launch.target,
            inputs: Some(inputs_file),
            scratch: folder.path().join("scratch-check"),
            ..Launch::default()
        };
        let mut check_driver = WirDriver::new(&check_launch, Settings::default()).expect("driver");
        let checked = check_driver
            .inputs()
            .expect("check inputs")
            .expect("inputs schema");
        assert_eq!(checked.values["cfg"], file_like);
    }

    #[test]
    fn encodes_remote_deliveries() {
        let file = |path: &str, name: &str| serde_json::json!({"class": "File", "location": path, "basename": name});
        let mut value = serde_json::json!([
            file("/store/a b.txt", "a b.txt"),
            file("/store/a%20b.txt", "a%20b.txt"),
            file("/store/a?b.txt", "a?b.txt"),
            file("/store/a#b.txt", "a#b.txt"),
            file("/store/100%.txt", "100%.txt"),
        ]);
        let (mut deliveries, mut places) = (Vec::new(), BTreeMap::new());
        deliver(
            &mut value,
            Path::new("s3://results"),
            &mut deliveries,
            &mut places,
        )
        .expect("delivers");
        let targets: Vec<&str> = deliveries.iter().map(|item| item.target.as_str()).collect();
        assert_eq!(
            targets,
            [
                "s3://results/a%20b.txt",
                "s3://results/a%2520b.txt",
                "s3://results/a%3Fb.txt",
                "s3://results/a%23b.txt",
                "s3://results/100%25.txt",
            ]
        );

        let mut remote_dir = serde_json::json!({
            "class": "Directory",
            "location": "s3://store/runs/1/d",
            "listing": [
                {"class": "File", "location": "s3://store/runs/1/d/a%20b.txt"},
                {"class": "File", "location": "s3://store/runs/1/d/a%2520b.txt"},
                {"class": "File", "location": "s3://store/runs/1/d/a%3Fb.txt"},
            ]
        });
        let (mut deliveries, mut places) = (Vec::new(), BTreeMap::new());
        deliver(
            &mut remote_dir,
            Path::new("/out"),
            &mut deliveries,
            &mut places,
        )
        .expect("delivers remote listing");
        assert_eq!(remote_dir["listing"][0]["location"], "/out/d/a b.txt");
        assert_eq!(remote_dir["listing"][1]["location"], "/out/d/a%20b.txt");
        assert_eq!(remote_dir["listing"][2]["location"], "/out/d/a?b.txt");

        let mut local_dir = serde_json::json!({
            "class": "Directory",
            "location": "/store/d",
            "listing": [
                {"class": "File", "location": "/store/d/a b.txt"},
                {"class": "File", "location": "/store/d/a%20b.txt"},
            ]
        });
        let (mut deliveries, mut places) = (Vec::new(), BTreeMap::new());
        deliver(
            &mut local_dir,
            Path::new("s3://results"),
            &mut deliveries,
            &mut places,
        )
        .expect("delivers local listing to s3");
        assert_eq!(
            local_dir["listing"][0]["location"],
            "s3://results/d/a%20b.txt"
        );
        assert_eq!(
            local_dir["listing"][1]["location"],
            "s3://results/d/a%2520b.txt"
        );
    }
}
