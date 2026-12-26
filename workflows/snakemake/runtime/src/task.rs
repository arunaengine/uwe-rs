//! Turns a job into a task: the formatted shell command or the script, wrapper or `run:`
//! block, the container image, the files it reads and writes, and its resources.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use python_evaluator::ruff_text_size::Ranged;
use python_evaluator::{Args, Error, Interpreter, Value};
use sha2::Digest;
use workflow_graph::{Input, Task, TaskId};

use crate::embedded::{self, Context, data};
use crate::files::WorkflowFiles;
use crate::functions::{call_input_function, is_callable};
use crate::objects::NamedList;
use crate::pattern;
use crate::plan::{Job, incomplete_target};
use crate::rule::{Action, Items, Rule};
use crate::shell::{command_line, format_command};
use crate::workflow::{State, workflow_error};

/// The text of an f-string `shell:` directive, evaluated as Snakemake evaluates it when the
/// job runs: in the rule function, whose names, like `output`, come before the globals.
fn shell_template(
    interpreter: &mut Interpreter,
    rule: &Rule,
    code: &crate::rule::ShellCode,
    names: &Args,
) -> Result<String, Error> {
    let locals = python_evaluator::Scope::new(None);
    for (name, value) in &names.keywords {
        locals.set(name, value.clone());
    }
    let frame = python_evaluator::Frame {
        locals,
        globals: rule.globals.clone(),
        source: code.source.clone(),
        kind: python_evaluator::FrameKind::Function,
        declared: std::rc::Rc::new(python_evaluator::value::Declared::default()),
        yields: None,
        method: None,
    };
    let value = interpreter.eval(&frame, &code.expression)?;
    interpreter.to_str(&value)
}

/// The longest command that Snakemake passes as one argument (`shell.MAX_ARG_LEN`).
const MAX_ARG_LEN: usize = 16 * 4096 - 1;

/// Plain texts of items, as `Namedlist._plainstrings` gives them to functions.
fn plain(items: &Items, kind: &'static str) -> Value {
    let values = items
        .values
        .iter()
        .map(|value| match value.as_str() {
            Some(text) => Value::str(text),
            None => value.clone(),
        })
        .collect();
    NamedList {
        values,
        names: items.names.clone(),
        kind,
    }
    .value()
}

/// The value of a directive that may be a function of wildcards and other job values.
pub fn evaluate(
    interpreter: &mut Interpreter,
    value: &Value,
    wildcards: &Value,
    aux: &[(&str, Value)],
) -> Result<Value, Error> {
    if is_callable(interpreter, value) {
        call_input_function(interpreter, value.plain(), wildcards, aux)
    } else {
        Ok(value.clone())
    }
}

/// The variables of numerical libraries that Snakemake's shell() sets to the job's threads.
const THREAD_VARIABLES: &[&str] = &[
    "OMP_NUM_THREADS",
    "GOTO_NUM_THREADS",
    "OPENBLAS_NUM_THREADS",
    "MKL_NUM_THREADS",
    "VECLIB_MAXIMUM_THREADS",
    "NUMEXPR_NUM_THREADS",
];

/// A container image as TES expects it: `docker://` URIs lose their scheme.
pub fn image_name(text: &str) -> String {
    text.strip_prefix("docker://").unwrap_or(text).to_owned()
}

/// The path of a source file of a rule, relative to the working directory when it is inside,
/// and its absolute location: the web address for a file of a remote module.
fn source_file(rule: &Rule, path: &str, setting: &TaskSetting) -> (String, String) {
    let workdir = setting.workdir;
    if path.contains("://") {
        let name = path.rsplit('/').next().unwrap_or(path).to_owned();
        return (name, path.to_owned());
    }
    let absolute = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        rule.basedir.join(path)
    };
    let absolute = python_evaluator::host::normalize(&absolute);
    if let Some(address) = setting.state.mirrors.address(&absolute) {
        return source_file(rule, &address, setting);
    }
    let relative = absolute
        .strip_prefix(workdir)
        .map(|relative| relative.to_string_lossy().into_owned())
        .unwrap_or_else(|_| {
            format!(
                ".snakemake/scripts/{}",
                absolute
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            )
        });
    (relative, absolute.to_string_lossy().into_owned())
}

/// The environment file of a rule where its task reads it, or the name of an environment. A
/// file on the web is fetched into its mirror as wrapper scripts are, unless the run is simulated.
fn conda_source(rule: &Rule, conda: &str, setting: &TaskSetting) -> Result<String, Error> {
    if !(conda.ends_with(".yaml") || conda.ends_with(".yml")) {
        return Ok(conda.to_owned());
    }
    // As Snakemake's `infer_source_file`, a `file:` address is a local path.
    let path = ["file://", "file:"]
        .iter()
        .find_map(|scheme| conda.strip_prefix(scheme))
        .unwrap_or(conda);
    let location = source_file(rule, path, setting).1;
    let mirrors = &setting.state.mirrors;
    let local = match setting.embedded.simulated {
        true => None,
        false => mirrors.url(&location),
    };
    let Some(local) = local else {
        return Ok(location);
    };
    mirrors.fetch(&local).map_err(|error| {
        workflow_error(format!(
            "Cannot fetch the Conda environment {location}: {error}"
        ))
    })?;
    let local = mirrors.copy(&local);
    if !local.is_file() {
        return Err(workflow_error(format!(
            "The Conda environment file {location} does not exist"
        )));
    }
    Ok(local.to_string_lossy().into_owned())
}

