//! Advances workflow nodes and starts calls whose dependencies are ready.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::rc::Rc;

use argo_parser::model::{
    AnyString, Artifact, LifecycleHook, Parameter, Template, TemplateRef, WorkflowSpec,
};
use argo_parser::{Node, Position, Value as Yaml, decode};
use jiff::Timestamp;
use workflow_graph::{Files, Note, Outcome, Task, TaskId};

use crate::Options;
use crate::checks::cluster_only;
use crate::child::{Child, runs_workflow};
use crate::library::{Document, Kind as DocumentKind, Library};
use crate::merge::with_defaults;
use crate::node::{ArtifactValue, Location, NodeKind, NodeOutputs, NodeStatus, Phase, RetryCall};
use crate::start::{Given, Joined, joined_spec, workflow_name, workflow_parameters};
use crate::tags::Variables;
use crate::validate::{Base, Check, Supplied};
use crate::value::Value;
use crate::volumes::{Privates, Volumes};

/// Templates may call templates this many levels deep; deeper recursion is taken as endless.
pub(crate) const MAX_DEPTH: usize = 100;

/// A run asks for at most this many tasks, which stops endless loops of other kinds.
pub(crate) const MAX_TASKS: u64 = 100_000;

/// The start of the value of a workflow parameter that has none.
pub(crate) const PLACEHOLDER: &str = "placeholder_";

/// Argo's message for a template that `failFast` ended.
const FAIL_FAST: &str = "template has failed or errored children and failFast enabled";

/// The value of a parameter that has none: one word, like `placeholder_run_data`, so that a
/// `when` condition reads it as a string.
pub(crate) fn placeholder(name: &str) -> AnyString {
    let word: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    AnyString(format!("{PLACEHOLDER}{word}"))
}

/// A template after its arguments are applied and its tags substituted.
#[derive(Debug)]
pub(crate) struct Processed {
    pub node: Node,
    pub template: Template,
    pub context: Rc<Context>,
    pub artifacts: Vec<ArtifactValue>,
}

/// Where template names resolve: the workflow, or a WorkflowTemplate that a `templateRef`
/// reached.
#[derive(Debug)]
pub(crate) struct Context {
    pub label: String,
    pub path: PathBuf,
    pub templates: Vec<Node>,
}

impl Context {
    fn template(&self, name: &str) -> Option<&Node> {
        self.templates
            .iter()
            .find(|template| template.get("name").and_then(Node::as_str) == Some(name))
    }
}

/// What names a template: a step, a task, a hook or the entrypoint.
#[derive(Clone, Debug, Default)]
pub(crate) struct Holder {
    pub template: String,
    pub template_ref: Option<TemplateRef>,
    pub inline: Option<Node>,
}

impl Holder {
    pub fn named(template: &str) -> Self {
        Holder {
            template: template.to_owned(),
            ..Holder::default()
        }
    }

    pub fn of_hook(hook: &LifecycleHook) -> Self {
        Holder {
            template: hook.template.clone(),
            template_ref: hook.template_ref.clone(),
            inline: None,
        }
    }
}

/// The arguments of a template call.
#[derive(Clone, Debug, Default)]
pub(crate) struct Args {
    pub parameters: Vec<Parameter>,
    pub artifacts: Vec<ArtifactValue>,
}

/// One entry of an expanded step group or DAG task: a step or task after substitution, with
/// its node name and resolved artifacts.
#[derive(Debug)]
pub(crate) struct Expanded {
    pub name: String,
    pub holder: Holder,
    pub when: String,
    pub args: Args,
    pub continue_on: (bool, bool),
    pub hooks: BTreeMap<String, LifecycleHook>,
    pub on_exit: String,
    /// The error of the step or task, which makes its node an error.
    pub error: Option<String>,
}

/// Why a run cannot go on. Unsupported features stop the run; other failures become nodes
/// in the Error phase, as in Argo.
#[derive(Clone, Debug)]
pub(crate) struct Failure {
    pub message: String,
    pub unsupported: bool,
}

