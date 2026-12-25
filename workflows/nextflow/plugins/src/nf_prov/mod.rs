//! nf-prov 1.8.0: provenance reports of a successful run, as a BioCompute Object, a Mermaid
//! task graph, a GEXF graph and a Workflow Run RO-Crate.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

mod actions;
mod bco;
mod dag;
mod data;
mod files;
mod gexf;
mod people;
mod wrroc;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use nextflow_config::Config;
use nextflow_evaluator::value::Value;

use crate::catalogue::{Kind, Plugin, State};
use crate::observer::{End, Event, File, Observer, Start, Task};
use crate::service::{credential, harmless, redacted, secret};

pub(crate) const PLUGIN: Plugin = Plugin {
    scopes: &["prov"],
    observer: Some(activate),
    ..Plugin::new("nf-prov", Kind::Observer, State::Implemented)
};

/// A report format, in the order the run end writes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    Bco,
    Dag,
    Gexf,
    Wrroc,
}

impl Format {
    const ALL: [Format; 4] = [Format::Bco, Format::Dag, Format::Gexf, Format::Wrroc];

    fn key(self) -> &'static str {
        match self {
            Format::Bco => "bco",
            Format::Dag => "dag",
            Format::Gexf => "gexf",
            Format::Wrroc => "wrroc",
        }
    }
}

/// A report that the config asks for, with the file it goes to.
struct Report {
    format: Format,
    file: PathBuf,
}

/// Reads the `prov` scope and checks the report files before any task runs: an existing
/// file stops the run, unless `overwrite` lets the plugin delete it.
fn activate(
    config: &Config,
    launch: &std::path::Path,
    environment: &crate::catalogue::Environment,
) -> Result<Option<Box<dyn Observer>>, String> {
    if matches!(
        config.get(&["prov", "enabled"]),
        Some(Value::Boolean(false))
    ) {
        return Ok(None);
    }
    if config.get(&["prov", "formats", "legacy"]).is_some() {
        tracing::warn!("The `legacy` provenance format is no longer supported");
    }
    let launch = launch.to_path_buf();
    let output_dir = (config.get(&["outputDir"]).map(|value| value.to_string()))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "results".to_owned());
    let output_dir = launch.join(output_dir);
    let directory = (config
        .get(&["prov", "directory"])
        .map(|value| value.to_string()))
    .filter(|value| !value.is_empty());
    let base = match &directory {
        Some(directory) => output_dir.join(inside(directory)?),
        None => launch.clone(),
    };
    let mut reports = Vec::new();
    for format in Format::ALL {
        let scope = config.get(&["prov", "formats", format.key()]);
        let filled =
            |map: &Value| matches!(map, Value::Map(map) if !map.borrow().entries.is_empty());
        if !scope.as_ref().is_some_and(filled) {
            continue;
        }
        let Some(file) = config.get(&["prov", "formats", format.key(), "file"]) else {
            continue;
        };
        let file = file.to_string();
        if directory.is_some() && Path::new(&file).is_absolute() {
            return Err(format!(
                "Config option `prov.directory` cannot be used when a report file is an absolute \
                 path -- offending value: {file}"
            ));
        }
        let file = base.join(&file);
        let overwrite = matches!(
            config.get(&["prov", "formats", format.key(), "overwrite"]),
            Some(value) if value.truth()
        );
        clear(&file, overwrite)?;
        reports.push(Report { format, file });
    }
    if reports.is_empty() {
        tracing::warn!(
            "Config setting `prov.formats` is not defined -- no provenance reports will be produced"
        );
        return Ok(None);
    }
    let patterns = match config.get(&["prov", "patterns"]) {
        Some(Value::List(list)) => list.borrow().items.iter().map(Value::to_string).collect(),
        _ => Vec::new(),
    };
    let names = [
        "prov",
        "formats",
        "bco",
        "execution_domain",
        "environment_variables",
    ];
    let variables = match config.get(&names) {
        Some(Value::List(list)) => (list.borrow().items.iter())
            .map(Value::to_string)
            .filter_map(|name| {
                let value = environment(&name)?;
                let value = if secret(&name) {
                    "[secret]".into()
                } else {
                    shown_path(&value)
                };
                Some((name, value))
            })
            .collect(),
        _ => BTreeMap::new(),
    };
    Ok(Some(Box::new(Provenance {
        reports,
        patterns,
        variables,
        output_dir,
        start: None,
        tasks: Vec::new(),
        published: Vec::new(),
    })))
}