/// A script of a rule with its text. A file of a remote module comes from its mirror, which the
/// workflow's files are read from; a simulated run reads no file on the web, and goes on
/// without a file that is not there, as Snakemake's dry run does not open scripts.
fn script_source(
    interpreter: &mut Interpreter,
    location: &str,
    setting: &TaskSetting<'_>,
) -> Result<embedded::script::Source, Error> {
    let simulated = setting.embedded.simulated;
    let local = if location.contains("://") {
        if simulated {
            None
        } else {
            setting.state.mirrors.url(location)
        }
    } else {
        Some(PathBuf::from(location))
    };
    let text = match local {
        Some(path) => match interpreter.host.read(&path) {
            Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
            Err(_) if simulated => None,
            Err(error) => {
                return Err(workflow_error(format!(
                    "Failed to open source file {location}\n{error}"
                )));
            }
        },
        None => None,
    };
    Ok(embedded::script::Source {
        location: location.to_owned(),
        text,
    })
}

/// The program that runs a script, by its file extension, as Snakemake's script support.
fn script_command(path: &str) -> Result<Vec<String>, Error> {
    let lower = path.to_ascii_lowercase();
    let command: Vec<&str> = if lower.ends_with(".py") {
        vec!["python", path]
    } else if lower.ends_with(".r") {
        vec!["Rscript", "--vanilla", path]
    } else if lower.ends_with(".rmd") {
        return Ok(vec![
            "Rscript".into(),
            "--vanilla".into(),
            "-e".into(),
            format!("rmarkdown::render('{path}')"),
        ]);
    } else if lower.ends_with(".jl") {
        vec!["julia", path]
    } else if lower.ends_with(".sh") {
        vec!["bash", path]
    } else if lower.ends_with(".rs") {
        vec!["rust-script", path]
    } else if lower.ends_with(".xsh") {
        vec!["xonsh", path]
    } else if lower.ends_with(".hy") {
        vec!["hy", path]
    } else {
        return Err(workflow_error(format!(
            "Unsupported script: Expecting either Python (.py), R (.R), RMarkdown (.Rmd), Julia (.jl), Rust (.rs), Bash (.sh), Xonsh (.xsh) or Hy (.hy) script ({path})."
        )));
    };
    Ok(command.into_iter().map(str::to_owned).collect())
}

/// What the session knows that tasks need besides the job.
pub struct TaskSetting<'a> {
    pub state: &'a State,
    pub files: &'a WorkflowFiles,
    pub workdir: &'a Path,
    /// What the code of jobs needs: the stand-in of the snakemake package.
    pub embedded: &'a embedded::Setting,
    /// The source files of the workflow, which every job sees in its work directory.
    pub sources: &'a crate::sources::Sources,
}

/// The task of a job, its signature for reruns, and its share of the global resources.
pub struct Built {
    pub task: Task,
    pub signature: serde_json::Value,
    /// The params as Snakemake records them, unless uwe knows no reliable text of one.
    pub params: Option<Vec<String>>,
    pub usage: crate::scheduling::Usage,
    /// The CWL document of a `cwl:` rule with its input object, which runs instead of the task.
    pub cwl: Option<crate::cwl::Job>,
    /// The `priority` of the job, by which Snakemake's scheduler picks among ready jobs.
    pub priority: f64,
}

/// A number of Python as a float, like a priority; 0 for other values.
fn number(value: &Value) -> f64 {
    match value.plain() {
        Value::Int(number) => *number as f64,
        Value::Float(number) => *number,
        Value::Bool(flag) => f64::from(u8::from(*flag)),
        _ => 0.0,
    }
}