impl Failure {
    pub fn unsupported(message: impl Into<String>) -> Self {
        Failure {
            message: message.into(),
            unsupported: true,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Failure {
            message: message.into(),
            unsupported: false,
        }
    }
}

pub(crate) type Result<T> = std::result::Result<T, Failure>;

/// How a template is called.
#[derive(Clone, Debug, Default)]
pub(crate) struct Call {
    pub boundary: Option<usize>,
    pub inbound: Vec<TaskId>,
    pub depth: usize,
}

type Admissions = Vec<(i64, Rc<Cell<usize>>)>;

pub(crate) struct Run {
    pub workflow_name: String,
    pub options: Options,
    pub library: Rc<Library>,
    pub document: Rc<Document>,
    pub spec: WorkflowSpec,
    pub defaults: Option<Node>,
    pub root_context: Rc<Context>,
    contexts: HashMap<(PathBuf, usize), Rc<Context>>,
    pub globals: BTreeMap<String, String>,
    pub global_artifacts: BTreeMap<String, ArtifactValue>,
    pub entrypoint: String,
    pub arguments: Args,
    pub nodes: Vec<NodeStatus>,
    pub names: HashMap<String, usize>,
    pub tasks: HashMap<TaskId, (usize, usize)>,
    acceptance: HashSet<(TaskId, u32)>,
    workflow_active: Rc<Cell<usize>>,
    template_invocations: HashSet<usize>,
    template_active: HashMap<usize, usize>,
    resource_admissions: HashMap<usize, Admissions>,
    admissions: HashMap<TaskId, Admissions>,
    pub next_task: u64,
    pub emitted: Vec<Task>,
    pub changed: bool,
    pub warnings: Vec<String>,
    /// Artifact URLs that tasks wrote, and the local files that hold them.
    pub store: HashMap<String, PathBuf>,
    /// The files of the volumes that tasks mount, by volume.
    pub volumes: Volumes,
    /// The files of host paths that tasks got and that not everybody may read.
    pub private: Privates,
    /// The claims that the run made, from `volumeClaimTemplates` or resource templates.
    pub claims: BTreeSet<String>,
    pub first_failure: Option<String>,
    pub root: Option<usize>,
    pub exit_node: Option<usize>,
    pub hook_nodes: Vec<usize>,
    pub created: Timestamp,
    /// The workflows that resource templates of this run started.
    pub children: Vec<Child>,
    /// Resource nodes that wait for a child, and the child.
    pub watches: Vec<(usize, usize)>,
    /// How deep this run is among workflows that start workflows: 0 for the run itself.
    pub nesting: usize,
    /// The tasks that the root waits for: those before the resource node of a child.
    pub inbound: Vec<TaskId>,
    /// The markers found since the engine last asked, for the graph.
    pub notes: Vec<Note>,
    /// The files of the tasks, where a real executor keeps them; outputs that the run reads,
    /// like output parameters, are read through them.
    pub files: Option<std::sync::Arc<dyn Files>>,
    pub clock: std::time::Instant,
    pub waits: HashMap<usize, std::time::Instant>,
    pub deadlines: HashMap<usize, crate::timers::Limit>,
    pub workflow_limit: Option<std::time::Instant>,
    pub stopped: bool,
    /// The Git checkouts that artifacts ask for, by their address.
    pub git_sources: HashMap<String, crate::GitSource>,
    /// The requests of `uwe resume` that arrived since the run last went on.
    pub requests: Vec<crate::resume::Request>,
    /// Whether the workflow waits for `uwe resume` before it starts (`spec.suspend`).
    pub held: bool,
    pub expired: HashMap<usize, String>,
    pub cancel_tasks: Vec<TaskId>,
    pub locks: crate::sync::SharedLocks,
    pub lock_wait: bool,
    lock_id: u64,
    pub archives: Option<tempfile::TempDir>,
    /// Folders of the run's own: writable copies of volumes and unpacked input artifacts.
    pub folders: Option<tempfile::TempDir>,
    /// Output files that Argo would store as they are (`archive: none`), not as tarballs.
    pub raw_outputs: HashSet<PathBuf>,
    pub packed: HashMap<(usize, String), PathBuf>,
    pub deliveries: Vec<workflow_graph::Delivery>,
}

/// The text of an output file of a task, read through `files` when the run has them.
pub fn output_text(files: Option<&dyn Files>, location: &str) -> std::io::Result<String> {
    let bytes = workflow_graph::files::read(files, location)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

impl Run {
    pub(crate) fn lock_owner(&self, owner: &str) -> String {
        format!("{}:{owner}", self.lock_id)
    }

    /// The text of an output file of a task, read through the files of the run when available.
    pub fn read_output(&self, location: &str) -> std::io::Result<String> {
        output_text(self.files.as_deref(), location)
    }

    /// The output artifacts that the steps of the run made as files, by the name of the step's
    /// node and the name of the artifact.
    pub(crate) fn output_artifacts(&self) -> Vec<(&str, &str, &std::path::Path)> {
        let mut found = Vec::new();
        for (index, node) in self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.kind == NodeKind::Pod)
        {
            for artifact in &node.outputs.artifacts {
                if let Some(Location::File(path)) = &artifact.location {
                    let path = self
                        .packed
                        .get(&(index, artifact.name.clone()))
                        .unwrap_or(path);
                    found.push((node.name.as_str(), artifact.name.as_str(), path.as_path()));
                }
            }
        }
        found
    }

    pub fn new(
        document: Rc<Document>,
        library: Rc<Library>,
        options: Options,
    ) -> std::result::Result<Run, Failure> {
        let created = options.now.unwrap_or_else(Timestamp::now);
        let mut warnings = Vec::new();
        let Joined {
            spec: spec_node,
            path: context_path,
            metadata,
        } = joined_spec(&document, &library)?;
        let (mut spec, _) = decode::<WorkflowSpec>(&spec_node)
            .map_err(|error| Failure::error(format!("spec: {error}")))?;
        let workflow_name = workflow_name(&document, metadata.as_ref());
        let entrypoint = options
            .entrypoint
            .clone()
            .filter(|entrypoint| !entrypoint.is_empty())
            .unwrap_or_else(|| spec.entrypoint.clone());
        if entrypoint.is_empty() {
            return Err(Failure::error("spec.entrypoint is required"));
        }
        let templates = match spec_node.get("templates").map(|node| &node.value) {
            Some(Yaml::Sequence(templates)) => templates.clone(),
            _ => Vec::new(),
        };
        let root_context = Rc::new(Context {
            label: String::new(),
            path: context_path,
            templates,
        });
        let entry = root_context.template(&entrypoint);
        let Given {
            parameters,
            entry_artifacts,
        } = workflow_parameters(
            &spec,
            entry,
            &options,
            (&library, &document.path, document.namespace()),
            &mut warnings,
        )?;
        spec.arguments.parameters = parameters;
        // The workflow is checked as Argo checks it when it is submitted, with the parameters
        // and artifacts it got.
        let mut supplied = spec.arguments.clone();
        for name in &entry_artifacts {
            supplied.artifacts.push(Artifact {
                name: name.clone(),
                ..Artifact::default()
            });
        }
        let base = Rc::new(Base::new(
            String::new(),
            root_context.path.clone(),
            &spec_node,
            document.kind,
        ));
        let mut check = Check::new(&library);
        check.metadata(metadata.as_ref());
        let entry = Some((entrypoint.as_str(), Supplied::Arguments(&supplied)));
        if let Err(message) = check.spec(&spec, &base, entry, false) {
            return Err(if check.unsupported() {
                Failure::unsupported(message)
            } else {
                Failure::error(message)
            });
        }
        static LOCK_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let locks = options.locks.clone();
        let mut run = Run {
            workflow_name,
            options,
            library,
            document: Rc::clone(&document),
            spec,
            defaults: spec_node.get("templateDefaults").cloned(),
            root_context,
            contexts: HashMap::new(),
            globals: BTreeMap::new(),
            global_artifacts: BTreeMap::new(),
            entrypoint,
            arguments: Args::default(),
            nodes: Vec::new(),
            names: HashMap::new(),
            tasks: HashMap::new(),
            acceptance: HashSet::new(),
            workflow_active: Rc::new(Cell::new(0)),
            template_invocations: HashSet::new(),
            template_active: HashMap::new(),
            resource_admissions: HashMap::new(),
            admissions: HashMap::new(),
            next_task: 1,
            emitted: Vec::new(),
            changed: false,
            warnings: Vec::new(),
            notes: Vec::new(),
            files: None,
            clock: std::time::Instant::now(),
            waits: HashMap::new(),
            deadlines: HashMap::new(),
            workflow_limit: None,
            stopped: false,
            requests: Vec::new(),
            git_sources: HashMap::new(),
            held: false,
            expired: HashMap::new(),
            cancel_tasks: Vec::new(),
            locks,
            lock_wait: false,
            lock_id: LOCK_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            archives: None,
            folders: None,
            raw_outputs: HashSet::new(),
            packed: HashMap::new(),
            deliveries: Vec::new(),
            store: HashMap::new(),
            volumes: Volumes::new(),
            private: Privates::new(),
            claims: BTreeSet::new(),
            first_failure: None,
            root: None,
            exit_node: None,
            hook_nodes: Vec::new(),
            created,
            children: Vec::new(),
            watches: Vec::new(),
            nesting: 0,
            inbound: Vec::new(),
        };
        for warning in warnings {
            run.warn(warning);
        }
        run.set_globals(metadata.as_ref());
        run.arm_workflow()?;
        run.warn_ignored(&spec_node);
        let mut artifacts = Vec::new();
        for artifact in run.spec.arguments.artifacts.clone() {
            artifacts.push(run.artifact_value(&artifact)?);
        }
        for name in entry_artifacts {
            let url = format!("placeholder://{name}");
            run.warn(format!(
                "input artifact {name} of the entrypoint is not supplied; using `{url}`"
            ));
            artifacts.push(ArtifactValue {
                name,
                path: String::new(),
                location: Some(Location::Url(url)),
                optional: false,
                directory: false,
            });
        }
        run.arguments = Args {
            parameters: run.spec.arguments.parameters.clone(),
            artifacts,
        };
        // Globals reach the spec outside the templates, like the exit handler's arguments.
        let variables = Variables::new(run.globals.clone());
        let mut hooks = run.spec.hooks.clone();
        for hook in hooks.values_mut() {
            for parameter in &mut hook.arguments.parameters {
                if let Some(value) = &mut parameter.value {
                    value.0 =
                        crate::tags::replace(&value.0, &variables, true).map_err(Failure::error)?;
                }
            }
        }
        run.spec.hooks = hooks;
        // A suspended workflow starts on `uwe resume`, as on `argo resume`.
        let suspended =
            (spec_node.get("suspend")).is_some_and(|node| node.value == Yaml::Bool(true));
        if suspended && !run.options.assume_inputs {
            if run.options.resume.is_none() {
                return Err(Failure::unsupported(
                    "spec.suspend needs `uwe resume`, which this run cannot hear",
                ));
            }
            run.held = true;
            let name = run.run_name();
            run.warn(format!(
                "the workflow is suspended until `uwe resume {name}`"
            ));
        }
        Ok(run)
    }

    pub fn warn(&mut self, message: String) {
        if !self.warnings.contains(&message) {
            if self.options.print_warnings {
                eprintln!("WARN: {message}");
            }
            self.warnings.push(message);
        }
    }

    /// Runs passes until one changes nothing, then hands out the tasks asked for.
    pub fn operate(&mut self) -> Result<Vec<Task>> {
        if !self.options.assume_inputs {
            self.clock = std::time::Instant::now();
        }
        self.take_requests();
        if self.held && self.requests.iter().any(|request| request.step.is_none()) {
            self.held = false;
        }
        loop {
            self.changed = false;
            self.lock_wait = false;
            if !self.held {
                self.pass()?;
            }
            if !self.changed {
                break;
            }
        }
        // Like `argo resume`, a request is for the steps that are suspended when it comes.
        self.requests.clear();
        Ok(std::mem::take(&mut self.emitted))
    }

    pub fn wake_at(&self) -> Option<std::time::Instant> {
        self.waits
            .values()
            .copied()
            .chain(self.deadlines.values().map(|limit| limit.at))
            .chain(self.workflow_limit)
            .chain(self.held.then(|| self.clock + crate::resume::POLL))
            .chain(
                self.lock_wait
                    .then(|| self.clock + std::time::Duration::from_millis(10)),
            )
            .chain(self.children.iter().filter_map(|child| child.run.wake_at()))
            .min()
    }

    pub fn active_tasks(&self) -> bool {
        !self.tasks.is_empty() || self.children.iter().any(|child| child.run.active_tasks())
    }

    pub fn wake(&mut self, now: std::time::Instant) -> Result<Vec<Task>> {
        self.clock = self.clock.max(now);
        for child in 0..self.children.len() {
            self.step_child(child, |run| run.wake(now))?;
        }
        self.operate()
    }

    fn pass(&mut self) -> Result<()> {
        self.expire();
        for child in 0..self.children.len() {
            self.step_child(child, Run::operate)?;
        }
        if !self.stopped && !self.lock_workflow()? {
            return Ok(());
        }
        let root = match self.root {
            Some(root) => {
                if !self.nodes[root].phase.fulfilled() {
                    self.reenter(root)?;
                }
                root
            }
            None => {
                let name = self.workflow_name.clone();
                let holder = Holder::named(&self.entrypoint.clone());
                let context = Rc::clone(&self.root_context);
                let args = self.arguments.clone();
                let call = Call {
                    inbound: self.inbound.clone(),
                    ..Call::default()
                };
                let root = self.execute_template(&name, &holder, &context, &args, &call)?;
                self.root = Some(root);
                root
            }
        };
        self.workflow_hooks(false)?;
        if !self.nodes[root].phase.fulfilled() {
            return Ok(());
        }
        self.workflow_hooks(true)?;
        self.exit_handler(root)?;
        if !self.busy()
            && self
                .exit_node
                .is_none_or(|index| self.nodes[index].phase.fulfilled())
            && self
                .hook_nodes
                .iter()
                .all(|&index| self.nodes[index].phase.fulfilled())
        {
            self.workflow_limit = None;
            self.locks.lock().release(&self.lock_owner("workflow"));
        }
        Ok(())
    }

    /// Calls a template: the node exists already and goes on, or it is made now.
    pub fn execute_template(
        &mut self,
        name: &str,
        holder: &Holder,
        context: &Rc<Context>,
        args: &Args,
        call: &Call,
    ) -> Result<usize> {
        if let Some(&index) = self.names.get(name) {
            if !self.nodes[index].phase.fulfilled() {
                self.reenter(index)?;
            }
            return Ok(index);
        }
        if self.stopped && !name.contains(".onExit") {
            return Ok(self.end_node(
                name,
                Phase::Failed,
                call,
                "Step exceeded its deadline".into(),
            ));
        }
        if call.depth > MAX_DEPTH {
            let template = holder
                .template_ref
                .as_ref()
                .map_or(holder.template.as_str(), |reference| {
                    reference.template.as_str()
                });
            return Err(Failure::error(format!(
                "templates call each other more than {MAX_DEPTH} levels deep, at template {template} of step {}; the recursion does not end",
                display_name(name)
            )));
        }
        let (context, template) = match self.resolve(holder, context) {
            Ok(found) => found,
            Err(message) => return Ok(self.error_node(name, "", call, message)),
        };
        let template = match &self.defaults {
            Some(defaults) => with_defaults(&template, defaults),
            None => template,
        };
        let template_name = template
            .get("name")
            .and_then(Node::as_str)
            .unwrap_or("")
            .to_owned();
        let processed = match self.process_args(name, &template, &context, args, None) {
            Ok(processed) => Rc::new(processed),
            Err(failure) if failure.unsupported => return Err(failure),
            Err(failure) => {
                return Ok(self.error_node(name, &template_name, call, failure.message));
            }
        };
        let strategy = processed
            .template
            .retry_strategy
            .clone()
            .or_else(|| self.spec.retry_strategy.clone());
        if let Some(strategy) = strategy {
            let index = self.new_node(name, NodeKind::Retry, &template_name, call);
            self.nodes[index].retry = Some(Rc::new(RetryCall {
                processed,
                strategy,
            }));
            self.continue_retry(index)?;
            return Ok(index);
        }
        let index = self.new_node(name, NodeKind::Pod, &template_name, call);
        self.start_node(index, processed)?;
        Ok(index)
    }

    /// Starts a node for its processed template.
    pub(crate) fn start_node(&mut self, index: usize, processed: Rc<Processed>) -> Result<()> {
        let template = &processed.template;
        // Templates that a tag chose come here without the checks at the start.
        if let Some(reason) = cluster_only(template) {
            return Err(Failure::unsupported(reason));
        }
        let kind = if !template.steps.is_empty() || processed.node.get("steps").is_some() {
            NodeKind::Steps
        } else if template.dag.is_some() {
            NodeKind::Dag
        } else if template.suspend.is_some() {
            NodeKind::Suspend
        } else if template.container.is_some()
            || template.script.is_some()
            || template.container_set.is_some()
            || template.resource.is_some()
            || template.http.is_some()
            || template.data.is_some()
        {
            NodeKind::Pod
        } else if template.plugin.is_some() {
            NodeKind::Plugin
        } else {
            let message = format!(
                "template {} has no type: it needs container, script, steps, dag or another",
                self.nodes[index].template
            );
            self.fail(index, Phase::Error, message);
            return Ok(());
        };
        self.nodes[index].kind = kind;
        self.nodes[index].processed = Some(Rc::clone(&processed));
        self.arm_template(index)?;
        if !self.admit_template(index) {
            return Ok(());
        }
        if !self.lock_template(index, &processed)? {
            return Ok(());
        }
        if self.nodes[index].phase == Phase::Pending
            && matches!(kind, NodeKind::Steps | NodeKind::Dag)
        {
            self.set_phase(index, Phase::Running, String::new());
        }
        self.nodes[index].daemoned = template.daemon == Some(true);
        if template.resource.is_some() && !self.resource_admissions.contains_key(&index) {
            if !self.admit(index) {
                return Ok(());
            }
            let limits = self.admission_limits();
            for (_, active) in &limits {
                active.set(active.get() + 1);
            }
            self.resource_admissions.insert(index, limits);
        }
        match kind {
            NodeKind::Steps => self.execute_steps(index),
            NodeKind::Dag => self.execute_dag(index),
            NodeKind::Suspend => {
                self.arm_active(index);
                self.suspend(index)
            }
            NodeKind::Plugin => self.start_plugin(index),
            _ if template.resource.as_ref().is_some_and(runs_workflow) => {
                self.start_workflow(index)
            }
            _ if template.resource.is_some() => self.start_claim(index),
            _ => self.start_pod(index),
        }
    }

    /// Goes on with a node that runs.
    pub fn reenter(&mut self, index: usize) -> Result<()> {
        if self.nodes[index].kind == NodeKind::Retry {
            return self.continue_retry(index);
        }
        if self.nodes[index].phase == Phase::Pending {
            if let Some(processed) = self.nodes[index].processed.clone() {
                return self.start_node(index, processed);
            }
            return Ok(());
        }
        match self.nodes[index].kind {
            NodeKind::Steps => self.execute_steps(index),
            NodeKind::Dag => self.execute_dag(index),
            NodeKind::Retry => self.continue_retry(index),
            NodeKind::Suspend => self.suspend(index),
            NodeKind::TaskGroup => self.continue_group(index),
            _ => Ok(()),
        }
    }

    /// Ends a loop over no items: skipped, with empty lists as its result and output
    /// parameters, which is what later steps that read the loop's outputs get.
    pub fn empty_loop(
        &mut self,
        name: &str,
        holder: &Holder,
        context: &Rc<Context>,
        call: &Call,
    ) -> usize {
        let index = self.end_node(
            name,
            Phase::Skipped,
            call,
            "Skipped, empty params".to_owned(),
        );
        let mut outputs = NodeOutputs {
            result: Some("[]".to_owned()),
            ..NodeOutputs::default()
        };
        if let Ok((_, template)) = self.resolve(holder, context)
            && let Ok((typed, _)) = decode::<Template>(&template)
        {
            for parameter in typed.outputs.parameters {
                outputs.parameters.push((parameter.name, "[]".to_owned()));
            }
        }
        self.nodes[index].outputs = outputs;
        index
    }

    /// Gives a skipped or omitted node the outputs that Argo's `addSkippedNodeOutputsToScope`
    /// gives it: the declared `valueFrom.default` of its output parameters, and for steps empty
    /// placeholders for its output artifacts. Outputs without a default stay absent.
    pub fn skipped_outputs(
        &mut self,
        index: usize,
        holder: &Holder,
        context: &Rc<Context>,
        artifacts: bool,
    ) {
        if !matches!(self.nodes[index].phase, Phase::Skipped | Phase::Omitted) {
            return;
        }
        let Ok((_, template)) = self.resolve(holder, context) else {
            return;
        };
        let Ok((typed, _)) = decode::<Template>(&template) else {
            return;
        };
        let mut outputs = NodeOutputs::default();
        for parameter in &typed.outputs.parameters {
            if let Some(default) = parameter
                .value_from
                .as_ref()
                .and_then(|from| from.default.as_ref())
            {
                outputs
                    .parameters
                    .push((parameter.name.clone(), default.0.clone()));
            }
        }
        if artifacts {
            for artifact in &typed.outputs.artifacts {
                outputs.artifacts.push(ArtifactValue {
                    name: artifact.name.clone(),
                    path: artifact.path.clone(),
                    location: None,
                    optional: true,
                    directory: false,
                });
            }
        }
        self.nodes[index].outputs = outputs;
    }

    fn suspend(&mut self, index: usize) -> Result<()> {
        let Some(processed) = self.nodes[index].processed.clone() else {
            return Ok(());
        };
        let duration = (processed.template.suspend.as_ref())
            .and_then(|suspend| suspend.duration.as_ref())
            .filter(|duration| !duration.0.is_empty());
        let mut supplied = std::collections::BTreeMap::new();
        if let Some(duration) = duration {
            let duration = crate::resources::duration(&duration.0)
                .ok_or_else(|| Failure::error("suspend.duration has invalid duration format"))?;
            let at = self.nodes[index]
                .started_at
                .checked_add(duration)
                .ok_or_else(|| Failure::error("suspend.duration overflow"))?;
            if self.clock < at {
                self.waits.insert(index, at);
                return Ok(());
            }
        } else if self.options.assume_inputs {
            self.warn(format!(
                "step {} waits for `uwe resume` in a real run",
                display_name(&self.nodes[index].name)
            ));
        } else if self.options.resume.is_none() {
            return Err(Failure::unsupported(
                "suspend without duration needs `uwe resume`, which this run cannot hear",
            ));
        } else {
            let Some(request) = self.request_for(index) else {
                if !self.waits.contains_key(&index) {
                    self.warn(format!(
                        "step {} is suspended until `uwe resume {} {}`",
                        display_name(&self.nodes[index].name),
                        self.run_name(),
                        self.resume_name(index)
                    ));
                }
                self.waits.insert(index, self.clock + crate::resume::POLL);
                return Ok(());
            };
            self.waits.remove(&index);
            supplied = request.outputs;
        }
        let mut parameters = Vec::new();
        for parameter in &processed.template.outputs.parameters {
            let given = supplied.get(&parameter.name).cloned().map(AnyString);
            let supplied = parameter.value_from.as_ref();
            let value = given
                .or_else(|| parameter.value.clone())
                .or_else(|| supplied.and_then(|from| from.default.clone()))
                .or_else(|| parameter.default.clone())
                .or_else(|| parameter.enumeration.first().cloned());
            let value = match value {
                Some(value) => value.0,
                None => {
                    self.warn(format!(
                        "suspend template {}: output parameter {} is supplied on resume; it is empty",
                        processed.template.name, parameter.name
                    ));
                    String::new()
                }
            };
            parameters.push((parameter.name.clone(), value));
        }
        self.nodes[index].outputs.parameters = parameters;
        self.set_phase(index, Phase::Succeeded, String::new());
        Ok(())
    }

    /// Finds the template a holder names, and where its own references resolve.
    pub(crate) fn resolve(
        &mut self,
        holder: &Holder,
        context: &Rc<Context>,
    ) -> std::result::Result<(Rc<Context>, Node), String> {
        if let Some(inline) = &holder.inline {
            return Ok((Rc::clone(context), inline.clone()));
        }
        if let Some(reference) = &holder.template_ref {
            let kind = if reference.cluster_scope {
                DocumentKind::ClusterWorkflowTemplate
            } else {
                DocumentKind::WorkflowTemplate
            };
            let Some(document) = self.library.template_in(
                kind,
                &reference.name,
                &reference.template,
                &context.path,
                self.document.namespace(),
            ) else {
                return Err(format!(
                    "templateRef: {} {} not found",
                    kind.name(),
                    reference.name
                ));
            };
            let context = self.context_of(&document);
            let Some(template) = context.template(&reference.template).cloned() else {
                return Err(format!(
                    "templateRef: template {} not found in {}",
                    reference.template,
                    document.label()
                ));
            };
            return Ok((context, template));
        }
        match context.template(&holder.template) {
            Some(template) => Ok((Rc::clone(context), template.clone())),
            None if context.label.is_empty() => {
                Err(format!("template {} not found", holder.template))
            }
            None => Err(format!(
                "template {} not found in {}",
                holder.template, context.label
            )),
        }
    }

    fn context_of(&mut self, document: &Rc<Document>) -> Rc<Context> {
        let key = (document.path.clone(), document.index);
        if let Some(context) = self.contexts.get(&key) {
            return Rc::clone(context);
        }
        let templates = match document
            .spec()
            .and_then(|spec| spec.get("templates"))
            .map(|node| &node.value)
        {
            Some(Yaml::Sequence(templates)) => templates.clone(),
            _ => Vec::new(),
        };
        let context = Rc::new(Context {
            label: document.label(),
            path: document.path.clone(),
            templates,
        });
        self.contexts.insert(key, Rc::clone(&context));
        context
    }

    /// The id of a new task. A run asks for at most [`MAX_TASKS`] tasks.
    pub fn next_task_id(&mut self) -> Result<TaskId> {
        if self.next_task > MAX_TASKS {
            return Err(Failure::error(format!(
                "the run asks for more than {MAX_TASKS} tasks; does a loop not end?"
            )));
        }
        let id = TaskId(self.next_task);
        self.next_task += 1;
        Ok(id)
    }

    /// Asks for a task of a node; its outcome comes back to the node.
    pub fn ask(&mut self, index: usize, task: Task) {
        self.arm_active(index);
        let limits = self.admission_limits();
        for (_, active) in &limits {
            active.set(active.get() + 1);
        }
        self.admissions.insert(task.id, limits);
        let slot = self.nodes[index].outcomes.len();
        self.tasks.insert(task.id, (index, slot));
        self.nodes[index].tasks.push(task.id);
        self.nodes[index].outcomes.push(None);
        self.emitted.push(task);
        self.changed = true;
    }

    pub(crate) fn admission_limits(&self) -> Vec<(i64, Rc<Cell<usize>>)> {
        let mut limits = Vec::new();
        if let Some(limit) = self.spec.parallelism {
            limits.push((limit, Rc::clone(&self.workflow_active)));
        }
        limits
    }

    fn admit_template(&mut self, index: usize) -> bool {
        if self.template_invocations.contains(&index) {
            return true;
        }
        if let Some(boundary) = self.nodes[index].boundary
            && self.fail_fast(boundary)
        {
            self.set_phase(index, Phase::Pending, FAIL_FAST.into());
            self.settle_fail_fast(boundary);
            return false;
        }
        if let Some(boundary) = self.nodes[index].boundary
            && let Some(limit) = self.nodes[boundary]
                .processed
                .as_ref()
                .and_then(|processed| processed.template.parallelism)
                .filter(|limit| *limit > 0)
        {
            let active = self.template_active.entry(boundary).or_default();
            if *active as i128 >= limit as i128 {
                self.set_phase(
                    index,
                    Phase::Pending,
                    "waiting for template parallelism admission".into(),
                );
                return false;
            }
            *active += 1;
            self.template_invocations.insert(index);
        }
        true
    }

    pub(crate) fn admit(&mut self, index: usize) -> bool {
        if self
            .admission_limits()
            .iter()
            .any(|(limit, active)| active.get() as i128 >= *limit as i128)
        {
            self.set_phase(
                index,
                Phase::Pending,
                "waiting for parallelism admission".into(),
            );
            return false;
        }
        if self.nodes[index].phase == Phase::Pending {
            self.set_phase(index, Phase::Running, String::new());
            self.nodes[index].started = self.options.now.unwrap_or_else(Timestamp::now);
        }
        true
    }

    /// A new empty folder that lasts as long as the run.
    pub(crate) fn private_folder(&mut self) -> std::io::Result<PathBuf> {
        if self.folders.is_none() {
            self.folders = Some(closed_folder()?);
        }
        let root = self
            .folders
            .as_ref()
            .map(|folders| folders.path().to_owned());
        let folder = tempfile::Builder::new().tempdir_in(root.unwrap_or_default())?;
        Ok(folder.keep())
    }

    /// Whether a steps or DAG node with template-level `failFast` has a failed child, which
    /// stops it from starting more, as Argo's `checkParallelism` does.
    pub(crate) fn fail_fast(&self, boundary: usize) -> bool {
        let processed = self.nodes[boundary].processed.as_ref();
        let enabled = processed.is_some_and(|processed| processed.template.fail_fast == Some(true));
        enabled
            && self.nodes.iter().any(|node| {
                node.boundary == Some(boundary)
                    && matches!(node.kind, NodeKind::Pod | NodeKind::Steps | NodeKind::Dag)
                    && node.phase.failed_or_error()
            })
    }

    /// Fails a node that `failFast` stopped once none of its pods runs, with its last step
    /// group, and drops the children that wait to start.
    pub(crate) fn settle_fail_fast(&mut self, boundary: usize) {
        let running = self.nodes.iter().any(|node| {
            node.boundary == Some(boundary)
                && node.kind == NodeKind::Pod
                && node.outcomes.iter().any(Option::is_none)
        });
        if running || self.nodes[boundary].phase.fulfilled() {
            return;
        }
        for index in 0..self.nodes.len() {
            let node = &self.nodes[index];
            if node.boundary == Some(boundary)
                && node.phase == Phase::Pending
                && node.tasks.is_empty()
            {
                self.set_phase(index, Phase::Omitted, FAIL_FAST.into());
            }
        }
        let groups = self.nodes[boundary].children.iter().rev();
        let last = groups
            .copied()
            .find(|&child| self.nodes[child].kind == NodeKind::StepGroup);
        if let Some(group) = last {
            self.set_phase(group, Phase::Failed, FAIL_FAST.into());
        }
        self.fail(boundary, Phase::Failed, FAIL_FAST.into());
    }

    pub fn new_node(&mut self, name: &str, kind: NodeKind, template: &str, call: &Call) -> usize {
        let index = self.nodes.len();
        self.nodes.push(NodeStatus {
            id: self.node_id(name),
            name: name.to_owned(),
            kind,
            phase: Phase::Running,
            message: String::new(),
            template: template.to_owned(),
            boundary: call.boundary,
            children: Vec::new(),
            outputs: NodeOutputs::default(),
            daemoned: false,
            inbound: call.inbound.clone(),
            tasks: Vec::new(),
            outcomes: Vec::new(),
            processed: None,
            entries: None,
            exit_hook: None,
            hooks: Vec::new(),
            depth: call.depth,
            retry: None,
            started: self.options.now.unwrap_or_else(Timestamp::now),
            finished: None,
            started_at: self.clock,
            finished_at: None,
            retry_limit: None,
            written: Vec::new(),
        });
        self.names.insert(name.to_owned(), index);
        self.changed = true;
        index
    }

    /// A node that ended before it started: skipped, omitted, or an error.
    pub fn end_node(&mut self, name: &str, phase: Phase, call: &Call, message: String) -> usize {
        if let Some(&index) = self.names.get(name) {
            return index;
        }
        let index = self.new_node(name, NodeKind::Skipped, "", call);
        if phase.failed_or_error() {
            self.fail(index, phase, message);
        } else {
            self.set_phase(index, phase, message);
        }
        index
    }

    fn error_node(&mut self, name: &str, template: &str, call: &Call, message: String) -> usize {
        let index = self.end_node(name, Phase::Error, call, message);
        self.nodes[index].template = template.to_owned();
        index
    }

    pub fn set_phase(&mut self, index: usize, phase: Phase, message: String) {
        // The daemons of a steps or DAG template stop when it ends, as Argo kills them.
        if phase.fulfilled()
            && !self.nodes[index].phase.fulfilled()
            && matches!(self.nodes[index].kind, NodeKind::Steps | NodeKind::Dag)
        {
            let daemons = (self.nodes.iter())
                .filter(|node| node.boundary == Some(index) && node.daemoned)
                .flat_map(|node| node.tasks.iter().copied());
            let daemons: Vec<TaskId> = daemons.collect();
            self.cancel_tasks.extend(daemons);
        }
        if phase.fulfilled() {
            self.locks
                .lock()
                .release(&self.lock_owner(&self.nodes[index].id));
            self.deadlines.remove(&index);
            for (_, active) in self.resource_admissions.remove(&index).unwrap_or_default() {
                active.set(active.get() - 1);
            }
            if self.template_invocations.remove(&index) {
                let boundary = self.nodes[index].boundary.unwrap();
                *self.template_active.get_mut(&boundary).unwrap() -= 1;
            }
        }
        let node = &mut self.nodes[index];
        if node.phase != phase {
            node.phase = phase;
            node.message = message;
            if phase.fulfilled() {
                node.finished_at = Some(self.clock);
                self.waits.remove(&index);
                node.finished = Some(
                    node.outcomes
                        .iter()
                        .flatten()
                        .filter_map(|outcome| outcome.ended)
                        .filter_map(|ended| Timestamp::try_from(ended).ok())
                        .max()
                        .unwrap_or_else(|| self.options.now.unwrap_or_else(Timestamp::now)),
                );
            }
            self.changed = true;
        }
    }

    /// Ends a node as failed or errored, and remembers the first such message of the run.
    pub fn fail(&mut self, index: usize, phase: Phase, message: String) {
        if self.first_failure.is_none() && !message.is_empty() {
            self.first_failure = Some(format!(
                "{}: {message}",
                display_name(&self.nodes[index].name)
            ));
        }
        self.set_phase(index, phase, message);
    }

    fn node_id(&self, name: &str) -> String {
        if name == self.workflow_name {
            name.to_owned()
        } else {
            format!("{}-{}", self.workflow_name, fnv32a(name))
        }
    }

    /// Argo's pod name, version 2: the workflow, the template and a hash of the node name.
    pub fn pod_name(&self, node: &str, template: &str) -> String {
        if node == self.workflow_name {
            return node.to_owned();
        }
        let mut prefix = if node.contains(".inline") || template.is_empty() {
            self.workflow_name.clone()
        } else {
            format!("{}-{template}", self.workflow_name)
        };
        if prefix.len() > 242 {
            prefix.truncate(242);
        }
        format!("{prefix}-{}", fnv32a(node))
    }

    /// The tasks at the end of a node, which the next nodes wait for. A node without tasks
    /// passes on the tasks it waited for itself.
    pub fn outbound(&self, index: usize) -> Vec<TaskId> {
        let node = &self.nodes[index];
        let mut tasks = match node.kind {
            // A resource node that waits for a child ends with the child.
            NodeKind::Pod => match self.watches.iter().find(|(node, _)| *node == index) {
                Some(&(_, child)) => self.children[child].run.last_tasks(),
                None => node.tasks.clone(),
            },
            // The calls of plugins follow each other; the last one gave the reply.
            NodeKind::Plugin => node.tasks.last().copied().into_iter().collect(),
            NodeKind::Retry => node
                .children
                .last()
                .map(|&child| self.outbound(child))
                .unwrap_or_default(),
            NodeKind::Steps => node
                .children
                .iter()
                .rev()
                .map(|&child| self.outbound(child))
                .find(|tasks| !tasks.is_empty())
                .unwrap_or_default(),
            NodeKind::StepGroup | NodeKind::TaskGroup => {
                let mut seen = HashSet::new();
                let children = node.children.iter().flat_map(|&child| self.outbound(child));
                children.filter(|&task| seen.insert(task)).collect()
            }
            NodeKind::Dag => self.dag_outbound(index),
            NodeKind::Skipped | NodeKind::Suspend => Vec::new(),
        };
        if tasks.is_empty() {
            tasks = node.inbound.clone();
        }
        // The exit hook runs after the node, so it ends the node.
        match node.exit_hook {
            Some(exit) => self.outbound(exit),
            None => tasks,
        }
    }

    /// Takes the outcome of a task.
    pub fn complete(&mut self, outcome: Outcome) -> Result<Vec<Task>> {
        self.record(outcome)?;
        self.operate()
    }

    /// Takes the outcome of a task into its node, which ends when all its tasks ended, and
    /// marks an attempt that the node accepts.
    pub(crate) fn record(&mut self, outcome: Outcome) -> Result<()> {
        if !self.options.assume_inputs {
            self.clock = std::time::Instant::now();
        }
        let identity = (outcome.id, outcome.attempt);
        self.acceptance.remove(&identity);
        let Some((index, slot)) = self.tasks.remove(&outcome.id) else {
            if let Some(child) = self
                .children
                .iter()
                .position(|child| child.run.owns(outcome.id))
            {
                self.step_child(child, |run| run.complete(outcome))?;
                if self.children[child]
                    .run
                    .take_acceptance(identity.0, identity.1)
                {
                    self.acceptance.insert(identity);
                }
                return Ok(());
            }
            return Err(Failure::error(format!(
                "the outcome of task {} arrived, which this run did not ask for",
                outcome.id
            )));
        };
        for (_, active) in self.admissions.remove(&outcome.id).unwrap_or_default() {
            active.set(active.get() - 1);
        }
        let node = &mut self.nodes[index];
        if let Some(entry) = node.outcomes.get_mut(slot) {
            *entry = Some(outcome);
        }
        if let Some(started) = node
            .outcomes
            .iter()
            .flatten()
            .filter_map(|outcome| outcome.started)
            .filter_map(|started| Timestamp::try_from(started).ok())
            .min()
        {
            node.started = started;
        }
        let ready = node.outcomes.iter().all(Option::is_some);
        if ready {
            let kind = self.nodes[index].kind;
            let initializing = self.initializing(index);
            if let Some(message) = self.expired.remove(&index) {
                self.fail(index, Phase::Failed, message);
            } else if kind == NodeKind::Plugin {
                self.finish_plugin(index)?;
            } else if initializing {
                self.finish_init(index)?;
            } else {
                self.finish_pod(index)?;
            }
            let phase = self.nodes[index].phase;
            if phase == Phase::Succeeded || (initializing && !phase.failed_or_error()) {
                self.acceptance.insert(identity);
            }
        }
        Ok(())
    }

    pub fn take_acceptance(&mut self, task: TaskId, attempt: u32) -> bool {
        self.acceptance.remove(&(task, attempt))
    }

    /// The phase of the whole run and its message, once nothing runs.
    pub fn result(&self) -> std::result::Result<(), String> {
        let Some(root) = self.root else {
            return Err("the workflow did not start".into());
        };
        let root = &self.nodes[root];
        if !root.phase.fulfilled() {
            let waiting = self.tasks.len();
            return Err(format!(
                "the workflow did not finish: {} is {} with {waiting} tasks outstanding",
                root.name,
                root.phase.name()
            ));
        }
        if self.busy() {
            return Err("the workflow has tasks or deferred leaves outstanding".into());
        }
        let exit = self.exit_node.map(|exit| &self.nodes[exit]);
        let failed = match root.phase {
            Phase::Failed | Phase::Error => Some(root.phase),
            _ => exit
                .filter(|exit| exit.phase.failed_or_error())
                .map(|exit| exit.phase),
        };
        match failed {
            None => Ok(()),
            Some(phase) => {
                let message = self
                    .first_failure
                    .clone()
                    .unwrap_or_else(|| root.message.clone());
                Err(format!(
                    "workflow {}: {message}",
                    phase.name().to_lowercase()
                ))
            }
        }
    }
}

/// A temporary folder that nobody else can enter.
pub(crate) fn closed_folder() -> std::io::Result<tempfile::TempDir> {
    let closed = std::fs::Permissions::from_mode(0o700);
    tempfile::Builder::new().permissions(closed).tempdir()
}

impl Drop for Run {
    fn drop(&mut self) {
        self.locks.lock().release_run(&format!("{}:", self.lock_id));
    }
}

pub(crate) fn is_pod(template: &Template) -> bool {
    template.container.is_some()
        || template.script.is_some()
        || template.container_set.is_some()
        || template.resource.is_some()
        || template.http.is_some()
        || template.data.is_some()
}

/// The name of a node without the names of its parents, as Argo shows it.
pub(crate) fn display_name(name: &str) -> String {
    let mut depth = 0;
    for (index, character) in name.char_indices().rev() {
        match character {
            ')' => depth += 1,
            '(' => depth -= 1,
            '.' if depth == 0 => return name[index + 1..].to_owned(),
            _ => {}
        }
    }
    name.to_owned()
}

pub(crate) fn entry_mut<'a>(node: &'a mut Node, key: &str) -> Option<&'a mut Node> {
    match &mut node.value {
        Yaml::Mapping(entries) => entries
            .iter_mut()
            .find(|entry| entry.key == key)
            .map(|entry| &mut entry.value),
        _ => None,
    }
}