/// `prov.directory`, which must stay inside the output directory.
fn inside(directory: &str) -> Result<PathBuf, String> {
    if Path::new(directory).is_absolute() {
        return Err(format!(
            "Config option `prov.directory` must be a relative path -- offending value: {directory}"
        ));
    }
    let mut normal = PathBuf::new();
    for component in Path::new(directory).components() {
        match component {
            Component::Normal(part) => normal.push(part),
            Component::ParentDir if normal.pop() => {}
            Component::CurDir => {}
            _ => {
                return Err(format!(
                    "Config option `prov.directory` cannot refer to a location outside of the \
                     workflow output directory -- offending value: {directory}"
                ));
            }
        }
    }
    Ok(normal)
}

/// Fails for an existing report file, or deletes it when the config lets it be replaced.
fn clear(file: &Path, overwrite: bool) -> Result<(), String> {
    if !file.exists() {
        return Ok(());
    }
    if !overwrite {
        return Err(format!(
            "Provenance file already exists: {}",
            file.display()
        ));
    }
    if file.is_dir() || std::fs::remove_file(file).is_err() {
        return Err(format!(
            "Unable to overwrite existing provenance file: {}",
            file.display()
        ));
    }
    Ok(())
}

/// What the reports record of a run: its start, the tasks that succeeded or were cached, and
/// the files it published.
struct Provenance {
    reports: Vec<Report>,
    patterns: Vec<String>,
    /// The variables that the BCO report names, read from the environment of the run.
    variables: BTreeMap<String, String>,
    output_dir: PathBuf,
    start: Option<Box<Start>>,
    tasks: Vec<Task>,
    /// Each published target with its source, in the order of the first publish.
    published: Vec<(String, String)>,
}

impl Observer for Provenance {
    fn notify(&mut self, event: &Event) {
        match event {
            Event::RunStarted(start) => self.start = Some(start.clone()),
            Event::TaskCompleted(task) | Event::TaskCached(task) => self.tasks.push(task.clone()),
            Event::FilePublished { source, target } if self.wanted(target) => {
                match self.published.iter_mut().find(|(known, _)| known == target) {
                    Some(entry) => entry.1 = source.clone(),
                    None => self.published.push((target.clone(), source.clone())),
                }
            }
            Event::RunEnded(end) if end.success => self.write(end),
            _ => {}
        }
    }
}

impl Provenance {
    fn wanted(&self, target: &str) -> bool {
        let target = target.trim_start_matches('/');
        self.patterns.is_empty()
            || (self.patterns.iter()).any(|pattern| {
                nextflow_evaluator::interpreter::glob::matches(&format!("**/{pattern}"), target)
            })
    }

    /// Writes each report; one that fails is reported and the next is still written.
    fn write(&self, end: &End) {
        let Some(start) = &self.start else {
            return;
        };
        let mut outputs = Vec::new();
        for output in &end.outputs {
            let files: Vec<String> = match &output.index {
                Some(index) => vec![shown_path(index)],
                None => output.files.iter().map(|file| shown_path(file)).collect(),
            };
            if files.is_empty() {
                tracing::warn!(
                    "Workflow output `{}` does not contain any files and will not be included \
                     in provenance reports",
                    output.name
                );
                continue;
            }
            outputs.push((output.name.clone(), files));
        }
        // Reports are made to be shared, so they show none of the credentials of the run. The
        // paths of tasks, params and outputs change alike and still name each other.
        let tasks = shown_tasks(&self.tasks);
        let published: Vec<_> = (self.published.iter())
            .map(|(target, source)| (shown_path(target), shown_path(source)))
            .collect();
        let mut params = redacted(&start.params);
        // The crate has the resolved config without credentials, and no file that it is from.
        let mut private: HashSet<_> = (start.config_files.iter())
            .filter_map(|file| Path::new(file).canonicalize().ok())
            .collect();
        for (name, value) in start.params.as_object().into_iter().flatten() {
            let files = private_files(value, secret(name), Path::new(&start.launch_dir));
            // The path of a private key is no credential, but its file is one.
            if value.is_string() && !files.is_empty() {
                params[name.as_str()] = value.clone();
            }
            private.extend(files);
        }
        let shown = Start {
            config: redacted(&start.config),
            params,
            command_line: shown_command(&start.command_line),
            repository: start.repository.as_deref().map(shown_path),
            ..Start::clone(start)
        };
        let run = Run {
            start: &shown,
            end,
            tasks: &tasks,
            published: &published,
            private,
            outputs,
            output_dir: &self.output_dir,
            steps: steps(start),
            variables: &self.variables,
        };
        for report in &self.reports {
            let pointer = format!("/prov/formats/{}", report.format.key());
            let options = start.config.pointer(&pointer).cloned();
            let options = options.unwrap_or_default();
            let written = match report.format {
                Format::Bco => save(&report.file, &bco::render(&run, &options)),
                Format::Dag => save(&report.file, &dag::render(&run)),
                Format::Gexf => save(&report.file, &gexf::render(&run)),
                Format::Wrroc => wrroc::write(&run, &options, &report.file),
            };
            if let Err(error) = written {
                let label = report.format.key().to_uppercase();
                tracing::warn!(
                    "Error occurred while rendering {label} provenance report -- see Nextflow log \
                     for details"
                );
                tracing::debug!(%error, "the {label} provenance report failed");
            }
        }
    }
}