/// Builds the task of a job.
pub fn build(
    interpreter: &mut Interpreter,
    setting: &TaskSetting<'_>,
    rule: &Rule,
    job: &Job,
    id: TaskId,
    attempt: u32,
) -> Result<Built, Error> {
    if rule.shadow.is_some() {
        for file in job
            .input
            .values
            .iter()
            .chain(&job.output.values)
            .chain(&job.log.values)
        {
            if let Some(path) = file.as_str()
                && !Path::new(path).is_absolute()
                && !interpreter
                    .host
                    .resolve(path)
                    .starts_with(interpreter.host.cwd())
            {
                return Err(workflow_error(format!(
                    "File {path} references a parent directory, which is not supported for shadow in rule {}",
                    rule.name
                )));
            }
        }
    }
    let wildcards = NamedList::wildcards(&job.wildcards);
    let input = plain(&job.input, "InputFiles");
    let output = plain(&job.output, "OutputFiles");
    let log = plain(&job.log, "Log");
    let attempt = Value::Int(attempt as i64);
    let rulename = Value::str(rule.name.as_str());
    let threads_value = match &rule.threads {
        Some(value) => evaluate(
            interpreter,
            value,
            &wildcards,
            &[
                ("input", input.clone()),
                ("attempt", attempt.clone()),
                ("rulename", rulename.clone()),
            ],
        )?,
        None => Value::Int(1),
    };
    // The workflow profile may set the threads of the rule.
    let threads_value = match setting
        .state
        .profile
        .set_threads
        .iter()
        .rev()
        .find(|(name, _)| *name == rule.name)
    {
        Some((_, value)) => crate::config::parse_value(value),
        None => threads_value,
    };
    let threads = match threads_value.plain() {
        Value::Float(value) => *value as i64,
        other => other.as_int().ok_or_else(|| {
            workflow_error(format!(
                "Threads must be given as an int (rule {})",
                rule.name
            ))
        })?,
    };
    // Snakemake caps threads at `max-threads` and at the cores of the run.
    let cores = match setting
        .state
        .global_resources
        .get("_cores")
        .map(Value::plain)
    {
        Some(Value::Int(cores)) => Some(*cores),
        _ => None,
    };
    let cap = setting
        .state
        .profile
        .max_threads
        .into_iter()
        .chain(cores)
        .min();
    let threads = cap.map_or(threads, |cap| threads.min(cap));
    // A handover job takes the cores of the run as its threads, as its `_cores` resource.
    let threads = match (rule.handover && rule.threads.is_none(), cores) {
        (true, Some(cores)) => cores,
        _ => threads,
    };
    // Snakemake's `expand_priority`: a priority function must give a number.
    let mut priority_value = rule.priority.as_ref().map_or(0.0, number);
    if let Some(priority) = &rule.priority
        && is_callable(interpreter, priority)
    {
        let aux = [
            ("input", input.clone()),
            ("attempt", attempt.clone()),
            ("rulename", rulename.clone()),
        ];
        let value = evaluate(interpreter, priority, &wildcards, &aux)?;
        if !matches!(
            value.plain(),
            Value::Int(_) | Value::Float(_) | Value::Bool(_)
        ) {
            return Err(workflow_error(format!(
                "RuleException in rule {}: Priority function must return a numeric value (int \
                 or float), got {}.",
                rule.name,
                python_evaluator::types::type_name(&value)
            )));
        }
        priority_value = number(&value);
    }
    let job_values = crate::resources::JobValues {
        wildcards: &wildcards,
        input: &input,
        attempt: &attempt,
        threads,
        rulename: &rulename,
    };
    let resources = crate::resources::evaluate(interpreter, rule, setting.state, &job_values)?;
    let resource_value = crate::resources::named_list(threads, &resources);
    let mut params = NamedList::new("Params", Vec::new());
    for (name, values, many) in rule.params.named_entries() {
        let start = params.values.len();
        for value in values {
            if value.tag("unpack").is_some() {
                return Err(workflow_error(format!(
                    "unpack() is not allowed with params. Simply return a dictionary which can be directly .used, e.g. via {{params[mykey]}}. (rule {})",
                    rule.name
                )));
            }
            let concrete = if is_callable(interpreter, &value) {
                match call_input_function(
                    interpreter,
                    value.plain(),
                    &wildcards,
                    &[
                        ("input", input.clone()),
                        ("output", output.clone()),
                        ("threads", Value::Int(threads)),
                        ("resources", resource_value.clone()),
                    ],
                ) {
                    Ok(result) => result,
                    Err(error) if incomplete_target(&error).is_some() => Value::str("<TBD>"),
                    Err(error) => {
                        let values: Vec<String> = job
                            .wildcards
                            .iter()
                            .map(|(name, value)| format!("{name}={value}"))
                            .collect();
                        let mut wrapped = workflow_error(format!(
                            "InputFunctionException in rule {} (wildcards: {}): {}: {}",
                            rule.name,
                            values.join(", "),
                            error.class_name(),
                            error.message()
                        ));
                        wrapped.location = error.location.clone();
                        return Err(if error.is_unsupported() {
                            error
                        } else {
                            wrapped
                        });
                    }
                }
            } else {
                apply_to_param(interpreter, &value, &job.wildcards)?
            };
            params.values.push(concrete);
        }
        if let Some(name) = name {
            let end = params.values.len();
            params
                .names
                .push((name, start, if many { Some(end) } else { None }));
        }
    }
    let recorded_params: Vec<Option<serde_json::Value>> = params
        .values
        .iter()
        .map(|value| snapshot_param(value, &mut HashSet::new()))
        .collect();
    let texts = param_texts(interpreter, rule, &params.values, &recorded_params);
    let param_names = params.names.clone();
    let params = params.value();
    // The names of the rule function that runs the command in Snakemake 9.27, then the globals.
    // Its dry run prints commands with `name` and `rulename` as the rule's name too, but the
    // command that runs sees the globals of those names.
    let names = Args {
        positional: Vec::new(),
        keywords: vec![
            ("input".into(), input.clone()),
            ("output".into(), output.clone()),
            ("params".into(), params.clone()),
            ("wildcards".into(), wildcards.clone()),
            ("threads".into(), Value::Int(threads)),
            ("resources".into(), resource_value.clone()),
            ("log".into(), log.clone()),
            ("jobid".into(), Value::Int(id.0 as i64)),
            ("rule".into(), rulename.clone()),
            ("bench_iteration".into(), Value::None),
        ],
    };
    // A module has a config of its own, in the globals of its Snakefile.
    let config = (rule.globals.get("config")).unwrap_or_else(|| setting.state.config.clone());
    // The values that scripts, wrappers, notebooks and `run:` blocks get.
    let context = |interpreter: &mut Interpreter| Context {
        input: named(data::files("InputFiles", &job.input)),
        output: named(data::files("OutputFiles", &job.output)),
        params: named(data::from_value(interpreter, &params)),
        wildcards: named(data::from_value(interpreter, &wildcards)),
        threads,
        resources: Context::resources(interpreter, threads, &resources),
        log: named(data::files("Log", &job.log)),
        config: data::from_value(interpreter, &config),
        rule: rule.name.clone(),
        bench_iteration: None,
        scriptdir: String::new(),
    };
    let mut inputs: Vec<Input> = Vec::new();
    for (input_index, file) in job.input_files().into_iter().enumerate() {
        // A file in storage comes from its address.
        let address = job
            .input
            .values
            .iter()
            .find_map(|value| {
                (value.as_str() == Some(file.as_str()))
                    .then(|| value.tag(crate::storage::TAG)?.as_str().map(str::to_owned))
                    .flatten()
            })
            .or_else(|| {
                setting
                    .files
                    .storage_address(&interpreter.host.resolve(&file))
            });
        if let Some(address) = address
            && setting
                .files
                .location(&interpreter.host.resolve(&file))
                .is_none()
        {
            inputs.push(Input {
                path: file.clone(),
                source: address,
                directory: interpreter
                    .host
                    .stat(&interpreter.host.resolve(&file))
                    .is_some_and(|stat| stat.kind == python_evaluator::FileKind::Directory),
                content: None,
                ..Default::default()
            });
            continue;
        }
        let path = interpreter.host.resolve(&file);
        let (source, directory) = match setting.files.location(&path) {
            Some((location, directory)) => (location, directory),
            None => {
                let directory = interpreter
                    .host
                    .stat(&path)
                    .is_some_and(|stat| stat.kind == python_evaluator::FileKind::Directory);
                // A file of a mirror keeps its path, and comes from the copy of this run.
                (setting.state.mirrors.copy(&path), directory)
            }
        };
        // A file that the job reads as it was before an update is a copy taken now, before
        // the job that updates it may deliver the new version.
        let before = (job.input.values.iter()).any(|value| {
            value.as_str() == Some(file.as_str()) && value.tag("before_update").is_some()
        });
        // In the shared directory the job reads what is there, as in Snakemake.
        let copied = !setting.embedded.simulated && !setting.embedded.shared;
        let source = match before && !directory && copied {
            true => {
                let copy = (setting.embedded.scratch())
                    .join("before_update")
                    .join(id.0.to_string())
                    .join(input_index.to_string())
                    .join(Path::new(&file).file_name().unwrap_or_default());
                copy.parent()
                    .map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| std::fs::copy(&source, &copy))
                    .map_err(|error| Error::os_error(&error, &file))?;
                copy
            }
            false => source,
        };
        // A `copy-minimal` shadow gives the job copies of its inputs.
        let writable = match rule.shadow.as_deref() {
            Some("copy-minimal") => workflow_graph::Writable::Copy,
            _ => workflow_graph::Writable::No,
        };
        inputs.push(Input {
            path: file,
            source: source.to_string_lossy().into_owned(),
            directory,
            content: None,
            writable,
            ..Default::default()
        });
    }
    // An `update()` output that exists is a copy that the job changes, as Snakemake leaves the
    // file in place for the job instead of removing it. In the shared directory the job
    // changes it in place, and its content counts for the cache key like an input.
    for value in (job.output.values.iter()).filter(|value| value.tag("update").is_some()) {
        let Some(file) = value.as_str() else {
            continue;
        };
        let path = interpreter.host.resolve(file);
        if setting.embedded.shared {
            if let Some(stat) = interpreter.host.stat(&path) {
                inputs.retain(|input| input.path != file);
                // Where it is, without `..`, which no executor takes in an input path.
                let place = path.to_string_lossy().into_owned();
                inputs.push(Input {
                    path: place.clone(),
                    source: place,
                    directory: stat.kind == python_evaluator::FileKind::Directory,
                    ..Default::default()
                });
            }
            continue;
        }
        let source = match setting.files.location(&path) {
            Some((location, _)) => location,
            None if interpreter.host.stat(&path).is_some() => path,
            None => continue,
        };
        inputs.retain(|input| input.path != file);
        inputs.push(Input {
            path: file.to_owned(),
            source: source.to_string_lossy().into_owned(),
            writable: workflow_graph::Writable::Copy,
            ..Default::default()
        });
    }
    let mut conda = match &rule.conda {
        Some(value) => {
            let value = evaluate(
                interpreter,
                value,
                &wildcards,
                &[("params", params.clone()), ("input", input.clone())],
            )?;
            if value.is_none() {
                None
            } else {
                Some(interpreter.to_str(&value)?)
            }
        }
        None => None,
    };
    let mut command: Vec<String> = Vec::new();
    let mut script: Option<String> = None;
    let mut cwl = None;
    let format = |interpreter: &mut Interpreter, value: &Value| -> Result<String, Error> {
        let text = interpreter.to_str(value)?;
        if text.contains('{') {
            format_command(interpreter, &text, &names, Some(&rule.globals))
        } else {
            Ok(text)
        }
    };
    match &rule.action {
        Action::None => {}
        Action::Shell(value) => {
            let template = match &rule.shell_code {
                Some(code) => shell_template(interpreter, rule, code, &names)?,
                None => interpreter.to_str(value)?,
            };
            let formatted = format_command(interpreter, &template, &names, Some(&rule.globals))
                .map_err(|error| shell_error(error, rule))?;
            command = command_line(setting.state, &formatted);
            // Snakemake writes a command too long for one argument into a script and runs it
            // with the shell.
            if command[2].replace('\'', "'\\''").len() + 2 > MAX_ARG_LEN {
                let path = ".snakemake/shell_tmp.uwe/script.sh";
                inputs.push(embedded::literal(path, &format!("{}\n", command[2])));
                command.truncate(1);
                command.push(path.into());
            }
            script = Some(formatted);
        }
        Action::Script(value) | Action::Notebook(value) => {
            let path = format(interpreter, value)?;
            let (relative, location) = source_file(rule, &path, setting);
            let source = script_source(interpreter, &location, setting)?;
            let context = context(interpreter);
            let parts = if matches!(rule.action, Action::Notebook(_)) {
                embedded::notebook::build(context, &source, setting.embedded)
                    .map(|parts| (parts.command, parts.inputs))
            } else {
                embedded::script::build(context, &source, setting.embedded, setting.workdir)
                    .map(|parts| (parts.command, parts.inputs))
            };
            match parts {
                Ok((script_command, script_inputs)) => {
                    command = script_command;
                    inputs.extend(script_inputs);
                }
                // A simulated run does not run the script, as Snakemake's dry run does not
                // make its preamble; it stages the script as it is.
                Err(_) if setting.embedded.simulated => {
                    command = if matches!(rule.action, Action::Notebook(_)) {
                        vec![
                            "jupyter".into(),
                            "nbconvert".into(),
                            "--execute".into(),
                            "--to".into(),
                            "notebook".into(),
                            relative.clone(),
                        ]
                    } else {
                        script_command(&relative)?
                    };
                    inputs.push(Input {
                        path: relative,
                        source: location,
                        directory: false,
                        content: None,
                        ..Default::default()
                    });
                }
                Err(message) => return Err(workflow_error(message)),
            }
        }
        Action::Wrapper(value) => {
            let wrapper = format(interpreter, value)?;
            let prefix = setting.state.profile.wrapper_prefix.as_deref();
            let wrapper = embedded::wrapper::prefixed(&wrapper, prefix);
            let simulated = setting.embedded.simulated;
            // Snakemake's dry run does not look for the wrapper's script.
            let source = match embedded::wrapper::source(
                &wrapper,
                setting.workdir,
                &setting.state.mirrors,
                simulated,
            ) {
                Ok(source) => source,
                Err(_) if simulated => embedded::script::Source {
                    location: embedded::wrapper::location(&wrapper, setting.workdir),
                    text: None,
                },
                Err(message) => return Err(workflow_error(message)),
            };
            let folder = embedded::wrapper::folder(&source.location).to_owned();
            let parts = embedded::script::build(
                context(interpreter),
                &source,
                setting.embedded,
                setting.workdir,
            );
            match parts {
                Ok(parts) => {
                    command = parts.command;
                    inputs.extend(parts.inputs);
                }
                Err(_) if simulated => {
                    command = vec!["python".into(), "wrapper.py".into()];
                    inputs.push(Input {
                        path: "wrapper.py".into(),
                        source: source.location.clone(),
                        directory: false,
                        content: None,
                        ..Default::default()
                    });
                }
                Err(message) => return Err(workflow_error(message)),
            }
            if conda.is_none() {
                conda = Some(format!("{folder}/environment.yaml"));
            }
        }
        Action::Run(text) => {
            let dedented = python_evaluator::modules::dedent(text);
            let block = embedded::run::Block {
                rule: &rule.name,
                text,
                globals: &rule.globals,
                jobid: id.0,
                basedir: &rule.basedir,
                shell: embedded::run::Shell {
                    executable: setting.state.shell_executable.as_deref(),
                    prefix: setting.state.shell_prefix.as_deref(),
                    suffix: &setting.state.shell_suffix,
                },
            };
            let context = context(interpreter);
            match embedded::run::build(
                interpreter,
                &context,
                &block,
                setting.embedded,
                setting.workdir,
            ) {
                Ok(parts) => {
                    command = parts.command;
                    inputs.extend(parts.inputs);
                }
                Err(_) if setting.embedded.simulated => {
                    command = vec!["python".into(), "-c".into(), dedented.clone()];
                }
                Err(message) => return Err(workflow_error(message)),
            }
            script = Some(dedented);
        }
        Action::TemplateEngine(value) => {
            let engine = interpreter.to_str(value)?;
            let variables = [
                ("params", params.clone()),
                ("wildcards", wildcards.clone()),
                ("config", config.clone()),
                ("input", input.clone()),
            ];
            let template = Template {
                engine: &engine,
                rule: &rule.name,
                simulated: setting.embedded.simulated,
            };
            let (rendered, output) = template.render(interpreter, job, &variables)?;
            // Snakemake renders on its main process; the task only writes the rendered text.
            let staged = format!("{}/template-{}", embedded::SCRIPTS_FOLDER, id.0);
            command = vec!["cp".into(), staged.clone(), output];
            inputs.push(Input {
                path: staged,
                content: Some(rendered),
                ..Default::default()
            });
        }
        Action::Cwl(value) => {
            let path = format(interpreter, value)?;
            let document = crate::cwl::document(&path, &rule.basedir);
            let lists = [&input, &params, &output, &log];
            let inputs = crate::cwl::inputs(interpreter, setting.workdir, lists)?;
            cwl = Some(crate::cwl::Job { document, inputs });
        }
    }
    let container = match &rule.container {
        Some(Some(value)) => {
            let value = evaluate(interpreter, value, &wildcards, &[])?;
            if value.is_none() {
                None
            } else {
                let text = interpreter.to_str(&value)?;
                Some(pattern::apply(&text, &job.wildcards).unwrap_or(text))
            }
        }
        _ => None,
    };
    let conda = conda.map(|conda| pattern::apply(&conda, &job.wildcards).unwrap_or(conda));
    // Only a task that runs in its environment fetches the environment file.
    let in_conda = !matches!(rule.action, Action::None)
        && (container.is_none() || setting.state.conda_enabled);
    let conda = match conda {
        Some(conda) if in_conda => Some(conda_source(rule, &conda, setting)?),
        other => other,
    };
    let software = conda.as_ref().map(|conda| {
        let source = match Path::new(conda).is_absolute() {
            true => conda.clone(),
            false => source_file(rule, conda, setting).1,
        };
        std::fs::read(source)
            .ok()
            .map(|bytes| sha2::Sha256::digest(bytes).to_vec())
    });
    let image = match (container, conda) {
        // A rule without an action is a no-op task: no command and no image.
        _ if matches!(rule.action, Action::None) => None,
        (Some(container), Some(conda)) if setting.state.conda_enabled => Some(format!(
            "conda-container:{}",
            serde_json::json!([image_name(&container), conda])
        )),
        (Some(container), _) => Some(image_name(&container)),
        // A `run:` block runs in the Python image that the user gave, else in the default
        // image of the executor.
        (None, None) if matches!(rule.action, Action::Run(_)) => setting
            .embedded
            .python_image
            .clone()
            .or_else(|| setting.state.default_image.clone()),
        // The task of a template only copies the rendered text, which any shell image can.
        (None, None) if matches!(rule.action, Action::TemplateEngine(_)) => Some(
            (setting.state.default_image.clone())
                .unwrap_or_else(|| crate::commands::DEFAULT_IMAGE.to_owned()),
        ),
        (None, Some(conda)) => Some(format!("conda-env:{conda}")),
        (None, None) => setting.state.default_image.clone(),
    };
    let mut outputs: Vec<String> = Vec::new();
    for value in job.output.values.iter().chain(job.log.values.iter()) {
        if let Some(text) = value.as_str() {
            let directory = value.tag("directory").is_some();
            outputs.push(if directory {
                format!("{}/", text.trim_end_matches('/'))
            } else {
                text.to_owned()
            });
        }
    }
    if let Some(benchmark) = job.benchmark.as_ref().and_then(Value::as_str) {
        outputs.push(benchmark.to_owned());
    }
    // Snakemake makes the folders of a job's outputs before the job runs; the shared
    // directory gets them when the job starts.
    let folders = match setting.embedded.shared {
        true => Vec::new(),
        false => output_folders(&outputs),
    };
    for folder in folders {
        inputs.push(Input {
            path: folder,
            source: String::new(),
            directory: true,
            content: None,
            ..Default::default()
        });
    }
    // The source files of the workflow, as Snakemake's jobs see them in the working directory.
    // In the shared directory they are there already, and count for the cache key alone.
    let taken: Vec<&str> = (inputs.iter().map(|input| input.path.as_str()))
        .chain(outputs.iter().map(String::as_str))
        .collect();
    if rule.shadow.is_none() || setting.embedded.shared {
        let sources = setting.sources.inputs(&taken);
        inputs.extend(sources);
    }
    if let Some(mode @ ("shallow" | "full")) = rule.shadow.as_deref()
        && !setting.embedded.shared
    {
        crate::shadow::stage(setting, mode, &mut inputs, &outputs, &mut command)?;
    }
    let mut environment = BTreeMap::new();
    // The variables of `envvars` are often secrets: the task names them, and the executor
    // gives the job their values when it starts, so that no record and no key holds them.
    if !setting.state.envvars.is_empty() {
        let mut names = setting.state.envvars.clone();
        names.sort();
        names.dedup();
        let names = serde_json::to_string(&names).unwrap_or_default();
        environment.insert(crate::ENVIRONMENT_NAMES.to_owned(), names);
    }
    // Snakemake's shell() gives every command of a job its threads for the numerical
    // libraries, and its temporary folder.
    for name in THREAD_VARIABLES {
        environment.insert((*name).to_owned(), threads.to_string());
    }
    if let Some((_, tmpdir)) = resources.iter().find(|(name, _)| name == "tmpdir")
        && let Some(tmpdir) = tmpdir.as_str()
    {
        for name in ["TMPDIR", "TMP", "TEMPDIR", "TEMP"] {
            environment.insert(name.to_owned(), tmpdir.to_owned());
        }
    }
    let label = if job.wildcards.is_empty() {
        rule.name.clone()
    } else {
        let values: Vec<String> = job
            .wildcards
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        format!("{} ({})", rule.name, values.join(", "))
    };
    // A fetched environment file counts by its address, wherever the cache folder is.
    let named = image
        .as_deref()
        .map(|image| setting.state.mirrors.describe(image));
    let signature = serde_json::json!({
        "version": 1, "rule": rule.name, "command": command, "script": script, "image": named,
        "params": recorded_params, "param_names": param_names,
        "inputs": job.input.values.iter().filter_map(Value::as_str).collect::<Vec<_>>(),
        "input_names": job.input.names,
        "input_sources": job.input.values.iter().map(|value| value.tag(crate::storage::TAG).and_then(Value::as_str)).collect::<Vec<_>>(),
        "code": code_identity(rule, job, setting), "software": software,
    });
    let usage = crate::scheduling::usage(threads, &resources);
    Ok(Built {
        task: Task {
            output_manifest: None,
            run_as: None,
            site: None,
            success_codes: Default::default(),
            id,
            name: label,
            step: rule.name.clone(),
            image,
            command,
            script,
            workdir: None,
            environment,
            inputs,
            outputs,
            stdin: None,
            defer_logs: true,
            resources: {
                let mut asked = crate::resources::task_resources(threads, &resources);
                // A local run of Snakemake only counts `gpu` against the global resources.
                if setting.embedded.local {
                    asked.gpus = None;
                }
                if setting.embedded.on_machine
                    && !crate::resources::states_memory(rule, setting.state)
                {
                    asked.memory_bytes = None;
                }
                asked
            },
            network: workflow_graph::Network::Unstated,
            after: Vec::new(),
            containers: Vec::new(),
            replaces_entrypoint: false,
            reuse: workflow_graph::Reuse::Allowed,
            mounts: Vec::new(),
            zero_fails: false,
            input_digest: None,
        },
        signature,
        params: texts,
        usage,
        cwl,
        priority: priority_value,
    })
}

