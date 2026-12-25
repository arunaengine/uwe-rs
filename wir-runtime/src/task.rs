//! Task ops: the uwe task of a wir `task` op, and the outputs that its captures read from
//! what the task made.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::{HashMap, HashSet};

use cwl_runtime::JavaScriptSettings;
use cwl_runtime::files::Access;

use serde_json::{Map, Value as Json, json};
use wdl_runtime::places::{HERE, Places, WORK};
use wir::{Argument, CaptureRule, Content, FileName, Op, Port, Type, TypeDef, resolve};
use workflow_graph::simulator::glob_matches;
use workflow_graph::{
    Files, Input, Network, Outcome, OutputFile, Resources, Reuse, Task, TaskId, Writable,
};

use crate::callback::Callbacks;
use crate::engine::Context;

/// Stands for the working folder of a task that names none in the paths that captures compare.
pub const WORKDIR: &str = "/work";

/// The most bytes of a file that a capture loads as its contents, as in CWL.
const CONTENTS_LIMIT: usize = 64 * 1024;

/// The task of a task op with its input values, or why its code arguments fail. Inputs are
/// staged below `inputs/<port>`, or at the `places` of a WDL task, and the attributes only
/// set what no cache key covers.
pub fn build(
    id: TaskId,
    (path, step): (&str, &str),
    (op, spec, defs): (&Op, &wir::Task, &[TypeDef]),
    (bound, omitted): (&Map<String, Json>, &HashSet<String>),
    (settings, simulated): (&JavaScriptSettings, bool),
    places: Option<Places>,
) -> Result<Task, String> {
    let mut param_fallbacks: HashMap<&str, &Json> = HashMap::new();
    let mut param_ports: HashSet<&str> = HashSet::new();
    if let Some(check) = &spec.parameter_schema {
        let mut values = Map::new();
        for (raw, value) in &check.constants {
            values.insert(raw.clone(), value.clone());
        }
        for (raw, port) in &check.inputs {
            param_ports.insert(port.as_str());
            if !omitted.contains(port)
                && let Some(value) = bound.get(port)
            {
                values.insert(raw.clone(), value.clone());
            } else if let Some(fallback) = check.constants.get(raw) {
                param_fallbacks.insert(port.as_str(), fallback);
            }
        }
        let findings = tool_definition::parameters::check(&check.schema, &Json::Object(values));
        if let Some(problem) = findings
            .into_iter()
            .find(|finding| finding.fit != tool_definition::Fit::Fits)
        {
            return Err(format!("invalid task parameters: {}", problem.reason));
        }
    }
    // Without a work folder, a task runs where the executor puts its files, as not every one
    // can mount a folder. Paths in the arguments then start there.
    let workdir = spec.workdir.as_deref().unwrap_or(".");
    let wdl = places.is_some();
    let mut staging = Staging {
        places,
        ..Staging::default()
    };
    let may_stage = |input: &str| {
        !param_ports.contains(input)
            && match op.inputs.iter().find(|port| port.name == input) {
                Some(port) if spec.replaces_entrypoint => {
                    crate::inputs::has_file_type(&port.r#type, defs)
                }
                Some(port) => crate::inputs::holds_files(&port.r#type, defs),
                None => true,
            }
    };
    if let Some(folder) = &spec.staging {
        let names: Vec<&String> = match &spec.staged {
            None => op.inputs.iter().map(|port| &port.name).collect(),
            Some(names) => names.iter().collect(),
        };
        for name in names {
            if may_stage(name) {
                staging.job(bound.get(name).unwrap_or(&Json::Null), folder);
            }
        }
    }
    for staged in &spec.files {
        let value = match &staged.value {
            Content::Text(text) => Json::String(text.clone()),
            Content::Input { input } => bound.get(input).cloned().unwrap_or(Json::Null),
        };
        let path = name(&staged.path, bound);
        staging.place(&value, path.as_deref(), staged.writable, workdir);
    }
    if let Some(clash) = staging.clash.take() {
        return Err(clash);
    }
    // Each word, and whether a shell command takes it as it is.
    let mut words: Vec<(String, bool)> = Vec::new();
    for (index, argument) in spec.command.iter().enumerate() {
        match argument {
            Argument::Text(text) => words.push((text.clone(), false)),
            Argument::Raw { raw } => words.push((raw.clone(), spec.shell)),
            Argument::Input {
                input,
                prefix,
                separate,
                separator,
                quote,
                each,
            } => {
                let value = param_fallbacks
                    .get(input.as_str())
                    .copied()
                    .or_else(|| bound.get(input))
                    .unwrap_or(&Json::Null);
                let texts = match may_stage(input) {
                    true => staging.texts(value, &format!("inputs/{input}")),
                    false => plain_texts(value),
                };
                let mode = ArrayMode::Input { each: *each };
                let binding = (prefix.as_deref(), *separate, separator.as_deref(), mode);
                let raw = spec.shell && !quote;
                words.extend(
                    bind(value, texts, binding)
                        .into_iter()
                        .map(|word| (word, raw)),
                );
            }
            Argument::Code {
                code,
                this,
                prefix,
                separate,
                separator,
                quote,
            } => {
                // As CWL binds no input that is null, its code gives no argument then.
                if this
                    .as_ref()
                    .is_some_and(|name| bound.get(name).is_none_or(Json::is_null))
                {
                    continue;
                }
                let staged = staging.adjusted(&Json::Object(bound.clone()), workdir);
                let given = this.as_ref().and_then(|name| staged.get(name)).cloned();
                let values = (staged, given.unwrap_or(Json::Null), json!({}));
                let given = match crate::expr::code(code, values, (&spec.library, settings)) {
                    Ok(value) => value,
                    // As uwe's CWL driver, a simulated run marks code over made-up contents.
                    Err(_) if simulated && code.contains("contents") => {
                        json!(cwl_runtime::tool::FAKE_ARGUMENT)
                    }
                    Err(why) => return Err(format!("argument {index}: {why}")),
                };
                let value = crate::cwl::to_wir(given.clone());
                // As CWL binds a bool: only a prefix, and only when it is true.
                if value.is_boolean() && prefix.is_none() {
                    continue;
                }
                let texts = staging.words(&given, &value, &format!("arguments/{index}"));
                let binding = (
                    prefix.as_deref(),
                    *separate,
                    separator.as_deref(),
                    ArrayMode::ValueFrom,
                );
                let raw = spec.shell && !quote;
                let bound = bind(&value, texts, binding).into_iter();
                words.extend(bound.map(|word| (word, raw)));
            }
        }
    }
    if words.iter().any(|(word, _)| word.contains('\0')) {
        return Err("command arguments cannot contain NUL bytes".into());
    }
    if spec.replaces_entrypoint && words.first().is_none_or(|(word, _)| word.trim().is_empty()) {
        return Err("the command must start with a non-empty executable".into());
    }
    let (stdout, stderr) = resolved_streams(spec, bound)?;
    let mut outputs: Vec<String> = stdout.iter().chain(&stderr).cloned().collect();
    for capture in &spec.captures {
        // A pattern of a Directory output ends with `/`, so executors know what to make.
        let port = op.outputs.iter().find(|port| port.name == capture.output);
        let folders = port.is_some_and(|port| directories(&port.r#type, defs));
        let extra = port
            .map(|port| secondaries(&port.r#type, defs))
            .unwrap_or_default();
        // A stream file has its secondary files beside it too.
        let read = match &capture.from {
            CaptureRule::Stdout => stdout.iter().cloned().collect(),
            CaptureRule::Stderr => stderr.iter().cloned().collect(),
            rule => {
                let items = patterns(rule, bound, workdir);
                for pattern in &items {
                    if !inside(pattern) {
                        return Err(format!(
                            "output {}: the pattern {pattern:?}",
                            capture.output
                        ));
                    }
                }
                items
            }
        };
        for pattern in read {
            let names: Vec<String> = (extra.iter())
                .map(|item| wir::secondary_name(&pattern, &item.pattern))
                .collect();
            let pattern = match folders {
                true => format!("{pattern}/"),
                false => pattern,
            };
            for name in [pattern].into_iter().chain(names) {
                if !outputs.contains(&name) {
                    outputs.push(name);
                }
            }
        }
    }
    // Code may name any file it made, so a real run takes them all, as uwe's CWL driver.
    let named = (spec.captures.iter()).any(|capture| {
        let port = op.outputs.iter().find(|port| port.name == capture.output);
        capture.code.is_some()
            && port.is_some_and(|port| crate::inputs::holds_files(&port.r#type, defs))
    });
    if named && !simulated && !outputs.iter().any(|output| output == "*") {
        outputs.push("*".into());
    }
    // A simulated run lists the results file only where an output needs it, as uwe's CWL driver.
    let listed = !simulated || (spec.captures.iter()).any(|item| item.from == CaptureRule::Results);
    if let Some(name) = spec
        .results
        .as_ref()
        .filter(|name| listed && !outputs.contains(name))
    {
        outputs.push(name.clone());
    }
    let stdin = match &spec.stdin {
        Some(Content::Text(path)) => Some(path.clone()),
        Some(Content::Input { input }) => {
            let value = bound.get(input).unwrap_or(&Json::Null);
            staging.texts(value, &format!("inputs/{input}")).pop()
        }
        None => None,
    };
    let mut environment = std::collections::BTreeMap::new();
    for (name, content) in &spec.environment {
        let value = match content {
            Content::Text(text) => Json::String(text.clone()),
            Content::Input { input } => bound.get(input).cloned().unwrap_or(Json::Null),
        };
        match value {
            Json::Null => {}
            Json::String(text) => drop(environment.insert(name.clone(), text)),
            other => drop(environment.insert(name.clone(), other.to_string())),
        }
    }
    let streams = [(">", &stdout), ("2>", &stderr), ("<", &stdin)];
    let redirections: Vec<String> = streams
        .into_iter()
        .filter_map(|(sign, name)| name.as_ref().map(|name| format!("{sign} {}", quote(name))))
        .collect();
    // As uwe's CWL driver builds them: a shell command or redirections make a script.
    let (command, script) = match spec.shell || !redirections.is_empty() {
        true => {
            let mut script = String::new();
            if !redirections.is_empty() {
                let mut parents = Vec::new();
                for name in stdout.iter().chain(&stderr) {
                    if let Some((parent, _)) = name.rsplit_once('/')
                        && !parent.is_empty()
                        && !parents.contains(&parent)
                    {
                        parents.push(parent);
                    }
                }
                if !parents.is_empty() {
                    let quoted: Vec<String> = parents.into_iter().map(quote).collect();
                    script.push_str(&format!("mkdir -p -- {} || exit 1\n", quoted.join(" ")));
                }
                script.push_str(&format!("exec {}\n", redirections.join(" ")));
            }
            let quoted: Vec<String> = (words.iter())
                .map(|(word, raw)| if *raw { word.clone() } else { quote(word) })
                .collect();
            script.push_str(&quoted.join(" "));
            (
                vec!["/bin/sh".into(), "-c".into(), script.clone()],
                Some(script),
            )
        }
        false => {
            let words: Vec<String> = words.into_iter().map(|(word, _)| word).collect();
            let script = match words.as_slice() {
                [shell, flag, script, ..]
                    if flag == "-c" && matches!(shell.rsplit('/').next(), Some("sh" | "bash")) =>
                {
                    Some(script.clone())
                }
                _ => None,
            };
            (words, script)
        }
    };
    let command = match wdl && command.iter().any(|word| word.contains(WORK)) {
        true => resolved(command),
        false => command,
    };
    let attributes = &op.attributes;
    let wanted = attributes.resources.clone().unwrap_or_default();
    let limits = spec.limits.as_ref().and_then(|name| bound.get(name));
    let limit = |key: &str| {
        limits
            .and_then(|limits| limits.get(key))
            .and_then(Json::as_f64)
    };
    Ok(Task {
        id,
        name: path.to_owned(),
        step: step.to_owned(),
        image: spec.image.clone(),
        command,
        script,
        workdir: spec.workdir.clone(),
        inputs: staging.inputs,
        outputs,
        resources: Resources {
            cpus: limit("cpus").or(wanted.cpus.map(f64::from)),
            memory_bytes: limit("memory").map(|bytes| bytes as u64).or(wanted.memory),
            disk_bytes: limit("disk").map(|bytes| bytes as u64).or(wanted.disk),
            time_seconds: limit("time")
                .map(|seconds| seconds as u64)
                .or(attributes.time),
            gpus: limit("gpus").map(|gpus| gpus as u32).or(wanted.gpus),
            ..Resources::default()
        },
        environment,
        output_manifest: spec.results.clone().filter(|_| !simulated),
        reuse: match attributes.cache {
            Some(wir::Cache::Never) => Reuse::Disabled,
            Some(wir::Cache::Rerun) => Reuse::Denied,
            _ if limits.and_then(|limits| limits.get("cache")) == Some(&json!("rerun")) => {
                Reuse::Denied
            }
            Some(wir::Cache::Resume) => Reuse::Lineage,
            // The outputs or the effect of an op with effects may differ from another run's.
            _ if !op.effects.is_empty() => Reuse::Lineage,
            _ => Reuse::Allowed,
        },
        // Without network, runs may share the results of the task.
        network: match spec.network {
            true => Network::Allowed,
            false => Network::Denied,
        },
        replaces_entrypoint: spec.replaces_entrypoint,
        success_codes: (spec.success_codes.iter().copied())
            .filter(|code| *code != 0)
            .collect(),
        zero_fails: !spec.success_codes.is_empty() && !spec.success_codes.contains(&0),
        ..Task::default()
    })
}

/// The command of a WDL task that first puts its work folder in the words that name it. A Bash
/// script does so itself, as no program starts with a word of more than 128 KiB.
fn resolved(mut command: Vec<String>) -> Vec<String> {
    let start = format!(
        "{HERE}uwe_words=()\nfor uwe_word; do uwe_words+=(\"${{uwe_word//\\/@uwe@\\//$uwe_here}}\"); done\n"
    );
    if let [shell, flag, script, ..] = command.as_mut_slice()
        && (shell.as_str(), flag.as_str()) == ("bash", "-c")
        && !script.contains(WORK)
    {
        *script = format!("{start}set -- \"${{uwe_words[@]}}\"\n{script}");
        return command;
    }
    let script = format!("{start}exec \"${{uwe_words[@]}}\"\n");
    let mut words = vec!["bash".into(), "-c".into(), script, "uwe".into()];
    words.append(&mut command);
    words
}

/// What a task gave back: its outcome, how to read its files, its input values and staged
/// inputs, whether the run is simulated, and how code reads files.
#[derive(Clone, Copy)]
pub struct Ended<'a> {
    pub outcome: &'a Outcome,
    pub files: Option<&'a dyn Files>,
    pub bound: &'a Map<String, Json>,
    pub inputs: &'a [Input],
    pub simulated: bool,
    pub settings: &'a JavaScriptSettings,
    pub access: &'a Access,
}

/// The output values that the captures of a task read from an outcome, with the optional
/// outputs that matched nothing and stay empty, or why the attempt is not accepted.
pub fn capture(
    spec: &wir::Task,
    ports: &[Port],
    ended: Ended<'_>,
    defs: &[TypeDef],
) -> Result<(Map<String, Json>, Vec<String>), String> {
    let Ended {
        outcome,
        files,
        bound,
        inputs,
        simulated,
        ..
    } = ended;
    let (stdout, stderr) = resolved_streams(spec, bound)?;
    let workdir = spec.workdir.as_deref().unwrap_or(WORKDIR);
    let codes: &[i32] = match spec.success_codes.is_empty() {
        true => &[0],
        false => &spec.success_codes,
    };
    // A simulated command always ends with 0, also when the task does not accept that.
    let pretended = simulated && outcome.exit_code == 0;
    if outcome.error.is_some() || !(pretended || codes.contains(&outcome.exit_code)) {
        return Err(format!(
            "the command ended with exit code {}",
            outcome.exit_code
        ));
    }
    let results = match &spec.results {
        Some(name) => self::results(name, outcome, files, simulated)?,
        None => None,
    };
    let (mut values, mut empty) = (Map::new(), Vec::new());
    for port in ports {
        let Some(capture) = spec.captures.iter().find(|item| item.output == port.name) else {
            return Err(format!("output {} has no capture", port.name));
        };
        let given = match (&results, &capture.from) {
            (Some(object), _) => object.get(&port.name).cloned(),
            (None, CaptureRule::Results) => Some(Json::Null),
            _ => None,
        };
        if results.is_some() || given.is_some() {
            let value = located(
                given.unwrap_or(Json::Null),
                (outcome, inputs, workdir, simulated),
            )
            .map_err(|problem| format!("output {}: {problem}", port.name))?;
            let mut value = crate::cwl::to_wir(value);
            // The Directories of the results hold the listings that CWL loads, as natively.
            if let Some(listing) = capture.listing {
                value = crate::load::listings(value, listing, ended.access)
                    .map_err(|problem| format!("output {}: {problem}", port.name))?;
            }
            values.insert(port.name.clone(), settled(value, port, defs, simulated)?);
            continue;
        }
        let found: Vec<&OutputFile> = match &capture.from {
            rule @ (CaptureRule::Glob(_) | CaptureRule::Patterns(_)) => {
                let mut found: Vec<&OutputFile> = Vec::new();
                for pattern in patterns(rule, bound, workdir) {
                    if !inside(&pattern) {
                        return Err(format!("output {}: the pattern {pattern:?}", port.name));
                    }
                    let branches = wir::expand_braces(&pattern, 256)
                        .ok_or_else(|| format!("output {}: the pattern {pattern:?}", port.name))?;
                    let mut matched: Vec<&OutputFile> = (outcome.files.iter())
                        .filter(|file| {
                            branches
                                .iter()
                                .any(|branch| glob_matches(branch, &file.path))
                        })
                        .filter(|file| !found.iter().any(|known| known.path == file.path))
                        .collect();
                    matched.sort_by(|a, b| a.path.cmp(&b.path));
                    found.extend(matched);
                }
                found
            }
            CaptureRule::Results | CaptureRule::Empty => Vec::new(),
            CaptureRule::Stdout => outcome
                .files
                .iter()
                .filter(|file| {
                    stdout.as_deref() == Some(wir::normalize_relative(&file.path).as_str())
                })
                .collect(),
            CaptureRule::Stderr => outcome
                .files
                .iter()
                .filter(|file| {
                    stderr.as_deref() == Some(wir::normalize_relative(&file.path).as_str())
                })
                .collect(),
        };
        // Arity counts the matched paths before they become the output value.
        if let Some(arity) = &capture.arity {
            let count = found.len() as u64;
            if count < arity.min || arity.max.is_some_and(|max| count > max) {
                let most = arity.max.map_or("any".to_owned(), |max| max.to_string());
                return Err(format!(
                    "output {}: {count} paths matched, not {} to {most}",
                    port.name, arity.min
                ));
            }
        }
        if capture.optional && found.is_empty() {
            empty.push(port.name.clone());
            continue;
        }
        if let Some(code) = &capture.code {
            let value = match evaluated((code, capture), &found, spec, ended) {
                // A simulated run makes files up, so code over them may fail.
                Err(_)
                    if simulated && ["self", "contents"].iter().any(|word| code.contains(word)) =>
                {
                    crate::expr::placeholder(&port.r#type, &port.name, defs)
                }
                other => other.map_err(|problem| format!("output {}: {problem}", port.name))?,
            };
            let mut value = single(crate::cwl::to_wir(value), &port.r#type, defs, simulated)
                .map_err(|problem| format!("output {}: {problem}", port.name))?;
            attach(&mut value, &port.r#type, outcome, defs)
                .map_err(|problem| format!("output {}: {problem}", port.name))?;
            values.insert(port.name.clone(), settled(value, port, defs, simulated)?);
            continue;
        }
        // A simulated run makes up a file for each pattern; as uwe's CWL driver, one value
        // takes the first.
        let one = !matches!(unwrapped(&port.r#type, defs), Some(Type::Array(_)));
        let found = match simulated && one && found.len() > 1 {
            true => found[..1].to_vec(),
            false => found,
        };
        let mut value = fill(&port.r#type, &found, defs)
            .and_then(|mut value| {
                attach(&mut value, &port.r#type, outcome, defs)?;
                Ok(value)
            })
            .map_err(|problem| format!("output {}: {problem}", port.name))?;
        if capture.load_contents {
            load(&mut value, files)
                .map_err(|problem| format!("output {}: {problem}", port.name))?;
        }
        if let Some(listing) = capture.listing {
            value = crate::load::listings(value, listing, ended.access)
                .map_err(|problem| format!("output {}: {problem}", port.name))?;
        }
        if let Some(code) = &capture.format {
            formatted(&mut value, code, spec, ended)
                .map_err(|problem| format!("output {}: {problem}", port.name))?;
        }
        if !wir::fits(&value, &port.r#type, defs) {
            return Err(format!("output {} does not fit its type", port.name));
        }
        values.insert(port.name.clone(), value);
    }
    Ok((values, empty))
}

/// The object that the retry callbacks of a task take for an attempt: the inputs, the round
/// index, the attempt from 1, and how the attempt before it was rejected, or null.
pub fn attempt_context(
    inputs: &Map<String, Json>,
    index: u64,
    attempt: u32,
    previous: Json,
) -> Json {
    json!({"inputs": inputs, "index": index, "attempt": attempt, "previous": previous})
}

/// What a retry callback gives for the attempt object `argument`.
pub fn callback(
    callbacks: &mut Callbacks,
    context: &Context<'_>,
    closure: &wir::Closure,
    argument: Json,
    inputs: &Map<String, Json>,
) -> Result<Json, String> {
    let body = wir::Body::Closure(closure.clone());
    callbacks.call(context, &body, (&["attempt"], &[argument]), inputs)
}

/// A task op as one attempt runs it: the base settings with the patch of that attempt.
pub fn patched(spec: &wir::Task, op: &Op, patch: &wir::TaskPatch) -> (wir::Task, Op) {
    let (mut spec, mut op) = (spec.clone(), op.clone());
    let wir::TaskPatch {
        image,
        command,
        resources,
        time,
        place,
        success_codes,
    } = patch.clone();
    spec.image = image.or(spec.image);
    spec.command = command.unwrap_or(spec.command);
    spec.success_codes = success_codes.unwrap_or(spec.success_codes);
    let attributes = &mut op.attributes;
    attributes.resources = resources.or(attributes.resources.take());
    attributes.time = time.or(attributes.time);
    attributes.place = place.or(attributes.place.take());
    (spec, op)
}

/// Whether the `accept` callback of a task holds for an attempt: it takes one object of the
/// inputs, the outputs, the round index, the attempt and the exit code, and gives a bool.
pub fn accepts(
    callbacks: &mut Callbacks,
    context: &Context<'_>,
    accept: &wir::Closure,
    attempt: (&Map<String, Json>, &Map<String, Json>, u64),
    outcome: &Outcome,
) -> Result<bool, String> {
    let (inputs, outputs, index) = attempt;
    let argument = json!({"inputs": inputs, "outputs": outputs, "index": index,
        "attempt": outcome.attempt, "exit_code": outcome.exit_code});
    let body = wir::Body::Closure(accept.clone());
    match callbacks.call(context, &body, (&["attempt"], &[argument]), inputs)? {
        Json::Bool(holds) => Ok(holds),
        other => Err(format!("the acceptance check gave {other}, not a bool")),
    }
}

/// The value of code for an output of one File or Directory: a list of no or one item is
/// that item or null, as uwe's CWL driver takes it; a simulated run takes the first of more.
fn single(value: Json, r#type: &Type, defs: &[TypeDef], simulated: bool) -> Result<Json, String> {
    let file =
        |r#type: &Type| matches!(resolve(r#type, defs), Some(Type::File(_) | Type::Directory));
    let one = match resolve(r#type, defs) {
        Some(Type::Optional(inner)) => file(inner),
        Some(Type::Union(members)) => members.iter().any(file),
        _ => file(r#type),
    };
    match value {
        Json::Array(mut items) if one && items.len() < 2 => Ok(items.pop().unwrap_or(Json::Null)),
        Json::Array(mut items) if one && simulated => Ok(items.swap_remove(0)),
        Json::Array(items) if one => Err(format!(
            "{} files match, where one is expected",
            items.len()
        )),
        value => Ok(value),
    }
}

/// An output value from the results or code, as wir holds it; a simulated run makes up one
/// that does not fit.
fn settled(value: Json, port: &Port, defs: &[TypeDef], simulated: bool) -> Result<Json, String> {
    let value = crate::state::widen(value, &port.r#type, defs);
    match wir::fits(&value, &port.r#type, defs) {
        true => Ok(value),
        false if simulated => Ok(crate::expr::placeholder(&port.r#type, &port.name, defs)),
        false => Err(format!("output {} does not fit its type", port.name)),
    }
}

/// The value of the code of a capture over the paths it matched, as uwe's CWL driver
/// evaluates `outputEval`.
fn evaluated(
    (code, capture): (&str, &wir::Capture),
    found: &[&OutputFile],
    spec: &wir::Task,
    ended: Ended<'_>,
) -> Result<Json, String> {
    let workdir = spec.workdir.as_deref().unwrap_or(WORKDIR);
    let mut this = Json::Array(found.iter().map(|file| entry(file, None)).collect());
    if capture.load_contents {
        load(&mut this, ended.files)?;
    }
    if let Some(listing) = capture.listing {
        this = crate::load::listings(this, listing, ended.access)?;
    }
    this = crate::load::checksums(this, ended.access)?;
    let runtime = json!({"exitCode": ended.outcome.exit_code});
    let made = |item: &Json| made_path(item, ended, workdir);
    let values = (
        seen_inputs(ended, workdir),
        with_paths(&this, &made),
        runtime,
    );
    let value = crate::expr::code(code, values, (&spec.library, ended.settings))?;
    located(
        value,
        (ended.outcome, ended.inputs, workdir, ended.simulated),
    )
}

/// Sets the format of each File of a value, alone or in arrays, to the value of the code
/// with that File as `self`; a simulated run whose code fails sets none, as uwe's CWL driver.
fn formatted(
    value: &mut Json,
    code: &str,
    spec: &wir::Task,
    ended: Ended<'_>,
) -> Result<(), String> {
    match value {
        Json::Array(items) => items
            .iter_mut()
            .try_for_each(|item| formatted(item, code, spec, ended)),
        Json::Object(file) if class(file) == Some("File") => {
            let workdir = spec.workdir.as_deref().unwrap_or(WORKDIR);
            // The code sees the checksum of uwe's CWL driver, not the digest of the executor.
            let checked = crate::load::checksums(Json::Object(file.clone()), ended.access)?;
            let this = with_paths(&checked, &|item| made_path(item, ended, workdir));
            let runtime = json!({"exitCode": ended.outcome.exit_code});
            let values = (seen_inputs(ended, workdir), this, runtime);
            match crate::expr::code(code, values, (&spec.library, ended.settings)) {
                Ok(Json::String(format)) => drop(file.insert("format".into(), json!(format))),
                Ok(_) => {}
                Err(_) if ended.simulated => {}
                Err(why) => return Err(format!("the format: {why}")),
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The path in the container of a file that the task made.
fn made_path(item: &Json, ended: Ended<'_>, workdir: &str) -> Option<String> {
    let location = item.get("location").and_then(Json::as_str)?;
    let file = (ended.outcome.files.iter()).find(|file| file.location == location)?;
    Some(absolute(file.path.trim_end_matches('/'), workdir))
}

/// The input values as the code of captures sees them, each staged file at its last place,
/// where the task sees it, as the entries of the working folder come last.
fn seen_inputs(ended: Ended<'_>, workdir: &str) -> Json {
    let given = |item: &Json| {
        let location = item.get("location").and_then(Json::as_str)?;
        let source = cwl_parser::iri::file_path(location).map_or(location.to_owned(), |path| {
            path.to_string_lossy().into_owned()
        });
        let input = ended.inputs.iter().rfind(|input| input.source == source)?;
        Some(absolute(&input.path, workdir))
    };
    with_paths(&Json::Object(ended.bound.clone()), &given)
}

/// The object of the results file that the task wrote, if any; the made-up file of a
/// simulated run may hold none.
fn results(
    name: &str,
    outcome: &Outcome,
    files: Option<&dyn Files>,
    simulated: bool,
) -> Result<Option<Map<String, Json>>, String> {
    let Some(file) = outcome.files.iter().find(|file| file.path == name) else {
        return Ok(None);
    };
    let bytes = workflow_graph::files::read(files, &file.location)
        .map_err(|error| format!("cannot read {name}: {error}"))?;
    match serde_json::from_slice(&bytes) {
        Ok(Json::Object(object)) => Ok(Some(object)),
        _ if simulated => Ok(None),
        Ok(_) => Err(format!("{name} holds no JSON object")),
        Err(error) => Err(format!("{name}: {error}")),
    }
}

/// A value of the results where each File and Directory that names a place in the container
/// becomes the file that the task made there, or the input staged there.
fn located(value: Json, task: (&Outcome, &[Input], &str, bool)) -> Result<Json, String> {
    let (outcome, inputs, workdir, simulated) = task;
    let mut object = match value {
        Json::Array(items) => {
            let items = items.into_iter().map(|item| located(item, task));
            return items.collect::<Result<_, _>>().map(Json::Array);
        }
        Json::Object(object) => object,
        other => return Ok(other),
    };
    for (_, item) in object.iter_mut() {
        *item = located(item.take(), task)?;
    }
    if !matches!(class(&object), Some("File" | "Directory")) {
        return Ok(Json::Object(object));
    }
    let place = (object.get("path").or(object.get("location"))).and_then(Json::as_str);
    let Some(place) = place.filter(|place| !place.starts_with("_:")) else {
        return Ok(Json::Object(object));
    };
    let path = cwl_parser::iri::file_path(place)
        .map_or(place.to_owned(), |path| path.to_string_lossy().into_owned());
    // `.` and `..` parts resolve first, so a place cannot leave the folder that holds it.
    let path = absolute(path.trim_start_matches("./"), workdir);
    let Some(path) = normalized(&path) else {
        return Err(format!("the results name {place}, which leaves the root"));
    };
    let made = (outcome.files.iter()).find(|file| {
        normalized(&absolute(file.path.trim_end_matches('/'), workdir)).as_ref() == Some(&path)
    });
    let mut found = match made {
        Some(file) => entry(file, None),
        None => {
            // A staged input, or a place below the deepest staged Directory that holds it.
            let staged = (inputs.iter())
                .filter(|input| !input.source.is_empty())
                .filter_map(|input| {
                    let at = absolute(&input.path, workdir);
                    if at == path {
                        return Some((at.len(), input.source.clone()));
                    }
                    let rest = path
                        .strip_prefix(&format!("{at}/"))
                        .filter(|_| input.directory)?;
                    Some((at.len(), join(&input.source, rest)))
                })
                .max_by_key(|(length, _)| *length)
                .map(|(_, location)| location);
            // A place in the working folder is in the folder of the outputs, as uwe's CWL driver.
            let folder = (outcome.files.iter()).find_map(|file| {
                let made = file.path.trim_end_matches('/');
                (file.location.trim_end_matches('/').strip_suffix(made))
                    .map(|folder| folder.trim_end_matches('/').to_owned())
            });
            // A path that names the working folder itself is `.` in it.
            let inner = match path == workdir.trim_end_matches('/') {
                true => Some(".".to_owned()),
                false => relative(&path, workdir),
            };
            let location = match (staged, inner.clone(), folder) {
                (Some(location), _, _) => location,
                // The working folder itself is the folder of the outputs, as uwe's CWL driver.
                (None, Some(inner), Some(folder)) if inner == "." => folder,
                (None, Some(inner), Some(folder)) => join(&folder, &inner),
                // A simulated run that made no files takes them as present.
                (None, Some(inner), None) if simulated => format!("_:{inner}"),
                _ => {
                    return Err(format!(
                        "the results name {place}, which the task did not make"
                    ));
                }
            };
            // Its basename comes from the place the results name, like `.`, as natively.
            let named = place.trim_end_matches('/').rsplit('/').next();
            let name = match inner.as_deref() {
                Some(".") => named.unwrap_or("."),
                _ => path.rsplit('/').next().unwrap_or_default(),
            };
            json!({"class": class(&object), "location": location, "basename": name})
        }
    };
    for (key, item) in object {
        if !matches!(
            key.as_str(),
            "location" | "path" | "dirname" | "nameroot" | "nameext"
        ) {
            found[key] = item;
        }
    }
    Ok(found)
}

/// Reads the text of each File of a value into its `contents`, up to the 64 KiB of CWL.
fn load(value: &mut Json, files: Option<&dyn Files>) -> Result<(), String> {
    match value {
        Json::Array(items) => items.iter_mut().try_for_each(|item| load(item, files)),
        Json::Object(file) if file.get("class") == Some(&json!("File")) => {
            let location = file
                .get("location")
                .and_then(Json::as_str)
                .unwrap_or_default();
            let bytes = workflow_graph::files::read(files, location)
                .map_err(|error| format!("cannot read {location}: {error}"))?;
            if bytes.len() > CONTENTS_LIMIT {
                return Err(format!("{location} is larger than {CONTENTS_LIMIT} bytes"));
            }
            let text = String::from_utf8_lossy(&bytes).into_owned();
            file.insert("contents".into(), Json::String(text));
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The value of an output of `r#type` from the files its capture found.
fn fill(r#type: &Type, found: &[&OutputFile], defs: &[TypeDef]) -> Result<Json, String> {
    match resolve(r#type, defs) {
        Some(Type::Array(array)) => {
            let format = declared_format(&array.items, defs);
            Ok(Json::Array(
                found.iter().map(|file| entry(file, format)).collect(),
            ))
        }
        Some(Type::Optional(_)) if found.is_empty() => Ok(Json::Null),
        Some(Type::Optional(inner)) => fill(inner, found, defs),
        _ => match found {
            [one] => Ok(entry(one, declared_format(r#type, defs))),
            [] => Err("no file matched".into()),
            _ => Err(format!("{} files matched one value", found.len())),
        },
    }
}

/// A type without the optional around it.
fn unwrapped<'a>(r#type: &'a Type, defs: &'a [TypeDef]) -> Option<&'a Type> {
    match resolve(r#type, defs)? {
        Type::Optional(inner) => unwrapped(inner, defs),
        other => Some(other),
    }
}

/// The format that a File type declares, also through an optional type.
fn declared_format<'a>(r#type: &'a Type, defs: &'a [TypeDef]) -> Option<&'a str> {
    match resolve(r#type, defs)? {
        Type::File(file) => file.format.as_deref(),
        Type::Optional(inner) => declared_format(inner, defs),
        _ => None,
    }
}

/// A File or Directory value of a file that a task made, with the format that its type
/// declares.
fn entry(file: &OutputFile, format: Option<&str>) -> Json {
    let class = if file.directory { "Directory" } else { "File" };
    let basename = file
        .path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let mut value = json!({"class": class, "location": file.location, "basename": basename});
    if let (false, Some(size)) = (file.directory, file.size) {
        value["size"] = json!(size);
    }
    if let (false, Some(digest)) = (file.directory, &file.digest) {
        value["checksum"] = json!(digest);
    }
    if let (false, Some(format)) = (file.directory, format) {
        value["format"] = json!(format);
    }
    value
}

#[derive(Clone, Copy)]
enum ArrayMode {
    Input { each: bool },
    ValueFrom,
}

/// The arguments of an input value from its texts, after its prefix or joined, as CWL binds
/// a value with a prefix or an item separator.
fn bind(
    value: &Json,
    texts: Vec<String>,
    (prefix, separate, separator, mode): (Option<&str>, bool, Option<&str>, ArrayMode),
) -> Vec<String> {
    let prefixed = |text: String| match (prefix, separate) {
        (Some(prefix), true) => vec![prefix.to_owned(), text],
        (Some(prefix), false) => vec![format!("{prefix}{text}")],
        (None, _) => vec![text],
    };
    match (value, prefix, separator) {
        (_, None, None) => texts,
        (Json::Null | Json::Bool(false), _, _) => Vec::new(),
        (Json::Bool(true), Some(prefix), _) => vec![prefix.to_owned()],
        (Json::Array(items), Some(prefix), _) if items.is_empty() => match mode {
            ArrayMode::ValueFrom => vec![prefix.to_owned()],
            ArrayMode::Input { .. } => Vec::new(),
        },
        (Json::Array(items), None, _) if items.is_empty() => Vec::new(),
        (Json::Array(_), _, Some(separator)) => prefixed(texts.join(separator)),
        (Json::Array(_), Some(prefix), None)
            if matches!(mode, ArrayMode::Input { each: true }) && !separate =>
        {
            texts
                .into_iter()
                .map(|text| format!("{prefix}{text}"))
                .collect()
        }
        (Json::Array(_), Some(prefix), None) => {
            [prefix.to_owned()].into_iter().chain(texts).collect()
        }
        _ => texts.into_iter().flat_map(prefixed).collect(),
    }
}

/// The inputs of a task, and the paths in the working folder of the values it places there.
#[derive(Default)]
struct Staging {
    inputs: Vec<Input>,
    placed: HashMap<String, String>,
    /// The paths of Files and Directories without a location, by their JSON text.
    literals: HashMap<String, String>,
    /// The absolute paths in the working folder of what its entries placed, by location.
    entries: HashMap<String, String>,
    /// The working folder while an entry places files there.
    placing: Option<String>,
    /// How many numbered folders the staging folder has.
    folders: usize,
    /// The folders of the files of a WDL task, by where the files come from.
    places: Option<Places>,
    /// Why two different files cannot be staged at one path.
    clash: Option<String>,
}

impl Staging {
    /// The arguments of an input value, staging its files and folders below `folder`, or
    /// where the working folder holds them.
    fn texts(&mut self, value: &Json, folder: &str) -> Vec<String> {
        match value {
            Json::Null => Vec::new(),
            Json::Bool(flag) => vec![flag.to_string()],
            // Floats in positional form, as uwe's CWL driver writes them.
            Json::Number(number) => match number.as_f64().filter(|_| number.is_f64()) {
                Some(float) => vec![cwl_runtime::value::plain_float(float)],
                None => vec![number.to_string()],
            },
            Json::String(text) => vec![text.clone()],
            Json::Array(items) => (items.iter().enumerate())
                .flat_map(|(index, item)| self.texts(item, &format!("{folder}/{index}")))
                .collect(),
            Json::Object(_) => {
                let place =
                    (self.places.as_mut()).and_then(|places| crate::wdl::folder(places, value));
                match self.stage(value, place.as_deref().unwrap_or(folder)) {
                    Some(path) => vec![path],
                    None => vec![value.to_string()],
                }
            }
        }
    }

    /// The arguments of the value of code: a File or Directory with a `path` is at that place,
    /// as uwe's CWL driver binds it; other values as [`Staging::texts`].
    fn words(&mut self, given: &Json, value: &Json, folder: &str) -> Vec<String> {
        match (given, value) {
            (Json::Array(items), Json::Array(values)) => (items.iter().zip(values).enumerate())
                .flat_map(|(index, (item, value))| {
                    self.words(item, value, &format!("{folder}/{index}"))
                })
                .collect(),
            (Json::Object(object), _) if matches!(class(object), Some("File" | "Directory")) => {
                match object.get("path").and_then(Json::as_str) {
                    Some(path) => vec![path.to_owned()],
                    None => self.texts(value, folder),
                }
            }
            _ => self.texts(value, folder),
        }
    }

    /// Stages a File or Directory value and its secondary files in `folder`; its path there,
    /// or in the working folder when an entry placed it there.
    fn stage(&mut self, value: &Json, folder: &str) -> Option<String> {
        let class = value.get("class").and_then(Json::as_str)?;
        if !matches!(class, "File" | "Directory") {
            return None;
        }
        let location = value.get("location").and_then(Json::as_str);
        // Arguments name what an entry placed by its path in the container, as in CWL.
        if let Some(path) = location.and_then(|location| self.entries.get(location)) {
            return Some(path.clone());
        }
        if let Some(path) = self.path(value) {
            return Some(path.clone());
        }
        let path = format!(
            "{folder}/{}",
            basename(value).unwrap_or_else(|| "input".into())
        );
        self.put(value, &path, false);
        if location.is_none() {
            self.literals.insert(value.to_string(), path.clone());
        }
        for item in value
            .get("secondary_files")
            .and_then(Json::as_array)
            .into_iter()
            .flatten()
        {
            self.stage(item, folder);
        }
        Some(path)
    }

    /// Stages each File and Directory with a location of an input value in a numbered folder
    /// of its own below `folder`, as uwe's CWL driver stages a job.
    fn job(&mut self, value: &Json, folder: &str) {
        match value {
            Json::Array(items) => items.iter().for_each(|item| self.job(item, folder)),
            Json::Object(object) if matches!(class(object), Some("File" | "Directory")) => {
                if self.path(value).is_none() {
                    self.stage(value, &format!("{folder}/{}", self.folders));
                    self.folders += 1;
                }
            }
            Json::Object(object) => object.values().for_each(|item| self.job(item, folder)),
            _ => {}
        }
    }

    /// Where a File or Directory value is staged.
    fn path(&self, value: &Json) -> Option<&String> {
        match value.get("location").and_then(Json::as_str) {
            Some(location) => self.placed.get(location),
            None => self.literals.get(&value.to_string()),
        }
    }

    /// A value whose staged Files and Directories have their paths in the container.
    fn adjusted(&self, value: &Json, workdir: &str) -> Json {
        with_paths(value, &|item| {
            self.path(item).map(|path| absolute(path, workdir))
        })
    }

    /// Places the value of an entry of the working folder at `path`, else by basename.
    fn place(&mut self, value: &Json, path: Option<&str>, writable: bool, workdir: &str) {
        let at = |name: String| relative(&name, workdir);
        match value {
            Json::Null => {}
            Json::Array(items) if path.is_none() => {
                (items.iter()).for_each(|item| self.place(item, None, writable, workdir));
            }
            Json::Object(object) if object.contains_key("entry") => {
                let name = object.get("entryname").and_then(Json::as_str).or(path);
                let writable = writable || object.get("writable") == Some(&Json::Bool(true));
                self.place(&object["entry"], name, writable, workdir);
            }
            Json::Object(object) if matches!(class(object), Some("File" | "Directory")) => {
                let name = path.map(str::to_owned).or_else(|| basename(value));
                let Some(name) = name.and_then(at) else {
                    return;
                };
                self.placing = Some(workdir.to_owned());
                self.put(value, &name, writable);
                let folder = name.rsplit_once('/').map_or("", |(folder, _)| folder);
                for item in object
                    .get("secondary_files")
                    .and_then(Json::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let Some(beside) = basename(item).map(|base| join(folder, &base)) {
                        self.put(item, &beside, writable);
                    }
                }
                self.placing = None;
            }
            other => {
                // Other values are JSON text as Python writes it, as in uwe's CWL driver.
                let python = |value: &Json| {
                    let value =
                        cwl_runtime::Value::parse(&crate::cwl::to_cwl(value.clone()).to_string());
                    value.map_or_else(|_| other.to_string(), |value| value.to_python_json(true))
                };
                let text = match other {
                    Json::String(text) => text.clone(),
                    other => python(other),
                };
                if let Some(name) = path.map(str::to_owned).and_then(at) {
                    self.add(Input {
                        path: name,
                        content: Some(text),
                        writable: copy(writable),
                        ..Input::default()
                    });
                }
            }
        }
    }

    /// Adds a task input in place of one at the same destination, as the later entry of the
    /// working folder wins in uwe's CWL driver.
    fn add(&mut self, input: Input) {
        let known = self.inputs.iter().find(|known| known.path == input.path);
        let clash = known.and_then(|known| known.clash(&input));
        self.clash = self.clash.take().or(clash);
        self.inputs.retain(|known| known.path != input.path);
        self.inputs.push(input);
    }

    /// Stages a File or Directory at `path`; a Directory without a location is made, with its
    /// listing in it.
    fn put(&mut self, value: &Json, path: &str, writable: bool) {
        let directory = value.get("class").and_then(Json::as_str) == Some("Directory");
        let location = value.get("location").and_then(Json::as_str);
        let source = match location {
            Some(text) => cwl_parser::iri::file_path(text)
                .map_or(text.to_owned(), |path| path.to_string_lossy().into_owned()),
            None => String::new(),
        };
        let content = (value.get("contents").and_then(Json::as_str)).filter(|_| location.is_none());
        self.add(Input {
            path: path.to_owned(),
            source,
            directory,
            content: content.map(str::to_owned),
            writable: copy(writable),
            ..Input::default()
        });
        if let Some(location) = location {
            self.placed.insert(location.to_owned(), path.to_owned());
            if let Some(workdir) = &self.placing {
                self.entries
                    .insert(location.to_owned(), absolute(path, workdir));
            }
        }
        if directory && location.is_none() {
            let listing = value.get("listing").and_then(Json::as_array);
            for item in listing.into_iter().flatten() {
                if let Some(name) = basename(item) {
                    self.put(item, &join(path, &name), writable);
                }
                let beside = item.get("secondary_files").and_then(Json::as_array);
                for secondary in beside.into_iter().flatten() {
                    if let Some(name) = basename(secondary) {
                        self.put(secondary, &join(path, &name), writable);
                    }
                }
            }
        }
    }
}

fn class(object: &Map<String, Json>) -> Option<&str> {
    object.get("class").and_then(Json::as_str)
}

/// The basename of a File or Directory, else the last part of its location, decoded.
pub(crate) fn basename(value: &Json) -> Option<String> {
    if let Some(name) = value.get("basename").and_then(Json::as_str) {
        return Some(name.to_owned());
    }
    let location = value.get("location").and_then(Json::as_str)?;
    let path = cwl_parser::iri::file_path(location).map(|path| path.to_string_lossy().into_owned());
    let path = path.unwrap_or_else(|| location.to_owned());
    Some(workflow_graph::files::basename(&path))
}

fn join(folder: &str, name: &str) -> String {
    match folder.is_empty() {
        true => name.to_owned(),
        false => format!("{folder}/{name}"),
    }
}

/// A value whose Files and Directories have the `path`, `dirname` and `basename` that
/// `path_of` gives them, as uwe's CWL driver adjusts them.
fn with_paths(value: &Json, path_of: &dyn Fn(&Json) -> Option<String>) -> Json {
    match value {
        Json::Array(items) => {
            Json::Array(items.iter().map(|item| with_paths(item, path_of)).collect())
        }
        Json::Object(object) => {
            let path = path_of(value);
            let mut object: Map<String, Json> = (object.iter())
                .map(|(key, item)| (key.clone(), with_paths(item, path_of)))
                .collect();
            if let Some(path) = path {
                let (folder, name) = path.rsplit_once('/').unwrap_or(("", &path));
                object.insert("dirname".into(), json!(folder));
                object.insert("basename".into(), json!(name));
                object.insert("path".into(), json!(path));
            }
            Json::Object(object)
        }
        other => other.clone(),
    }
}

/// An absolute path with its `.` and `..` parts resolved, or none when it climbs above the
/// root.
fn normalized(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(parts.pop()?),
            part => parts.push(part),
        }
    }
    Some(format!("/{}", parts.join("/")))
}

/// A path in the container, from the working folder when it is relative.
fn absolute(path: &str, workdir: &str) -> String {
    match path.starts_with('/') {
        true => path.to_owned(),
        false => join(workdir, path),
    }
}

fn copy(writable: bool) -> Writable {
    match writable {
        true => Writable::Copy,
        false => Writable::No,
    }
}

/// A path of the working folder relative to it, also when it names the folder, or none when
/// it leaves the folder.
fn relative(path: &str, workdir: &str) -> Option<String> {
    let inner = format!("{}/", workdir.trim_end_matches('/'));
    let path = path.strip_prefix(&inner).unwrap_or(path);
    let path = path.strip_prefix("./").unwrap_or(path);
    inside(path).then(|| path.to_owned())
}

/// The name that a stream or an entry names: text, or the string value of a task input.
fn name(named: &Option<FileName>, bound: &Map<String, Json>) -> Option<String> {
    match named.as_ref()? {
        FileName::Text(text) => Some(text.clone()),
        FileName::Input { input } => match bound.get(input) {
            Some(Json::String(text)) if !text.is_empty() => Some(text.clone()),
            _ => None,
        },
    }
}

/// Resolves an explicit or dynamic stream filename, rejecting empty or non-string values.
fn stream_declared(
    label: &str,
    named: &Option<FileName>,
    bound: &Map<String, Json>,
) -> Result<Option<String>, String> {
    match named.as_ref() {
        None => Ok(None),
        Some(FileName::Text(text)) => Ok(Some(text.clone())),
        Some(FileName::Input { input }) => match bound.get(input) {
            None | Some(Json::Null) => Ok(None),
            Some(Json::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(format!("{label} input {input} must be a string")),
        },
    }
}

/// The patterns of a glob capture, also from the value of a task input, relative to the
/// working folder, which a pattern may name, as in CWL.
fn patterns(rule: &CaptureRule, bound: &Map<String, Json>, workdir: &str) -> Vec<String> {
    let texts = match rule {
        CaptureRule::Glob(pattern) => vec![pattern.clone()],
        CaptureRule::Patterns(input) => match bound.get(input) {
            Some(Json::String(text)) => vec![text.clone()],
            Some(Json::Array(items)) => (items.iter())
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    let inner = format!("{}/", workdir.trim_end_matches('/'));
    (texts.into_iter())
        .filter(|text| !text.is_empty())
        .map(|text| match text.strip_prefix(&inner) {
            Some(rest) => rest.to_owned(),
            None => text.strip_prefix("./").map_or(text.clone(), str::to_owned),
        })
        .collect()
}

/// The secondary files that the File type of an output asks for, also inside an optional, an
/// array or a union.
fn secondaries(r#type: &Type, defs: &[TypeDef]) -> Vec<wir::SecondaryFile> {
    match resolve(r#type, defs) {
        Some(Type::File(file)) => file.secondary_files.clone(),
        Some(Type::Optional(inner)) => secondaries(inner, defs),
        Some(Type::Array(array)) => secondaries(&array.items, defs),
        Some(Type::Union(members)) => {
            let branches: Vec<Vec<wir::SecondaryFile>> = members
                .iter()
                .filter(|member| has_file(member, defs))
                .map(|member| secondaries(member, defs))
                .collect();
            let mut found: Vec<wir::SecondaryFile> = Vec::new();
            for item in branches.iter().flatten() {
                if !found.iter().any(|known| known.pattern == item.pattern) {
                    // A union value matches one file branch, so require only patterns every branch requires.
                    let required = branches.iter().all(|branch| {
                        branch
                            .iter()
                            .any(|other| other.pattern == item.pattern && other.required)
                    });
                    found.push(wir::SecondaryFile {
                        pattern: item.pattern.clone(),
                        required,
                    });
                }
            }
            found
        }
        _ => Vec::new(),
    }
}

/// Whether a type can hold a File, resolving named aliases.
fn has_file(r#type: &Type, defs: &[TypeDef]) -> bool {
    match resolve(r#type, defs) {
        Some(Type::File(_)) => true,
        Some(Type::Optional(inner)) => has_file(inner, defs),
        Some(Type::Array(array)) => has_file(&array.items, defs),
        Some(Type::Union(members)) => members.iter().any(|member| has_file(member, defs)),
        _ => false,
    }
}

/// Adds to each File of an output the secondary files that its type asks for, from the files
/// beside it that the task made; a required one that is missing fails the output.
fn attach(
    value: &mut Json,
    r#type: &Type,
    outcome: &Outcome,
    defs: &[TypeDef],
) -> Result<(), String> {
    match (value, resolve(r#type, defs)) {
        (Json::Array(items), Some(Type::Array(array))) => {
            (items.iter_mut()).try_for_each(|item| attach(item, &array.items, outcome, defs))
        }
        (value, Some(Type::Optional(inner))) => attach(value, inner, outcome, defs),
        (Json::Object(file), Some(r#type @ (Type::File(_) | Type::Union(_))))
            if file.get("class").and_then(Json::as_str) == Some("File") =>
        {
            let wanted = secondaries(r#type, defs);
            let location = file.get("location").and_then(Json::as_str);
            let made = (outcome.files.iter()).find(|item| Some(item.location.as_str()) == location);
            let Some(primary) = made.filter(|_| !wanted.is_empty()) else {
                return Ok(());
            };
            let mut found = Vec::new();
            for item in &wanted {
                let name = wir::secondary_name(&primary.path, &item.pattern);
                match outcome.files.iter().find(|file| file.path == name) {
                    Some(file) => found.push(entry(file, None)),
                    None if item.required => {
                        return Err(format!("the secondary file {name} is missing"));
                    }
                    None => {}
                }
            }
            file.insert("secondary_files".into(), Json::Array(found));
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Whether a type is a Directory, also inside an optional or an array.
fn directories(r#type: &Type, defs: &[TypeDef]) -> bool {
    match resolve(r#type, defs) {
        Some(Type::Directory) => true,
        Some(Type::Optional(inner)) => directories(inner, defs),
        Some(Type::Array(array)) => directories(&array.items, defs),
        _ => false,
    }
}

/// Renders a non-file parameter value into command words without filesystem staging.
fn plain_texts(value: &Json) -> Vec<String> {
    match value {
        Json::Null => Vec::new(),
        Json::Bool(flag) => vec![flag.to_string()],
        Json::Number(number) => match number.as_f64().filter(|_| number.is_f64()) {
            Some(float) => vec![cwl_runtime::value::plain_float(float)],
            None => vec![number.to_string()],
        },
        Json::String(text) => vec![text.clone()],
        Json::Array(items) => items.iter().flat_map(plain_texts).collect(),
        Json::Object(_) => vec![value.to_string()],
    }
}

/// Whether a pattern is relative and stays inside the working folder.
fn inside(pattern: &str) -> bool {
    wir::inside_workdir(pattern)
}

/// Resolves and normalizes the single physical filename for stdout and stderr across captures.
fn resolved_streams(
    spec: &wir::Task,
    bound: &Map<String, Json>,
) -> Result<(Option<String>, Option<String>), String> {
    let names = (
        stream_declared("stdout", &spec.stdout, bound)?,
        stream_declared("stderr", &spec.stderr, bound)?,
    );
    let resolve = |label: &str, rule: CaptureRule| -> Result<Option<String>, String> {
        let named = match rule {
            CaptureRule::Stderr => &names.1,
            _ => &names.0,
        };
        let captured = (spec.captures.iter()).find(|capture| capture.from == rule);
        let raw = (named.clone())
            .or_else(|| captured.map(|capture| stream_name(&names, &capture.output, &rule)));
        let Some(raw) = raw else {
            return Ok(None);
        };
        if !inside(&raw) {
            return Err(format!("{label} path {raw:?} leaves the working folder"));
        }
        let normalized = wir::normalize_relative(&raw);
        if normalized.is_empty() {
            return Err(format!("{label} path {raw:?} names no file"));
        }
        Ok(Some(normalized))
    };
    let stdout = resolve("stdout", CaptureRule::Stdout)?;
    let stderr = resolve("stderr", CaptureRule::Stderr)?;
    if let (Some(out), Some(err)) = (&stdout, &stderr)
        && out == err
    {
        return Err(format!(
            "stdout and stderr cannot write to the same file {out:?}"
        ));
    }
    Ok((stdout, stderr))
}

/// The file that a stream capture of an output reads: the one the task names, else one
/// named after the output.
fn stream_name(
    names: &(Option<String>, Option<String>),
    output: &str,
    rule: &CaptureRule,
) -> String {
    match (rule, &names.0, &names.1) {
        (CaptureRule::Stderr, _, Some(name)) => name.clone(),
        (CaptureRule::Stderr, _, None) => format!("{output}.stderr"),
        (_, Some(name), _) => name.clone(),
        _ => format!("{output}.stdout"),
    }
}

/// A word quoted for `/bin/sh` where it needs it, as uwe's CWL driver quotes.
fn quote(word: &str) -> String {
    cwl_runtime::binding::shell_quote(word)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn words_name_folder() {
        let folder = tempfile::tempdir().expect("a temporary directory");
        let root = folder.path().canonicalize().expect("a folder");
        let script = "printf '%s|' \"$0\" \"$@\"";
        for (command, shown) in [
            (["bash", "-c", script, "wdl", "in /@uwe@/a"], "wdl|in "),
            (["printf", "%s|", "wdl", "", "in /@uwe@/a"], "wdl||in "),
        ] {
            let words = super::resolved(command.map(str::to_owned).to_vec());
            let output = std::process::Command::new(&words[0])
                .args(&words[1..])
                .current_dir(&root)
                .output()
                .expect("bash runs");
            let expected = format!("{shown}{}/a|", root.display());
            assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
        }
    }

    #[test]
    fn binds_prefixed_values() {
        let words = |value: Json, binding| {
            let texts = Staging::default().texts(&value, "inputs/x");
            bind(&value, texts, binding)
        };
        let input = ArrayMode::Input { each: false };
        let each = ArrayMode::Input { each: true };
        let flag = (Some("-v"), true, None, input);
        assert_eq!(words(json!(true), flag), ["-v"]);
        assert!(words(json!(false), flag).is_empty(), "false gives nothing");
        assert!(words(Json::Null, flag).is_empty());
        assert_eq!(words(json!(3), (Some("-n"), false, None, input)), ["-n3"]);
        assert_eq!(words(json!(["a", "b"]), flag), ["-v", "a", "b"]);
        assert_eq!(
            words(json!(["a", "b"]), (Some("-I"), false, None, input)),
            ["-I", "a", "b"]
        );
        assert_eq!(
            words(json!(["a", "b"]), (Some("--in="), false, None, each)),
            ["--in=a", "--in=b"]
        );
        assert_eq!(
            words(json!([1, 2]), (Some("-l"), true, Some(","), input)),
            ["-l", "1,2"]
        );
        assert!(
            words(json!([]), flag).is_empty(),
            "an empty array gives nothing"
        );
        assert_eq!(
            words(json!([]), (Some("-f"), true, None, ArrayMode::ValueFrom)),
            ["-f"],
            "CWL valueFrom keeps prefix on empty array"
        );
        assert_eq!(
            words(
                json!([]),
                (Some("-f"), false, Some(","), ArrayMode::ValueFrom)
            ),
            ["-f"],
            "CWL valueFrom with separator still keeps prefix on empty array"
        );
        assert_eq!(words(json!(true), (None, true, None, input)), ["true"]);
    }

    #[test]
    fn enforces_task_guards() {
        let settings = JavaScriptSettings::default();
        let none = HashSet::new();
        let make_op = |spec: wir::Task, inputs: Vec<Port>, outputs: Vec<Port>| {
            let op = Op {
                path: "step".into(),
                kind: wir::Kind::Task(spec.clone()),
                inputs,
                outputs,
                after: Vec::new(),
                depends: None,
                handles: Vec::new(),
                effects: Vec::new(),
                attributes: Default::default(),
                origin: None,
                values: Default::default(),
            };
            (op, spec)
        };
        let file_port = |name: &str| Port {
            name: name.into(),
            r#type: Type::File(Default::default()),
            flow: Default::default(),
            default: None,
        };
        // Brace-escaped glob, newline, NUL argument and colliding streams fail before dispatch.
        for bad_glob in ["{a,/etc/passwd}", "{a,../secret}", "out\n/etc/passwd"] {
            let (op, spec) = make_op(
                wir::Task {
                    command: vec![Argument::Text("echo".into())],
                    captures: vec![wir::Capture {
                        output: "out".into(),
                        from: CaptureRule::Glob(bad_glob.into()),
                        load_contents: false,
                        optional: false,
                        arity: None,
                        listing: None,
                        code: None,
                        format: None,
                    }],
                    ..wir::Task::default()
                },
                Vec::new(),
                vec![file_port("out")],
            );
            assert!(
                build(
                    TaskId(1),
                    ("step", "step"),
                    (&op, &spec, &[]),
                    (&Map::new(), &none),
                    (&settings, true),
                    None
                )
                .is_err(),
                "{bad_glob}"
            );
        }
        let (op, spec) = make_op(
            wir::Task {
                command: vec![Argument::Text("a\0b".into())],
                ..wir::Task::default()
            },
            Vec::new(),
            Vec::new(),
        );
        assert!(
            build(
                TaskId(1),
                ("step", "step"),
                (&op, &spec, &[]),
                (&Map::new(), &none),
                (&settings, true),
                None
            )
            .is_err()
        );
        // Entrypoint replacement and parameter schema validation before dispatch.
        let (op, spec) = make_op(
            wir::Task {
                command: vec![Argument::Text("sort".into())],
                replaces_entrypoint: true,
                parameter_schema: Some(wir::ParameterSchema {
                    schema: json!({
                        "type": "object",
                        "properties": {"threads": {"type": "integer", "minimum": 1}},
                        "required": ["threads"]
                    }),
                    inputs: std::collections::BTreeMap::from([(
                        "threads".into(),
                        "threads".into(),
                    )]),
                    constants: std::collections::BTreeMap::new(),
                }),
                ..wir::Task::default()
            },
            vec![Port {
                name: "threads".into(),
                r#type: Type::Int,
                flow: Default::default(),
                default: None,
            }],
            Vec::new(),
        );
        let ok = build(
            TaskId(1),
            ("step", "step"),
            (&op, &spec, &[]),
            (&Map::from_iter([("threads".into(), json!(4))]), &none),
            (&settings, true),
            None,
        )
        .expect("valid threads");
        assert!(ok.replaces_entrypoint);
        let rejected = build(
            TaskId(2),
            ("step", "step"),
            (&op, &spec, &[]),
            (&Map::from_iter([("threads".into(), json!(0))]), &none),
            (&settings, true),
            None,
        )
        .expect_err("threads=0 violates minimum: 1");
        assert!(rejected.contains("invalid task parameters"), "{rejected}");
        // Two stdout captures without an explicit filename share one redirected file.
        let (op, spec) = make_op(
            wir::Task {
                command: vec![Argument::Text("echo".into()), Argument::Text("hi".into())],
                captures: vec![
                    wir::Capture {
                        output: "first".into(),
                        from: CaptureRule::Stdout,
                        load_contents: false,
                        optional: false,
                        arity: None,
                        listing: None,
                        code: None,
                        format: None,
                    },
                    wir::Capture {
                        output: "second".into(),
                        from: CaptureRule::Stdout,
                        load_contents: false,
                        optional: false,
                        arity: None,
                        listing: None,
                        code: None,
                        format: None,
                    },
                ],
                ..wir::Task::default()
            },
            Vec::new(),
            vec![file_port("first"), file_port("second")],
        );
        let built = build(
            TaskId(3),
            ("step", "step"),
            (&op, &spec, &[]),
            (&Map::new(), &none),
            (&settings, true),
            None,
        )
        .expect("builds");
        assert_eq!(built.outputs, ["first.stdout"]);
        let outcome = Outcome {
            files: vec![OutputFile {
                path: "first.stdout".into(),
                location: "/tmp/first.stdout".into(),
                directory: false,
                size: Some(3),
                digest: None,
            }],
            ..Outcome::default()
        };
        let ended = Ended {
            outcome: &outcome,
            files: None,
            bound: &Map::new(),
            inputs: &[],
            simulated: true,
            settings: &settings,
            access: &Access::default(),
        };
        let (values, empty) = capture(&spec, &op.outputs, ended, &[]).expect("captures both");
        assert!(empty.is_empty());
        assert_eq!(values["first"]["location"], "/tmp/first.stdout");
        assert_eq!(values["second"]["location"], "/tmp/first.stdout");

        // Normalized stream collision (`log` vs `./log`) and empty executable fail before dispatch.
        let (op, spec) = make_op(
            wir::Task {
                command: vec![Argument::Text("echo".into())],
                stdout: Some(FileName::Text("log".into())),
                stderr: Some(FileName::Text("./log".into())),
                ..wir::Task::default()
            },
            Vec::new(),
            Vec::new(),
        );
        assert!(
            build(
                TaskId(4),
                ("step", "step"),
                (&op, &spec, &[]),
                (&Map::new(), &none),
                (&settings, true),
                None
            )
            .is_err()
        );
        let (op, spec) = make_op(
            wir::Task {
                command: vec![Argument::Text(" ".into())],
                replaces_entrypoint: true,
                ..wir::Task::default()
            },
            Vec::new(),
            Vec::new(),
        );
        assert!(
            build(
                TaskId(5),
                ("step", "step"),
                (&op, &spec, &[]),
                (&Map::new(), &none),
                (&settings, true),
                None
            )
            .is_err()
        );

        // Empty dynamic stream name fails instead of falling back to capture-derived filename.
        let (op, spec) = make_op(
            wir::Task {
                command: vec![Argument::Text("echo".into())],
                stdout: Some(FileName::Input {
                    input: "out_name".into(),
                }),
                captures: vec![wir::Capture {
                    output: "out".into(),
                    from: CaptureRule::Stdout,
                    load_contents: false,
                    optional: false,
                    arity: None,
                    listing: None,
                    code: None,
                    format: None,
                }],
                ..wir::Task::default()
            },
            vec![Port {
                name: "out_name".into(),
                r#type: Type::String,
                flow: Default::default(),
                default: None,
            }],
            vec![file_port("out")],
        );
        assert!(
            build(
                TaskId(7),
                ("step", "step"),
                (&op, &spec, &[]),
                (&Map::from_iter([("out_name".into(), json!(""))]), &none),
                (&settings, true),
                None
            )
            .is_err(),
            "empty dynamic stdout filename must fail"
        );

        // Dynamic parameter presence: explicit null behind $ref passes, omitted key fails required.
        let (op, spec) = make_op(
            wir::Task {
                command: vec![Argument::Text("echo".into())],
                parameter_schema: Some(wir::ParameterSchema {
                    schema: json!({
                        "$defs": {"maybe_int": {"type": ["integer", "null"]}},
                        "type": "object",
                        "properties": {"seed": {"$ref": "#/$defs/maybe_int"}},
                        "required": ["seed"]
                    }),
                    inputs: std::collections::BTreeMap::from([("seed".into(), "seed".into())]),
                    constants: std::collections::BTreeMap::new(),
                }),
                ..wir::Task::default()
            },
            vec![Port {
                name: "seed".into(),
                r#type: Type::Optional(Box::new(Type::Int)),
                flow: Default::default(),
                default: None,
            }],
            Vec::new(),
        );
        let null_bound = Map::from_iter([("seed".into(), Json::Null)]);
        let omitted_seed = HashSet::from(["seed".to_owned()]);
        build(
            TaskId(8),
            ("step", "step"),
            (&op, &spec, &[]),
            (&null_bound, &none),
            (&settings, true),
            None,
        )
        .expect("explicit null passes required $ref nullable schema");
        assert!(
            build(
                TaskId(9),
                ("step", "step"),
                (&op, &spec, &[]),
                (&null_bound, &omitted_seed),
                (&settings, true),
                None
            )
            .is_err(),
            "omitted optional input must fail required even when nullable"
        );

        // Nested brace pattern matches in capture and explicit null constant passes schema check.
        let (op, spec) = make_op(
            wir::Task {
                command: vec![Argument::Text("echo".into())],
                parameter_schema: Some(wir::ParameterSchema {
                    schema: json!({
                        "type": "object",
                        "properties": {"seed": {"type": ["integer", "null"]}},
                        "required": ["seed"]
                    }),
                    inputs: std::collections::BTreeMap::new(),
                    constants: std::collections::BTreeMap::from([("seed".into(), Json::Null)]),
                }),
                captures: vec![wir::Capture {
                    output: "out".into(),
                    from: CaptureRule::Glob("{a,{b,c}}.txt".into()),
                    load_contents: false,
                    optional: false,
                    arity: None,
                    listing: None,
                    code: None,
                    format: None,
                }],
                ..wir::Task::default()
            },
            Vec::new(),
            vec![file_port("out")],
        );
        build(
            TaskId(6),
            ("step", "step"),
            (&op, &spec, &[]),
            (&Map::new(), &none),
            (&settings, true),
            None,
        )
        .expect("explicit null constant passes required nullable schema");

        let nested_outcome = Outcome {
            files: vec![OutputFile {
                path: "b.txt".into(),
                location: "/tmp/b.txt".into(),
                directory: false,
                size: Some(1),
                digest: None,
            }],
            ..Outcome::default()
        };
        let nested_ended = Ended {
            outcome: &nested_outcome,
            files: None,
            bound: &Map::new(),
            inputs: &[],
            simulated: true,
            settings: &settings,
            access: &Access::default(),
        };
        let (nested_values, _) =
            capture(&spec, &op.outputs, nested_ended, &[]).expect("matches nested brace");
        assert_eq!(nested_values["out"]["location"], "/tmp/b.txt");

        // Bulk `staging` skips declared parameter ports even when values are file-shaped objects.
        let (op, spec) = make_op(
            wir::Task {
                command: vec![Argument::Text("echo".into()), Argument::input("cfg")],
                staging: Some("/stage".into()),
                parameter_schema: Some(wir::ParameterSchema {
                    schema: json!({"type": "object", "properties": {"cfg": {"type": "object"}}}),
                    inputs: std::collections::BTreeMap::from([("cfg".into(), "cfg".into())]),
                    constants: std::collections::BTreeMap::new(),
                }),
                ..wir::Task::default()
            },
            vec![Port {
                name: "cfg".into(),
                r#type: Type::Map(wir::MapType {
                    key: wir::KeyType::String,
                    value: Box::new(Type::Dynamic),
                }),
                flow: Default::default(),
                default: None,
            }],
            Vec::new(),
        );
        let staged_task = build(
            TaskId(10),
            ("step", "step"),
            (&op, &spec, &[]),
            (
                &Map::from_iter([(
                    "cfg".into(),
                    json!({"class": "File", "location": "/etc/passwd"}),
                )]),
                &none,
            ),
            (&settings, true),
            None,
        )
        .expect("builds without staging param");
        assert!(
            staged_task.inputs.is_empty(),
            "bulk staging must skip parameter ports: {:?}",
            staged_task.inputs
        );

        // Named file type on a container task resolves through document definitions and stages.
        let defs = vec![TypeDef {
            name: "Reads".into(),
            r#type: Type::File(wir::FileType::default()),
        }];
        let (op, spec) = make_op(
            wir::Task {
                command: vec![Argument::Text("cat".into()), Argument::input("reads")],
                replaces_entrypoint: true,
                staging: Some("/stage".into()),
                ..wir::Task::default()
            },
            vec![Port {
                name: "reads".into(),
                r#type: Type::Named("Reads".into()),
                flow: Default::default(),
                default: None,
            }],
            Vec::new(),
        );
        let named_task = build(
            TaskId(11),
            ("step", "step"),
            (&op, &spec, &defs),
            (
                &Map::from_iter([(
                    "reads".into(),
                    json!({"class": "File", "location": "/data/a.fq", "basename": "a.fq"}),
                )]),
                &none,
            ),
            (&settings, true),
            None,
        )
        .expect("builds container task with named file type");
        assert_eq!(named_task.inputs.len(), 1, "{:?}", named_task.inputs);
        assert_eq!(named_task.command, ["cat", "/stage/0/a.fq"]);
    }

    #[test]
    fn places_working_files() {
        let mut staging = Staging::default();
        let genome = json!({"class": "File", "location": "/data/g.fa", "basename": "g.fa"});
        staging.place(&genome, None, true, "/var/spool/cwl");
        staging.place(&json!("x=1"), Some("conf/x.conf"), false, "/var/spool/cwl");
        let folder = json!({"class": "Directory", "basename": "d", "listing": [genome.clone()]});
        staging.place(&folder, Some("/var/spool/cwl/out"), false, "/var/spool/cwl");
        staging.place(&json!("no"), Some("../x"), false, "/var/spool/cwl");
        let paths: Vec<&str> = staging
            .inputs
            .iter()
            .map(|input| input.path.as_str())
            .collect();
        assert_eq!(paths, ["g.fa", "conf/x.conf", "out", "out/g.fa"]);
        assert_eq!(staging.inputs[0].writable, Writable::Copy);
        assert_eq!(staging.inputs[1].content.as_deref(), Some("x=1"));
        assert!(staging.inputs[2].directory && staging.inputs[2].source.is_empty());
        let words = staging.texts(&genome, "inputs/genome");
        let path = ["/var/spool/cwl/out/g.fa"];
        assert_eq!(
            words, path,
            "the last place of a file is its path in the container"
        );
    }

    #[test]
    fn reads_results_file() {
        let folder = tempfile::tempdir().unwrap();
        let written = folder.path().join("cwl.output.json");
        let object = json!({"made": {"class": "File", "path": "/w/a.txt"},
            "given": {"class": "File", "location": "in/b.txt"}, "count": 3,
            "child": {"class": "File", "path": "/w/in/d/sub/c.txt"}});
        std::fs::write(&written, object.to_string()).unwrap();
        let file = |path: &str, location: &str| OutputFile {
            path: path.into(),
            location: location.into(),
            directory: false,
            size: None,
            digest: None,
        };
        let outcome = Outcome {
            files: vec![
                file("a.txt", "/out/a.txt"),
                file("cwl.output.json", &written.to_string_lossy()),
            ],
            ..Outcome::default()
        };
        let rule = |output: &str, from| wir::Capture {
            output: output.into(),
            from,
            load_contents: false,
            optional: false,
            arity: None,
            listing: None,
            code: None,
            format: None,
        };
        let spec = wir::Task {
            workdir: Some("/w".into()),
            results: Some("cwl.output.json".into()),
            captures: vec![
                rule("made", CaptureRule::Glob("none".into())),
                rule("given", CaptureRule::Results),
                rule("count", CaptureRule::Results),
                rule("child", CaptureRule::Results),
            ],
            ..wir::Task::default()
        };
        let port = |name: &str, r#type: Type| Port {
            name: name.into(),
            r#type,
            flow: wir::Flow::Value,
            default: None,
        };
        let text = Type::File(wir::FileType::default());
        let ports = [
            port("made", text.clone()),
            port("given", text.clone()),
            port("count", Type::Int),
            port("child", text),
        ];
        let staged = |path: &str, source: &str, directory| Input {
            path: path.into(),
            source: source.into(),
            directory,
            ..Input::default()
        };
        let inputs = [
            staged("in/b.txt", "/data/b.txt", false),
            staged("in/d", "/data/d", true),
            staged("in/d/sub", "/other/sub", true),
        ];
        let ended = Ended {
            outcome: &outcome,
            files: None,
            bound: &Map::new(),
            inputs: &inputs,
            simulated: false,
            settings: &JavaScriptSettings::default(),
            access: &Access::default(),
        };
        let (values, _) = capture(&spec, &ports, ended, &[]).unwrap();
        assert_eq!(
            values["made"]["location"], "/out/a.txt",
            "the file the task made"
        );
        assert_eq!(
            values["given"]["location"], "/data/b.txt",
            "the staged input"
        );
        assert_eq!(values["given"]["basename"], "b.txt");
        assert_eq!(values["count"], 3);
        let child = &values["child"]["location"];
        assert_eq!(child, "/other/sub/c.txt", "below the deepest staged folder");
    }

    #[test]
    fn refuses_escaping_results() {
        let folder = tempfile::tempdir().unwrap();
        let written = folder.path().join("cwl.output.json");
        let leak = json!({"class": "File", "path": "/var/lib/cwl/inputs/0/d/../private.txt"});
        std::fs::write(&written, json!({"leak": leak}).to_string()).unwrap();
        let outcome = Outcome {
            files: vec![OutputFile {
                path: "cwl.output.json".into(),
                location: written.to_string_lossy().into_owned(),
                directory: false,
                size: None,
                digest: None,
            }],
            ..Outcome::default()
        };
        let rule = wir::Capture {
            output: "leak".into(),
            from: CaptureRule::Results,
            load_contents: false,
            optional: false,
            arity: None,
            listing: None,
            code: None,
            format: None,
        };
        let spec = wir::Task {
            workdir: Some("/w".into()),
            results: Some("cwl.output.json".into()),
            captures: vec![rule],
            ..wir::Task::default()
        };
        let ports = [Port {
            name: "leak".into(),
            r#type: Type::File(wir::FileType::default()),
            flow: wir::Flow::Value,
            default: None,
        }];
        let inputs = [Input {
            path: "/var/lib/cwl/inputs/0/d".into(),
            source: "/data/d".into(),
            directory: true,
            ..Input::default()
        }];
        let (bound, settings) = (Map::new(), JavaScriptSettings::default());
        let ended = Ended {
            outcome: &outcome,
            files: None,
            bound: &bound,
            inputs: &inputs,
            simulated: false,
            settings: &settings,
            access: &Access::default(),
        };
        let error = capture(&spec, &ports, ended, &[]).unwrap_err();
        assert!(
            error.contains("did not make"),
            "no file beside the staged folder: {error}"
        );
    }

    #[test]
    fn maps_working_folder() {
        let folder = tempfile::tempdir().unwrap();
        let written = folder.path().join("cwl.output.json");
        let object = json!({"out": {"class": "Directory", "path": "."}});
        std::fs::write(&written, object.to_string()).unwrap();
        let outcome = Outcome {
            files: vec![OutputFile {
                path: "cwl.output.json".into(),
                location: written.to_string_lossy().into_owned(),
                directory: false,
                size: None,
                digest: None,
            }],
            ..Outcome::default()
        };
        let rule = wir::Capture {
            output: "out".into(),
            from: CaptureRule::Results,
            load_contents: false,
            optional: false,
            arity: None,
            listing: None,
            code: None,
            format: None,
        };
        let spec = wir::Task {
            workdir: Some("/var/spool/cwl".into()),
            results: Some("cwl.output.json".into()),
            captures: vec![rule],
            ..wir::Task::default()
        };
        let ports = [Port {
            name: "out".into(),
            r#type: Type::Directory,
            flow: wir::Flow::Value,
            default: None,
        }];
        let (bound, settings) = (Map::new(), JavaScriptSettings::default());
        let ended = Ended {
            outcome: &outcome,
            files: None,
            bound: &bound,
            inputs: &[],
            simulated: false,
            settings: &settings,
            access: &Access::default(),
        };
        let (values, _) = capture(&spec, &ports, ended, &[]).unwrap();
        let out = &values["out"];
        assert_eq!(
            out["location"],
            folder.path().to_string_lossy().as_ref(),
            "{out}"
        );
        assert_eq!(out["basename"], ".", "as uwe's CWL driver names it");
    }

    #[test]
    fn lists_result_folders() {
        let folder = tempfile::tempdir().unwrap();
        let made = folder.path().join("d");
        std::fs::create_dir_all(made.join("e")).unwrap();
        std::fs::write(made.join("e/f.txt"), "f").unwrap();
        let written = folder.path().join("cwl.output.json");
        let object = json!({"dir": {"class": "Directory", "path": "/w/d"}});
        std::fs::write(&written, object.to_string()).unwrap();
        let file = |path: &str, location: &std::path::Path, directory| OutputFile {
            path: path.into(),
            location: location.to_string_lossy().into_owned(),
            directory,
            size: None,
            digest: None,
        };
        let outcome = Outcome {
            files: vec![
                file("d/", &made, true),
                file("cwl.output.json", &written, false),
            ],
            ..Outcome::default()
        };
        let rule = wir::Capture {
            output: "dir".into(),
            from: CaptureRule::Results,
            load_contents: false,
            optional: false,
            arity: None,
            listing: Some(wir::Listing::Deep),
            code: None,
            format: None,
        };
        let spec = wir::Task {
            workdir: Some("/w".into()),
            results: Some("cwl.output.json".into()),
            captures: vec![rule],
            ..wir::Task::default()
        };
        let ports = [Port {
            name: "dir".into(),
            r#type: Type::Directory,
            flow: wir::Flow::Value,
            default: None,
        }];
        let (bound, settings) = (Map::new(), JavaScriptSettings::default());
        let ended = Ended {
            outcome: &outcome,
            files: None,
            bound: &bound,
            inputs: &[],
            simulated: false,
            settings: &settings,
            access: &Access::default(),
        };
        let (values, _) = capture(&spec, &ports, ended, &[]).unwrap();
        let inner = &values["dir"]["listing"][0];
        assert_eq!(
            inner["basename"], "e",
            "the listing of the results: {values:?}"
        );
        assert_eq!(inner["listing"][0]["basename"], "f.txt", "a deep listing");
    }

    /// The format that `code` gives the File `a.txt` that a task made with `content`.
    fn formatted_file(code: &str, content: &str) -> Json {
        let folder = tempfile::tempdir().unwrap();
        let made = folder.path().join("a.txt");
        std::fs::write(&made, content).unwrap();
        let outcome = Outcome {
            files: vec![OutputFile {
                path: "a.txt".into(),
                location: made.to_string_lossy().into_owned(),
                directory: false,
                size: None,
                digest: Some("sha256:0000".into()),
            }],
            exit_code: 3,
            ..Outcome::default()
        };
        let rule = wir::Capture {
            output: "text".into(),
            from: CaptureRule::Glob("a.txt".into()),
            load_contents: false,
            optional: false,
            arity: None,
            listing: None,
            code: None,
            format: Some(code.into()),
        };
        let spec = wir::Task {
            captures: vec![rule],
            success_codes: vec![3],
            ..wir::Task::default()
        };
        let ports = [Port {
            name: "text".into(),
            r#type: Type::File(wir::FileType::default()),
            flow: wir::Flow::Value,
            default: None,
        }];
        let (bound, settings) = (Map::new(), JavaScriptSettings::default());
        let ended = Ended {
            outcome: &outcome,
            files: None,
            bound: &bound,
            inputs: &[],
            simulated: false,
            settings: &settings,
            access: &Access::default(),
        };
        let (values, _) = capture(&spec, &ports, ended, &[]).unwrap();
        values["text"]["format"].clone()
    }

    #[test]
    fn simulated_exits_pass() {
        let spec = wir::Task {
            success_codes: vec![3],
            ..wir::Task::default()
        };
        let (outcome, settings) = (Outcome::default(), JavaScriptSettings::default());
        for simulated in [true, false] {
            let ended = Ended {
                outcome: &outcome,
                files: None,
                bound: &Map::new(),
                inputs: &[],
                simulated,
                settings: &settings,
                access: &Access::default(),
            };
            assert_eq!(capture(&spec, &[], ended, &[]).is_ok(), simulated);
        }
    }

    #[test]
    fn formats_see_exits() {
        let format = formatted_file("http://edam/code_$(runtime.exitCode)", "a\n");
        assert_eq!(
            format, "http://edam/code_3",
            "format code sees the exit code"
        );
    }

    #[test]
    fn formats_see_checksums() {
        let format = formatted_file("$(self.checksum)", "hello\n");
        let sha1 = "sha1$f572d396fae9206628714fb2ce00f72e94f2258f";
        assert_eq!(
            format, sha1,
            "format code sees the checksum of uwe's CWL driver"
        );
    }

    #[test]
    fn formats_read_files() {
        let op: Op = serde_json::from_value(json!({
            "path": "sort",
            "kind": {"task": {}},
            "inputs": [{"name": "kind", "type": "string"}],
            "outputs": [{"name": "sorted", "type": {"file": {}}}]
        }))
        .unwrap();
        let rule = wir::Capture {
            output: "sorted".into(),
            from: CaptureRule::Glob("a.txt".into()),
            load_contents: false,
            optional: false,
            arity: None,
            listing: None,
            code: None,
            format: Some("$(inputs.kind)".into()),
        };
        let spec = wir::Task {
            command: vec![Argument::Text("sort".into())],
            captures: vec![rule],
            ..wir::Task::default()
        };
        let bound = Map::from_iter([("kind".to_owned(), json!("http://edam/format_1"))]);
        let settings = JavaScriptSettings::default();
        let task = build(
            TaskId(1),
            ("sort", "sort"),
            (&op, &spec, &[]),
            (&bound, &HashSet::new()),
            (&settings, false),
            None,
        );
        assert_eq!(
            task.unwrap().outputs,
            ["a.txt"],
            "a format takes no other files"
        );
        let folder = tempfile::tempdir().unwrap();
        let made = folder.path().join("a.txt");
        std::fs::write(&made, "a\n").unwrap();
        let outcome = Outcome {
            files: vec![OutputFile {
                path: "a.txt".into(),
                location: made.to_string_lossy().into_owned(),
                directory: false,
                size: None,
                digest: None,
            }],
            ..Outcome::default()
        };
        let ended = Ended {
            outcome: &outcome,
            files: None,
            bound: &bound,
            inputs: &[],
            simulated: false,
            settings: &settings,
            access: &Access::default(),
        };
        let (values, _) = capture(&spec, &op.outputs, ended, &[]).unwrap();
        assert_eq!(values["sorted"]["format"], "http://edam/format_1");
    }

    #[test]
    fn codes_see_checksums() {
        let folder = tempfile::tempdir().unwrap();
        let made = folder.path().join("a.txt");
        std::fs::write(&made, "hello\n").unwrap();
        let outcome = Outcome {
            files: vec![OutputFile {
                path: "a.txt".into(),
                location: made.to_string_lossy().into_owned(),
                directory: false,
                size: Some(6),
                digest: Some("sha256:0000".into()),
            }],
            ..Outcome::default()
        };
        let rule = wir::Capture {
            output: "sum".into(),
            from: CaptureRule::Glob("a.txt".into()),
            load_contents: false,
            optional: false,
            arity: None,
            listing: None,
            code: Some("$(self[0].checksum)".into()),
            format: None,
        };
        let spec = wir::Task {
            captures: vec![rule],
            ..wir::Task::default()
        };
        let ports = [Port {
            name: "sum".into(),
            r#type: Type::String,
            flow: wir::Flow::Value,
            default: None,
        }];
        let (bound, settings) = (Map::new(), JavaScriptSettings::default());
        let ended = Ended {
            outcome: &outcome,
            files: None,
            bound: &bound,
            inputs: &[],
            simulated: false,
            settings: &settings,
            access: &Access::default(),
        };
        let (values, _) = capture(&spec, &ports, ended, &[]).unwrap();
        let sha1 = "sha1$f572d396fae9206628714fb2ce00f72e94f2258f";
        assert_eq!(values["sum"], sha1, "the checksum of uwe's CWL driver");
    }

    #[test]
    fn codes_see_placements() {
        let rule = wir::Capture {
            output: "where".into(),
            from: CaptureRule::Empty,
            load_contents: false,
            optional: false,
            arity: None,
            listing: None,
            code: Some("$(inputs.file.path)".into()),
            format: None,
        };
        let spec = wir::Task {
            workdir: Some("/w".into()),
            captures: vec![rule],
            ..wir::Task::default()
        };
        let ports = [Port {
            name: "where".into(),
            r#type: Type::String,
            flow: wir::Flow::Value,
            default: None,
        }];
        let staged = |path: &str| Input {
            path: path.into(),
            source: "/data/a.txt".into(),
            ..Input::default()
        };
        let inputs = [staged("/var/lib/cwl/inputs/0/a.txt"), staged("a.txt")];
        let file = json!({"class": "File", "location": "/data/a.txt"});
        let bound = Map::from_iter([("file".to_owned(), file)]);
        let (outcome, settings) = (Outcome::default(), JavaScriptSettings::default());
        let ended = Ended {
            outcome: &outcome,
            files: None,
            bound: &bound,
            inputs: &inputs,
            simulated: false,
            settings: &settings,
            access: &Access::default(),
        };
        let (values, _) = capture(&spec, &ports, ended, &[]).unwrap();
        assert_eq!(
            values["where"], "/w/a.txt",
            "the place of the working folder entry"
        );
    }

    #[test]
    fn simulations_take_first() {
        let file = |path: &str| OutputFile {
            path: path.into(),
            location: format!("/out/{path}"),
            directory: false,
            size: None,
            digest: None,
        };
        let outcome = Outcome {
            files: vec![file("r.fastq"), file("r_1.fastq")],
            ..Outcome::default()
        };
        let rule = wir::Capture {
            output: "reads".into(),
            from: CaptureRule::Glob("r*.fastq".into()),
            load_contents: false,
            optional: false,
            arity: None,
            listing: None,
            code: None,
            format: None,
        };
        let spec = wir::Task {
            captures: vec![rule],
            ..wir::Task::default()
        };
        let ports = [Port {
            name: "reads".into(),
            r#type: Type::File(wir::FileType::default()),
            flow: wir::Flow::Value,
            default: None,
        }];
        let (settings, access, bound) =
            (JavaScriptSettings::default(), Access::default(), Map::new());
        let ended = |simulated| Ended {
            outcome: &outcome,
            files: None,
            bound: &bound,
            inputs: &[],
            simulated,
            settings: &settings,
            access: &access,
        };
        let (values, _) = capture(&spec, &ports, ended(true), &[]).unwrap();
        assert_eq!(
            values["reads"]["basename"], "r.fastq",
            "the first made-up file"
        );
        let error = capture(&spec, &ports, ended(false), &[]).unwrap_err();
        assert!(error.contains("2 files matched one value"), "{error}");
    }

    #[test]
    fn binds_code_flags() {
        let op: Op = serde_json::from_value(json!({
            "path": "echo",
            "kind": {"task": {}},
            "inputs": [{"name": "flag", "type": "bool"}]
        }))
        .unwrap();
        let flag = |prefix: Option<&str>| Argument::Code {
            code: "$(inputs.flag)".into(),
            this: None,
            prefix: prefix.map(str::to_owned),
            separate: true,
            separator: None,
            quote: true,
        };
        let spec = wir::Task {
            command: vec![Argument::Text("echo".into()), flag(None), flag(Some("-v"))],
            ..wir::Task::default()
        };
        let settings = JavaScriptSettings::default();
        let command = |value: bool| {
            let bound = Map::from_iter([("flag".to_owned(), json!(value))]);
            let task = build(
                TaskId(1),
                ("echo", "echo"),
                (&op, &spec, &[]),
                (&bound, &HashSet::new()),
                (&settings, false),
                None,
            );
            task.unwrap().command
        };
        assert_eq!(
            command(true),
            ["echo", "-v"],
            "a bool is no word of its own"
        );
        assert_eq!(command(false), ["echo"]);
    }

    #[test]
    fn replaces_repeated_places() {
        let mut staging = Staging::default();
        staging.place(&json!("a=1"), Some("config.txt"), false, "/var/spool/cwl");
        staging.place(&json!("a=2"), Some("config.txt"), false, "/var/spool/cwl");
        assert_eq!(staging.inputs.len(), 1, "one input per destination");
        assert_eq!(
            staging.inputs[0].content.as_deref(),
            Some("a=2"),
            "the later wins"
        );
    }

    #[test]
    fn binds_staged_literals() {
        let op: Op = serde_json::from_value(json!({
            "path": "cat",
            "kind": {"task": {}},
            "inputs": [{"name": "file", "type": {"file": {}}}]
        }))
        .unwrap();
        let spec = wir::Task {
            command: vec![
                Argument::Text("cat".into()),
                Argument::Code {
                    code: "$(inputs.file)".into(),
                    this: None,
                    prefix: None,
                    separate: true,
                    separator: None,
                    quote: true,
                },
            ],
            staging: Some("/var/lib/cwl/inputs".into()),
            ..wir::Task::default()
        };
        let literal = json!({"class": "File", "basename": "a.txt", "contents": "x"});
        let bound = Map::from_iter([("file".to_owned(), literal)]);
        let settings = JavaScriptSettings::default();
        let task = build(
            TaskId(1),
            ("cat", "cat"),
            (&op, &spec, &[]),
            (&bound, &HashSet::new()),
            (&settings, false),
            None,
        );
        let task = task.unwrap();
        assert_eq!(task.command, ["cat", "/var/lib/cwl/inputs/0/a.txt"]);
        assert_eq!(task.inputs.len(), 1, "the literal is staged once");
    }

    #[test]
    fn attaches_secondary_files() {
        let made = |path: &str| OutputFile {
            path: path.into(),
            location: format!("/out/{path}"),
            directory: false,
            size: None,
            digest: None,
        };
        let outcome = Outcome {
            files: vec![made("a.bam"), made("a.bam.bai")],
            ..Outcome::default()
        };
        let wanted: Type = serde_json::from_value(json!({"file": {"secondary_files": [
            {"pattern": ".bai"}, {"pattern": "^.txt", "required": false}
        ]}}))
        .unwrap();
        let mut value = json!({"class": "File", "location": "/out/a.bam", "basename": "a.bam"});
        attach(&mut value, &wanted, &outcome, &[]).unwrap();
        assert_eq!(value["secondary_files"][0]["basename"], "a.bam.bai");
        assert_eq!(value["secondary_files"].as_array().unwrap().len(), 1);
        let required: Type =
            serde_json::from_value(json!({"file": {"secondary_files": [{"pattern": ".csi"}]}}))
                .unwrap();
        let missing = attach(&mut value, &required, &outcome, &[]).unwrap_err();
        assert!(missing.contains("a.bam.csi"), "{missing}");
    }

    #[test]
    fn makes_stream_parents() {
        let settings = JavaScriptSettings::default();
        let none = HashSet::new();
        let file_port = |name: &str| Port {
            name: name.to_owned(),
            r#type: Type::File(wir::FileType::default()),
            flow: Default::default(),
            default: None,
        };
        let capture_rule = |output: &str, from: CaptureRule| wir::Capture {
            output: output.to_owned(),
            from,
            load_contents: false,
            optional: false,
            arity: None,
            listing: None,
            code: None,
            format: None,
        };
        let nested_task = wir::Task {
            command: vec![Argument::Raw {
                raw: "printf ok; printf oops >&2".into(),
            }],
            shell: true,
            stdout: Some(FileName::Text("results/out.txt".into())),
            stderr: Some(FileName::Text("logs/sub/err.txt".into())),
            captures: vec![
                capture_rule("out_file", CaptureRule::Stdout),
                capture_rule("err_file", CaptureRule::Stderr),
            ],
            ..wir::Task::default()
        };
        let nested_op = Op {
            path: "step".into(),
            kind: wir::Kind::Task(nested_task.clone()),
            inputs: Vec::new(),
            outputs: vec![file_port("out_file"), file_port("err_file")],
            after: Vec::new(),
            depends: None,
            handles: Vec::new(),
            effects: Vec::new(),
            attributes: Default::default(),
            origin: None,
            values: Default::default(),
        };
        let built = build(
            TaskId(1),
            ("step", "step"),
            (&nested_op, &nested_task, &[]),
            (&Map::new(), &none),
            (&settings, false),
            None,
        )
        .expect("builds nested stream task");
        let script = built.script.as_deref().expect("shell script");
        assert!(
            script.starts_with(
                "mkdir -p -- results logs/sub || exit 1\nexec > results/out.txt 2> logs/sub/err.txt\n"
            ),
            "unexpected script: {script}"
        );
        #[cfg(unix)]
        {
            let folder = tempfile::tempdir().expect("tempdir");
            let status = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .current_dir(folder.path())
                .status()
                .expect("runs shell script");
            assert!(status.success(), "script failed: {status}");
            assert_eq!(
                std::fs::read_to_string(folder.path().join("results/out.txt")).unwrap(),
                "ok"
            );
            assert_eq!(
                std::fs::read_to_string(folder.path().join("logs/sub/err.txt")).unwrap(),
                "oops"
            );
        }

        let flat_task = wir::Task {
            command: vec![Argument::Text("echo".into()), Argument::Text("hi".into())],
            stdout: Some(FileName::Text("out.txt".into())),
            captures: vec![capture_rule("out_file", CaptureRule::Stdout)],
            ..wir::Task::default()
        };
        let flat_op = Op {
            path: "flat".into(),
            kind: wir::Kind::Task(flat_task.clone()),
            inputs: Vec::new(),
            outputs: vec![file_port("out_file")],
            after: Vec::new(),
            depends: None,
            handles: Vec::new(),
            effects: Vec::new(),
            attributes: Default::default(),
            origin: None,
            values: Default::default(),
        };
        let flat_built = build(
            TaskId(2),
            ("flat", "flat"),
            (&flat_op, &flat_task, &[]),
            (&Map::new(), &none),
            (&settings, false),
            None,
        )
        .expect("builds flat stream task");
        let flat_script = flat_built.script.as_deref().expect("flat shell script");
        assert!(
            !flat_script.contains("mkdir -p"),
            "flat stream should not emit mkdir: {flat_script}"
        );
    }

    #[test]
    fn keeps_union_secondaries() {
        let settings = JavaScriptSettings::default();
        let defs: Vec<TypeDef> = serde_json::from_value(json!([
            {
                "name": "IndexedBam",
                "type": {"file": {"secondary_files": [{"pattern": ".bai"}]}}
            },
            {
                "name": "OutDir",
                "type": "directory"
            }
        ]))
        .unwrap();
        let union_type: Type = serde_json::from_value(json!({
            "union": [
                {"file": {"format": "edam:format_2572", "secondary_files": [
                    {"pattern": ".bai"},
                    {"pattern": ".csi"}
                ]}},
                {"file": {"format": "edam:format_3462", "secondary_files": [
                    {"pattern": ".bai"},
                    {"pattern": ".csi"}
                ]}}
            ]
        }))
        .unwrap();
        let capture_rule = |output: &str, glob: &str| wir::Capture {
            output: output.to_owned(),
            from: CaptureRule::Glob(glob.to_owned()),
            load_contents: false,
            optional: false,
            arity: None,
            listing: None,
            code: None,
            format: None,
        };
        let spec = wir::Task {
            command: vec![Argument::Text("true".into())],
            captures: vec![
                capture_rule("multi", "out.bam"),
                capture_rule("named_file", "named.bam"),
                capture_rule("named_dir", "outdir"),
            ],
            ..wir::Task::default()
        };
        let op = Op {
            path: "step".into(),
            kind: wir::Kind::Task(spec.clone()),
            inputs: Vec::new(),
            outputs: vec![
                Port {
                    name: "multi".into(),
                    r#type: union_type.clone(),
                    flow: Default::default(),
                    default: None,
                },
                Port {
                    name: "named_file".into(),
                    r#type: Type::Named("IndexedBam".into()),
                    flow: Default::default(),
                    default: None,
                },
                Port {
                    name: "named_dir".into(),
                    r#type: Type::Named("OutDir".into()),
                    flow: Default::default(),
                    default: None,
                },
            ],
            after: Vec::new(),
            depends: None,
            handles: Vec::new(),
            effects: Vec::new(),
            attributes: Default::default(),
            origin: None,
            values: Default::default(),
        };
        let built = build(
            TaskId(1),
            ("step", "step"),
            (&op, &spec, &defs),
            (&Map::new(), &HashSet::new()),
            (&settings, false),
            None,
        )
        .unwrap();
        assert!(
            built.outputs.contains(&"out.bam.bai".to_owned()),
            "{:?}",
            built.outputs
        );
        assert!(
            built.outputs.contains(&"out.bam.csi".to_owned()),
            "{:?}",
            built.outputs
        );
        assert!(
            built.outputs.contains(&"named.bam.bai".to_owned()),
            "{:?}",
            built.outputs
        );
        assert!(
            built.outputs.contains(&"outdir/".to_owned()),
            "{:?}",
            built.outputs
        );
        let made = |path: &str| OutputFile {
            path: path.into(),
            location: format!("/out/{path}"),
            directory: false,
            size: None,
            digest: None,
        };
        let outcome = Outcome {
            files: vec![made("out.bam"), made("out.bam.bai"), made("out.bam.csi")],
            ..Outcome::default()
        };
        let mut value = json!({"class": "File", "location": "/out/out.bam", "basename": "out.bam"});
        attach(&mut value, &union_type, &outcome, &defs).unwrap();
        let attached = value["secondary_files"].as_array().unwrap();
        assert_eq!(attached.len(), 2, "{attached:?}");
        assert_eq!(attached[1]["basename"], "out.bam.csi");

        let bam_cram: Type = serde_json::from_value(json!({
            "union": [
                {"file": {"format": "edam:format_2572", "secondary_files": [
                    {"pattern": ".bai", "required": true}
                ]}},
                {"file": {"format": "edam:format_3462", "secondary_files": [
                    {"pattern": ".crai", "required": true}
                ]}}
            ]
        }))
        .unwrap();
        let bam_only = Outcome {
            files: vec![made("out.bam"), made("out.bam.bai")],
            ..Outcome::default()
        };
        let mut bam = json!({"class": "File", "location": "/out/out.bam", "basename": "out.bam"});
        attach(&mut bam, &bam_cram, &bam_only, &defs).unwrap();
        let attached = bam["secondary_files"].as_array().unwrap();
        assert_eq!(attached.len(), 1, "{attached:?}");
        assert_eq!(attached[0]["basename"], "out.bam.bai");
    }

    #[test]
    fn skips_directory_secondaries() {
        let defs: Vec<TypeDef> = serde_json::from_value(json!([
            {
                "name": "IndexedBam",
                "type": {"file": {"secondary_files": [{"pattern": ".bai", "required": true}]}}
            }
        ]))
        .unwrap();
        let union_type: Type = serde_json::from_value(json!({
            "union": [{"named": "IndexedBam"}, "directory"]
        }))
        .unwrap();
        let made = |path: &str, directory: bool| OutputFile {
            path: path.into(),
            location: format!("/out/{path}"),
            directory,
            size: None,
            digest: None,
        };
        let outcome = Outcome {
            files: vec![
                made("out.bam", false),
                made("out.bam.bai", false),
                made("outdir", true),
            ],
            ..Outcome::default()
        };
        let mut file = json!({"class": "File", "location": "/out/out.bam", "basename": "out.bam"});
        attach(&mut file, &union_type, &outcome, &defs).unwrap();
        let attached = file["secondary_files"].as_array().unwrap();
        assert_eq!(attached.len(), 1, "{attached:?}");
        assert_eq!(attached[0]["basename"], "out.bam.bai");

        let mut folder =
            json!({"class": "Directory", "location": "/out/outdir", "basename": "outdir"});
        attach(&mut folder, &union_type, &outcome, &defs).unwrap();
        assert!(folder.get("secondary_files").is_none(), "{folder}");
    }

    /// One of two files of one name would be lost in the working folder.
    #[test]
    fn refuses_listing_clash() {
        let op: Op = serde_json::from_value(json!({
            "path": "cat",
            "kind": {"task": {
                "image": "debian:stable-slim",
                "workdir": "/data",
                "command": ["cat"],
                "files": [{"value": {"input": "all"}}],
                "captures": []
            }},
            "inputs": [{"name": "all", "type": {"array": {"items": {"file": {}}}}}],
            "outputs": []
        }))
        .unwrap();
        let wir::Kind::Task(spec) = &op.kind else {
            panic!("a task op");
        };
        let file = |path: &str| json!({"class": "File", "location": path});
        let text = |text: &str| json!({"class": "File", "basename": "x.txt", "contents": text});
        let built = |first: Json, second: Json| {
            let all = json!([first, second]);
            let bound = Map::from_iter([("all".into(), all)]);
            let settings = (&JavaScriptSettings::default(), true);
            build(
                TaskId(1),
                ("cat", "cat"),
                (&op, spec, &[]),
                (&bound, &HashSet::new()),
                settings,
                None,
            )
            .map(|task| task.inputs.len())
        };
        assert_eq!(built(file("/a/x.txt"), file("/a/x.txt")), Ok(1));
        for (first, second) in [
            (file("/a/x.txt"), file("/b/x.txt")),
            (text("one"), text("two")),
            (file("/a/x.txt"), text("two")),
        ] {
            let error = built(first, second).expect_err("one file would be lost");
            assert!(error.contains("both be staged as x.txt"), "{error}");
        }
    }

    /// Only a folder that every executor picks itself is mounted by all of them. Arguments
    /// then name files by their paths in it.
    #[test]
    fn omits_unasked_workdir() {
        let op = |workdir: Json| -> Op {
            let mut task = json!({
                "image": "debian:stable-slim",
                "command": ["cat", {"input": "file"}, {"input": "placed"},
                    {"code": "$(inputs.file.path)"}, {"code": "$(inputs.placed.path)"}],
                "files": [{"value": {"input": "placed"}, "path": "in/b.txt"}],
                "captures": [{"output": "out", "from": "stdout"}]
            });
            if !workdir.is_null() {
                task["workdir"] = workdir;
            }
            serde_json::from_value(json!({
                "path": "cat",
                "kind": {"task": task},
                "inputs": [{"name": "file", "type": {"file": {}}},
                    {"name": "placed", "type": {"file": {}}}],
                "outputs": [{"name": "out", "type": {"file": {}}}]
            }))
            .unwrap()
        };
        let file = |name: &str| json!({"class": "File", "location": format!("/data/{name}")});
        let bound = Map::from_iter([
            ("file".into(), file("a.txt")),
            ("placed".into(), file("b.txt")),
        ]);
        let built = |op: Op| {
            let wir::Kind::Task(spec) = &op.kind else {
                panic!("a task op");
            };
            let scope = (&bound, &HashSet::new());
            let settings = (&JavaScriptSettings::default(), true);
            build(
                TaskId(1),
                ("cat", "cat"),
                (&op, spec, &[]),
                scope,
                settings,
                None,
            )
            .unwrap()
        };
        let task = built(op(Json::Null));
        assert_eq!(
            task.workdir, None,
            "nothing mounts a folder that no one asked for"
        );
        let script = task.script.unwrap();
        let words = "cat inputs/file/a.txt ./in/b.txt ./inputs/file/a.txt ./in/b.txt";
        assert!(script.ends_with(words), "{script}");
        let task = built(op(json!("/data")));
        assert_eq!(task.workdir.as_deref(), Some("/data"));
        let script = task.script.unwrap();
        let words = "cat inputs/file/a.txt /data/in/b.txt /data/inputs/file/a.txt /data/in/b.txt";
        assert!(script.ends_with(words), "{script}");
    }
}
