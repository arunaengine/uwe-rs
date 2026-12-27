//! Evaluates Snakefiles, plans dependent jobs, and replans after checkpoint outputs arrive.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::JoinHandle;

use python_evaluator::{Args, Error, Host, Interpreter, Value};
use sha2::Digest;
use snakemake_parser::keyword::GlobalKeyword;
use storage::Storage;
use workflow_graph::{
    Delivery, DeliveryMode, Driver, DriverError, Files, Inputs, Language, Launch, Marker,
    MarkerKind, Note, Outcome, Task, TaskId,
};

use crate::commands::{Channel, CommandRunner, InputsReply, OutputsReply, Reply, Request};
use crate::files::{Produced, WorkflowFiles};
use crate::plan::Planner;
use crate::python::{ContainerStarter, PythonContainers};
use crate::remote::Mirrors;
use crate::workflow::{Hook, State};

#[path = "adapter.rs"]
mod adapter;

pub(crate) use adapter::JobCall;
pub use adapter::{
    Answer, FileKind, JobFile, JobKey, JobResult, PlannedJob, Prepared, Producer, WAITING,
};

/// The Snakefile of a workflow folder, as Snakemake looks for it.
pub fn find_snakefile(folder: &Path) -> Option<PathBuf> {
    [
        "Snakefile",
        "snakefile",
        "workflow/Snakefile",
        "workflow/snakefile",
    ]
    .iter()
    .map(|name| folder.join(name))
    .find(|path| path.is_file())
}

/// Turns an evaluation error into a driver error; unsupported features exit with 33.
pub fn driver_error(error: &Error, workdir: &Path) -> DriverError {
    let prefix = format!("{}/", workdir.display());
    let message = error.to_string().replace(&prefix, "");
    // A package that the workflow imports and that is not there is missing, as in Python;
    // modules of the standard library without a stand-in are unsupported.
    if error.is_unsupported() {
        DriverError::unsupported(message)
    } else {
        DriverError::new(message)
    }
}

/// A workflow run: the interpreter with the evaluated Snakefile, and the planned jobs.
pub struct Session {
    launch: Launch,
    workdir: PathBuf,
    snakefile: PathBuf,
    interpreter: Interpreter,
    state: Rc<RefCell<State>>,
    hook: Rc<Hook>,
    files: Rc<WorkflowFiles>,
    planner: Option<Planner>,
    roots: Vec<usize>,
    needrun: HashMap<usize, bool>,
    forced: HashSet<usize>,
    /// The jobs that `prioritize` of the profile names and the jobs they wait for, which
    /// start first, as Snakemake gives them the highest priority.
    urgent: HashSet<usize>,
    tasks: HashMap<usize, TaskId>,
    jobs_of_tasks: HashMap<TaskId, usize>,
    /// The tasks of service jobs with the jobs that use them, which run as one task: each
    /// job with the outputs that it declared (`services`).
    groups: HashMap<TaskId, Vec<(usize, Vec<String>)>>,
    components: HashMap<usize, Rc<Vec<usize>>>,
    done: HashSet<usize>,
    outstanding: usize,
    /// The number of the next task, which commands of workflow code share.
    next_task: Rc<Cell<u64>>,
    replan: bool,
    /// The planned jobs in the order their tasks are asked for, the position of each, and
    /// the jobs that wait for each job, as the last planning left them.
    order: Vec<usize>,
    position: HashMap<usize, usize>,
    dependents: HashMap<usize, Vec<usize>>,
    /// How many jobs that must run each job still waits for.
    remaining: HashMap<usize, usize>,
    /// The markers found since the engine last asked, like the tasks of checkpoints.
    notes: Vec<Note>,
    /// The attempt of each job whose task was asked for, from 1.
    attempts: HashMap<usize, u32>,
    /// The runs that ended of the jobs whose benchmark measures several.
    measured: HashMap<usize, Vec<Outcome>>,
    signatures: HashMap<usize, serde_json::Value>,
    prepared: HashMap<usize, Task>,
    /// What the built tasks of jobs take of the global resources, until they run.
    usages: HashMap<usize, crate::scheduling::Usage>,
    /// The jobs that wait for global resources, which running jobs free when they end.
    held: Vec<usize>,
    gate: crate::scheduling::Gate,
    /// What the job held back last takes of the limited resources, for jobs that run one by one.
    refused: Option<crate::scheduling::Usage>,
    publications: Vec<SignaturePublication>,
    protections: Vec<Delivery>,
    /// The files that stay even when they are temporary, as Snakemake's `derived_targetfiles`:
    /// the target files, and the inputs of target jobs without outputs, like those of `all`.
    kept: Vec<String>,
    /// The outputs to deliver to the working directory, which the driver hands to the engine.
    pub deliveries: Arc<Mutex<Vec<Delivery>>>,
    /// The files of the targets once the run has finished, which the driver hands out.
    results: Arc<Mutex<Option<serde_json::Value>>>,
    /// How the evaluation of the Snakefile ended, once it ran; it runs once.
    evaluation: Option<Result<(), DriverError>>,
    /// What the code of jobs needs, like the stand-in of the snakemake package.
    embedded: crate::embedded::Setting,
    /// The folder of the `touch()` outputs that the driver made, once there is one.
    touched: Option<PathBuf>,
    /// The source files of the workflow, which every job sees in its work directory; found
    /// when the run starts.
    sources: Rc<crate::sources::Sources>,
    /// Why the jobs that failed failed, in the order they ended. After the first, no job
    /// starts unless the run keeps going, and the run fails once the running jobs have ended,
    /// as Snakemake does.
    failures: Vec<String>,
    acceptance: Arc<Mutex<HashSet<(TaskId, u32)>>>,
    hooks_started: bool,
    hooks_finished: bool,
    rerun_triggers: Option<Vec<String>>,
    /// Whether jobs run in the working directory itself, as in Snakemake, rather than each
    /// in a folder of its own; the tasks that run there, with what the session must undo.
    shared: bool,
    placed: HashMap<TaskId, crate::shared::Placed>,
    /// The CWL runs of `cwl:` jobs by job, the job of each of their tasks, the CWL documents
    /// of jobs whose run has not started, and what the runs need from the session.
    cwl: HashMap<usize, crate::cwl::Run>,
    cwl_tasks: HashMap<TaskId, usize>,
    /// The outcome of the task of a job whose CWL run ended, for a job that runs alone.
    cwl_ended: Option<Outcome>,
    cwl_jobs: HashMap<usize, crate::cwl::Job>,
    cwl_javascript: Option<(cwl_runtime::JavaScriptSettings, executor::CancellationToken)>,
    cwl_worker: Option<cwl_runtime::JavaScriptSettings>,
    storage: Storage,
    /// Temporary files whose removal waits until no checkpoint is pending, with their jobs.
    deferred: Vec<(String, usize)>,
    /// Whether jobs run on this machine, where Snakemake forms no group jobs.
    local: bool,
    /// The files written into the shared directory for running tasks, with how many need them.
    written: HashMap<PathBuf, usize>,
    /// The lock of the working directory while jobs run, as Snakemake takes it.
    lock: Option<crate::locks::Lock>,
    /// A name of this run among others in the folder, for the files that it holds there.
    run: String,
    /// The `priority` of each built job, by which ready jobs start, highest first.
    priorities: HashMap<usize, f64>,
    /// The planned jobs by their identity, for jobs that run one by one, and the jobs of the
    /// compiled group of each task of them, whose files it gives.
    keys: HashMap<JobKey, usize>,
    recorded: HashMap<TaskId, Vec<usize>>,
    /// The jobs of each group task that started, by each of its jobs.
    started_groups: HashMap<usize, Vec<usize>>,
}

struct SignaturePublication {
    deliveries: Vec<Delivery>,
    records: Vec<OutputRecord>,
}

struct OutputRecord {
    output: String,
    signature: serde_json::Value,
    temporary: bool,
    directory: bool,
    storage: Option<String>,
}

/// How the outcome of the task of one job was taken.
enum Taken {
    Accepted,
    Retry(Box<Task>),
    Failed(String),
}

impl Session {
    pub fn new(launch: &Launch, storage: &Storage) -> Result<Session, DriverError> {
        Session::within(launch, storage, (None, None, false), None)
    }