/// Renders a jinja2 template in the Python process of the packages, as Snakemake's
/// `Jinja2Renderer` does; the job's named lists go there as plain data.
fn jinja(
    interpreter: &mut Interpreter,
    text: &str,
    variables: &[(&str, Value)],
) -> Result<String, Error> {
    let module = interpreter.import_module("jinja2")?;
    let class = interpreter.get_attribute(&module, "Template")?;
    let template = interpreter.call(&class, Args::new(vec![Value::str(text)]))?;
    let render = interpreter.get_attribute(&template, "render")?;
    let keywords = (variables.iter())
        .map(|(name, value)| ((*name).into(), record(value)))
        .collect();
    let rendered = interpreter.call(
        &render,
        Args {
            positional: Vec::new(),
            keywords,
        },
    )?;
    interpreter.to_str(&rendered)
}

/// A named list as plain data for the Python process; other values as they are.
fn record(value: &Value) -> Value {
    let Some(list) = value.as_native::<NamedList>() else {
        return value.clone();
    };
    let names = (list.names.iter())
        .map(|(name, start, end)| {
            let item = match end {
                Some(end) => Value::list(list.values[*start..*end].to_vec()),
                None => list.values[*start].clone(),
            };
            (name.clone(), item)
        })
        .collect();
    Value::native(python_evaluator::packages::Record {
        items: list.values.clone(),
        names,
    })
}