pub(crate) fn remove_key(node: &mut Node, key: &str) {
    if let Yaml::Mapping(entries) = &mut node.value {
        entries.retain(|entry| entry.key != key);
    }
}

pub(crate) fn empty_mapping() -> Node {
    Node::new(Yaml::Mapping(Vec::new()), Position::default())
}

/// A scalar as the text Argo sees after turning YAML into JSON.
pub(crate) fn scalar_text(node: &Node) -> String {
    match &node.value {
        Yaml::Null => String::new(),
        Yaml::Bool(flag) => flag.to_string(),
        Yaml::Integer(number) => number.to_string(),
        Yaml::Unsigned(number) => number.to_string(),
        Yaml::Float(number) => argo_parser::model::json_float(*number),
        Yaml::String(text) => text.clone(),
        _ => crate::pod::node_json(node),
    }
}

/// Parameters as Argo marshals them for `workflow.parameters` and `inputs.parameters`.
pub(crate) fn parameters_json(parameters: &[Parameter]) -> String {
    let list: Vec<Value> = parameters
        .iter()
        .map(|parameter| {
            let mut map = BTreeMap::new();
            map.insert("name".to_owned(), Value::string(parameter.name.clone()));
            if let Some(default) = &parameter.default {
                map.insert("default".to_owned(), Value::string(default.0.clone()));
            }
            if let Some(value) = &parameter.value {
                map.insert("value".to_owned(), Value::string(value.0.clone()));
            }
            if !parameter.enumeration.is_empty() {
                map.insert(
                    "enum".to_owned(),
                    Value::Array(
                        parameter
                            .enumeration
                            .iter()
                            .map(|item| Value::string(item.0.clone()))
                            .collect(),
                    ),
                );
            }
            Value::Map(map)
        })
        .collect();
    Value::Array(list).to_json()
}