    /// A session that starts in `folder` rather than in the working directory of the process:
    /// relative config files and profiles start there, and so does the work of a Snakefile.
    /// A project folder works in its `directory`, copied into `folder`, as `--directory` does.
    fn within(
        launch: &Launch,
        storage: &Storage,
        (folder, directory, planning): (Option<&Path>, Option<&Path>, bool),
        environment: Option<Vec<(String, String)>>,
    ) -> Result<Session, DriverError> {
        // Config files are relative to where the run starts, as Snakemake takes them.
        let mut launch = launch.clone();
        let started = |path: &Path| match folder {
            Some(folder) => folder.join(path),
            None => std::path::absolute(path).unwrap_or_else(|_| path.to_owned()),
        };
        for path in launch.configs.iter_mut().chain(launch.inputs.iter_mut()) {
            *path = started(path);
        }
        let target = std::path::absolute(&launch.target).unwrap_or_else(|_| launch.target.clone());
        let (snakefile, workdir) = if target.is_dir() {
            let snakefile = find_snakefile(&target).ok_or_else(|| {
                DriverError::new(format!("No Snakefile found in {}", target.display()))
            })?;
            match directory {
                Some(directory) => {
                    let workdir = staged(&target, directory, folder, launch.simulated)?;
                    (snakefile, workdir)
                }
                None => (snakefile, target.clone()),
            }
        } else if target.is_file() {
            let workdir = match folder {
                Some(folder) => folder.to_owned(),
                None => {
                    std::env::current_dir().map_err(|error| DriverError::new(error.to_string()))?
                }
            };
            (target.clone(), workdir)
        } else {
            return Err(DriverError::new(format!(
                "{} does not exist",
                target.display()
            )));
        };
        // A profile is a path from the folder, else a workflow profile that Snakemake finds.
        for name in launch.profiles.iter_mut().filter(|_| folder.is_some()) {
            let path = started(Path::new(name));
            let found = crate::profile::find_named(&workdir, &snakefile, name);
            let path = found.filter(|_| !path.exists()).unwrap_or(path);
            *name = path.to_string_lossy().into_owned();
        }
        let launch = &launch;
        let mirrors = Rc::new(Mirrors::new(
            launch.scratch.join("downloads").join("snakemake"),
            storage,
        ));
        let mut files = WorkflowFiles::new(&workdir, mirrors.clone());
        files.environment = environment;
        let files = Rc::new(files);
        match (launch.simulated, planning) {
            (true, _) => {}
            (false, true) => files.look_up(),
            (false, false) => files.write_to_disk(),
        }
        let mut interpreter = Interpreter::new(files.clone());
        interpreter.stack_limit = 480 << 20;
        let globals = interpreter.new_globals("snakemake.workflow", None);
        let state = Rc::new(RefCell::new(State::new(
            globals.clone(),
            snakefile.clone(),
            workdir.clone(),
            mirrors,
        )));
        state.borrow_mut().logfile = launch.scratch.join("snakemake.log");
        crate::functions::install(&globals, &state);
        crate::utils::register(&mut interpreter, &state, &globals);
        crate::namespace::install(&mut interpreter, &globals)
            .map_err(|error| driver_error(&error, &workdir))?;
        let hook = Rc::new(Hook {
            state: state.clone(),
        });
        interpreter.hook = Some(hook.clone());
        interpreter.attribute_hook = Some(Rc::new(crate::iofile::FileAttributes));
        Ok(Session {
            launch: launch.clone(),
            workdir,
            snakefile,
            interpreter,
            state,
            hook,
            files,
            planner: None,
            roots: Vec::new(),
            needrun: HashMap::new(),
            forced: HashSet::new(),
            urgent: HashSet::new(),
            tasks: HashMap::new(),
            jobs_of_tasks: HashMap::new(),
            groups: HashMap::new(),
            components: HashMap::new(),
            done: HashSet::new(),
            outstanding: 0,
            next_task: Rc::new(Cell::new(1)),
            replan: false,
            order: Vec::new(),
            position: HashMap::new(),
            dependents: HashMap::new(),
            remaining: HashMap::new(),
            notes: Vec::new(),
            attempts: HashMap::new(),
            measured: HashMap::new(),
            signatures: HashMap::new(),
            prepared: HashMap::new(),
            usages: HashMap::new(),
            held: Vec::new(),
            gate: crate::scheduling::Gate::default(),
            refused: None,
            publications: Vec::new(),
            protections: Vec::new(),
            kept: Vec::new(),
            deliveries: Arc::default(),
            results: Arc::default(),
            evaluation: None,
            embedded: crate::embedded::Setting::new(&launch.scratch, launch.simulated),
            touched: None,
            sources: Rc::default(),
            failures: Vec::new(),
            acceptance: Arc::default(),
            hooks_started: false,
            hooks_finished: false,
            rerun_triggers: None,
            shared: false,
            placed: HashMap::new(),
            cwl: HashMap::new(),
            cwl_tasks: HashMap::new(),
            cwl_ended: None,
            cwl_jobs: HashMap::new(),
            cwl_javascript: None,
            cwl_worker: None,
            storage: storage.clone(),
            deferred: Vec::new(),
            local: false,
            written: HashMap::new(),
            lock: None,
            run: {
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |time| time.as_nanos());
                format!("{}-{nanos}", std::process::id())
            },
            priorities: HashMap::new(),
            keys: HashMap::new(),
            recorded: HashMap::new(),
            started_groups: HashMap::new(),
        })
    }

    /// What the session noted since the last call: task outputs that workflow code read or
    /// listed, and the tasks of checkpoints.
    fn take_notes(&mut self) -> Vec<Note> {
        let mut notes = std::mem::take(&mut self.notes);
        notes.append(&mut self.files.notes.borrow_mut());
        notes
    }

    fn error(&self, error: &Error) -> DriverError {
        let mut error = driver_error(error, &self.workdir);
        // Files on the web by their address rather than their local copy.
        error.message = self.state.borrow().mirrors.describe(&error.message);
        // A simulated run goes on without the input files that do not exist; say so, as the error
        // may come from that.
        let assumed = self
            .planner
            .as_ref()
            .map(Planner::all_assumed_files)
            .unwrap_or_default();
        if let Some(first) = assumed.first() {
            error.message.push_str(&format!(
                " (the simulated run assumed {} input files that do not exist and that no rule makes, like {first}; a real run needs them)",
                assumed.len()
            ));
        }
        // Code that reads what a task made gets empty files from the simulator.
        let read = self.files.last_output_read.borrow().clone();
        if self.launch.simulated
            && let Some(read) = read
        {
            let shown = read.strip_prefix(&self.workdir).unwrap_or(&read);
            error.message.push_str(&format!(
                " (the workflow read {}, a task output that the simulator made without its content)",
                shown.display()
            ));
        }
        error
    }

    /// Sets the config from the command line and runs the Snakefile.
    pub fn evaluate(&mut self) -> Result<(), DriverError> {
        // The profiles of the launch, else the workflow profile that Snakemake finds by itself,
        // give config files and values unless the launch does.
        let mut profile = if self.launch.profiles.is_empty() {
            match crate::profile::find(&self.workdir, &self.snakefile) {
                Some(folder) => crate::profile::Profile::load(&mut self.interpreter, &folder),
                None => Ok(crate::profile::Profile::default()),
            }
        } else {
            // A path, or the name of a workflow profile in a `profiles` folder.
            let paths: Vec<PathBuf> = self
                .launch
                .profiles
                .iter()
                .map(|name| {
                    let path = std::path::absolute(name).unwrap_or_else(|_| PathBuf::from(name));
                    if path.exists() {
                        return path;
                    }
                    crate::profile::find_named(&self.workdir, &self.snakefile, name).unwrap_or(path)
                })
                .collect();
            crate::profile::Profile::given(&mut self.interpreter, &paths)
        }
        .map_err(|error| self.error(&error))?;
        if let Some(triggers) = &self.rerun_triggers {
            crate::profile::validate_triggers(triggers).map_err(|error| self.error(&error))?;
            profile.rerun_triggers = Some(triggers.clone());
        }
        let launch_configs: Vec<PathBuf> = self
            .launch
            .configs
            .iter()
            .chain(self.launch.inputs.iter())
            .cloned()
            .collect();
        let config_paths = if launch_configs.is_empty() {
            profile.configfiles.clone()
        } else {
            launch_configs
        };
        let params = if self.launch.params.is_empty() {
            profile.config.clone()
        } else {
            self.launch.params.clone()
        };
        {
            let mut state = self.state.borrow_mut();
            for (name, value) in profile.global_resources() {
                if let ("_cores", Value::Int(cores)) = (name.as_str(), &value) {
                    state.cores = *cores;
                }
                state.global_resources.insert(name, value);
            }
            state.scatter.extend(profile.set_scatter.clone());
            state.profile = profile;
        }
        let overwrite = Value::dict(python_evaluator::Dict::default());
        let mut configfiles = Vec::new();
        for path in &config_paths {
            let text = path.to_string_lossy().into_owned();
            let loaded = crate::config::load_config(&mut self.interpreter, &text)
                .map_err(|error| self.error(&error))?;
            crate::config::update(&mut self.interpreter, &overwrite, &loaded)
                .map_err(|error| self.error(&error))?;
            configfiles.push(text);
        }
        // Each value of `--config` merges into the values of the config files, as Snakemake's
        // `parse_config` and `update_config` do: a mapping keeps the keys that it does not set.
        for (name, value) in &params {
            let name = name.trim_start_matches('-').to_owned();
            let mut entry = python_evaluator::Dict::default();
            entry.insert(&name, crate::config::parse_value(value));
            crate::config::update(&mut self.interpreter, &overwrite, &Value::dict(entry))
                .map_err(|error| self.error(&error))?;
        }
        // The config starts as a copy of the config from the command line.
        let config = Value::dict(python_evaluator::Dict::default());
        crate::config::update(&mut self.interpreter, &config, &overwrite)
            .map_err(|error| self.error(&error))?;
        {
            let mut state = self.state.borrow_mut();
            state.config = config.clone();
            state.overwrite_config = overwrite;
            state.overwrite_configfiles = configfiles;
            state.globals.set("config", config.clone());
        }
        // Path variables of the config from the command line, as the workflow starts with them.
        let pathvars = crate::pathvars::Pathvars::from_config(
            &mut self.interpreter,
            &config,
            crate::pathvars::Level::Config,
        )
        .map_err(|error| self.error(&error))?;
        self.hook
            .update_pathvars(&pathvars)
            .map_err(|error| self.error(&error))?;
        let snakefile = self.snakefile.clone();
        self.hook
            .include(&mut self.interpreter, &snakefile, true)
            .map_err(|error| self.error(&error))?;
        // A `workdir:` directive moves the working directory; jobs run and place their files
        // there, not in the folder that the run started in.
        self.workdir = self.state.borrow().workdir.clone();
        // The variables of `envvars` in the profile reach the jobs, as `--envvars` does.
        let names = self.state.borrow().profile.envvars.clone();
        crate::workflow::check_envvars(&self.interpreter, &names)
            .map_err(|error| self.error(&error))?;
        self.state.borrow_mut().envvars.extend(names);
        Ok(())
    }

    /// Plans the jobs of the targets, keeping jobs that already have tasks.
    fn plan(&mut self) -> Result<(), DriverError> {
        if self.planner.is_none() {
            let state = self.state.borrow();
            self.planner = Some(Planner::new(
                state.rules.clone(),
                state.ruleorder.clone(),
                self.launch.simulated,
            ));
            if let Some(planner) = self.planner.as_mut() {
                planner.allowed = state.profile.allowed_rules.clone();
                planner.batch = state.profile.batch.clone();
                planner.local = self.local;
            }
        }
        let mut targets = {
            let state = self.state.borrow();
            resolved_targets(
                &state.rules,
                &self.launch.targets,
                state.default_target.as_ref(),
            )
        };
        let planner = self
            .planner
            .as_mut()
            .ok_or_else(|| DriverError::new("the Snakemake session has not planned its jobs"))?;
        planner.reset();
        planner.running = (self.tasks.keys().copied())
            .filter(|job| !self.done.contains(job))
            .collect();
        let prioritize = self.state.borrow().profile.prioritize.clone();
        let [until, mut omit_from, forcerun, prioritize] = [
            &self.launch.until,
            &self.launch.omit_from,
            &self.launch.forcerun,
            &prioritize,
        ]
        .map(|targets| {
            targets
                .iter()
                .map(|target| {
                    if planner.rules.iter().any(|rule| rule.name == *target)
                        || Path::new(target).is_absolute()
                    {
                        target.clone()
                    } else {
                        crate::functions::normpath(target)
                    }
                })
                .collect::<Vec<_>>()
        });
        planner.forcerun = forcerun;
        planner.forceall = self.launch.forceall;
        // The jobs from the `batch` rule on wait for the final batch, as Snakemake omits them.
        if let Some((rule, number, total)) = &planner.batch
            && number < total
        {
            omit_from.push(rule.clone());
        }
        // Prioritized files and rules without wildcards are targets too.
        for target in &prioritize {
            let rule = planner.rules.iter().find(|rule| rule.name == *target);
            if !targets.contains(target) && rule.is_none_or(|rule| !rule.has_wildcards()) {
                targets.push(target.clone());
            }
        }
        planner.mtime = self
            .state
            .borrow()
            .profile
            .rerun_triggers
            .as_ref()
            .is_none_or(|triggers| triggers.iter().any(|trigger| trigger == "mtime"));
        planner.code = self
            .state
            .borrow()
            .profile
            .rerun_triggers
            .as_ref()
            .is_none_or(|triggers| triggers.iter().any(|trigger| trigger == "code"));
        let roots = match planner.plan_targets(&mut self.interpreter, &targets, &until, &omit_from)
        {
            Ok(roots) => roots,
            Err(error) => return Err(self.error(&error)),
        };
        self.kept = (targets.iter().chain(&until).chain(&planner.forcerun))
            .filter(|target| !planner.rules.iter().any(|rule| rule.name == **target))
            .cloned()
            .collect();
        for root in &roots {
            let job = &planner.jobs[*root];
            if job.output_files().is_empty() {
                self.kept.extend(job.input_files());
            }
        }
        self.needrun = planner.needrun(&self.interpreter, &roots);
        self.forced = planner.forced_jobs(&roots);
        self.order = planner.ordered_jobs(&roots);
        let mut pending: Vec<usize> = (self.order.iter().copied())
            .filter(|job| {
                let entry = &planner.jobs[*job];
                prioritize.contains(&planner.rules[entry.rule].name)
                    || entry
                        .output_files()
                        .iter()
                        .any(|file| prioritize.contains(file))
            })
            .collect();
        self.urgent.clear();
        while let Some(job) = pending.pop() {
            if self.needrun.get(&job).copied().unwrap_or(false) && self.urgent.insert(job) {
                pending.extend(planner.jobs[job].dependencies.iter().map(|(_, job)| *job));
            }
        }
        // Snakemake's `check_incomplete`: outputs that are there with an incomplete record of a
        // job that ran in place, of uwe or of Snakemake, stop the run unless the profile sets
        // `rerun-incomplete`, which also counts for jobs that wait when the run plans again.
        let started = |job: &usize| self.tasks.contains_key(job);
        let runs = |job: usize| planner.runs(planner.jobs[job].rule);
        let rerun = self.state.borrow().profile.rerun_incomplete;
        let mut incomplete = Vec::new();
        for job in self.order.iter().filter(|job| !started(job)) {
            let outputs = (planner.jobs[*job].output.values.iter())
                .filter(|value| value.tag("service").is_none())
                .filter_map(Value::as_str);
            for output in outputs {
                // An allowed job makes an output again whose delivery did not end, see below.
                let marked = crate::metadata::snakemake_incomplete(&self.workdir, output).is_file()
                    || !runs(*job)
                        && crate::metadata::incomplete_path(&self.workdir, output).is_file();
                let path = self.interpreter.host.resolve(output.trim_end_matches('/'));
                if marked && std::fs::symlink_metadata(path).is_ok() {
                    incomplete.push((*job, output.to_owned()));
                }
            }
        }
        if !rerun && !incomplete.is_empty() {
            let files: Vec<&str> = incomplete.iter().map(|(_, file)| file.as_str()).collect();
            let message = format!(
                "IncompleteFilesException: The files below seem to be incomplete. If you are \
                 sure that certain files are not incomplete, mark them as complete by \
                 removing their records in .snakemake/incomplete and .snakemake/uwe-incomplete. \
                 To re-generate the files, set `rerun-incomplete: true` in a profile that does \
                 not exclude their rules with `allowed-rules`.\nIncomplete files:\n{}",
                files.join("\n")
            );
            return Err(DriverError::new(message));
        }
        for (job, _) in incomplete {
            self.needrun.insert(job, runs(job));
        }
        self.prepared.clear();
        if !self.launch.simulated {
            for job in &self.order {
                let entry = &planner.jobs[*job];
                if !planner.runs(entry.rule) {
                    continue;
                }
                let waits = |(file, dependency): &(String, usize)| {
                    self.needrun.get(dependency).copied().unwrap_or(false)
                        && !planner.keeps_ancient(&self.interpreter, *job, file)
                };
                if entry.dependencies.iter().any(waits) {
                    self.needrun.insert(*job, true);
                }
                if self.needrun.get(job).copied().unwrap_or(false)
                    || self.done.contains(job)
                    || entry.needs_groupid
                {
                    continue;
                }
                let outputs: Vec<_> = entry
                    .output
                    .values
                    .iter()
                    .filter(|value| value.tag("service").is_none())
                    .filter_map(Value::as_str)
                    .collect();
                // An output whose delivery did not end is made again.
                if outputs.iter().any(|output| {
                    crate::metadata::incomplete_path(&self.workdir, output)
                        .try_exists()
                        .unwrap_or(true)
                }) {
                    self.needrun.insert(*job, true);
                    continue;
                }
                if self
                    .state
                    .borrow()
                    .profile
                    .rerun_triggers
                    .as_ref()
                    .is_some_and(|triggers| triggers.iter().all(|trigger| trigger == "mtime"))
                {
                    continue;
                }
                let recorded =
                    |output: &&str| crate::metadata::signature_path(&self.workdir, output).exists();
                let recorded = outputs.iter().any(recorded);
                let state = self.state.borrow();
                // Outputs that Snakemake itself made have its records, which tell of new params.
                let mut records = Vec::new();
                if !recorded {
                    let compared = (state.profile.rerun_triggers.as_ref())
                        .is_none_or(|triggers| triggers.iter().any(|trigger| trigger == "params"));
                    let found = (outputs.iter())
                        .map(|output| crate::metadata::snakemake_record(&self.workdir, output))
                        .collect::<Option<Vec<_>>>();
                    let known = compared && !entry.incomplete;
                    records = found.filter(|_| known).unwrap_or_default();
                    if records.is_empty() {
                        continue;
                    }
                }
                let setting = crate::task::TaskSetting {
                    state: &state,
                    files: &self.files,
                    workdir: &self.workdir,
                    embedded: &self.embedded,
                    sources: &self.sources,
                };
                let id = TaskId(self.next_task.get());
                self.next_task.set(id.0 + 1);
                let rule = &planner.rules[entry.rule];
                let built = crate::task::build(&mut self.interpreter, &setting, rule, entry, id, 1);
                if !recorded {
                    let params = built.ok().and_then(|built| built.params);
                    if params.is_some_and(|new| crate::metadata::params_changed(&records, &new)) {
                        self.needrun.insert(*job, true);
                    }
                    continue;
                }
                let changed = |signature: &serde_json::Value| {
                    outputs.iter().any(|output| {
                        crate::metadata::signature_changed(
                            &self.workdir,
                            output,
                            signature,
                            state.profile.rerun_triggers.as_deref(),
                        )
                    })
                };
                let needed = !matches!(&built, Ok(built) if !changed(&built.signature));
                // Pipes and services are never there after a run, so they hide nothing.
                let stream = |value: &Value, file: &str| {
                    let flagged = value.tag("pipe").or(value.tag("service")).is_some();
                    flagged && value.as_str() == Some(file)
                };
                let gone = |file: &str| {
                    let makers = entry.dependencies.iter().filter(|(input, _)| input == file);
                    let mut made = makers.flat_map(|(_, job)| &planner.jobs[*job].output.values);
                    self.files.stat(&self.files.resolve(file)).is_none()
                        && !made.any(|value| stream(value, file))
                };
                let mut inputs = entry.input.values.iter().filter_map(Value::as_str);
                // Without an input only what is known without it counts, and the job is built
                // once the input is there. One that cannot be built now runs again in doubt.
                if needed && inputs.any(gone) {
                    let known = built.map(|built| crate::task::known(rule, built.signature));
                    if !known.is_ok_and(|known| !changed(&known)) {
                        self.needrun.insert(*job, true);
                    }
                    continue;
                }
                let crate::task::Built {
                    task,
                    signature,
                    usage,
                    cwl,
                    priority,
                    ..
                } = built.map_err(|error| driver_error(&error, &self.workdir))?;
                self.usages.insert(*job, usage);
                self.priorities.insert(*job, priority);
                if needed {
                    self.needrun.insert(*job, true);
                    self.signatures.insert(*job, signature);
                    self.prepared.insert(*job, task);
                    // The task of a `cwl:` job is a placeholder; its CWL run does the work.
                    if let Some(cwl) = cwl {
                        self.cwl_jobs.insert(*job, cwl);
                    }
                }
            }
            planner.spread_needrun(&self.interpreter, &roots, &mut self.needrun);
            // A job that waits after all is built again once its inputs are there.
            self.prepared.retain(|job, _| {
                !(planner.jobs[*job].dependencies.iter())
                    .any(|(_, producer)| self.needrun[producer])
            });
        }
        // Snakemake's `check_directory_outputs`: no output of a job lies in a directory
        // output of another job. Logs and benchmarks do not count, as in Snakemake.
        let mut outputs: Vec<(PathBuf, usize)> = (self.order.iter())
            .flat_map(|job| {
                (planner.jobs[*job].output.values.iter())
                    .filter_map(|value| value.as_str())
                    .map(|file| {
                        (
                            self.interpreter.host.resolve(file.trim_end_matches('/')),
                            *job,
                        )
                    })
            })
            .collect();
        // Snakemake's `check_jobs`: no two jobs make the same file. A job planned on inputs
        // that a simulated run assumed may be one that Snakemake would not plan, since the
        // input that it lacks rules it out, so such jobs do not count.
        let mut seen: HashMap<&PathBuf, usize> = HashMap::new();
        let assumed = |job: &usize| planner.jobs[*job].assumed;
        for (path, job) in &outputs {
            match seen.get(path) {
                Some(other) if other != job && !assumed(other) && !assumed(job) => {
                    let rule = |job: &usize| planner.rules[planner.jobs[*job].rule].name.clone();
                    let file = path.strip_prefix(&self.workdir).unwrap_or(path);
                    let message = format!(
                        "AmbiguousRuleException: Rules {} and {} are ambiguous for the file {}.",
                        rule(other),
                        rule(job),
                        file.display()
                    );
                    return Err(self.error(&crate::workflow::workflow_error(message)));
                }
                _ => {
                    seen.insert(path, *job);
                }
            }
        }
        if let Some(message) = pipe_problem(planner, &self.order, &self.needrun) {
            return Err(self.error(&crate::workflow::workflow_error(message)));
        }
        // Snakemake's `check_protected_output`: any output that is there and that this user
        // may not write, other than a link, stops the run, whatever its flags.
        if !self.launch.simulated {
            for job in &self.order {
                if !self.needrun.get(job).copied().unwrap_or(false) || started(job) {
                    continue;
                }
                let protected: Vec<&str> = (planner.jobs[*job].output.values.iter())
                    .filter_map(Value::as_str)
                    .filter(|output| {
                        let path = self.interpreter.host.resolve(output.trim_end_matches('/'));
                        std::fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_symlink())
                            && rustix::fs::access(&path, rustix::fs::Access::WRITE_OK).is_err()
                    })
                    .collect();
                if !protected.is_empty() {
                    let rule = &planner.rules[planner.jobs[*job].rule].name;
                    return Err(DriverError::new(format!(
                        "ProtectedOutputException in rule {rule}: Write-protected output files for rule {rule}:\n    affected files:\n        {}",
                        protected.join("\n        ")
                    )));
                }
            }
        }
        outputs.sort();
        outputs.dedup();
        // Snakemake checks this when it first builds the DAG, not when a checkpoint changed
        // it, so jobs may write into the directory output of a finished checkpoint.
        if !planner.checkpoints_done.is_empty() {
            outputs.clear();
        }
        for pair in outputs.windows(2) {
            let ((parent, parent_job), (child, child_job)) = (&pair[0], &pair[1]);
            if parent != child && child.starts_with(parent) && parent_job != child_job {
                let rule = |job: &usize| planner.rules[planner.jobs[*job].rule].name.clone();
                let message = format!(
                    "ChildIOException: File/directory is a child to another output:\n{} (rule {})\n{} (rule {})",
                    parent.display(),
                    rule(parent_job),
                    child.display(),
                    rule(child_job)
                );
                return Err(self.error(&crate::workflow::workflow_error(message)));
            }
        }
        self.components.clear();
        crate::pipes::components(
            planner,
            &self.order,
            &mut self.needrun,
            &mut self.components,
        )
        .map_err(DriverError::new)?;
        if let Some(message) = pipe_problem(planner, &self.order, &self.needrun) {
            return Err(driver_error(
                &crate::workflow::workflow_error(message),
                &self.workdir,
            ));
        }
        for job in &self.order {
            if !planner.runs(planner.jobs[*job].rule) {
                continue;
            }
            if planner.jobs[*job]
                .dependencies
                .iter()
                .any(|(file, producer)| {
                    self.needrun.get(producer).copied().unwrap_or(false)
                        && !(planner.jobs[*job].input.values.iter().any(|value| {
                            value.as_str() == Some(file) && value.tag("ancient").is_some()
                        }) && self
                            .interpreter
                            .host
                            .stat(&self.interpreter.host.resolve(file))
                            .is_some())
                })
            {
                self.needrun.insert(*job, true);
            }
        }
        // A local run of Snakemake forms no group jobs; jobs of pipes and services still
        // run together.
        let profile = self.state.borrow().profile.clone();
        self.components = match self.local {
            true => HashMap::new(),
            false => crate::groups::components(
                &mut self.interpreter,
                planner,
                &self.order,
                &self.needrun,
                &self.tasks,
                &profile,
            )
            .map_err(|error| driver_error(&error, &self.workdir))?,
        };
        let mut assigned = false;
        if !self.local
            && self
                .order
                .iter()
                .any(|job| planner.jobs[*job].needs_groupid)
        {
            // The id is that of the whole group, also when only a part of it runs, so the inputs
            // of a job stay the same from run to run.
            let all: HashMap<usize, bool> = self.order.iter().map(|job| (*job, true)).collect();
            let whole = crate::groups::components(
                &mut self.interpreter,
                planner,
                &self.order,
                &all,
                &self.tasks,
                &profile,
            )
            .map_err(|error| driver_error(&error, &self.workdir))?;
            for job in &self.order {
                let entry = &planner.jobs[*job];
                if !entry.needs_groupid {
                    continue;
                }
                let job_key = crate::plan::key(entry.rule, &entry.wildcards);
                if !planner.groupids.contains_key(&job_key) {
                    // As in Snakemake, a job without a group gets the id of local jobs.
                    let id = match whole.get(job) {
                        Some(members) => crate::groups::group_jobid(planner, members),
                        None => crate::plan::GROUP_ID.to_owned(),
                    };
                    planner.groupids.insert(job_key, id);
                    assigned = true;
                }
            }
        }
        if assigned {
            return self.plan();
        }
        crate::pipes::components(
            planner,
            &self.order,
            &mut self.needrun,
            &mut self.components,
        )
        .map_err(DriverError::new)?;
        // An incomplete file stays so when its rule may not run or the input of its rule is
        // gone, so no job may start on it, and no target may ask for it.
        let marked = |file: &String| {
            let path = self.interpreter.host.resolve(file.trim_end_matches('/'));
            (crate::metadata::snakemake_incomplete(&self.workdir, file).is_file()
                || crate::metadata::incomplete_path(&self.workdir, file).is_file())
                && std::fs::symlink_metadata(path).is_ok()
        };
        let made = |file: &String| {
            let mut jobs = self.order.iter().map(|job| &planner.jobs[*job]);
            jobs.any(|job| planner.runs(job.rule) && job.output_files().contains(file))
        };
        let unmade: BTreeSet<String> = (self.order.iter())
            .filter(|job| self.needrun.get(job).copied().unwrap_or(false) && !started(job))
            .flat_map(|job| {
                // An input function reads the files of its checkpoints.
                let read = planner.jobs[*job].checkpoints.iter().cloned();
                planner.jobs[*job].input_files().into_iter().chain(read)
            })
            .chain(self.kept.iter().cloned())
            // A target that names a rule asks for its files, or for what its checkpoints named.
            .chain((roots.iter()).flat_map(|root| {
                let read = planner.jobs[*root].checkpoints.iter().cloned();
                planner.jobs[*root].output_files().into_iter().chain(read)
            }))
            .filter(|file| marked(file) && !made(file))
            .collect();
        if !unmade.is_empty() {
            return Err(DriverError::new(format!(
                "IncompleteFilesException: The files below seem to be incomplete, and no job can \
                 make them again, as `allowed-rules` excludes their rules or the inputs of their \
                 rules are gone. If you are sure that certain files are not incomplete, remove \
                 their records in .snakemake/incomplete and .snakemake/uwe-incomplete.\n\
                 Incomplete files:\n{}",
                Vec::from_iter(unmade).join("\n")
            )));
        }
        self.position = self
            .order
            .iter()
            .enumerate()
            .map(|(position, job)| (*job, position))
            .collect();
        self.dependents.clear();
        self.remaining.clear();
        for job in &self.order {
            let mut waiting_for: Vec<usize> = planner.jobs[*job]
                .dependencies
                .iter()
                .map(|(_, dependency)| *dependency)
                .collect();
            waiting_for.sort_unstable();
            waiting_for.dedup();
            let mut count = 0;
            for dependency in waiting_for {
                self.dependents.entry(dependency).or_default().push(*job);
                if self.needrun.get(&dependency).copied().unwrap_or(false)
                    && !self.done.contains(&dependency)
                {
                    count += 1;
                }
            }
            self.remaining.insert(*job, count);
        }
        // As in Snakemake's `handle_temp`, the temporary outputs of a target job stay, unless its
        // rule is the default target or a job of the run reads them.
        for root in &roots {
            let job = &planner.jobs[*root];
            if self.state.borrow().default_target.as_ref() == Some(&planner.rules[job.rule].name) {
                continue;
            }
            let read = |file: &String| {
                let mut readers = self.dependents.get(root).into_iter().flatten();
                readers.any(|reader| {
                    self.needrun[reader]
                        && (planner.jobs[*reader].dependencies.iter())
                            .any(|(input, _)| input == file)
                })
            };
            let own = job.temporary_files().into_iter();
            self.kept.extend(own.filter(|file| !read(file)));
        }
        self.roots = roots;
        let cwl: Vec<usize> = (self.order.iter().copied())
            .filter(|job| {
                self.needrun.get(job).copied().unwrap_or(false)
                    && matches!(
                        planner.rules[planner.jobs[*job].rule].action,
                        crate::rule::Action::Cwl(_)
                    )
            })
            .collect();
        self.check_repeats(&cwl)?;
        Ok(())
    }

    /// The tasks of the jobs that can run now.
    /// The tasks of the jobs that can run now, among all planned jobs, or only among the jobs
    /// that wait for a job that finished, so that a run of many jobs stays fast.
    fn ready_tasks(&mut self, finished: Option<usize>) -> Result<Vec<Task>, DriverError> {
        let candidates: Vec<usize> = match finished {
            None => self.order.clone(),
            Some(job) => {
                let mut waiting = self.dependents.get(&job).cloned().unwrap_or_default();
                // A job that ended freed global resources that held jobs wait for.
                waiting.extend(self.held.iter().copied());
                waiting.sort_by_key(|job| self.position.get(job).copied().unwrap_or(usize::MAX));
                waiting.dedup();
                waiting
            }
        };
        // A job that uses a service starts with the service job, so that one is a candidate too.
        let mut candidates = candidates;
        let planner = self
            .planner
            .as_ref()
            .ok_or_else(|| DriverError::new("the Snakemake session has not planned its jobs"))?;
        let services: Vec<usize> = (candidates.iter())
            .flat_map(|job| {
                planner.jobs[*job]
                    .dependencies
                    .iter()
                    .map(|(_, producer)| *producer)
            })
            .filter(|producer| !crate::services::service_files(&planner.jobs[*producer]).is_empty())
            .collect();
        for producer in services {
            if !candidates.contains(&producer) {
                candidates.push(producer);
            }
        }
        let anchors: Vec<usize> = candidates
            .iter()
            .filter_map(|job| self.components.get(job)?.first().copied())
            .collect();
        for anchor in anchors {
            if !candidates.contains(&anchor) {
                candidates.push(anchor);
            }
        }
        candidates.sort_by_key(|job| !self.urgent.contains(job));
        let mut tasks = Vec::new();
        let mut built = Vec::new();
        for job in candidates {
            if !self.needrun.get(&job).copied().unwrap_or(false) || self.tasks.contains_key(&job) {
                continue;
            }
            let planner = self.planner.as_ref().ok_or_else(|| {
                DriverError::new("the Snakemake session has not planned its jobs")
            })?;
            let entry = &planner.jobs[job];
            if entry.incomplete {
                continue;
            }
            if self.remaining.get(&job).copied().unwrap_or(0) > 0 {
                continue;
            }
            let services = crate::services::service_files(entry);
            let piped = self
                .components
                .get(&job)
                .is_some_and(|jobs| !crate::pipes::files(planner, jobs).is_empty());
            if !services.is_empty() && !piped {
                tasks.extend(self.service_group(job, &services, None)?);
                continue;
            }
            if let Some(members) = self.components.get(&job).cloned()
                && members.len() > 1
            {
                if members.first() == Some(&job) {
                    tasks.extend(self.rule_group(&members, None)?);
                }
                if self.components.contains_key(&job) {
                    continue;
                }
            }
            let task = self.prepare_job(job)?;
            built.push((job, task));
        }
        // Snakemake's scheduler picks the ready jobs of the highest priority first: those of
        // `prioritize` and the jobs they wait for, then by the `priority` of their rules.
        let rank = |job: &usize| match self.urgent.contains(job) {
            true => f64::INFINITY,
            false => self.priorities.get(job).copied().unwrap_or(0.0),
        };
        built.sort_by(|(one, ..), (other, ..)| rank(other).total_cmp(&rank(one)));
        for (job, task) in built {
            let id = task.id;
            let usage = self.tallied(self.usages.get(&job).cloned().unwrap_or_default());
            let limits = crate::scheduling::limits(&self.state.borrow().global_resources);
            if !self.gate.fits(&usage, &limits) || self.updates_read(job) {
                self.prepared.insert(job, task);
                if !self.held.contains(&job) {
                    self.held.push(job);
                }
                continue;
            }
            self.held.retain(|held| *held != job);
            self.usages.remove(&job);
            let Some(task) = self.start_job(job, task)? else {
                continue;
            };
            self.gate.take(id, usage);
            match self.cwl_jobs.remove(&job) {
                Some(cwl) => tasks.extend(self.start_cwl(job, id, cwl)?),
                None => tasks.push(task),
            }
        }
        Ok(tasks)
    }

    /// The first task of a job, which planning may have built already; records what it
    /// takes of the resources, its priority, its signature and its CWL run.
    fn prepare_job(&mut self, job: usize) -> Result<Task, DriverError> {
        if let Some(task) = self.prepared.remove(&job) {
            return Ok(task);
        }
        let planner = self
            .planner
            .as_ref()
            .ok_or_else(|| DriverError::new("No Snakemake plan"))?;
        let id = TaskId(self.next_task.get());
        self.next_task.set(id.0 + 1);
        let entry = &planner.jobs[job];
        let rule = planner.rules[entry.rule].clone();
        let entry = entry.clone();
        let crate::task::Built {
            task,
            signature,
            usage,
            cwl,
            priority,
            ..
        } = {
            let state = self.state.borrow();
            let setting = crate::task::TaskSetting {
                state: &state,
                files: &self.files,
                workdir: &self.workdir,
                embedded: &self.embedded,
                sources: &self.sources,
            };
            crate::task::build(&mut self.interpreter, &setting, &rule, &entry, id, 1)
        }
        .map_err(|error| self.error(&error))?;
        self.signatures.insert(job, signature);
        self.usages.insert(job, usage);
        self.priorities.insert(job, priority);
        if let Some(cwl) = cwl {
            self.cwl_jobs.insert(job, cwl);
        }
        Ok(task)
    }

    /// Starts the prepared task of a job: places it in the shared directory, notes a
    /// checkpoint and records the job as running. `None` when its inputs are missing there.
    fn start_job(&mut self, job: usize, task: Task) -> Result<Option<Task>, DriverError> {
        let Some(mut task) = self.share(&[job], vec![task], |members| Ok(members.remove(0)))?
        else {
            return Ok(None);
        };
        let id = task.id;
        let planner = self
            .planner
            .as_mut()
            .ok_or_else(|| DriverError::new("the Snakemake session has not planned its jobs"))?;
        let rule = &planner.rules[planner.jobs[job].rule];
        if rule.checkpoint {
            let reason = format!(
                "rule `{}` is a checkpoint: Snakemake plans the workflow again after it",
                rule.name
            );
            let marker = Marker::new(MarkerKind::Checkpoint, reason);
            self.notes.push(Note::Mark(id, marker));
        }
        if self.forced.contains(&job) {
            task.reuse = crate::groups::stricter_reuse(task.reuse, workflow_graph::Reuse::Denied);
        }
        // A job whose input function looked into a checkpoint's outputs runs after it,
        // even when it reads none of its files.
        for file in &planner.jobs[job].checkpoints {
            for (other, other_task) in &self.tasks {
                if planner.jobs[*other].output_files().contains(file)
                    && !task.after.contains(other_task)
                {
                    task.after.push(*other_task);
                }
            }
        }
        planner.fixed.insert(job);
        self.tasks.insert(job, id);
        self.attempts.insert(job, 1);
        self.jobs_of_tasks.insert(id, job);
        self.outstanding += 1;
        Ok(Some(task))
    }

    /// Starts the CWL run of a `cwl:` job, whose task `id` ends once the run did. Snakemake
    /// writes the input object to a file and runs cwltool, which leaves the outputs in the
    /// working directory.
    fn start_cwl(
        &mut self,
        job: usize,
        id: TaskId,
        cwl: crate::cwl::Job,
    ) -> Result<Vec<Task>, DriverError> {
        self.check_repeats(&[job])?;
        let folder = (self.launch.scratch.join("snakemake"))
            .join("cwl")
            .join(id.0.to_string());
        let inputs = folder.join("job.json");
        std::fs::create_dir_all(&folder)
            .and_then(|()| std::fs::write(&inputs, cwl.inputs.to_string()))
            .map_err(|error| DriverError::new(format!("cannot write the CWL job: {error}")))?;
        let launch = Launch {
            target: PathBuf::from(&cwl.document),
            inputs: Some(inputs),
            output_dir: Some(self.workdir.clone()),
            scratch: folder.clone(),
            simulated: self.launch.simulated,
            ..Launch::default()
        };
        let mut options = cwl_runtime::Options {
            on_machine: self.embedded.on_machine,
            // The standard output belongs to the run, as for a CWL block of a wir document.
            print: false,
            ..Default::default()
        };
        if let Some(image) = self.state.borrow().default_image.clone() {
            options.image = image;
        }
        if let Some((javascript, cancel)) = &self.cwl_javascript {
            options.javascript = javascript.clone();
            options.javascript.bind_cancel(cancel.clone());
        }
        let downloads = folder.join("downloads");
        let mut driver =
            cwl_runtime::driver_with_options(&launch, &self.storage, downloads, options)?;
        if let Some(files) = self.files.task_files() {
            driver.use_files(files);
        }
        let tasks = driver.start()?;
        let mut run = crate::cwl::Run::new(driver, id);
        let counter = self.next_task.clone();
        let next = || {
            let id = TaskId(counter.get());
            counter.set(id.0 + 1);
            id
        };
        let tasks = run.number(tasks, &next);
        for task in &tasks {
            self.cwl_tasks.insert(task.id, job);
        }
        self.outstanding += tasks.len();
        let idle = run.idle();
        self.cwl.insert(job, run);
        if idle {
            return self.end_cwl(job, None);
        }
        Ok(tasks)
    }

    /// Takes the outcome of a task of the CWL run of a job.
    fn complete_cwl(&mut self, job: usize, outcome: Outcome) -> Result<Vec<Task>, DriverError> {
        self.outstanding = self.outstanding.saturating_sub(1);
        let Some(run) = self.cwl.get_mut(&job) else {
            return Err(DriverError::new(format!("unknown task {}", outcome.id)));
        };
        let identity = (outcome.id, outcome.attempt);
        let more = match run.complete(outcome) {
            Ok((more, accepted)) => {
                if accepted {
                    let acceptance = self.acceptance.lock();
                    acceptance
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(identity);
                }
                more
            }
            Err(error) => return self.end_cwl(job, Some(error.message)),
        };
        let counter = self.next_task.clone();
        let next = || {
            let id = TaskId(counter.get());
            counter.set(id.0 + 1);
            id
        };
        let more = run.number(more, &next);
        let idle = run.idle();
        for task in &more {
            self.cwl_tasks.insert(task.id, job);
        }
        self.outstanding += more.len();
        if !idle {
            return Ok(more);
        }
        self.end_cwl(job, None)
    }

    /// Ends the CWL run of a job: its output files go to the working directory, and the
    /// task of the job ends with those that the job declared.
    fn end_cwl(&mut self, job: usize, error: Option<String>) -> Result<Vec<Task>, DriverError> {
        let Some(mut run) = self.cwl.remove(&job) else {
            return Ok(Vec::new());
        };
        let finished = match error {
            Some(message) => Err(message),
            None => run.finish().map_err(|error| error.message),
        };
        let declared = (self.planner.as_ref())
            .map(|planner| planner.jobs[job].output_files())
            .unwrap_or_default();
        let mut outcome = Outcome {
            id: run.task,
            attempt: self.attempts.get(&job).copied().unwrap_or(1),
            ..Outcome::default()
        };
        match finished {
            Err(message) => {
                eprintln!("{message}");
                outcome.exit_code = 1;
            }
            Ok(deliveries) => {
                for delivery in deliveries {
                    let target = PathBuf::from(&delivery.target);
                    let own = (declared.iter())
                        .find(|output| self.interpreter.host.resolve(output) == target);
                    if let Some(path) = own {
                        let local = self.files.local_location(Path::new(&delivery.location));
                        outcome.files.push(workflow_graph::OutputFile {
                            path: path.clone(),
                            location: delivery.location.clone(),
                            directory: local.as_ref().is_ok_and(|local| local.is_dir()),
                            ..workflow_graph::OutputFile::default()
                        });
                    }
                    // Jobs of the shared directory read the outputs in place at once. They may
                    // change them, as cwltool leaves its outputs writable.
                    if self.shared {
                        let local = self.files.local_location(Path::new(&delivery.location));
                        local
                            .and_then(|local| crate::shared::copy_into(&local, &target))
                            .and_then(|()| crate::shared::make_writable(&target))
                            .map_err(|error| {
                                DriverError::new(format!(
                                    "cannot place {}: {error}",
                                    delivery.target
                                ))
                            })?;
                    } else if own.is_none() {
                        (self.deliveries.lock())
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(delivery);
                    }
                }
            }
        }
        // A job that runs alone, by its key, is taken by the caller.
        if !self.keys.is_empty() {
            self.cwl_ended = Some(outcome);
            return Ok(Vec::new());
        }
        self.complete(outcome)
    }

    /// Runs the Python packages without a stand-in in a container of the local engine
    /// (decision 19), which sees the folders of the workflow.
    pub fn use_python_containers(&mut self, settings: PythonContainers) {
        self.use_cancellable_python(settings, executor::CancellationToken::new());
    }

    pub fn use_cancellable_python(
        &mut self,
        settings: PythonContainers,
        cancel: executor::CancellationToken,
    ) {
        self.embedded.python_image = settings.image.clone();
        let mut javascript = self.cwl_worker.clone().unwrap_or_else(|| {
            cwl_runtime::JavaScriptSettings::new(settings.engine.clone(), cancel.clone())
        });
        javascript.journals = settings.journals.clone();
        javascript.bind_cancel(cancel.clone());
        self.cwl_javascript = Some((javascript, cancel.clone()));
        let mut folders = vec![self.workdir.clone()];
        if let Some(folder) = self.snakefile.parent() {
            folders.push(folder.to_path_buf());
        }
        let target = std::path::absolute(&self.launch.target).unwrap_or_default();
        if target.is_dir() {
            folders.push(target);
        }
        if let Some(project) = self.snakefile.parent().and_then(Path::parent) {
            folders.push(project.to_path_buf());
        }
        self.interpreter
            .packages
            .set_pins(crate::python::workflow_pins(&folders));
        self.interpreter
            .packages
            .set_starter(Rc::new(ContainerStarter::with_cancel(
                settings, folders, cancel,
            )));
    }

    /// Stops the Python container once no more Python code runs: every job that must run has
    /// its task, and no checkpoint job is left whose outputs make the workflow planned again.
    fn stop_unneeded_python(&self) {
        if !self.hooks_finished && !self.state.borrow().lifecycle.is_empty() {
            return;
        }
        if !self.interpreter.packages.is_running() {
            return;
        }
        let Some(planner) = &self.planner else {
            return;
        };
        let pending = self.needrun.iter().any(|(job, needed)| {
            *needed
                && (!self.tasks.contains_key(job)
                    || (!self.done.contains(job)
                        && planner.rules[planner.jobs[*job].rule].checkpoint))
        });
        if !pending && !self.replan {
            self.interpreter.packages.stop();
        }
    }

    /// Evaluates the Snakefile, once: the inputs and the start of a run share it.
    fn evaluate_once(&mut self) -> Result<(), DriverError> {
        if let Some(result) = &self.evaluation {
            return result.clone();
        }
        let result = self.evaluate();
        self.evaluation = Some(result.clone());
        result
    }

    /// The inputs of the workflow, described once its Snakefile is evaluated.
    pub fn inputs(&mut self) -> Result<Inputs, DriverError> {
        self.evaluate_once()?;
        let workflow = crate::inputs::Workflow::of(&self.state.borrow());
        crate::inputs::inputs(&mut self.interpreter, &workflow).map_err(|error| self.error(&error))
    }

    /// The outputs of the workflow: the files of its target rules for the config of the launch.
    pub fn outputs(&mut self) -> Result<serde_json::Value, DriverError> {
        self.evaluate_once()?;
        let (rules, targets, title) = {
            let state = self.state.borrow();
            let targets = resolved_targets(
                &state.rules,
                &self.launch.targets,
                state.default_target.as_ref(),
            );
            let folder = state.main_snakefile.parent();
            let title = folder.and_then(crate::inputs::workflow_folder);
            (state.rules.clone(), targets, title.unwrap_or_default())
        };
        crate::output_schema::schema(&mut self.interpreter, &rules, &targets, &title)
            .map_err(|error| self.error(&error))
    }

    pub fn start(&mut self) -> Result<Vec<Task>, DriverError> {
        self.evaluate_once()?;
        self.sources = Rc::new(crate::sources::Sources::find(&self.state.borrow()));
        self.plan()?;
        self.begin_run()?;
        self.ready_tasks(None)
    }

    /// What a run does once it has planned, before its first task: it reports assumed
    /// inputs, takes the lock and runs `onstart` when a job runs.
    fn begin_run(&mut self) -> Result<(), DriverError> {
        self.report_assumed();
        self.take_lock()?;
        if self.needrun.values().any(|needed| *needed) {
            if !self.state.borrow().lifecycle.is_empty() {
                std::fs::create_dir_all(&self.launch.scratch)
                    .and_then(|()| {
                        std::fs::write(
                            self.launch.scratch.join("snakemake.log"),
                            self.files.messages.borrow().join("\n"),
                        )
                    })
                    .map_err(|error| DriverError::new(error.to_string()))?;
            }
            self.run_hook(GlobalKeyword::OnStart)?;
            self.hooks_started = true;
        }
        Ok(())
    }

    /// Locks the working directory for the files of the planned jobs, as Snakemake does
    /// before it runs them: the inputs of all jobs, and the outputs of those that run.
    fn take_lock(&mut self) -> Result<(), DriverError> {
        let Some(planner) = &self.planner else {
            return Ok(());
        };
        if self.launch.simulated || self.state.borrow().profile.nolock {
            return Ok(());
        }
        let mut inputs = Vec::new();
        let mut outputs = Vec::new();
        for job in &self.order {
            inputs.extend(planner.jobs[*job].input_files());
            if self.needrun.get(job).copied().unwrap_or(false) {
                let values = planner.jobs[*job].output.values.iter();
                outputs.extend(values.filter_map(Value::as_str).map(str::to_owned));
            }
        }
        for files in [&mut inputs, &mut outputs] {
            let mut seen = HashSet::new();
            files.retain(|file| seen.insert(file.clone()));
        }
        match &mut self.lock {
            Some(lock) => lock.extend(&inputs, &outputs).map_err(DriverError::new)?,
            None => {
                self.lock = Some(
                    crate::locks::Lock::take(&self.workdir, &inputs, &outputs)
                        .map_err(DriverError::new)?,
                );
            }
        }
        Ok(())
    }

    fn run_hook(&mut self, keyword: GlobalKeyword) -> Result<(), DriverError> {
        let function = self.state.borrow().lifecycle.get(&keyword).cloned();
        let Some(function) = function else {
            return Ok(());
        };
        let log = self.launch.scratch.join("snakemake.log");
        let before = self.files.messages.borrow().len();
        self.files.lifecycle.set(Some(keyword.text()));
        let result = self.interpreter.call(
            &function,
            Args::new(vec![Value::str(log.to_string_lossy().as_ref())]),
        );
        self.files.lifecycle.set(None);
        let messages = self.files.messages.borrow()[before..].to_vec();
        for message in &messages {
            eprintln!("{message}");
        }
        std::fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .and_then(|mut file| writeln!(file, "{}", messages.join("\n")))
            .map_err(|error| DriverError::new(error.to_string()))?;
        result.map(|_| ()).map_err(|error| self.error(&error))
    }

    fn failure_hook(&mut self, error: &str) -> Result<(), DriverError> {
        self.abandon();
        let result = if self.hooks_started && !self.hooks_finished {
            self.hooks_finished = true;
            if self
                .state
                .borrow()
                .lifecycle
                .contains_key(&GlobalKeyword::OnError)
            {
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(self.launch.scratch.join("snakemake.log"))
                    .and_then(|mut file| writeln!(file, "{error}"))
                    .map_err(|error| DriverError::new(error.to_string()))?;
            }
            self.run_hook(GlobalKeyword::OnError)
        } else {
            Ok(())
        };
        // The files of the workflow that it never closed are written, as at CPython's exit.
        let _ = self.interpreter.close_files(true);
        self.interpreter.packages.stop();
        result
    }

    fn report_assumed(&self) {
        let Some(planner) = &self.planner else { return };
        let assumed = planner.assumed_files(&self.roots);
        if assumed.is_empty() || std::env::var_os("UWE_QUIET").is_some() {
            return;
        }
        eprintln!(
            "snakemake: {} input files that no rule makes do not exist and are assumed to, like {}",
            assumed.len(),
            assumed[0]
        );
    }

    pub fn complete(&mut self, outcome: Outcome) -> Result<Vec<Task>, DriverError> {
        if let Some(job) = self.cwl_tasks.remove(&outcome.id) {
            return self.complete_cwl(job, outcome);
        }
        let mut outcome = outcome;
        self.unplace(&mut outcome)?;
        if let Some(members) = self.groups.remove(&outcome.id) {
            return self.complete_group(members, outcome);
        }
        let identity = (outcome.id, outcome.attempt);
        let Some(job) = self.jobs_of_tasks.get(&outcome.id).copied() else {
            return Err(DriverError::new(format!("unknown task {}", outcome.id)));
        };
        match self.take_job(job, outcome)? {
            Taken::Retry(task) => Ok(vec![*task]),
            Taken::Failed(message) => self.failed(message),
            // Accepted before the next jobs, whose workflow code may run commands first.
            Taken::Accepted => {
                self.accept(identity);
                self.next_tasks(&[job])
            }
        }
    }

    /// Ends the task of the shared directory that gave the outcome: takes its outputs from
    /// where the job left them, or puts a stored result there.
    fn unplace(&mut self, outcome: &mut Outcome) -> Result<(), DriverError> {
        let Some(placed) = self.placed.remove(&outcome.id) else {
            return Ok(());
        };
        let succeeded = outcome.exit_code == 0;
        let written = placed.written.clone();
        crate::shared::finish(placed, outcome, succeeded).map_err(|error| {
            DriverError::new(format!("cannot finish task {}: {error}", outcome.id))
        })?;
        self.release_written(&written);
        if outcome.cached && succeeded {
            self.restore(outcome)?;
        }
        Ok(())
    }

    /// Takes the outcome of the task of one job as Snakemake does: a failed attempt runs
    /// again while the rule allows, else the job fails; outputs are checked and delivered.
    fn take_job(&mut self, job: usize, mut outcome: Outcome) -> Result<Taken, DriverError> {
        self.outstanding = self.outstanding.saturating_sub(1);
        self.gate.release(outcome.id);
        // Only reads while this outcome is handled explain an error of it.
        *self.files.last_output_read.borrow_mut() = None;
        if outcome.exit_code != 0
            && let Some(task) = self.retry(job, outcome.id)?
        {
            return Ok(Taken::Retry(Box::new(task)));
        }
        if outcome.exit_code != 0 {
            let message = format!(
                "Error in rule {}: the task ended with exit code {}",
                self.rule_name(job),
                outcome.exit_code
            );
            self.remove_failed(&[job])?;
            return Ok(Taken::Failed(message));
        }
        if !self.launch.simulated
            && let Err(error) = self.check_outputs(job, &mut outcome)
        {
            if let Some(task) = self.retry(job, outcome.id)? {
                return Ok(Taken::Retry(Box::new(task)));
            }
            self.remove_failed(&[job])?;
            return Ok(Taken::Failed(error.message));
        }
        if let Some(task) = self.measure(job, &outcome)? {
            return Ok(Taken::Retry(Box::new(task)));
        }
        self.drop_backups(&[job])?;
        let delivery_start = self
            .deliveries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        if let Some(message) = self.take_outcome(job, outcome)? {
            return Ok(Taken::Failed(message));
        }
        self.queue_signatures(&[job], delivery_start)?;
        self.release_temporary(&[job])?;
        Ok(Taken::Accepted)
    }

    /// Takes the outcome of a group of a service job and the jobs that use it: each job gets
    /// the files that it declared.
    fn complete_group(
        &mut self,
        members: Vec<(usize, Vec<String>)>,
        outcome: Outcome,
    ) -> Result<Vec<Task>, DriverError> {
        let identity = (outcome.id, outcome.attempt);
        let jobs: Vec<usize> = members.iter().map(|(job, _)| *job).collect();
        match self.take_group(members, outcome)? {
            Taken::Retry(task) => Ok(vec![*task]),
            Taken::Failed(message) => self.failed(message),
            Taken::Accepted => {
                let next = self.next_tasks(&jobs);
                if next.is_ok() {
                    self.accept(identity);
                }
                next
            }
        }
    }

    /// Takes the outcome of the task of a group as Snakemake does: a failed attempt runs again
    /// while a rule of the group allows, else the group fails; each job takes its outputs.
    fn take_group(
        &mut self,
        members: Vec<(usize, Vec<String>)>,
        outcome: Outcome,
    ) -> Result<Taken, DriverError> {
        self.outstanding = self.outstanding.saturating_sub(1);
        self.gate.release(outcome.id);
        *self.files.last_output_read.borrow_mut() = None;
        let jobs: Vec<usize> = members.iter().map(|(job, _)| *job).collect();
        if outcome.exit_code != 0 {
            if let Some(task) = self.retry_group(&members, outcome.id)? {
                return Ok(Taken::Retry(Box::new(task)));
            }
            let rules: Vec<String> = (members.iter())
                .map(|(job, _)| self.rule_name(*job))
                .collect();
            let message = format!(
                "Error in group of rules {}: the task ended with exit code {}",
                rules.join(", "),
                outcome.exit_code
            );
            self.remove_failed(&jobs)?;
            return Ok(Taken::Failed(message));
        }
        let mut outcomes = Vec::new();
        for (job, declared) in &members {
            let mut own = outcome.clone();
            let trimmed = |path: &str| {
                path.trim_start_matches('/')
                    .trim_end_matches('/')
                    .to_owned()
            };
            own.files.retain(|file| {
                let path = trimmed(&file.path);
                (declared.iter()).any(|output| {
                    let output = trimmed(output);
                    path == output || path.starts_with(&format!("{output}/"))
                })
            });
            if !self.launch.simulated
                && let Err(error) = self.check_outputs(*job, &mut own)
            {
                if let Some(task) = self.retry_group(&members, outcome.id)? {
                    return Ok(Taken::Retry(Box::new(task)));
                }
                self.remove_failed(&jobs)?;
                return Ok(Taken::Failed(error.message));
            }
            outcomes.push((*job, own));
        }
        self.drop_backups(&jobs)?;
        let delivery_start = self
            .deliveries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        for (job, own) in outcomes {
            if let Some(message) = self.take_outcome(job, own)? {
                return Ok(Taken::Failed(message));
            }
        }
        self.queue_signatures(&jobs, delivery_start)?;
        self.release_temporary(&jobs)?;
        Ok(Taken::Accepted)
    }

    /// Readies the task of `jobs` for the shared working directory when jobs run there: each
    /// job is prepared, then `combine` makes the task of their tasks. `None` when a job lacks
    /// an input, which fails it, as Snakemake's `wait_for_files` does.
    fn share(
        &mut self,
        jobs: &[usize],
        mut members: Vec<Task>,
        combine: impl FnOnce(&mut Vec<Task>) -> Result<Task, DriverError>,
    ) -> Result<Option<Task>, DriverError> {
        if !self.shared {
            return combine(&mut members).map(Some);
        }
        let planner = self
            .planner
            .as_ref()
            .ok_or_else(|| DriverError::new("the Snakemake session has not planned its jobs"))?;
        // The jobs of one task make some inputs of the others while it runs.
        let later: Vec<String> = (jobs.iter())
            .flat_map(|job| planner.jobs[*job].output_files())
            .collect();
        for job in jobs {
            let missing = crate::shared::missing_inputs(&self.workdir, &planner.jobs[*job], &later);
            if !missing.is_empty() {
                let message = format!(
                    "WorkflowError in rule {}: Missing files after the jobs before it ended: {}",
                    planner.rules[planner.jobs[*job].rule].name,
                    missing.join(", ")
                );
                self.failures.push(message);
                return Ok(None);
            }
        }
        let mut placed = crate::shared::Placed::default();
        for (job, task) in jobs.iter().zip(&mut members) {
            let entry = &planner.jobs[*job];
            let shadow = planner.rules[entry.rule].shadow.as_deref();
            let backup = !self.measured.contains_key(job);
            crate::shared::prepare(&self.workdir, entry, shadow, backup, task, &mut placed)
                .map_err(|error| DriverError::new(format!("cannot prepare a job: {error}")))?;
            // Outputs in place are incomplete until the job ended well, so that a run that
            // stops meanwhile makes them again, as Snakemake's incomplete markers do.
            let outputs = (entry.output.values.iter())
                .filter(|value| value.tag("service").is_none())
                .filter_map(Value::as_str);
            for output in outputs {
                crate::metadata::mark_running(&self.workdir, output).map_err(|error| {
                    DriverError::new(format!("cannot mark output {output} incomplete: {error}"))
                })?;
            }
        }
        let mut task = combine(&mut members)?;
        crate::shared::place(&self.workdir, &mut task, &mut placed, &self.run)
            .map_err(|error| DriverError::new(format!("cannot place a job: {error}")))?;
        for file in &placed.written {
            *self.written.entry(file.clone()).or_default() += 1;
        }
        self.placed.insert(task.id, placed);
        Ok(Some(task))
    }

    /// Removes the files written for a task that ended once no running task needs them.
    fn release_written(&mut self, files: &[PathBuf]) {
        for file in files {
            let Some(count) = self.written.get_mut(file) else {
                continue;
            };
            *count -= 1;
            if *count == 0 {
                self.written.remove(file);
                let _ = crate::shared::release(&self.workdir, file, &self.run);
            }
        }
    }

    /// Puts the outputs of a stored result that answered a job of the shared directory into
    /// the directory, where the job would have written them; Snakemake's checks then see a
    /// job that ran.
    fn restore(&self, outcome: &Outcome) -> Result<(), DriverError> {
        for file in &outcome.files {
            let target = self.interpreter.host.resolve(&file.path);
            let restored = self
                .files
                .local_location(Path::new(&file.location))
                .and_then(|local| {
                    match file.directory {
                        true => crate::shared::remove(&target)?,
                        false => crate::shared::remove_output(&target, &file.path)?,
                    }
                    crate::shared::copy_restored(&local, &target, &self.workdir)?;
                    // The store keeps its files read-only; the job's own outputs are not.
                    crate::shared::make_writable(&target)
                });
            restored.map_err(|error| {
                DriverError::new(format!("cannot restore output {}: {error}", file.path))
            })?;
        }
        Ok(())
    }

    /// Whether a job updates a file in the shared directory that another job still has to
    /// read as it was before, which Snakemake runs first (`handle_update_flags`), or would
    /// remove a file that a running job reads, when a checkpoint made it run again.
    fn updates_read(&self, job: usize) -> bool {
        let Some(planner) = self.planner.as_ref().filter(|_| self.shared) else {
            return false;
        };
        let running = |reader: &usize| {
            (self.tasks.get(reader)).is_some_and(|task| self.placed.contains_key(task))
        };
        if (self.dependents.get(&job)).is_some_and(|readers| readers.iter().any(running)) {
            return true;
        }
        let updated: Vec<&str> = (planner.jobs[job].output.values.iter())
            .filter(|value| value.tag("update").is_some())
            .filter_map(Value::as_str)
            .collect();
        !updated.is_empty()
            && self.order.iter().any(|reader| {
                *reader != job
                    && self.needrun.get(reader).copied().unwrap_or(false)
                    && !self.done.contains(reader)
                    && (planner.jobs[*reader].input.values.iter()).any(|value| {
                        value.tag("before_update").is_some()
                            && value.as_str().is_some_and(|file| updated.contains(&file))
                    })
            })
    }

    /// Whether a task of several jobs, or of a job that runs by its key, fits beside the running
    /// ones; a job of it waits for the global resources otherwise, as Snakemake's scheduler
    /// holds a group job back. A retry keeps what its task took.
    fn admit(&mut self, anchor: usize, retry: bool, usage: &crate::scheduling::Usage) -> bool {
        let limits = crate::scheduling::limits(&self.state.borrow().global_resources);
        let mut usage = self.tallied(usage.clone());
        if !retry && !self.gate.fits(&usage, &limits) {
            if !self.held.contains(&anchor) {
                self.held.push(anchor);
            }
            usage.retain(|(name, _)| limits.contains_key(name));
            self.refused = Some(usage);
            return false;
        }
        self.held.retain(|held| *held != anchor);
        true
    }

    /// What of a job's usage the run tallies: a run that submits jobs elsewhere leaves out the
    /// resources whose scope is `local`, which each job has a pool of, as in Snakemake.
    fn tallied(&self, mut usage: crate::scheduling::Usage) -> crate::scheduling::Usage {
        if !self.local {
            let state = self.state.borrow();
            usage.retain(|(name, _)| {
                state
                    .resource_scopes
                    .get(name)
                    .is_none_or(|scope| scope != "local")
            });
        }
        usage
    }

    /// Snakemake's `cleanup_workdir`: removes the empty folders of the files of the jobs that
    /// are not there, like those of temporary files, and their empty parents.
    fn clean_folders(&self) {
        let Some(planner) = &self.planner else {
            return;
        };
        let mut folders = std::collections::BTreeSet::new();
        for job in &self.order {
            let entry = &planner.jobs[*job];
            let files = (entry.output.values.iter()).chain(&entry.input.values);
            for file in files.filter_map(Value::as_str) {
                let path = self.workdir.join(file);
                if !path.exists()
                    && let Some(parent) = path.parent()
                {
                    folders.insert(parent.to_path_buf());
                }
            }
        }
        for folder in folders {
            let mut current = folder.as_path();
            // `remove_dir` removes only empty folders; the working directory stays.
            while current.starts_with(&self.workdir)
                && current != self.workdir
                && std::fs::remove_dir(current).is_ok()
            {
                let Some(parent) = current.parent() else {
                    break;
                };
                current = parent;
            }
        }
    }

    /// Cleans the shared folder of a task before a machine retry starts it again.
    fn prepare_retry(&mut self, id: TaskId) -> Result<(), DriverError> {
        let Some(planner) = self.planner.as_ref().filter(|_| self.shared) else {
            return Ok(());
        };
        let jobs: Vec<usize> = match self.groups.get(&id) {
            Some(members) => members.iter().map(|(job, _)| *job).collect(),
            None => self.jobs_of_tasks.get(&id).copied().into_iter().collect(),
        };
        for job in jobs {
            let entry = &planner.jobs[job];
            let shadow = planner.rules[entry.rule].shadow.as_deref();
            crate::shared::reset(&self.workdir, entry, shadow, self.placed.get(&id))
                .map_err(|error| DriverError::new(format!("cannot reset retry: {error}")))?;
        }
        Ok(())
    }

    /// Removes the outputs of failed jobs in the shared directory, as Snakemake does since
    /// they might be corrupted.
    fn remove_failed(&self, jobs: &[usize]) -> Result<(), DriverError> {
        self.restore_updates(jobs)?;
        let Some(planner) = self.planner.as_ref().filter(|_| self.shared) else {
            return Ok(());
        };
        for job in jobs {
            crate::shared::remove_outputs(&self.workdir, &planner.jobs[*job], false)
                .map_err(|error| DriverError::new(format!("cannot remove outputs: {error}")))?;
            // Snakemake's `cleanup`: the outputs of a failed job are not incomplete anymore.
            let outputs = (planner.jobs[*job].output.values.iter()).filter_map(Value::as_str);
            for output in outputs {
                let _ = crate::metadata::clear_incomplete(&self.workdir, output);
            }
        }
        Ok(())
    }

    /// Cleans up after the tasks that the run stopped, as Snakemake does for the jobs it
    /// terminates: their shadow directories go, `update()` outputs get their content back,
    /// and the other outputs are removed.
    fn abandon(&mut self) {
        let placed: Vec<(TaskId, crate::shared::Placed)> = self.placed.drain().collect();
        for (id, placed) in placed {
            let written = placed.written.clone();
            let mut outcome = Outcome::default();
            if let Err(error) = crate::shared::finish(placed, &mut outcome, false) {
                eprintln!("cannot clean up task {id}: {error}");
            }
            self.release_written(&written);
            let jobs: Vec<usize> = match self.groups.get(&id) {
                Some(members) => members.iter().map(|(job, _)| *job).collect(),
                None => self.jobs_of_tasks.get(&id).copied().into_iter().collect(),
            };
            if let Err(error) = self.remove_failed(&jobs) {
                eprintln!("cannot clean up task {id}: {}", error.message);
            }
        }
    }

    /// Gives the `update()` outputs of failed jobs in the shared directory their content from
    /// before the jobs, as Snakemake does before it removes the other outputs or retries.
    fn restore_updates(&self, jobs: &[usize]) -> Result<(), DriverError> {
        let Some(planner) = self.planner.as_ref().filter(|_| self.shared) else {
            return Ok(());
        };
        for job in jobs {
            crate::shared::restore_updates(&self.workdir, &planner.jobs[*job])
                .map_err(|error| DriverError::new(format!("cannot restore outputs: {error}")))?;
        }
        Ok(())
    }

    /// Removes the backups of the `update()` outputs of jobs that ended well.
    fn drop_backups(&self, jobs: &[usize]) -> Result<(), DriverError> {
        let Some(planner) = self.planner.as_ref().filter(|_| self.shared) else {
            return Ok(());
        };
        for job in jobs {
            crate::shared::drop_backups(&self.workdir, &planner.jobs[*job])
                .map_err(|error| DriverError::new(format!("cannot remove a backup: {error}")))?;
        }
        Ok(())
    }

    /// Removes the `temp()` outputs of the shared directory that no job waits for anymore,
    /// as Snakemake's `handle_temp`: those of the `finished` jobs and of their inputs.
    fn release_temporary(&mut self, finished: &[usize]) -> Result<(), DriverError> {
        let notemp = self.state.borrow().profile.notemp;
        let Some(planner) = self.planner.as_ref().filter(|_| self.shared && !notemp) else {
            return Ok(());
        };
        let mut candidates = std::mem::take(&mut self.deferred);
        for job in finished {
            let own = planner.jobs[*job].temporary_files();
            candidates.extend(own.into_iter().map(|file| (file, *job)));
            for (file, producer) in &planner.jobs[*job].dependencies {
                if planner.jobs[*producer].temporary_files().contains(file) {
                    candidates.push((file.clone(), *producer));
                }
            }
        }
        // A job that waits for a checkpoint may still need any file.
        if self.replan || self.order.iter().any(|job| planner.jobs[*job].incomplete) {
            self.deferred = candidates;
            return Ok(());
        }
        for (file, producer) in candidates {
            let waiting = self.order.iter().any(|consumer| {
                self.needrun.get(consumer).copied().unwrap_or(false)
                    && !self.done.contains(consumer)
                    && (planner.jobs[*consumer].dependencies.iter())
                        .any(|(input, maker)| *input == file && *maker == producer)
            });
            if waiting || self.kept.contains(&file) {
                continue;
            }
            let whole = planner.jobs[producer].output.values.iter().any(|value| {
                value.as_str() == Some(file.as_str()) && value.tag("directory").is_some()
            });
            let path = self.workdir.join(file.trim_end_matches('/'));
            let removed = match whole {
                true => crate::shared::remove(&path),
                false => crate::shared::remove_output(&path, &file),
            };
            removed.map_err(|error| {
                DriverError::new(format!("cannot remove temporary output {file}: {error}"))
            })?;
        }
        Ok(())
    }

    fn accept(&self, identity: (TaskId, u32)) {
        let mut acceptance = self
            .acceptance
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        acceptance.insert(identity);
    }

    fn queue_signatures(
        &mut self,
        jobs: &[usize],
        delivery_start: usize,
    ) -> Result<(), DriverError> {
        if self.launch.simulated {
            return Ok(());
        }
        let deliveries = self
            .deliveries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)[delivery_start..]
            .to_vec();
        let planner = self
            .planner
            .as_ref()
            .ok_or_else(|| DriverError::new("the Snakemake session has not planned its jobs"))?;
        let (mut placed, mut sent, mut kept) = (Vec::new(), Vec::new(), Vec::new());
        for job in jobs {
            let Some(signature) = self.signatures.get(job) else {
                continue;
            };
            for value in &planner.jobs[*job].output.values {
                if value.tag("service").is_some() {
                    continue;
                }
                let Some(output) = value.as_str() else {
                    continue;
                };
                let storage = value
                    .tag(crate::storage::TAG)
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let target = storage.clone().unwrap_or_else(|| {
                    self.interpreter
                        .host
                        .resolve(output.trim_end_matches('/'))
                        .to_string_lossy()
                        .into_owned()
                });
                let delivered = deliveries.iter().any(|delivery| {
                    delivery.target.trim_end_matches('/') == target.trim_end_matches('/')
                });
                let mut record = OutputRecord {
                    output: output.to_owned(),
                    signature: signature.clone(),
                    temporary: value.tag("temp").is_some() || value.tag("pipe").is_some(),
                    directory: value.tag("directory").is_some(),
                    storage,
                };
                if self.shared
                    && !delivered
                    && record.temporary
                    && record.storage.is_some()
                    && !self.state.borrow().profile.notemp
                    && let Some(fields) = record.signature.as_object_mut()
                {
                    fields.insert("undelivered".into(), serde_json::Value::Bool(true));
                }
                let uploaded = delivered && record.storage.is_some();
                match (self.shared && !uploaded, delivered) {
                    (true, _) => placed.push(record),
                    (_, true) => sent.push(record),
                    (_, false) => kept.push(record),
                }
            }
        }
        // In the shared directory the outputs are in place already, but for uploads.
        for record in &placed {
            let output = &record.output;
            crate::metadata::publish_signature(&self.workdir, output, &record.signature).map_err(
                |error| {
                    DriverError::new(format!("cannot record successful output {output}: {error}"))
                },
            )?;
            let _ = crate::metadata::clear_incomplete(&self.workdir, output);
        }
        if !sent.is_empty() {
            for record in &sent {
                let output = &record.output;
                crate::metadata::mark_incomplete(&self.workdir, output).map_err(|error| {
                    DriverError::new(format!("cannot mark output {output} incomplete: {error}"))
                })?;
                // The mark of the running job would stop the next run, this one repeats the job.
                let running = crate::metadata::snakemake_incomplete(&self.workdir, output);
                let _ = std::fs::remove_file(running);
            }
            self.publications.push(SignaturePublication {
                deliveries,
                records: sent,
            });
        }
        // Undelivered outputs wait until the run ends well, so a later failure still repeats them.
        if !kept.is_empty() {
            self.publications.push(SignaturePublication {
                deliveries: Vec::new(),
                records: kept,
            });
        }
        Ok(())
    }

    fn delivered(&mut self, delivery: &Delivery) -> Result<(), DriverError> {
        if let Some(position) = self
            .protections
            .iter()
            .position(|expected| expected == delivery)
        {
            crate::metadata::protect(Path::new(&delivery.target)).map_err(|error| {
                DriverError::new(format!(
                    "cannot protect output {}: {error}",
                    delivery.target
                ))
            })?;
            self.protections.remove(position);
        }
        for index in (0..self.publications.len()).rev() {
            let pending = &mut self.publications[index];
            if let Some(position) = pending
                .deliveries
                .iter()
                .position(|expected| expected == delivery)
            {
                pending.deliveries.remove(position);
                if pending.deliveries.is_empty() {
                    let pending = self.publications.remove(index);
                    for record in &pending.records {
                        let output = &record.output;
                        crate::metadata::publish_signature(
                            &self.workdir,
                            output,
                            &record.signature,
                        )
                        .map_err(|error| {
                            DriverError::new(format!(
                                "cannot record successful output {output}: {error}"
                            ))
                        })?;
                    }
                    for record in pending.records {
                        let output = &record.output;
                        crate::metadata::clear_incomplete(&self.workdir, output).map_err(
                            |error| {
                                DriverError::new(format!(
                                    "cannot complete output {output} metadata: {error}"
                                ))
                            },
                        )?;
                    }
                }
                break;
            }
        }
        Ok(())
    }

    /// Takes the outcome of a job that ended well: checks its outputs, hands them to the
    /// working directory and lets the jobs after it go on. Gives why its outputs are wrong, if
    /// they are.
    fn take_outcome(
        &mut self,
        job: usize,
        outcome: Outcome,
    ) -> Result<Option<String>, DriverError> {
        // The outputs go to the working directory, as Snakemake leaves them there, except the
        // temporary ones.
        let mut temporary = (self.planner.as_ref())
            .map(|planner| planner.jobs[job].temporary_files())
            .unwrap_or_default();
        temporary.retain(|file| !self.kept.contains(file));
        // `notemp` keeps them, as Snakemake skips `handle_temp`.
        if self.state.borrow().profile.notemp {
            temporary.clear();
        }
        // An executor may give an absolute output without its leading `/`, as the simulator does.
        let declared = self
            .planner
            .as_ref()
            .map(|planner| planner.jobs[job].output_files())
            .unwrap_or_default();
        for file in &outcome.files {
            let relative = file.path.trim_end_matches('/');
            let absolute = declared.iter().find(|output| {
                output.starts_with('/')
                    && Path::new(&file.path).is_relative()
                    && output.trim_start_matches('/').trim_end_matches('/') == relative
            });
            let path = match absolute {
                Some(output) => PathBuf::from(output.trim_end_matches('/')),
                None => self.interpreter.host.resolve(&file.path),
            };
            let storage_target = self.planner.as_ref().and_then(|planner| {
                planner.jobs[job].output.values.iter().find_map(|value| {
                    let output = value.as_str()?;
                    (self.interpreter.host.resolve(output.trim_end_matches('/')) == path)
                        .then(|| value.tag(crate::storage::TAG)?.as_str().map(str::to_owned))
                        .flatten()
                })
            });
            let protected = || {
                self.planner.as_ref().is_some_and(|planner| {
                    planner.jobs[job].output.values.iter().any(|value| {
                        value.tag("protected").is_some()
                            && value.as_str().is_some_and(|output| {
                                self.interpreter.host.resolve(output.trim_end_matches('/')) == path
                            })
                    })
                })
            };
            // Snakemake protects the local copy of a file in storage, not the object.
            let stored = storage_target.is_some();
            if self.shared && stored && protected() && path.exists() {
                crate::metadata::protect(&path).map_err(|error| {
                    DriverError::new(format!("cannot protect output {}: {error}", path.display()))
                })?;
            }
            // A job of the shared directory left its outputs in place.
            if self.shared && !stored {
                if protected() {
                    crate::metadata::protect(&path).map_err(|error| {
                        DriverError::new(format!(
                            "cannot protect output {}: {error}",
                            path.display()
                        ))
                    })?;
                }
            } else if !temporary
                .iter()
                .any(|output| self.interpreter.host.resolve(output) == path)
            {
                let mut deliveries = self
                    .deliveries
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let delivery = Delivery {
                    location: file.location.clone(),
                    target: storage_target.unwrap_or_else(|| path.to_string_lossy().into_owned()),
                    mode: DeliveryMode::Copy,
                    overwrite: true,
                };
                if !self.launch.simulated && !stored && protected() {
                    self.protections.push(delivery.clone());
                }
                deliveries.push(delivery);
            }
            if file.directory
                && let Some(planner) = self.planner.as_mut()
            {
                planner.made_folders.push(path.clone());
            }
            if !self.shared {
                self.files.add_output(
                    &path,
                    Produced {
                        location: PathBuf::from(&file.location),
                        directory: file.directory,
                    },
                );
            }
        }
        if !self.launch.simulated {
            self.empty_logs(job, &outcome)?;
            self.benchmark(job, &outcome)?;
        }
        self.done.insert(job);
        if self.needrun.get(&job).copied().unwrap_or(false) {
            for dependent in self.dependents.get(&job).cloned().unwrap_or_default() {
                if let Some(count) = self.remaining.get_mut(&dependent) {
                    *count = count.saturating_sub(1);
                }
            }
        }
        let planner = self
            .planner
            .as_mut()
            .ok_or_else(|| DriverError::new("the Snakemake session has not planned its jobs"))?;
        if planner.rules[planner.jobs[job].rule].checkpoint {
            planner
                .checkpoints_done
                .extend(planner.jobs[job].output_files());
            self.replan = true;
        }
        Ok(None)
    }

    /// The tasks that can run after `jobs` ended.
    fn next_tasks(&mut self, jobs: &[usize]) -> Result<Vec<Task>, DriverError> {
        // After a failure, running jobs end, but no job starts unless the run keeps going.
        if !self.failures.is_empty() && !self.launch.keep_going {
            return Ok(Vec::new());
        }
        if self.replan {
            self.replan = false;
            self.plan()?;
            self.take_lock()?;
            return self.ready_tasks(None);
        }
        let mut tasks = Vec::new();
        for job in jobs {
            tasks.extend(self.ready_tasks(Some(*job))?);
        }
        Ok(tasks)
    }

    /// The task of a service job that is ready to run, with the jobs that use its `services`
    /// outputs, once they wait for nothing else; `None` while one of them still waits.
    fn service_group(
        &mut self,
        job: usize,
        services: &[String],
        retry: Option<TaskId>,
    ) -> Result<Option<Task>, DriverError> {
        let (users, expanded) = self.service_users(job, services)?;
        let planner = self
            .planner
            .as_ref()
            .ok_or_else(|| DriverError::new("the Snakemake session has not planned its jobs"))?;
        let waiting = |user: &usize| {
            planner.jobs[*user].incomplete
                || planner.jobs[*user]
                    .dependencies
                    .iter()
                    .any(|(_, producer)| {
                        *producer != job
                            && !users.contains(producer)
                            && self.needrun.get(producer).copied().unwrap_or(false)
                            && !self.done.contains(producer)
                    })
                || self.tasks.contains_key(user)
        };
        if retry.is_none() && users.iter().any(waiting) {
            return Ok(None);
        }
        let id = retry.unwrap_or_else(|| {
            let id = TaskId(self.next_task.get());
            self.next_task.set(id.0 + 1);
            id
        });
        let attempt = if retry.is_some() {
            self.attempts.get(&job).copied().unwrap_or(1) + 1
        } else {
            1
        };
        let mut members = Vec::new();
        let mut declared = Vec::new();
        let mut usages = Vec::new();
        for member in std::iter::once(job).chain(users) {
            let planner = self.planner.as_ref().ok_or_else(|| {
                DriverError::new("the Snakemake session has not planned its jobs")
            })?;
            let rule = planner.rules[planner.jobs[member].rule].clone();
            let entry = planner.jobs[member].clone();
            let crate::task::Built {
                task,
                signature,
                cwl,
                usage,
                ..
            } = {
                let state = self.state.borrow();
                let setting = crate::task::TaskSetting {
                    state: &state,
                    files: &self.files,
                    workdir: &self.workdir,
                    embedded: &self.embedded,
                    sources: &self.sources,
                };
                crate::task::build(&mut self.interpreter, &setting, &rule, &entry, id, attempt)
            }
            .map_err(|error| self.error(&error))?;
            if cwl.is_some() {
                return Err(cwl_grouped());
            }
            self.signatures.insert(member, signature);
            declared.push((member, task.outputs.clone()));
            members.push(task);
            usages.push(usage);
        }
        if expanded
            && members
                .iter()
                .any(|member| member.image != members[0].image)
        {
            tracing::debug!(
                "Snakemake service group has different images; running explicit group members separately"
            );
            for (member, _) in &declared {
                self.components.remove(member);
            }
            return self.service_group(job, services, retry);
        }
        let jobs: Vec<usize> = declared.iter().map(|(member, _)| *member).collect();
        self.check_repeats(&jobs)?;
        // The jobs of a service run at once.
        let usage = crate::scheduling::combined(&usages, &vec![0; usages.len()]);
        if !self.admit(job, retry.is_some(), &usage) {
            return Ok(None);
        }
        let combine = |members: &mut Vec<Task>| {
            crate::services::combine(members, services, id).map_err(DriverError::new)
        };
        let Some(mut task) = self.share(&jobs, members, combine)? else {
            return Ok(None);
        };
        let usage = self.tallied(usage);
        self.gate.take(id, usage);
        if retry.is_some()
            || declared
                .iter()
                .any(|(member, _)| self.forced.contains(member))
        {
            task.reuse = crate::groups::stricter_reuse(task.reuse, workflow_graph::Reuse::Denied);
        }
        for (member, _) in &declared {
            self.planner
                .as_mut()
                .ok_or_else(|| DriverError::new("the Snakemake session has not planned its jobs"))?
                .fixed
                .insert(*member);
            self.tasks.insert(*member, id);
            self.attempts.insert(*member, attempt);
        }
        self.jobs_of_tasks.insert(id, job);
        self.groups.insert(id, declared);
        self.outstanding += 1;
        Ok(Some(task))
    }

    /// The jobs that use the `services` of `job` and run in its task, with the jobs that run
    /// together with them, and whether those came in through groups or pipes.
    fn service_users(
        &self,
        job: usize,
        services: &[String],
    ) -> Result<(Vec<usize>, bool), DriverError> {
        let planner = self
            .planner
            .as_ref()
            .ok_or_else(|| DriverError::new("the Snakemake session has not planned its jobs"))?;
        let mut users: Vec<usize> = (self.order.iter().copied())
            .filter(|user| {
                (planner.jobs[*user].dependencies.iter())
                    .any(|(file, producer)| *producer == job && services.contains(file))
            })
            .filter(|user| self.needrun.get(user).copied().unwrap_or(false))
            .collect();
        let direct_users = users.clone();
        let mut expanded = false;
        for user in direct_users {
            if let Some(component) = self.components.get(&user) {
                for member in component.iter() {
                    if !users.contains(member) {
                        users.push(*member);
                        expanded = true;
                    }
                }
            }
        }
        let mut connected = HashSet::from([job]);
        for member in &self.order {
            if planner.jobs[*member]
                .dependencies
                .iter()
                .any(|(_, producer)| connected.contains(producer))
            {
                connected.insert(*member);
            }
        }
        let mut required = HashSet::new();
        let mut pending = users;
        while let Some(member) = pending.pop() {
            if required.insert(member) {
                pending.extend(
                    planner.jobs[member]
                        .dependencies
                        .iter()
                        .map(|(_, producer)| *producer),
                );
            }
        }
        let users = self
            .order
            .iter()
            .copied()
            .filter(|member| {
                *member != job
                    && connected.contains(member)
                    && required.contains(member)
                    && self.needrun.get(member).copied().unwrap_or(false)
                    && !self.done.contains(member)
            })
            .collect();
        Ok((users, expanded))
    }

    fn retry_group(
        &mut self,
        members: &[(usize, Vec<String>)],
        id: TaskId,
    ) -> Result<Option<Task>, DriverError> {
        let Some((job, _)) = members.first() else {
            return Ok(None);
        };
        let planner = self
            .planner
            .as_ref()
            .ok_or_else(|| DriverError::new("the Snakemake session has not planned its jobs"))?;
        let retries = members
            .iter()
            .filter_map(|(member, _)| {
                planner.rules[planner.jobs[*member].rule]
                    .retries
                    .as_ref()
                    .and_then(Value::as_int)
            })
            .max()
            .unwrap_or(0)
            .max(0) as u32;
        if self.attempts.get(job).copied().unwrap_or(1) > retries {
            return Ok(None);
        }
        let jobs = members.iter().map(|(job, _)| *job).collect::<Vec<_>>();
        self.restore_updates(&jobs)?;
        let planner = self
            .planner
            .as_ref()
            .ok_or_else(|| DriverError::new("the Snakemake session has not planned its jobs"))?;
        let services = crate::services::service_files(&planner.jobs[*job]);
        if services.is_empty() || !crate::pipes::files(planner, &jobs).is_empty() {
            return self.rule_group(&jobs, Some(id));
        }
        self.service_group(*job, &services, Some(id))
    }

    fn rule_group(
        &mut self,
        jobs: &[usize],
        retry: Option<TaskId>,
    ) -> Result<Option<Task>, DriverError> {
        let planner = self
            .planner
            .as_ref()
            .ok_or_else(|| DriverError::new("No Snakemake plan"))?;
        if retry.is_none()
            && jobs.iter().any(|job| {
                planner.jobs[*job].incomplete
                    || self.tasks.contains_key(job)
                    || planner.jobs[*job].dependencies.iter().any(|(_, producer)| {
                        !jobs.contains(producer)
                            && self.needrun.get(producer).copied().unwrap_or(false)
                            && !self.done.contains(producer)
                    })
            })
        {
            return Ok(None);
        }
        let id = retry.unwrap_or_else(|| {
            let id = TaskId(self.next_task.get());
            self.next_task.set(id.0 + 1);
            id
        });
        let attempt = retry.map_or(1, |_| self.attempts.get(&jobs[0]).copied().unwrap_or(1) + 1);
        let mut members = Vec::new();
        let mut declared = Vec::new();
        let mut usages = Vec::new();
        for job in jobs {
            let entry = &planner.jobs[*job];
            let state = self.state.borrow();
            let setting = crate::task::TaskSetting {
                state: &state,
                files: &self.files,
                workdir: &self.workdir,
                embedded: &self.embedded,
                sources: &self.sources,
            };
            let crate::task::Built {
                task,
                signature,
                cwl,
                usage,
                ..
            } = crate::task::build(
                &mut self.interpreter,
                &setting,
                &planner.rules[entry.rule],
                entry,
                id,
                attempt,
            )
            .map_err(|error| driver_error(&error, &self.workdir))?;
            if cwl.is_some() {
                return Err(cwl_grouped());
            }
            self.signatures.insert(*job, signature);
            declared.push((*job, task.outputs.clone()));
            members.push(task);
            usages.push(usage);
        }
        let pipes = crate::pipes::files(planner, jobs);
        let services: Vec<_> = jobs
            .iter()
            .flat_map(|job| crate::services::service_files(&planner.jobs[*job]))
            .collect();
        if members
            .iter()
            .any(|member| member.image != members[0].image)
        {
            if !pipes.is_empty() {
                let mut required = HashMap::new();
                crate::pipes::components(planner, &self.order, &mut self.needrun, &mut required)
                    .map_err(DriverError::new)?;
                let conflict = jobs.iter().enumerate().any(|(index, job)| {
                    required.get(job).is_some_and(|component| {
                        component.iter().any(|peer| {
                            jobs.iter()
                                .position(|candidate| candidate == peer)
                                .is_some_and(|other| members[other].image != members[index].image)
                        })
                    })
                });
                if conflict {
                    return Err(DriverError::unsupported(
                        "Snakemake pipe jobs must run together and require the same container image",
                    ));
                }
                for job in jobs {
                    self.components.remove(job);
                    if let Some(component) = required.get(job) {
                        self.components.insert(*job, component.clone());
                    }
                }
                if let Some(component) = required.get(&jobs[0]) {
                    return self.rule_group(component, retry);
                }
                return Ok(None);
            }
            tracing::debug!(jobs = ?jobs, "Snakemake group uses different images; running separate tasks");
            for job in jobs {
                self.components.remove(job);
            }
            return Ok(None);
        }
        self.check_repeats(jobs)?;
        // Jobs joined by pipes or services run at once; the others in layers.
        let layers = match pipes.is_empty() && services.is_empty() {
            true => crate::groups::layers(planner, jobs),
            false => vec![0; jobs.len()],
        };
        let usage = crate::scheduling::combined(&usages, &layers);
        let prior: Vec<Vec<String>> = (jobs.iter())
            .map(|job| {
                (planner.jobs[*job].input.values.iter())
                    .filter(|value| value.tag("before_update").is_some())
                    .filter_map(|value| value.as_str().map(|s| s.trim_end_matches('/').to_owned()))
                    .collect()
            })
            .collect();
        if !self.admit(jobs[0], retry.is_some(), &usage) {
            return Ok(None);
        }
        let combine = |members: &mut Vec<Task>| {
            crate::groups::combine(members, id, &pipes, &services, &prior).map_err(DriverError::new)
        };
        let Some(mut task) = self.share(jobs, members, combine)? else {
            return Ok(None);
        };
        let usage = self.tallied(usage);
        self.gate.take(id, usage);
        if retry.is_some() || jobs.iter().any(|job| self.forced.contains(job)) {
            task.reuse = crate::groups::stricter_reuse(task.reuse, workflow_graph::Reuse::Denied);
        }
        for job in jobs {
            self.planner.as_mut().unwrap().fixed.insert(*job);
            self.tasks.insert(*job, id);
            self.attempts.insert(*job, attempt);
        }
        self.jobs_of_tasks.insert(id, jobs[0]);
        self.groups.insert(id, declared);
        self.outstanding += 1;
        Ok(Some(task))
    }

    /// Refuses a benchmark of several runs for a job that uwe runs once, as part of a group or as
    /// a CWL run.
    fn check_repeats(&self, jobs: &[usize]) -> Result<(), DriverError> {
        let planner = self.planner.as_ref();
        let repeated = planner.and_then(|planner| {
            let mut repeated = jobs.iter().filter(|job| planner.jobs[**job].repeats() > 1);
            repeated.next()
        });
        match repeated {
            None => Ok(()),
            Some(job) => Err(DriverError::unsupported(format!(
                "repeat() in the benchmark of rule {}: uwe measures several runs only of a job \
                 with a task of its own, not in a group, a pipe, a service or a cwl rule",
                self.rule_name(*job)
            ))),
        }
    }

    /// Whether the run ends after a failed job: the running jobs end, and no other job starts.
    pub fn draining(&self) -> bool {
        !self.failures.is_empty() && !self.launch.keep_going
    }

    /// The name of the rule of a job.
    fn rule_name(&self, job: usize) -> String {
        (self.planner.as_ref())
            .map(|planner| planner.rules[planner.jobs[job].rule].name.clone())
            .unwrap_or_default()
    }

    /// Notes a job that failed. Snakemake starts no job after it, and with `--keep-going` the
    /// jobs that do not depend on it; so the jobs after it never become ready either way. A
    /// run that keeps going plans again when a checkpoint waited for this job.
    fn failed(&mut self, message: String) -> Result<Vec<Task>, DriverError> {
        self.failures.push(message);
        if self.launch.keep_going && self.replan {
            return self.next_tasks(&[]);
        }
        // A run that keeps going starts the held jobs that the failed job made room for.
        if self.launch.keep_going && !self.held.is_empty() {
            return self.ready_tasks(None);
        }
        Ok(Vec::new())
    }

    /// Makes the `touch()` outputs that the job did not make, as Snakemake touches them after
    /// the job, and fails as Snakemake does when other outputs are missing.
    fn check_outputs(&mut self, job: usize, outcome: &mut Outcome) -> Result<(), DriverError> {
        let planner = self
            .planner
            .as_ref()
            .ok_or_else(|| DriverError::new("the Snakemake session has not planned its jobs"))?;
        let entry = &planner.jobs[job];
        let rule = planner.rules[entry.rule].name.clone();
        let touched = entry.touched_files();
        let directories: Vec<String> = (entry.output.values.iter())
            .filter(|value| value.tag("directory").is_some())
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect();
        let ensured: Vec<(String, Value)> = entry
            .output
            .values
            .iter()
            .filter_map(|value| Some((value.as_str()?.to_owned(), value.tag("ensure")?.clone())))
            .collect();
        let wildcards = crate::objects::NamedList::wildcards(&entry.wildcards);
        // Pipes and services do not become stored output files.
        let outputs: Vec<String> = (entry.output.values.iter())
            .filter(|value| value.tag("service").is_none() && value.tag("pipe").is_none())
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect();
        let made = |outcome: &Outcome, output: &str| {
            let output = output.trim_start_matches('/').trim_end_matches('/');
            (outcome.files.iter())
                .any(|file| file.path.trim_start_matches('/').trim_end_matches('/') == output)
        };
        let mut missing = Vec::new();
        for output in &outputs {
            if made(outcome, output) {
                continue;
            }
            if touched.iter().any(|file| file == output) {
                let directory = directories.contains(output);
                let location = self.touch(output, directory).map_err(|error| {
                    DriverError::new(format!("cannot touch {output} of rule {rule}: {error}"))
                })?;
                outcome.files.push(workflow_graph::OutputFile {
                    path: output.clone(),
                    location: location.to_string_lossy().into_owned(),
                    ..workflow_graph::OutputFile::default()
                });
                continue;
            }
            missing.push(output.clone());
        }
        if missing.is_empty()
            && self.shared
            && let Some(planner) = &self.planner
        {
            let improper = crate::shared::settle(&self.workdir, &planner.jobs[job])
                .map_err(|error| DriverError::new(format!("cannot touch outputs: {error}")))?;
            if !improper.is_empty() {
                return Err(DriverError::new(format!(
                    "ImproperOutputException in rule {rule}: Outputs of incorrect type \
                     (directories when expecting files or vice versa). Output directories must \
                     be flagged with directory(): {}",
                    improper.join(", ")
                )));
            }
        }
        if missing.is_empty() {
            for (output, options) in ensured {
                let Value::Dict(options) = options.plain() else {
                    continue;
                };
                let options = options.borrow().clone();
                let file = outcome
                    .files
                    .iter()
                    .find(|file| {
                        file.path.trim_start_matches('/').trim_end_matches('/')
                            == output.trim_start_matches('/').trim_end_matches('/')
                    })
                    .ok_or_else(|| {
                        DriverError::new(format!("ensure output {output} is missing"))
                    })?;
                let path = self
                    .files
                    .local_location(Path::new(&file.location))
                    .map_err(|error| DriverError::new(format!("cannot check {output}: {error}")))?;
                let non_empty = options.get("non_empty").cloned().unwrap_or(Value::None);
                if self
                    .interpreter
                    .truthy(&non_empty)
                    .map_err(|error| self.error(&error))?
                    && std::fs::metadata(&path)
                        .map_err(|error| DriverError::new(error.to_string()))?
                        .len()
                        == 0
                {
                    return Err(DriverError::new(format!(
                        "EnsureException in rule {rule}: {output} is empty"
                    )));
                }
                let mut expected = Vec::new();
                for algorithm in ["sha256", "md5", "sha1"] {
                    let value = options.get(algorithm).cloned().unwrap_or(Value::None);
                    if matches!(value.plain(), Value::None) {
                        continue;
                    }
                    let value =
                        crate::task::evaluate(&mut self.interpreter, &value, &wildcards, &[])
                            .map_err(|error| self.error(&error))?;
                    let checksum = value.as_str().ok_or_else(|| DriverError::new(format!(
                        "EnsureException in rule {rule}: {algorithm} for {output} must be a string"
                    )))?;
                    expected.push((algorithm, checksum.to_owned()));
                }
                if !expected.is_empty() {
                    let checksums = output_checksums(&path).map_err(|error| {
                        DriverError::new(format!("cannot checksum {output}: {error}"))
                    })?;
                    for (algorithm, expected) in expected {
                        if checksums
                            .iter()
                            .find(|(name, _)| *name == algorithm)
                            .is_none_or(|(_, checksum)| checksum != &expected)
                        {
                            return Err(DriverError::new(format!(
                                "EnsureException in rule {rule}: {algorithm} checksum mismatch for {output}"
                            )));
                        }
                    }
                }
            }
            return Ok(());
        }
        Err(DriverError::new(format!(
            "MissingOutputException in rule {rule}: Job {} completed successfully, but some \
             output files are missing: {}",
            outcome.id,
            missing.join(", ")
        )))
    }

    /// An empty file for a `touch()` output in the scratch folder of the run, or in place in
    /// the shared directory.
    fn touch(&mut self, output: &str, directory: bool) -> std::io::Result<PathBuf> {
        if self.shared {
            let path = self.workdir.join(output);
            crate::shared::touch(&path, directory)?;
            return Ok(path);
        }
        let folder = self.touched.get_or_insert_with(|| {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |time| time.as_nanos());
            self.launch
                .scratch
                .join("snakemake")
                .join("touched")
                .join(format!("{}-{nanos}", std::process::id()))
        });
        let path = folder.join(output.trim_start_matches('/'));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, b"")?;
        Ok(path)
    }

    /// The benchmark file of a finished job, which Snakemake writes with the time the job took
    /// and what it used, unless the job wrote it itself.
    fn benchmark(&mut self, job: usize, outcome: &Outcome) -> Result<(), DriverError> {
        let name = (self.planner.as_ref())
            .and_then(|planner| planner.jobs[job].benchmark.as_ref())
            .and_then(|value| value.as_str().map(str::to_owned));
        let Some(name) = name else {
            return Ok(());
        };
        let path = self.interpreter.host.resolve(&name);
        if (outcome.files.iter()).any(|file| self.interpreter.host.resolve(&file.path) == path) {
            return Ok(());
        }
        let runs = (self.measured.remove(&job)).unwrap_or_else(|| vec![outcome.clone()]);
        let text = crate::benchmark::text(&runs, &name);
        if self.shared {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| DriverError::new(error.to_string()))?;
            }
            let temp = path.with_file_name(format!(".uwe-{}-{}.part", self.run, outcome.id));
            if let Err(error) =
                std::fs::write(&temp, &text).and_then(|()| std::fs::rename(&temp, &path))
            {
                let _ = std::fs::remove_file(&temp);
                return Err(DriverError::new(error.to_string()));
            }
            return Ok(());
        }
        let file = self
            .launch
            .scratch
            .join(format!("benchmark-{}", outcome.id));
        std::fs::create_dir_all(&self.launch.scratch)
            .and_then(|()| std::fs::write(&file, text))
            .map_err(|error| DriverError::new(error.to_string()))?;
        self.files.add_output(
            &path,
            Produced {
                location: file.clone(),
                directory: false,
            },
        );
        let mut deliveries = self
            .deliveries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        deliveries.push(Delivery {
            location: file.to_string_lossy().into_owned(),
            target: path.to_string_lossy().into_owned(),
            mode: DeliveryMode::Copy,
            overwrite: true,
        });
        Ok(())
    }

    /// Snakemake's `handle_log`: a log file that a finished job did not write is delivered
    /// empty.
    fn empty_logs(&mut self, job: usize, outcome: &Outcome) -> Result<(), DriverError> {
        let logs: Vec<String> = (self.planner.as_ref())
            .map(|planner| {
                (planner.jobs[job].log.values.iter())
                    .filter_map(|value| value.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let written: Vec<PathBuf> = (outcome.files.iter())
            .map(|file| self.interpreter.host.resolve(&file.path))
            .collect();
        for log in logs {
            let path = self.interpreter.host.resolve(&log);
            if written.contains(&path) {
                continue;
            }
            let empty = self.launch.scratch.join("empty-log");
            std::fs::create_dir_all(&self.launch.scratch)
                .and_then(|()| std::fs::write(&empty, ""))
                .map_err(|error| DriverError::new(error.to_string()))?;
            let mut deliveries = self
                .deliveries
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            deliveries.push(Delivery {
                location: empty.to_string_lossy().into_owned(),
                target: path.to_string_lossy().into_owned(),
                mode: DeliveryMode::Copy,
                overwrite: true,
            });
        }
        Ok(())
    }

    /// The next attempt of a failed job, while its rule's `retries` allow one, with its
    /// resources evaluated for that attempt, as Snakemake runs it.
    fn retry(&mut self, job: usize, id: TaskId) -> Result<Option<Task>, DriverError> {
        let planner = self
            .planner
            .as_ref()
            .ok_or_else(|| DriverError::new("the Snakemake session has not planned its jobs"))?;
        let rule = &planner.rules[planner.jobs[job].rule];
        let attempt = self.attempts.get(&job).copied().unwrap_or(1);
        let retries = (rule.retries.as_ref())
            .and_then(Value::as_int)
            .map_or(0, |retries| retries.max(0) as u32);
        // The CWL run of a `cwl:` job does not start again.
        if attempt > retries || matches!(rule.action, crate::rule::Action::Cwl(_)) {
            return Ok(None);
        }
        let name = rule.name.clone();
        self.restore_updates(&[job])?;
        eprintln!(
            "Trying to restart job of rule {name} (attempt {}).",
            attempt + 1
        );
        // Snakemake measures all runs of a benchmark again.
        self.measured.remove(&job);
        self.again(job, id, attempt + 1)
    }

    /// The next run of a job that ended well, while its benchmark measures more runs, which
    /// Snakemake runs one after the other. A stored result is no measured run.
    fn measure(&mut self, job: usize, outcome: &Outcome) -> Result<Option<Task>, DriverError> {
        let repeats = (self.planner.as_ref()).map_or(1, |planner| planner.jobs[job].repeats());
        if repeats == 1 || self.launch.simulated {
            return Ok(None);
        }
        let runs = self.measured.entry(job).or_default();
        if !outcome.cached {
            runs.push(outcome.clone());
        }
        if runs.len() >= repeats {
            return Ok(None);
        }
        self.accept((outcome.id, outcome.attempt));
        let attempt = self.attempts.get(&job).copied().unwrap_or(1);
        self.again(job, outcome.id, attempt)
    }

    /// The task of a job that runs again as its `attempt`, with the resources of that attempt.
    /// `None` when an input is missing.
    fn again(&mut self, job: usize, id: TaskId, attempt: u32) -> Result<Option<Task>, DriverError> {
        let planner = self
            .planner
            .as_ref()
            .ok_or_else(|| DriverError::new("the Snakemake session has not planned its jobs"))?;
        let rule = planner.rules[planner.jobs[job].rule].clone();
        let entry = planner.jobs[job].clone();
        let crate::task::Built {
            task,
            signature,
            usage,
            ..
        } = {
            let state = self.state.borrow();
            let setting = crate::task::TaskSetting {
                state: &state,
                files: &self.files,
                workdir: &self.workdir,
                embedded: &self.embedded,
                sources: &self.sources,
            };
            crate::task::build(&mut self.interpreter, &setting, &rule, &entry, id, attempt)
        }
        .map_err(|error| self.error(&error))?;
        self.signatures.insert(job, signature);
        let Some(mut task) = self.share(&[job], vec![task], |members| Ok(members.remove(0)))?
        else {
            return Ok(None);
        };
        task.reuse = crate::groups::stricter_reuse(task.reuse, workflow_graph::Reuse::Denied);
        // The new attempt may take more of the global resources; it does not wait for them.
        let usage = self.tallied(usage);
        self.gate.take(id, usage);
        self.attempts.insert(job, attempt);
        self.outstanding += 1;
        Ok(Some(task))
    }

    pub fn finish(&mut self) -> Result<(), DriverError> {
        if let Some(first) = self.failures.first() {
            let message = match self.failures.len() {
                1 => first.clone(),
                count => format!("{first}; and {} more jobs failed", count - 1),
            };
            return Err(DriverError::new(message));
        }
        let Some(planner) = &self.planner else {
            return Ok(());
        };
        let waiting: Vec<String> = self
            .needrun
            .iter()
            .filter(|(job, needed)| **needed && !self.done.contains(job))
            .map(|(job, _)| planner.rules[planner.jobs[*job].rule].name.clone())
            .collect();
        if !waiting.is_empty() {
            return Err(DriverError::new(format!(
                "{} jobs did not run, like a job of rule {}",
                waiting.len(),
                waiting[0]
            )));
        }
        let mut remaining = Vec::new();
        let mut undelivered = Vec::new();
        for pending in std::mem::take(&mut self.publications) {
            match pending.deliveries.is_empty() {
                true => undelivered.extend(pending.records),
                false => remaining.push(pending),
            }
        }
        self.publications = remaining;
        let clean = !self.shared && !self.launch.simulated && !self.state.borrow().profile.notemp;
        for mut record in undelivered {
            let output = &record.output;
            if clean && record.temporary {
                let path = self.interpreter.host.resolve(output.trim_end_matches('/'));
                if self.kept.contains(output) {
                    if let Some((location, _)) = self.files.location(&path) {
                        crate::metadata::mark_incomplete(&self.workdir, output).map_err(
                            |error| {
                                DriverError::new(format!(
                                    "cannot mark output {output} incomplete: {error}"
                                ))
                            },
                        )?;
                        let target = record
                            .storage
                            .clone()
                            .unwrap_or_else(|| path.to_string_lossy().into_owned());
                        let delivery = Delivery {
                            location: location.to_string_lossy().into_owned(),
                            target,
                            mode: DeliveryMode::Copy,
                            overwrite: true,
                        };
                        self.deliveries
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(delivery.clone());
                        self.publications.push(SignaturePublication {
                            deliveries: vec![delivery],
                            records: vec![record],
                        });
                        continue;
                    }
                } else if record.storage.is_none() {
                    let removed = match record.directory {
                        true => crate::shared::remove(&path),
                        false => crate::shared::remove_output(&path, output),
                    };
                    removed.map_err(|error| {
                        DriverError::new(format!(
                            "cannot remove temporary output {output}: {error}"
                        ))
                    })?;
                } else if let Some(fields) = record.signature.as_object_mut() {
                    fields.insert("undelivered".into(), serde_json::Value::Bool(true));
                }
            }
            match crate::metadata::clear_incomplete(&self.workdir, output) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(DriverError::new(format!(
                        "cannot complete output {output} metadata: {error}"
                    )));
                }
                _ => {}
            }
            crate::metadata::publish_signature(&self.workdir, output, &record.signature).map_err(
                |error| DriverError::new(format!("cannot record output {output}: {error}")),
            )?;
        }
        self.release_temporary(&[])?;
        if self.shared {
            self.clean_folders();
        }
        if self.hooks_started && !self.hooks_finished {
            self.hooks_finished = true;
            self.run_hook(GlobalKeyword::OnSuccess)?;
        }
        // The files of the workflow that it never closed are written, as at CPython's exit.
        self.interpreter
            .close_files(true)
            .map_err(|error| self.error(&error))?;
        self.interpreter.packages.stop();
        let results = self.target_files();
        *self.results.lock().unwrap_or_else(PoisonError::into_inner) = Some(results);
        Ok(())
    }

    /// The files of the targets, as [`Session::outputs`] names them: the items of the target
    /// jobs, their inputs where they have no outputs, like those of `all`, and target files.
    pub(crate) fn target_files(&self) -> serde_json::Value {
        let Some(planner) = &self.planner else {
            return serde_json::Value::Object(serde_json::Map::new());
        };
        let targets = resolved_targets(
            &planner.rules,
            &self.launch.targets,
            self.state.borrow().default_target.as_ref(),
        );
        let mut groups = Vec::new();
        for target in &targets {
            if !planner.rules.iter().any(|rule| rule.name == *target) {
                // A file behind `until` or `omit-from` is none that this run brought up to date.
                let limited = !self.launch.until.is_empty() || !self.launch.omit_from.is_empty();
                let mut planned = self
                    .order
                    .iter()
                    .map(|job| planner.jobs[*job].output_files());
                if limited && !planned.any(|files| files.contains(target)) {
                    continue;
                }
                let mut made =
                    (self.order.iter()).flat_map(|job| &planner.jobs[*job].output.values);
                let directory = made.any(|value| {
                    value.as_str() == Some(target) && value.tag("directory").is_some()
                });
                groups.push((None, vec![(target.clone(), directory)], false));
                continue;
            }
            let found = (self.roots.iter()).find(|job| {
                let rule = planner.jobs[**job].rule;
                planner.rules[rule].name == *target
            });
            let Some(job) = found.map(|job| &planner.jobs[*job]) else {
                continue;
            };
            let items = match job.output.values.is_empty() {
                true => &job.input,
                false => &job.output,
            };
            for (name, values, many) in items.named_entries() {
                let files = (values.iter())
                    .filter_map(|value| {
                        let directory = value.tag("directory").is_some();
                        value.as_str().map(|path| (path.to_owned(), directory))
                    })
                    .collect();
                groups.push((name, files, many));
            }
        }
        crate::output_schema::results(groups, &self.workdir)
    }
}