/// The files that credential params name, also those of a nested scope.
fn private_files(value: &serde_json::Value, named: bool, folder: &Path) -> Vec<PathBuf> {
    use serde_json::Value as Json;
    match value {
        Json::Object(scope) => (scope.iter())
            .flat_map(|(name, value)| private_files(value, named || secret(name), folder))
            .collect(),
        Json::Array(items) => (items.iter())
            .flat_map(|item| private_files(item, named, folder))
            .collect(),
        Json::String(path) if named && !path.is_empty() => {
            local_file(path, folder).into_iter().collect()
        }
        _ => Vec::new(),
    }
}

/// The full path of a local file as a param names it, also as a `file://` address.
fn local_file(path: &str, folder: &Path) -> Option<PathBuf> {
    let path = path.strip_prefix("file://").unwrap_or(path);
    folder.join(path).canonicalize().ok()
}

/// A path or address without the credentials that an address may hold.
fn shown_path(path: &str) -> String {
    match redacted(&path.into()) {
        serde_json::Value::String(shown) => shown,
        _ => path.to_owned(),
    }
}

/// A word of a tag without credentials. It may be the name of a file staged from an address,
/// which keeps the query of the address.
fn shown_word(word: &str) -> String {
    let query = word.split_once('?').map_or("", |(_, query)| query);
    match query.split('&').any(credential) {
        true => harmless(word),
        false => shown_path(word),
    }
}

/// The tasks with their files, and the tags in their names, without credentials.
fn shown_tasks(tasks: &[Task]) -> Vec<Task> {
    let mut tasks = tasks.to_vec();
    for task in &mut tasks {
        let text = |key: &str| task.record.get(key).and_then(|value| value.as_str());
        if let (Some(name), Some(tag)) = (text("name"), text("tag").filter(|tag| !tag.is_empty())) {
            let shown: Vec<String> = tag.split(' ').map(shown_word).collect();
            let name = name.replace(tag, &shown.join(" "));
            task.record.insert("name".into(), name.into());
        }
        for file in task.inputs.iter_mut().chain(&mut task.outputs) {
            show_file(file);
        }
    }
    tasks
}

/// Shows a file by [`shown_path`], also its name when that is the end of its address.
fn show_file(file: &mut File) {
    let shown = shown_path(&file.path);
    let last = file_name(&file.name);
    if shown != file.path && file.path.ends_with(last) {
        let folder = &file.name[..file.name.len() - last.len()];
        file.name = format!("{folder}{}", file_name(&shown));
    }
    file.path = shown;
}

/// A command line without the values of its credential options, as in `--api_key [secret]`
/// or `--config=aws.secretKey=[secret]`, and without the credentials of its addresses. A
/// value may go on after a space.
fn shown_command(line: &str) -> String {
    let mut hides = false;
    let words = line.split(' ').map(|word| {
        let option = word.starts_with('-');
        if hides && !option {
            return "[secret]".to_owned();
        }
        let named = (word.match_indices('='))
            .map(|(end, _)| &word[..end])
            .find(|name| secret(name) && !name.contains("://"));
        hides = named.is_some() || option && !word.contains('=') && secret(word);
        named.map_or_else(|| shown_path(word), |name| format!("{name}=[secret]"))
    });
    words.collect::<Vec<_>>().join(" ")
}