/// The FNV-1a hash of a text, which Argo uses for node IDs and pod names.
pub(crate) fn fnv32a(text: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in text.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// The IP address the run gives the pod of a node.
pub(crate) fn pod_ip(node: &str) -> String {
    let hash = fnv32a(node).to_be_bytes();
    format!("10.{}.{}.{}", hash[1], hash[2], hash[3])
}

/// A stable UUID-shaped identifier for `workflow.uid` and the uid of a pod.
pub(crate) fn uid(name: &str) -> String {
    let parts: Vec<u32> = (0..4)
        .map(|round| fnv32a(&format!("{round}{name}")))
        .collect();
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:04x}{:08x}",
        parts[0],
        parts[1] >> 16,
        (parts[1] & 0x0fff) | 0x4000,
        (parts[2] >> 16 & 0x3fff) | 0x8000,
        parts[2] & 0xffff,
        parts[3]
    )
}

#[cfg(test)]
mod files_tests {
    use std::path::PathBuf;

    use super::output_text;

    /// A store elsewhere, whose `s3://store/` locations have their content in a local folder.
    struct Elsewhere(PathBuf);

    impl workflow_graph::Files for Elsewhere {
        fn local(&self, location: &str) -> std::io::Result<PathBuf> {
            let key = location.strip_prefix("s3://store/");
            Ok(self.0.join(key.ok_or(std::io::ErrorKind::NotFound)?))
        }