/// Normalizes relative targets once rules are known, leaving any that would match a rule name.
fn resolved_targets(
    rules: &[crate::rule::Rule],
    targets: &[String],
    default: Option<&String>,
) -> Vec<String> {
    if targets.is_empty() {
        return default.cloned().into_iter().collect();
    }
    let is_rule = |name: &str| rules.iter().any(|rule| rule.name == name);
    (targets.iter())
        .map(|target| {
            if is_rule(target) || Path::new(target).is_absolute() {
                return target.clone();
            }
            let normalized = crate::functions::normpath(target);
            match is_rule(&normalized) {
                true => target.clone(),
                false => normalized,
            }
        })
        .collect()
}

/// Why a `cwl:` job cannot run in a pipe or service group: its CWL run has tasks of its own.
fn cwl_grouped() -> DriverError {
    DriverError::unsupported(
        "a cwl rule in a pipe or service: uwe runs the CWL document of a cwl rule as tasks of their own",
    )
}

fn output_checksums(path: &Path) -> std::io::Result<[(&'static str, String); 3]> {
    let mut input = BufReader::new(std::fs::File::open(path)?);
    let mut sha256 = sha2::Sha256::new();
    let mut md5 = md5::Md5::new();
    let mut sha1 = sha1::Sha1::new();
    loop {
        let bytes = input.fill_buf()?;
        if bytes.is_empty() {
            break;
        }
        sha256.update(bytes);
        md5.update(bytes);
        sha1.update(bytes);
        let length = bytes.len();
        input.consume(length);
    }
    let hex = |bytes: &[u8]| bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok([
        ("sha256", hex(&sha256.finalize())),
        ("md5", hex(&md5.finalize())),
        ("sha1", hex(&sha1.finalize())),
    ])
}

/// The driver the engine talks to. The session lives on a thread of its own with a large
/// stack, since workflow code may recurse deeply.
pub struct SnakemakeDriver {
    requests: Sender<Request>,
    replies: Receiver<Reply>,
    /// The answers to requests for the inputs.
    inputs: Receiver<InputsReply>,
    /// The answers to requests for the outputs.
    outputs: Receiver<OutputsReply>,
    worker: Option<JoinHandle<()>>,
    /// The notes of the session, which it adds before each reply.
    notes: Arc<Mutex<Vec<Note>>>,
    /// The outputs that the session asked to deliver.
    deliveries: Arc<Mutex<Vec<Delivery>>>,
    /// The files of the tasks, which the session reads outputs through.
    files: Arc<OnceLock<Arc<dyn Files>>>,
    /// Whether the session drains the run after a failed job, as of its last reply.
    draining: Arc<AtomicBool>,
    acceptance: Arc<Mutex<HashSet<(TaskId, u32)>>>,
    /// The files of the targets once the session has finished.
    results: Arc<Mutex<Option<serde_json::Value>>>,
    simulated: bool,
    /// The answer of the session to the last request of a job.
    answers: adapter::Answers,
    /// The commands of workflow code that a request of a job waits for.
    commands: HashSet<TaskId>,
}

impl SnakemakeDriver {
    /// The files of the targets of a finished run, also of a simulated one, whose files the
    /// simulator made up: each output of [`Driver::outputs`] by its name, as File values.
    pub fn exported(&self) -> Option<serde_json::Value> {
        let results = self.results.lock().unwrap_or_else(PoisonError::into_inner);
        results.clone()
    }

    fn ask(&mut self, request: Request) -> Reply {
        if self.requests.send(request).is_err() {
            return Err(DriverError::new("the Snakemake session ended unexpectedly"));
        }
        self.replies
            .recv()
            .unwrap_or_else(|_| Err(DriverError::new("the Snakemake session ended unexpectedly")))
    }
}

impl Driver for SnakemakeDriver {
    fn language(&self) -> Language {
        Language::Snakemake
    }

    fn start(&mut self) -> Result<Vec<Task>, DriverError> {
        self.ask(Request::Start)
    }

    fn complete(&mut self, outcome: Outcome) -> Result<Vec<Task>, DriverError> {
        self.ask(Request::Complete(Box::new(outcome)))
    }

    fn prepare_retry(&mut self, task: TaskId) -> Result<(), DriverError> {
        self.ask(Request::PrepareRetry(task)).map(|_| ())
    }

    fn take_acceptance(&mut self, task: TaskId, attempt: u32) -> bool {
        let mut acceptance = self
            .acceptance
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        acceptance.remove(&(task, attempt))
    }

    fn notes(&mut self) -> Vec<Note> {
        self.notes
            .lock()
            .map(|mut notes| std::mem::take(&mut *notes))
            .unwrap_or_default()
    }

    fn deliveries(&mut self) -> Vec<Delivery> {
        let mut deliveries = self
            .deliveries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut deliveries)
    }

    fn delivered(&mut self, delivery: &Delivery) -> Result<(), DriverError> {
        self.ask(Request::Delivered(delivery.clone())).map(|_| ())
    }

    fn use_files(&mut self, files: Arc<dyn Files>) {
        let _ = self.files.set(files);
    }

    fn draining(&self) -> bool {
        self.draining.load(Ordering::Relaxed)
    }

    fn results(&self) -> Option<serde_json::Value> {
        self.exported().filter(|_| !self.simulated)
    }

    fn inputs(&mut self) -> Result<Option<Inputs>, DriverError> {
        let ended = || DriverError::new("the Snakemake session ended unexpectedly");
        self.requests.send(Request::Inputs).map_err(|_| ended())?;
        self.inputs.recv().unwrap_or_else(|_| Err(ended()))
    }

    fn outputs(&mut self) -> Result<Option<serde_json::Value>, DriverError> {
        let ended = || DriverError::new("the Snakemake session ended unexpectedly");
        self.requests.send(Request::Outputs).map_err(|_| ended())?;
        self.outputs.recv().unwrap_or_else(|_| Err(ended()))
    }

    fn finish(&mut self) -> Result<(), DriverError> {
        let result = self.ask(Request::Finish).map(|_| ());
        let pending = !self
            .deliveries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty();
        if result.is_ok()
            && !pending
            && let Some(worker) = self.worker.take()
        {
            let _ = worker.join();
        }
        result
    }

    fn failed(&mut self, error: &workflow_graph::ExecuteError) -> Result<(), DriverError> {
        if self.worker.is_none() {
            return Ok(());
        }
        let result = self.ask(Request::Failed(error.to_string())).map(|_| ());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        result
    }
}