/// A finished run as the reports see it.
struct Run<'a> {
    start: &'a Start,
    end: &'a End,
    tasks: &'a [Task],
    published: &'a [(String, String)],
    /// The files that credential params name, which no report copies.
    private: HashSet<PathBuf>,
    /// Each workflow output with files, by name: its index file, else its files.
    outputs: Vec<(String, Vec<String>)>,
    output_dir: &'a Path,
    /// The process step of each process, by its number.
    steps: HashMap<u32, u32>,
    variables: &'a BTreeMap<String, String>,
}

impl Run<'_> {
    /// The process step of a task, 0 when its process is not known.
    fn step(&self, task: &Task) -> u32 {
        (task.process_id)
            .and_then(|id| self.steps.get(&id).copied())
            .unwrap_or(0)
    }

    /// The input files of the tasks that no recorded task made, in the order tasks staged
    /// them.
    fn inputs(&self) -> Vec<String> {
        let made: Vec<&str> = (self.tasks.iter())
            .flat_map(|task| task.outputs.iter().map(|file| file.path.as_str()))
            .collect();
        let mut seen = HashSet::new();
        let mut inputs = Vec::new();
        for task in self.tasks {
            for input in &task.inputs {
                let path = input.path.as_str();
                let produced = (made.iter())
                    .any(|output| path == *output || path.starts_with(&format!("{output}/")));
                if !produced && seen.insert(path) {
                    inputs.push(path.to_owned());
                }
            }
        }
        inputs
    }

    /// The task that made a file, with the file's name in its work directory.
    fn producer(&self, path: &str) -> Option<(usize, &str)> {
        (self.tasks.iter().enumerate()).find_map(|(index, task)| {
            (task.outputs.iter())
                .find(|output| output.path == path)
                .map(|output| (index, output.name.as_str()))
        })
    }
}

/// For each process, the number of processes on the longest path to it in the process graph,
/// itself included; a path that closes a cycle counts 0 there.
fn steps(start: &Start) -> HashMap<u32, u32> {
    let mut feeders: HashMap<u32, Vec<u32>> = HashMap::new();
    for process in &start.processes {
        for fed in &process.feeds {
            feeders.entry(*fed).or_default().push(process.id);
        }
    }
    let mut steps = HashMap::new();
    for process in &start.processes {
        depth(process.id, &feeders, &mut steps, &mut Vec::new());
    }
    steps
}

fn depth(
    id: u32,
    feeders: &HashMap<u32, Vec<u32>>,
    steps: &mut HashMap<u32, u32>,
    path: &mut Vec<u32>,
) -> u32 {
    if let Some(step) = steps.get(&id) {
        return *step;
    }
    if path.contains(&id) {
        return 0;
    }
    path.push(id);
    let before = (feeders.get(&id).into_iter().flatten())
        .map(|feeder| depth(*feeder, feeders, steps, path))
        .max()
        .unwrap_or(0);
    path.pop();
    steps.insert(id, before + 1);
    before + 1
}

/// A path as Nextflow's path normaliser writes it: a local path as a `file://` address, an
/// address as it is.
fn normalise(path: &str) -> String {
    if path.starts_with('/') {
        format!("file://{path}")
    } else {
        path.to_owned()
    }
}

/// The last part of a path or address.
fn file_name(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    path.rsplit('/').next().unwrap_or(path)
}

/// The media type of a file by its name, `None` for a directory, a missing local file or a
/// name without a known type.
fn media_type(path: &str) -> Option<&'static str> {
    if path.starts_with('/') && !Path::new(path).is_file() {
        return None;
    }
    let name = file_name(path).to_ascii_lowercase();
    let extension = name.rsplit_once('.')?.1;
    Some(match extension {
        "txt" | "log" | "text" => "text/plain",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "xml" => "application/xml",
        "md" => "text/markdown",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "gz" => "application/gzip",
        "zip" => "application/zip",
        "tar" => "application/x-tar",
        "yml" | "yaml" => "application/yaml",
        "js" => "application/javascript",
        "sh" => "application/x-sh",
        _ => return None,
    })
}

/// The first 32 hex digits of a task's hash, the length of a Nextflow task hash.
fn task_hash(task: &Task) -> &str {
    task.hash.get(..32).unwrap_or(&task.hash)
}