/// A `template_engine:` rule, whose template Snakemake renders on its main process.
struct Template<'a> {
    engine: &'a str,
    rule: &'a str,
    /// A simulated run renders an absent template as empty text.
    simulated: bool,
}

impl Template<'_> {
    /// The rendered text and the output file of a job, as Snakemake's `render_template`.
    fn render(
        &self,
        interpreter: &mut Interpreter,
        job: &Job,
        variables: &[(&str, Value)],
    ) -> Result<(String, String), Error> {
        let failed = |message: String| {
            workflow_error(format!(
                "Error rendering template in rule {}: {message}",
                self.rule
            ))
        };
        match self.engine {
            "yte" | "jinja2" => {}
            engine => {
                return Err(workflow_error(format!(
                    "Unsupported template engine {engine} in rule {}. So far, only yte and jinja2 are supported.",
                    self.rule
                )));
            }
        }
        let files = |items: &Items| -> Vec<String> {
            (items.values.iter())
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect()
        };
        let outputs = files(&job.output);
        let [output] = outputs.as_slice() else {
            return Err(failed(
                "ValueError: More than one output file specified for template_engine rule.".into(),
            ));
        };
        let inputs = files(&job.input);
        let named = (job.input.names.iter()).find(|(name, _, _)| name == "template");
        let template = match (inputs.as_slice(), named) {
            ([single], _) => single.clone(),
            (_, Some((_, start, _))) => inputs.get(*start).cloned().unwrap_or_default(),
            _ => {
                return Err(failed(
                    "ValueError: More than one input file specified for template engine rule, but no input file named as 'template'.".into(),
                ));
            }
        };
        let path = interpreter.host.resolve(&template);
        let text = match interpreter.host.read(&path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) if self.simulated => return Ok((String::new(), output.clone())),
            Err(error) => return Err(failed(format!("{template}: {error}"))),
        };
        let wrap = |error: Error| match error.is_unsupported() {
            true => error,
            false => failed(format!("{}: {}", error.class_name(), error.message())),
        };
        if self.engine == "jinja2" {
            // A simulated run starts no Python process.
            if self.simulated {
                return Ok((String::new(), output.clone()));
            }
            let rendered = jinja(interpreter, &text, variables).map_err(wrap)?;
            return Ok((rendered, output.clone()));
        }
        let mut scope = python_evaluator::Dict::default();
        for (name, value) in variables {
            scope.insert(name, value.clone());
        }
        let document = python_evaluator::modules::data::load_yaml(&text).map_err(wrap)?;
        let scope = Value::dict(scope);
        let result =
            python_evaluator::modules::render_yte(interpreter, document, Some(&scope), false)
                .map_err(wrap)?;
        let rendered = python_evaluator::modules::data::dump_yaml(interpreter, &result, false)
            .map_err(wrap)?;
        Ok((rendered, output.clone()))
    }
}