impl Drop for SnakemakeDriver {
    fn drop(&mut self) {
        let (closed, _) = channel();
        self.requests = closed;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// What a Snakemake run may use besides its launch.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    /// The Python container of decision 19; without it, an import of a package without a
    /// stand-in stops the run.
    pub python: Option<PythonContainers>,
    /// The storage providers that files of the workflow on the web come from, like modules
    /// from a private server; the built-in ones without it.
    pub storage: Storage,
    pub cancel: executor::CancellationToken,
    /// The local worker for the JavaScript of `cwl:` jobs, which all blocks of a run share;
    /// `None` uses the helper container.
    pub javascript_worker: Option<cwl_runtime::JavaScriptSettings>,
    /// The Git client for Snakefiles of `gitfile(...)` in repositories on the web.
    pub git: Option<crate::gitfile::GitClient>,
    /// The environment that the workflow reads, like `os.environ` and the variables of
    /// `envvars`; `None` reads the environment of the process.
    pub environment: Option<Vec<(String, String)>>,
    /// The folders that workflow code may reach on disk besides its working folder and the
    /// files of the launch; `None` reaches all. It only reads and lists the folder of the workflow.
    pub roots: Option<Vec<PathBuf>>,
    /// Shared folders of an isolated run, like the cache and the store, whose files workflow
    /// code may read by their paths but not list or change. The scratch folder is one too.
    pub read_only: Vec<PathBuf>,
    /// Folders of an isolated run whose files workflow code may read and list but not change.
    pub readable: Vec<PathBuf>,
}

/// Runtime options supplied by the CLI in addition to workflow profile defaults.
#[derive(Clone, Debug, Default)]
pub struct RunSettings {
    pub image: Option<String>,
    pub offline: bool,
    pub rerun_triggers: Option<Vec<String>>,
    pub conda: bool,
    /// Whether the executor sees the working directory at its path, so that jobs run in it
    /// as in Snakemake; a simulated run never does.
    pub shared_workdir: bool,
    /// Whether jobs run on this machine, as Snakemake's local runs, which form no group jobs.
    pub local: bool,
    /// Whether no site of another executor takes a job either, so that no scheduler needs the
    /// memory of a job that states none.
    pub on_machine: bool,
    /// The folder that the run starts in, as if launched there: the working directory of a
    /// Snakefile, and where relative config files and profiles start. Else the process's.
    pub workdir: Option<PathBuf>,
    /// A folder of a project folder target to work in, like Snakemake's `--directory .test`:
    /// the run works in a copy of it in `workdir`, so that it writes nothing into the project.
    pub directory: Option<PathBuf>,
    /// Whether the run only plans its jobs, like a compile into wir: the code of the Snakefile
    /// writes its files in memory then, as in a simulated run, and the run writes them.
    pub planning: bool,
}

/// The working folder of a run of the project `target` in its `directory`: a copy in the
/// folder that the run starts in, else in the working directory of the process. A simulated
/// run writes nothing, so it reads the folder of the project itself.
fn staged(
    target: &Path,
    directory: &Path,
    folder: Option<&Path>,
    simulated: bool,
) -> Result<PathBuf, DriverError> {
    let outside = || {
        DriverError::new(format!(
            "the working folder {} is no folder inside {}",
            directory.display(),
            target.display()
        ))
    };
    let inside = (directory.components()).all(|part| matches!(part, Component::Normal(_)));
    let project = std::fs::canonicalize(target).map_err(|_| outside())?;
    let source = std::fs::canonicalize(target.join(directory)).map_err(|_| outside())?;
    if !inside || !source.starts_with(&project) || !source.is_dir() {
        return Err(outside());
    }
    if simulated {
        return Ok(source);
    }
    let workdir = match folder {
        Some(folder) => folder.to_owned(),
        None => std::env::current_dir().map_err(|error| DriverError::new(error.to_string()))?,
    };
    std::fs::create_dir_all(&workdir).map_err(|error| DriverError::new(error.to_string()))?;
    let mut copying = Vec::new();
    copy_missing(&source, &workdir, &project, &mut copying)
        .map_err(|error| DriverError::new(format!("cannot copy {}: {error}", source.display())))?;
    Ok(workdir)
}

/// Copies the files of `from` in `project` that `to` lacks, so a resume keeps what its run made.
/// It reads only through links that stay in the project and writes through no link of `to`;
/// `copying` holds the folders being copied, which a link back to one would copy forever.
fn copy_missing(
    from: &Path,
    to: &Path,
    project: &Path,
    copying: &mut Vec<PathBuf>,
) -> std::io::Result<()> {
    let refused = |text: String| std::io::Error::other(text);
    if copying.iter().any(|folder| folder == from) {
        return Err(refused(format!("{} is a link loop", from.display())));
    }
    copying.push(from.to_owned());
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let source = std::fs::canonicalize(entry.path())?;
        if !source.starts_with(project) {
            let shown = entry.path().display().to_string();
            return Err(refused(format!("{shown} leads outside the project")));
        }
        let target = to.join(entry.file_name());
        let found = match std::fs::symlink_metadata(&target) {
            Ok(found) => Some(found),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if found
            .as_ref()
            .is_some_and(|found| found.file_type().is_symlink())
        {
            let shown = target.display().to_string();
            return Err(refused(format!(
                "{shown} is a link, which the copy does not follow"
            )));
        }
        match (source.is_dir(), found) {
            (true, Some(found)) if !found.is_dir() => continue,
            (true, found) => {
                if found.is_none() {
                    std::fs::create_dir(&target)?;
                }
                copy_missing(&source, &target, project, copying)?;
            }
            (false, Some(_)) => continue,
            (false, None) => {
                let mut written = std::fs::File::options()
                    .write(true)
                    .create_new(true)
                    .open(&target)?;
                std::io::copy(&mut std::fs::File::open(&source)?, &mut written)?;
                // A script of the folder stays executable.
                written.set_permissions(std::fs::metadata(&source)?.permissions())?;
            }
        }
    }
    copying.pop();
    Ok(())
}

/// The driver of a Snakemake workflow: `launch.target` is a Snakefile, or a folder with a
/// `Snakefile` or `workflow/Snakefile`, which is then the working directory.
pub fn driver(launch: &Launch) -> Result<Box<dyn Driver>, DriverError> {
    driver_with(launch, Settings::default())
}

/// The driver of a Snakemake workflow with settings, like the Python container.
pub fn driver_with(launch: &Launch, settings: Settings) -> Result<Box<dyn Driver>, DriverError> {
    driver_with_options(launch, settings, RunSettings::default())
}

pub fn driver_with_options(
    launch: &Launch,
    settings: Settings,
    options: RunSettings,
) -> Result<Box<dyn Driver>, DriverError> {
    Ok(Box::new(spawn_driver(launch, settings, options)?))
}

/// The driver of a Snakemake workflow with settings and options, whose session starts on a
/// thread of its own.
pub fn spawn_driver(
    launch: &Launch,
    settings: Settings,
    options: RunSettings,
) -> Result<SnakemakeDriver, DriverError> {
    let (requests, incoming) = channel::<Request>();
    let (outgoing, replies) = channel::<Reply>();
    let (inputs_outgoing, inputs) = channel::<InputsReply>();
    let (outputs_outgoing, outputs) = channel::<OutputsReply>();
    let launch = launch.clone();
    let notes: Arc<Mutex<Vec<Note>>> = Arc::default();
    let session_notes = notes.clone();
    let deliveries: Arc<Mutex<Vec<Delivery>>> = Arc::default();
    let shared = deliveries.clone();
    let files: Arc<OnceLock<Arc<dyn Files>>> = Arc::default();
    let task_files = files.clone();
    let draining: Arc<AtomicBool> = Arc::default();
    let session_draining = draining.clone();
    let acceptance: Arc<Mutex<HashSet<(TaskId, u32)>>> = Arc::default();
    let session_acceptance = acceptance.clone();
    let results: Arc<Mutex<Option<serde_json::Value>>> = Arc::default();
    let session_results = results.clone();
    let answers: adapter::Answers = Arc::default();
    let session_answers = answers.clone();
    let simulated = launch.simulated;
    let worker = std::thread::Builder::new()
        .name("snakemake".into())
        .stack_size(512 << 20)
        .spawn(move || {
            let channel = Rc::new(Channel::new(incoming, outgoing));
            let open = || -> Result<Session, DriverError> {
                let folder = options.workdir.as_deref();
                if settings.roots.is_some() && folder.is_none() && !launch.target.is_dir() {
                    return Err(DriverError::new(
                        "an isolated Snakemake run needs a working folder of its own",
                    ));
                }
                let environment = settings.environment.clone();
                let place = (folder, options.directory.as_deref(), options.planning);
                let mut session = Session::within(&launch, &settings.storage, place, environment)?;
                if let Some(roots) = &settings.roots {
                    let mut folders = roots.clone();
                    folders.push(session.workdir.clone());
                    folders.extend(launch.configs.iter().chain(&launch.inputs).cloned());
                    let shared = (settings.read_only.iter())
                        .chain([&launch.scratch])
                        .cloned();
                    let roots = workflow_graph::Roots::new(folders).with_read_only(shared);
                    // The folder of the Snakefile stays writable only as the working folder.
                    let mut readable = settings.readable.clone();
                    readable.extend(session.snakefile.parent().map(Path::to_owned));
                    // A project that works in a copy of its folder only reads its own files.
                    if options.directory.is_some() {
                        readable.push(
                            std::path::absolute(&launch.target).unwrap_or(launch.target.clone()),
                        );
                    }
                    session.files.confine(roots.with_readable(readable));
                }
                *session.state.borrow().mirrors.git.borrow_mut() = settings.git.clone();
                session.rerun_triggers = options.rerun_triggers.clone();
                session.shared = options.shared_workdir && !launch.simulated;
                session.local = options.local;
                session.embedded.local = options.local;
                session.embedded.on_machine = options.on_machine;
                session.embedded.shared = session.shared;
                session.state.borrow_mut().conda_enabled = options.conda;
                session.state.borrow_mut().default_image = options.image.clone();
                session.acceptance = session_acceptance.clone();
                session.deliveries = shared.clone();
                session.results = session_results.clone();
                session.files.read_outputs_through(task_files.clone());
                session.cwl_worker = settings.javascript_worker.clone();
                if let Some(python) = settings.python.clone() {
                    session.use_cancellable_python(python, settings.cancel.clone());
                }
                session.files.set_commands(Rc::new(CommandRunner {
                    channel: channel.clone(),
                    next_task: session.next_task.clone(),
                    state: session.state.clone(),
                    settings: options.clone(),
                    engine: settings
                        .python
                        .as_ref()
                        .map(|python| python.engine.clone())
                        .unwrap_or_default(),
                    journals: (settings.python.as_ref()).and_then(|python| python.journals.clone()),
                    scratch: launch.scratch.clone(),
                    simulated: launch.simulated,
                    cancel: settings.cancel.clone(),
                }));
                Ok(session)
            };
            let mut session = match open() {
                Ok(session) => session,
                Err(error) => {
                    // Every request gets the error of the setup.
                    while let Ok(request) = channel.requests.recv() {
                        let _ = match request {
                            Request::Inputs => inputs_outgoing.send(Err(error.clone())).is_ok(),
                            Request::Outputs => outputs_outgoing.send(Err(error.clone())).is_ok(),
                            Request::Finish | Request::Failed(_) => {
                                let _ = channel.replies.send(Err(error.clone()));
                                break;
                            }
                            _ => channel.replies.send(Err(error.clone())).is_ok(),
                        };
                    }
                    return;
                }
            };
            let session = &mut session;
            let mut waiting: Option<usize> = None;
            while let Ok(request) = channel.requests.recv() {
                let mut reply = match request {
                    Request::Inputs => {
                        let described = describe(session, &channel, &open, Session::inputs);
                        if let Ok(mut notes) = session_notes.lock() {
                            notes.extend(session.take_notes());
                        }
                        if inputs_outgoing.send(described).is_err() {
                            break;
                        }
                        continue;
                    }
                    Request::Outputs => {
                        let described = describe(session, &channel, &open, Session::outputs);
                        if let Ok(mut notes) = session_notes.lock() {
                            notes.extend(session.take_notes());
                        }
                        if outputs_outgoing.send(described).is_err() {
                            break;
                        }
                        continue;
                    }
                    Request::Start => session.start(),
                    Request::Complete(outcome) => session.complete(*outcome),
                    Request::PrepareRetry(task) => session.prepare_retry(task).map(|()| Vec::new()),
                    request @ (Request::Jobs(_)
                    | Request::Prepare(_)
                    | Request::Take(_)
                    | Request::Targets
                    | Request::Entry
                    | Request::Replan) => {
                        channel
                            .planning
                            .set(matches!(request, Request::Jobs(false)));
                        let reply = session.answer(request, &session_answers);
                        channel.planning.set(false);
                        reply
                    }
                    Request::Delivered(delivery) => {
                        if let Some(left) = waiting.as_mut() {
                            *left = left.saturating_sub(1);
                        }
                        session.delivered(&delivery).map(|()| Vec::new())
                    }
                    Request::Finish => {
                        let result = session.finish().map(|()| Vec::new());
                        let pending = session
                            .deliveries
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .len();
                        if result.is_ok() {
                            waiting = Some(pending);
                        }
                        let _ = channel.replies.send(result);
                        if waiting == Some(0) {
                            break;
                        }
                        continue;
                    }
                    Request::Failed(error) => {
                        let result = session.failure_hook(&error).map(|()| Vec::new());
                        let _ = channel.replies.send(result);
                        break;
                    }
                };
                if let Some(error) = channel.failed.borrow_mut().take() {
                    let result = session.failure_hook(&error).map(|()| Vec::new());
                    let _ = channel.replies.send(result);
                    break;
                }
                // The outcomes that came while commands of workflow code ran.
                reply = reply.and_then(|mut tasks| {
                    loop {
                        let parked = channel.parked.borrow_mut().pop_front();
                        let Some(outcome) = parked else {
                            break;
                        };
                        tasks.extend(session.complete(outcome)?);
                    }
                    Ok(tasks)
                });
                while let Some(delivery) = { channel.parked_deliveries.borrow_mut().pop_front() } {
                    let acknowledged = session.delivered(&delivery);
                    if reply.is_ok()
                        && let Err(error) = acknowledged
                    {
                        reply = Err(error);
                    }
                }
                session.stop_unneeded_python();
                if let Ok(mut notes) = session_notes.lock() {
                    notes.extend(session.take_notes());
                }
                session_draining.store(session.draining(), Ordering::Relaxed);
                if waiting == Some(0) {
                    session.lock = None;
                }
                if channel.replies.send(reply).is_err() || waiting == Some(0) {
                    break;
                }
            }
        })
        .map_err(|error| {
            DriverError::new(format!("cannot start the Snakemake session: {error}"))
        })?;
    Ok(SnakemakeDriver {
        requests,
        replies,
        inputs,
        outputs,
        worker: Some(worker),
        notes,
        deliveries,
        files,
        draining,
        acceptance,
        results,
        simulated,
        answers,
        commands: HashSet::new(),
    })
}

/// The inputs or outputs of the workflow of a session. Workflow code that runs a command while
/// the workflow is loaded needs a run, which runs the command as a task: such a workflow has no
/// inputs or outputs to describe before the run, and the session starts again for the run.
fn describe<T>(
    session: &mut Session,
    channel: &Channel,
    open: &dyn Fn() -> Result<Session, DriverError>,
    what: impl FnOnce(&mut Session) -> Result<T, DriverError>,
) -> Result<Option<T>, DriverError> {
    channel.describing.set(true);
    let described = what(session);
    channel.describing.set(false);
    if !channel.refused.replace(false) {
        return described.map(Some);
    }
    let _ = session.finish();
    *session = open()?;
    Ok(None)
}

/// Snakemake's `handle_pipes_and_services`: a pipe or service output of a job that runs has
/// one consumer (a pipe exactly one), which runs something, and neither side is a `run:`
/// block; the first problem, if any, in Snakemake's words.
fn pipe_problem(
    planner: &crate::plan::Planner,
    order: &[usize],
    needrun: &HashMap<usize, bool>,
) -> Option<String> {
    use crate::rule::Action;
    let action = |job: usize| &planner.rules[planner.jobs[job].rule].action;
    for job in order.iter().copied() {
        if !needrun.get(&job).copied().unwrap_or(false) {
            continue;
        }
        for value in &planner.jobs[job].output.values {
            let pipe = value.tag("pipe").is_some();
            if !pipe && value.tag("service").is_none() {
                continue;
            }
            let Some(file) = value.as_str() else {
                continue;
            };
            if matches!(action(job), Action::Run(_)) {
                return Some(
                    "Rule defines pipe output but uses a 'run' directive. This is not possible \
                     for technical reasons. Consider using 'shell' or 'script'."
                        .into(),
                );
            }
            let consumers: Vec<usize> = (order.iter().copied())
                .filter(|consumer| {
                    (planner.jobs[*consumer].dependencies.iter())
                        .any(|(input, producer)| *producer == job && input == file)
                })
                .collect();
            match consumers.as_slice() {
                [_, _, ..] if pipe => {
                    return Some(format!(
                        "Output file {file} is marked as pipe but more than one job depends on \
                         it. Make sure that any pipe output is only consumed by one job"
                    ));
                }
                [] => {
                    return Some(format!(
                        "Output file {file} is marked as pipe or service but it has no \
                         consumer. This is invalid because it can lead to a dead lock."
                    ));
                }
                [first, ..] if pipe && matches!(action(*first), Action::None) => {
                    return Some(format!(
                        "Output file {file} is marked as pipe but is requested by a rule that \
                         does not execute anything. This is not allowed because it would lead \
                         to a dead lock."
                    ));
                }
                _ => {}
            }
            if consumers
                .iter()
                .any(|consumer| matches!(action(*consumer), Action::Run(_)))
            {
                return Some(
                    "Rule consumes pipe or service input but uses a 'run' directive. This is \
                     not possible for technical reasons. Consider using 'shell' or 'script'."
                        .into(),
                );
            }
        }
    }
    None
}