/// Writes a report file, with the folders it needs.
fn save(file: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(file, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observer::Process;

    #[test]
    fn hides_file_credentials() {
        let file = |path: &str| crate::observer::File {
            name: "a.fq".into(),
            path: path.into(),
            digest: None,
        };
        let record = serde_json::json!({
            "name": "GET (b.fq?id=1&sig=made-up https://host/a.fq?token=made-up)",
            "tag": "b.fq?id=1&sig=made-up https://host/a.fq?token=made-up",
        });
        let task = Task {
            record: record.as_object().cloned().unwrap(),
            process_id: None,
            hash: String::new(),
            executor: String::new(),
            inputs: vec![file("https://host/a.fq?token=made-up"), file("/data/a.fq")],
            outputs: vec![file("s3://me:made-up@bucket/a.fq")],
            values: Vec::new(),
            declared: Vec::new(),
            stdout: String::new(),
            stderr: String::new(),
        };
        let [shown] = shown_tasks(&[task]).try_into().unwrap();
        assert_eq!(shown.record["name"], "GET (b.fq?id=1 https://host/a.fq)");
        let paths: Vec<_> = (shown.inputs.iter().chain(&shown.outputs))
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(
            paths,
            ["https://host/a.fq", "/data/a.fq", "s3://bucket/a.fq"]
        );
    }

    /// The name of a file staged from an address keeps the harmless part of its query only.
    #[test]
    fn hides_query_credentials() {
        for (path, name, shown) in [
            (
                "https://host/get?id=1&token=up",
                "get?id=1&token=up",
                "get?id=1",
            ),
            ("https://host/get?id=2&sv=3&sig=u/p", "p", "get?id=2&sv=3"),
            (
                "https://host/get?id=3&sig=up",
                "in/get?id=3&sig=up",
                "in/get?id=3",
            ),
            ("https://me:up@host/a?part=1#up", "b.fq", "b.fq"),
            ("/data/a?key=1", "a?key=1", "a?key=1"),
        ] {
            let mut file = crate::observer::File {
                name: name.into(),
                path: path.into(),
                digest: None,
            };
            show_file(&mut file);
            assert_eq!(file.name, shown);
            assert!(!file.path.contains("up"), "{}", file.path);
            assert!(file.path.contains('?'), "{}", file.path);
        }
    }

    #[test]
    fn hides_command_values() {
        let line = "uwe run main.nf --api_key made up --greeting hello -with-token=made-up \
                    --input https://me:made-up@host/a.txt?x=1 --config aws.secretKey=made up \
                    --config=aws.secretKey=made-up --count 2";
        let shown = "uwe run main.nf --api_key [secret] [secret] --greeting hello \
                     -with-token=[secret] --input https://host/a.txt?x=1 --config \
                     aws.secretKey=[secret] [secret] --config=aws.secretKey=[secret] --count 2";
        assert_eq!(shown_command(line), shown);
    }

    #[test]
    fn numbers_steps() {
        let process = |id: u32, feeds: &[u32]| Process {
            id,
            name: format!("P{id}"),
            definition: format!("P{id}"),
            script: None,
            feeds: feeds.to_vec(),
        };
        let processes = vec![process(1, &[2, 3]), process(2, &[3]), process(3, &[2])];
        let start = Start {
            processes,
            ..crate::nf_prov::tests::start()
        };
        let steps = steps(&start);
        assert_eq!((steps[&1], steps[&2], steps[&3]), (1, 3, 2));
    }

    pub(crate) fn start() -> Start {
        Start {
            run_name: String::new(),
            session_id: String::new(),
            launch_dir: String::new(),
            work_dir: String::new(),
            project_dir: String::new(),
            script: String::new(),
            project_name: String::new(),
            repository: None,
            commit_id: None,
            revision: None,
            command_line: String::new(),
            profile: String::new(),
            config_files: Vec::new(),
            params: serde_json::Value::Null,
            config: serde_json::Value::Null,
            manifest: serde_json::Value::Null,
            processes: Vec::new(),
            start: 0,
            resume: false,
        }
    }

    #[test]
    fn keeps_directory_inside() {
        assert!(inside("../x").is_err());
        assert!(inside("/x").is_err());
        assert_eq!(inside("a/../b"), Ok(PathBuf::from("b")));
    }
}