/// The part of a job's signature that is known while an input is gone, as Snakemake compares
/// jobs: the text of the rule rather than its command, and no params of functions that may use
/// the input.
pub fn known(rule: &Rule, mut signature: serde_json::Value) -> serde_json::Value {
    let params = rule.params.named_entries();
    let params: Vec<Value> = params
        .into_iter()
        .flat_map(|(_, values, _)| values)
        .collect();
    // The text of an f-string does not show a changed variable, which Snakemake would notice,
    // so its command still counts.
    if let Some(fields) = signature
        .as_object_mut()
        .filter(|_| rule.shell_code.is_none())
    {
        fields.remove("command");
        fields.remove("script");
    }
    let recorded = signature["params"].as_array_mut().into_iter().flatten();
    for (recorded, param) in recorded.zip(&params) {
        let derived = crate::functions::parameters(param).is_some_and(|(names, all)| {
            all || (names.iter()).any(|name| ["input", "threads", "resources"].contains(&&**name))
        });
        if derived {
            *recorded = serde_json::Value::Null;
        }
    }
    signature
}

fn code_identity(rule: &Rule, job: &Job, setting: &TaskSetting<'_>) -> serde_json::Value {
    let (kind, code) = match &rule.action {
        Action::None => ("none", String::new()),
        Action::Run(code) => ("run", code.clone()),
        Action::Shell(value) => {
            let code = rule
                .shell_code
                .as_ref()
                .map(|code| {
                    let range = code.expression.range();
                    code.source.text[range.start().to_usize()..range.end().to_usize()].to_owned()
                })
                .or_else(|| value.as_str().map(str::to_owned))
                .unwrap_or_default();
            ("shell", code)
        }
        action => {
            let (kind, value) = match action {
                Action::Script(value) => ("script", value),
                Action::Notebook(value) => ("notebook", value),
                Action::Wrapper(value) => ("wrapper", value),
                Action::TemplateEngine(value) => ("template", value),
                Action::Cwl(value) => ("cwl", value),
                _ => unreachable!(),
            };
            let name = value.as_str().unwrap_or_default();
            let file = pattern::apply(name, &job.wildcards).unwrap_or_else(|_| name.into());
            let source = source_file(rule, &file, setting).1;
            let content = std::fs::read(source)
                .ok()
                .map(|bytes| sha2::Sha256::digest(bytes).to_vec());
            (kind, format!("{name}:{content:?}"))
        }
    };
    serde_json::json!([
        kind,
        code,
        setting.state.shell_executable,
        setting.state.shell_prefix,
        setting.state.shell_suffix
    ])
}