        fn deliver(&self, _delivery: &workflow_graph::Delivery) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn reads_remote_outputs() {
        let folder = tempfile::tempdir().expect("a temporary directory");
        std::fs::write(folder.path().join("result"), "42\n").expect("writes");
        let files = Elsewhere(folder.path().to_owned());
        assert_eq!(
            output_text(Some(&files), "s3://store/result").unwrap(),
            "42\n"
        );
        assert!(output_text(None, "s3://store/result").is_err());
    }

    #[test]
    fn counts_retry_duration() {
        use super::*;
        let node = argo_parser::parse_yaml(
            r#"apiVersion: argoproj.io/v1alpha1
kind: Workflow
metadata: {name: timing}
spec:
  entrypoint: retry
  templates:
  - name: retry
    retryStrategy: {limit: 1, expression: 'asInt(lastRetry.duration) >= 5'}
    container: {image: alpine, command: ['false']}
"#,
        )
        .unwrap()
        .unwrap();
        let document = Rc::new(Document {
            path: PathBuf::from("timing.yaml"),
            index: 0,
            kind: DocumentKind::Workflow,
            name: "timing".into(),
            node,
        });
        for order in [[0, 1], [1, 0]] {
            let library = Rc::new(Library::new());
            let mut run = Run::new(document.clone(), library, Options::default()).unwrap();
            let tasks = run.operate().unwrap();
            let index = run.tasks[&tasks[0].id].0;
            let second = run.next_task_id().unwrap();
            let mut task = tasks[0].clone();
            task.id = second;
            run.ask(index, task);
            run.emitted.clear();
            let ids = [tasks[0].id, second];
            let epoch = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
            for slot in order {
                let outcome = Outcome {
                    id: ids[slot],
                    exit_code: 1,
                    started: Some(epoch + std::time::Duration::from_secs([3, 0][slot])),
                    ended: Some(epoch + std::time::Duration::from_secs([6, 5][slot])),
                    ..Outcome::default()
                };
                let next = run.complete(outcome).unwrap();
                assert_eq!(
                    next.len(),
                    usize::from(run.nodes[index].outcomes.iter().all(Option::is_some))
                );
            }
            assert_eq!(run.nodes[index].started.as_second(), 1_000);
            assert_eq!(run.nodes[index].finished.unwrap().as_second(), 1_006);
        }
    }
}