fn snapshot_param(value: &Value, seen: &mut HashSet<usize>) -> Option<serde_json::Value> {
    let (kind, items) = match value {
        Value::None => return Some(serde_json::json!(["none"])),
        Value::Bool(value) => return Some(serde_json::json!(["bool", value])),
        Value::Int(value) => return Some(serde_json::json!(["int", value.to_string()])),
        Value::BigInt(value) => return Some(serde_json::json!(["int", value.to_string()])),
        Value::Float(value) => return Some(serde_json::json!(["float", value.to_bits()])),
        Value::Str(value) => return Some(serde_json::json!(["str", &**value])),
        Value::Bytes(value) => return Some(serde_json::json!(["bytes", &**value])),
        Value::List(items) => ("list", items.try_borrow().ok()?.clone()),
        Value::Tuple(items) => ("tuple", items.to_vec()),
        Value::Dict(items) => {
            let items = items.try_borrow().ok()?;
            if !matches!(items.kind, python_evaluator::value::DictKind::Plain) {
                return None;
            }
            (
                "dict",
                items
                    .entries
                    .iter()
                    .map(|(key, item)| Value::tuple(vec![key.0.clone(), item.clone()]))
                    .collect(),
            )
        }
        Value::Set(items) => {
            let items = items.try_borrow().ok()?;
            ("set", items.iter().map(|key| key.0.clone()).collect())
        }
        Value::FrozenSet(items) => ("frozenset", items.iter().map(|key| key.0.clone()).collect()),
        _ => return None,
    };
    let identity = match value {
        Value::FrozenSet(items) => std::rc::Rc::as_ptr(items) as usize,
        _ => value.address(),
    };
    if seen.len() >= 256 || !seen.insert(identity) {
        return None;
    }
    let snapshots: Option<Vec<_>> = items
        .iter()
        .map(|item| snapshot_param(item, seen))
        .collect();
    seen.remove(&identity);
    let mut snapshots = snapshots?;
    if matches!(kind, "dict" | "set" | "frozenset") {
        snapshots.sort_by_key(serde_json::Value::to_string);
    }
    Some(serde_json::json!([kind, snapshots]))
}

/// The Python texts of the params of a job, as Snakemake records them: without those of functions
/// that take files or resources of the job. A set has no fixed text, and other objects no known one.
fn param_texts(
    interpreter: &mut Interpreter,
    rule: &Rule,
    values: &[Value],
    recorded: &[Option<serde_json::Value>],
) -> Option<Vec<String>> {
    let params = rule.params.named_entries().into_iter();
    let params = params.flat_map(|(_, values, _)| values);
    let mut texts = Vec::new();
    for ((param, value), recorded) in params.zip(values).zip(recorded) {
        let derived = crate::functions::parameters(&param).is_some_and(|(names, _)| {
            let derives = ["input", "output", "threads", "resources"];
            names.iter().any(|name| derives.contains(&&**name))
        });
        if derived {
            continue;
        }
        (recorded.as_ref()).filter(|recorded| !recorded.to_string().contains("set\",["))?;
        texts.push(interpreter.repr(value).ok()?);
    }
    Some(texts)
}

/// The folders of relative outputs, without the ones inside another of them: made folders
/// that the task gets as empty directories.
fn output_folders(outputs: &[String]) -> Vec<String> {
    let mut folders: Vec<String> = outputs
        .iter()
        .filter(|output| !output.starts_with('/'))
        .filter_map(|output| {
            let parent = Path::new(output.trim_end_matches('/')).parent()?;
            let parent = parent.to_string_lossy().into_owned();
            (!parent.is_empty() && !parent.split('/').any(|part| part == "..")).then_some(parent)
        })
        .collect();
    folders.sort();
    folders.dedup();
    let mut kept: Vec<String> = Vec::new();
    for folder in folders.into_iter().rev() {
        if !kept
            .iter()
            .any(|inner| inner.starts_with(&format!("{folder}/")))
        {
            kept.push(folder);
        }
    }
    kept.reverse();
    kept
}

/// A value of the context that is a `Namedlist`; other values become a list of one item.
fn named(data: data::Data) -> data::Named {
    match data {
        data::Data::Named(named) => named,
        other => data::Named::new("Namedlist", vec![other]),
    }
}

/// A param that is not a function: texts and lists of texts get their wildcards filled in.
fn apply_to_param(
    interpreter: &mut Interpreter,
    value: &Value,
    wildcards: &pattern::Wildcards,
) -> Result<Value, Error> {
    let fill = |text: &str| -> Result<Value, Error> {
        pattern::apply(text, wildcards).map(Value::str).map_err(|name| {
            workflow_error(format!(
                "Wildcards in params cannot be determined from output files. Note that you have to use a function to deactivate automatic wildcard expansion in params strings, e.g., `lambda wildcards: '{{test}}'`. Also see https://snakemake.readthedocs.io/en/stable/snakefiles/rules.html#non-file-parameters-for-rules: '{name}'"
            ))
        })
    };
    Ok(match value.plain() {
        Value::Str(text) => fill(text)?,
        Value::List(items) => {
            let items = items.borrow().clone();
            let mut filled = Vec::with_capacity(items.len());
            for item in items {
                filled.push(match item.as_str() {
                    Some(text) => fill(text)?,
                    None => item,
                });
            }
            Value::list(filled)
        }
        _ => {
            let _ = interpreter;
            value.clone()
        }
    })
}

fn shell_error(error: Error, rule: &Rule) -> Error {
    if error.is_unsupported() {
        return error;
    }
    let mut wrapped = workflow_error(format!(
        "RuleException in rule {} in file {}, line {}: {}: {}, when formatting the shell command",
        rule.name,
        rule.snakefile,
        rule.line,
        error.class_name(),
        error.message()
    ));
    wrapped.location = error.location;
    wrapped
}
