//! The single-task adapter builds, accepts and retries tasks as the native driver does.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::Path;

use nextflow_runtime::driver::{Nextflow, Settings};
use nextflow_runtime::{Adapter, Call, Completed, Prepared};
use serde_json::{Value as Json, json};
use workflow_graph::{Delivery, Driver, Launch, Outcome, OutputFile, Task, TaskId};

const PIPELINE: &str = r#"
process GREET {
    tag "${meta.id}"
    container 'debian:stable-slim'
    memory { 1.GB * task.attempt }
    errorStrategy { task.attempt < 2 ? 'retry' : 'ignore' }
    publishDir "${params.outdir}/greet", mode: 'copy'
    input:
    tuple val(meta), val(name)
    output:
    tuple val(meta), path("${name}.txt"), emit: text
    path 'versions.yml', optional: true
    script:
    def args = task.ext.args ?: ''
    """
    echo ${params.greeting} ${args} ${name} > ${name}.txt
    """
}

process SHOUT {
    input:
    tuple val(meta), path(text)
    val suffix
    output:
    path 'shout.txt'
    script:
    """
    tr a-z A-Z < ${text} > shout.txt
    echo ${suffix} >> shout.txt
    """
}

workflow {
    words = channel.of([[id: 'a'], 'hello'], [[id: 'b'], 'world'])
    SHOUT(GREET(words).text, '!')
}
"#;

const CONFIG: &str = r#"
params.greeting = 'hi'
params.outdir = 'results'
env.MODE = 'fast'
process {
    withName: 'GREET' {
        ext.args = { "--id ${meta.id}" }
    }
}
"#;

/// A host in the folder of the test that prints nothing.
struct Quiet(String);

impl nextflow_evaluator::interpreter::Host for Quiet {
    fn print(&mut self, _: &str) {}

    fn launch_dir(&self) -> String {
        self.0.clone()
    }
}

fn setup(directory: &Path) -> (Launch, Call, Call) {
    std::fs::write(directory.join("main.nf"), PIPELINE).unwrap();
    std::fs::write(directory.join("nextflow.config"), CONFIG).unwrap();
    let launch = Launch {
        target: directory.to_owned(),
        scratch: directory.join("scratch"),
        ..Launch::default()
    };
    let script = directory.join("main.nf").to_string_lossy().into_owned();
    let call = |name: &str| Call {
        script: script.clone(),
        process: name.into(),
        name: name.into(),
        singleton: false,
    };
    (launch, call("GREET"), call("SHOUT"))
}

fn settings(directory: &Path) -> Settings {
    Settings {
        host: Box::new(Quiet(directory.to_string_lossy().into_owned())),
        ..Settings::default()
    }
}

/// A finished attempt that made the given files in its work folder.
fn outcome(task: &Task, attempt: u32, exit_code: i32, files: &[&str]) -> Outcome {
    let made = files.iter().map(|name| OutputFile {
        path: (*name).into(),
        location: format!("/work/{}/{attempt}/{name}", task.id.0),
        ..OutputFile::default()
    });
    Outcome {
        id: task.id,
        attempt,
        exit_code,
        files: made.collect(),
        ..Outcome::default()
    }
}

fn run(prepared: Prepared) -> Task {
    match prepared {
        Prepared::Run(task) => *task,
        other => panic!("a task to run, not {other:?}"),
    }
}

fn accepted(completed: Completed) -> (Vec<Option<Json>>, Vec<Delivery>) {
    match completed {
        Completed::Accepted {
            outputs,
            deliveries,
            ..
        } => (outputs, deliveries),
        other => panic!("an accepted attempt, not {other:?}"),
    }
}

/// The task as the resume database and the task cache see it, which must match.
fn same(native: &Task, adapted: &Task) {
    assert_eq!(native, adapted, "the adapter builds the native task");
    let native = run_database::fingerprint(native, &[]);
    assert_eq!(native, run_database::fingerprint(adapted, &[]));
}

#[test]
fn matches_native_tasks() {
    let directory = tempfile::tempdir().unwrap();
    let (launch, greet, shout) = setup(directory.path());
    let mut native = Nextflow::new(&launch, settings(directory.path())).unwrap();
    let mut adapter = Adapter::new(&launch, settings(directory.path()), json!({})).unwrap();
    let started = native.start().unwrap();
    assert_eq!(started.len(), 2, "one task for each word");
    let script = started[0].script.as_deref().unwrap_or_default();
    assert!(
        script.contains("hi --id a hello"),
        "the selector sets ext.args: {script}"
    );
    let words = [json!([{"id": "a"}, "hello"]), json!([{"id": "b"}, "world"])];
    for (index, (task, word)) in started.iter().zip(&words).enumerate() {
        let index = index as u32 + 1;
        let prepared = adapter.prepare(&greet, std::slice::from_ref(word), index, task.id);
        same(task, &run(prepared.unwrap()));
    }
    let first = &started[0];
    let shouted = native
        .complete(outcome(first, 1, 0, &["hello.txt"]))
        .unwrap();
    let published = native.deliveries();
    let completed = adapter.complete(outcome(first, 1, 0, &["hello.txt"]));
    let (outputs, deliveries) = accepted(completed.unwrap());
    assert_eq!(deliveries, published, "publishDir publishes the same files");
    assert_eq!(outputs[1], None, "a missing optional output is empty");
    let text = outputs[0].clone().expect("the text output");
    assert_eq!(text[1]["location"], "/work/1/1/hello.txt");
    let inputs = [text, json!("!")];
    let prepared = adapter.prepare(&shout, &inputs, 1, shouted[0].id);
    same(&shouted[0], &run(prepared.unwrap()));
}

#[test]
fn matches_native_retries() {
    let directory = tempfile::tempdir().unwrap();
    let (launch, greet, _) = setup(directory.path());
    let mut native = Nextflow::new(&launch, settings(directory.path())).unwrap();
    let mut adapter = Adapter::new(&launch, settings(directory.path()), json!({})).unwrap();
    let started = native.start().unwrap();
    let word = [json!([{"id": "b"}, "world"])];
    run(adapter.prepare(&greet, &word, 2, started[1].id).unwrap());
    // A missing required output fails the attempt like a failed command.
    let retried = native.complete(outcome(&started[1], 1, 0, &[])).unwrap();
    let completed = adapter.complete(outcome(&started[1], 1, 0, &[])).unwrap();
    let Completed::Retry(task) = completed else {
        panic!("a retry, not {completed:?}")
    };
    assert_eq!(retried.len(), 1, "the native driver retries too");
    same(&retried[0], &task);
    assert_eq!(task.resources.memory_bytes, Some(2 << 30), "attempt 2");
    let ignored = native.complete(outcome(&task, 2, 3, &[])).unwrap();
    assert!(ignored.is_empty(), "the second failure is ignored");
    let completed = adapter.complete(outcome(&task, 2, 3, &[])).unwrap();
    let Completed::Ignored(message) = completed else {
        panic!("an ignored failure, not {completed:?}")
    };
    assert!(message.contains("exit status (3)"), "{message}");
    assert!(!native.take_acceptance(task.id, 2));
}

#[test]
fn refuses_unknown_processes() {
    let directory = tempfile::tempdir().unwrap();
    let (launch, mut greet, _) = setup(directory.path());
    let mut adapter = Adapter::new(&launch, settings(directory.path()), json!({})).unwrap();
    greet.process = "MISSING".into();
    let error = adapter.prepare(&greet, &[], 1, TaskId(1)).unwrap_err();
    assert!(
        error.message.contains("no process MISSING"),
        "{}",
        error.message
    );
}

#[test]
fn finds_normal_scripts() {
    let directory = tempfile::tempdir().unwrap();
    let (launch, mut greet, _) = setup(directory.path());
    let mut adapter = Adapter::new(&launch, settings(directory.path()), json!({})).unwrap();
    let folder = directory.path().join("modules");
    greet.script = folder.join("../main.nf").to_string_lossy().into_owned();
    let word = [json!([{"id": "a"}, "hello"])];
    run(adapter.prepare(&greet, &word, 1, TaskId(1)).unwrap());
}

/// The trace of a run that `finish` delivered.
fn trace(deliveries: &[Delivery]) -> String {
    let trace = deliveries
        .iter()
        .find(|delivery| delivery.target.ends_with("trace.txt"));
    std::fs::read_to_string(&trace.expect("the trace").location).unwrap()
}

#[test]
fn matches_native_traces() {
    let directory = tempfile::tempdir().unwrap();
    let (launch, greet, shout) = setup(directory.path());
    let fields = "trace.enabled = true\ntrace.file = 'trace.txt'\ntrace.fields = 'task_id,name,status,exit,attempt'\n";
    std::fs::write(
        directory.path().join("nextflow.config"),
        format!("{CONFIG}{fields}"),
    )
    .unwrap();
    let mut native = Nextflow::new(&launch, settings(directory.path())).unwrap();
    let started = native.start().unwrap();
    let mut shouts = Vec::new();
    for (task, file) in started.iter().zip(["hello.txt", "world.txt"]) {
        native.started(task.id, 1);
        shouts.extend(native.complete(outcome(task, 1, 0, &[file])).unwrap());
    }
    for task in &shouts {
        native.started(task.id, 1);
        native
            .complete(outcome(task, 1, 0, &["shout.txt"]))
            .unwrap();
    }
    native.finish().unwrap();
    let expected = trace(&native.deliveries());
    drop(native);
    let mut adapter = Adapter::new(&launch, settings(directory.path()), json!({})).unwrap();
    adapter.start(Vec::new()).unwrap();
    let words = [json!([{"id": "a"}, "hello"]), json!([{"id": "b"}, "world"])];
    for (index, (task, word)) in started.iter().zip(&words).enumerate() {
        let prepared = adapter.prepare(
            &greet,
            std::slice::from_ref(word),
            index as u32 + 1,
            task.id,
        );
        run(prepared.unwrap());
    }
    let mut texts = Vec::new();
    for (task, file) in started.iter().zip(["hello.txt", "world.txt"]) {
        adapter.started(task.id, 1);
        let (outputs, _) = accepted(adapter.complete(outcome(task, 1, 0, &[file])).unwrap());
        texts.push(outputs[0].clone().unwrap());
    }
    for (index, (task, text)) in shouts.iter().zip(texts).enumerate() {
        run(adapter
            .prepare(&shout, &[text, json!("!")], index as u32 + 1, task.id)
            .unwrap());
    }
    for task in &shouts {
        adapter.started(task.id, 1);
        accepted(
            adapter
                .complete(outcome(task, 1, 0, &["shout.txt"]))
                .unwrap(),
        );
    }
    let written = trace(&adapter.end(None).unwrap());
    assert_eq!(written, expected, "the adapter writes the native trace");
    assert_eq!(
        expected.lines().count(),
        5,
        "a header and four tasks: {expected}"
    );
}

/// A files provider whose locations `store://<name>` are files in its folder.
struct Store(std::path::PathBuf);

impl workflow_graph::Files for Store {
    fn local(&self, location: &str) -> std::io::Result<std::path::PathBuf> {
        let name = location.strip_prefix("store://").unwrap_or(location);
        Ok(self.0.join(name))
    }

    fn deliver(&self, _: &Delivery) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn reads_provided_stdout() {
    let directory = tempfile::tempdir().unwrap();
    let script = "process SAY {\n    output:\n    stdout\n    script:\n    'echo hi'\n}\n\
                  workflow {\n    SAY()\n}\n";
    std::fs::write(directory.path().join("main.nf"), script).unwrap();
    std::fs::write(directory.path().join("out"), "hi\n").unwrap();
    let launch = Launch {
        target: directory.path().to_owned(),
        scratch: directory.path().join("scratch"),
        ..Launch::default()
    };
    let mut adapter = Adapter::new(&launch, settings(directory.path()), json!({})).unwrap();
    adapter.use_files(std::sync::Arc::new(Store(directory.path().to_owned())));
    let call = Call {
        script: directory
            .path()
            .join("main.nf")
            .to_string_lossy()
            .into_owned(),
        process: "SAY".into(),
        name: "SAY".into(),
        singleton: true,
    };
    let task = run(adapter.prepare(&call, &[], 1, TaskId(1)).unwrap());
    let log = workflow_graph::Stream {
        location: "store://out".into(),
        digest: String::new(),
        size: 3,
    };
    let outcome = Outcome {
        id: task.id,
        attempt: 1,
        stdout_log: Some(log),
        ..Outcome::default()
    };
    let (outputs, _) = accepted(adapter.complete(outcome).unwrap());
    assert_eq!(
        outputs,
        [Some(json!("hi\n"))],
        "the output read through the provider"
    );
}

#[test]
fn names_remote_files() {
    let directory = tempfile::tempdir().unwrap();
    let script = "process MAKE {\n    output:\n    path 'result.txt'\n    script:\n    'touch result.txt'\n}\n\
                  workflow {\n    MAKE()\n}\n";
    std::fs::write(directory.path().join("main.nf"), script).unwrap();
    let launch = Launch {
        target: directory.path().to_owned(),
        scratch: directory.path().join("scratch"),
        ..Launch::default()
    };
    let mut adapter = Adapter::new(&launch, settings(directory.path()), json!({})).unwrap();
    let call = Call {
        script: directory
            .path()
            .join("main.nf")
            .to_string_lossy()
            .into_owned(),
        process: "MAKE".into(),
        name: "MAKE".into(),
        singleton: true,
    };
    let task = run(adapter.prepare(&call, &[], 1, TaskId(1)).unwrap());
    let location = "s3://bucket/work/1/result.txt";
    let made = OutputFile {
        path: "result.txt".into(),
        location: location.into(),
        ..OutputFile::default()
    };
    let outcome = Outcome {
        id: task.id,
        attempt: 1,
        files: vec![made],
        ..Outcome::default()
    };
    let Completed::Accepted { outputs, names, .. } = adapter.complete(outcome).unwrap() else {
        panic!("an accepted attempt");
    };
    let output = outputs[0].clone().unwrap();
    assert_eq!(output["location"], location, "the address keeps its scheme");
    assert_eq!(
        names,
        [(location.to_owned(), "result.txt".to_owned())],
        "named by it too"
    );
}

/// A resumed compiled run leaves the published files of the tasks it takes from an earlier run.
#[test]
fn keeps_published_files() {
    let directory = tempfile::tempdir().unwrap();
    let (launch, greet, _) = setup(directory.path());
    let word = [json!([{"id": "a"}, "hello"])];
    for (resume, cached) in [(true, true), (true, false), (false, true)] {
        let settings = Settings {
            resume,
            ..settings(directory.path())
        };
        let mut adapter = Adapter::new(&launch, settings, json!({})).unwrap();
        let task = run(adapter.prepare(&greet, &word, 1, TaskId(1)).unwrap());
        let outcome = Outcome {
            cached,
            ..outcome(&task, 1, 0, &["hello.txt"])
        };
        let (_, deliveries) = accepted(adapter.complete(outcome).unwrap());
        let kept = resume && cached;
        assert_eq!(deliveries[0].overwrite, !kept, "{resume}, {cached}");
    }
}

/// A retry reads the trace of the attempt before, as the Nextflow documentation shows it.
#[test]
fn reads_previous_traces() {
    let directory = tempfile::tempdir().unwrap();
    let (launch, _, _) = setup(directory.path());
    let script = r#"
process GROW {
    tag "sample"
    cpus 2
    time '1h'
    memory { task.attempt > 1 ? task.previousTrace.memory * 2 : 1.GB }
    errorStrategy { task.previousTrace?.exit in 137..140 ? 'retry' : 'terminate' }
    maxRetries 3
    script:
    def before = task.previousTrace
    """
    echo ${before?.exit} ${before?.cpus} ${before?.attempt} ${before?.status} ${before?.name}
    echo ${before?.process} ${before?.tag} ${before?.time} ${before?.peak_rss}
    """
}

workflow {
    GROW()
}
"#;
    std::fs::write(directory.path().join("main.nf"), script).unwrap();
    std::fs::remove_file(directory.path().join("nextflow.config")).unwrap();
    let mut native = Nextflow::new(&launch, settings(directory.path())).unwrap();
    let mut adapter = Adapter::new(&launch, settings(directory.path()), json!({})).unwrap();
    let call = Call {
        script: directory
            .path()
            .join("main.nf")
            .to_string_lossy()
            .into_owned(),
        process: "GROW".into(),
        name: "GROW".into(),
        singleton: true,
    };
    let mut task = native.start().unwrap().remove(0);
    same(
        &task,
        &run(adapter.prepare(&call, &[], 1, task.id).unwrap()),
    );
    let gigabytes = |task: &Task| task.resources.memory_bytes.map(|bytes| bytes >> 30);
    assert_eq!(gigabytes(&task), Some(1));
    for (attempt, memory) in [(1, 2), (2, 4)] {
        let failed = outcome(&task, attempt, 137, &[]);
        let retried = native.complete(failed.clone()).unwrap().remove(0);
        let Completed::Retry(again) = adapter.complete(failed).unwrap() else {
            panic!("a retry")
        };
        same(&retried, &again);
        assert_eq!(gigabytes(&retried), Some(memory), "after attempt {attempt}");
        let script = retried.script.as_deref().unwrap_or_default();
        let expected =
            format!("echo 137 2 {attempt} FAILED GROW (sample)\necho GROW sample 3600000 null\n");
        assert!(script.ends_with(&expected), "{script}");
        task = retried;
    }
}

/// Plain numbers for `time` (milliseconds) and `memory` (bytes) on retries convert cleanly and
/// respect `resourceLimits`, as in Nextflow's `TaskConfig.groovy`.
#[test]
fn limits_retried_resources() {
    let directory = tempfile::tempdir().unwrap();
    let (launch, _, _) = setup(directory.path());
    let script = r#"
process GROW {
    resourceLimits memory: 3.GB, time: '3h'
    time { task.attempt > 1 ? task.previousTrace.time * 2 : '1h' }
    memory { task.attempt > 1 ? task.previousTrace.memory * 2 : 1.GB }
    errorStrategy 'retry'
    maxRetries 3
    script:
    "echo ${task.time} ${task.memory}"
}

workflow {
    GROW()
}
"#;
    std::fs::write(directory.path().join("main.nf"), script).unwrap();
    std::fs::remove_file(directory.path().join("nextflow.config")).unwrap();
    let mut native = Nextflow::new(&launch, settings(directory.path())).unwrap();
    let mut adapter = Adapter::new(&launch, settings(directory.path()), json!({})).unwrap();
    let call = Call {
        script: directory
            .path()
            .join("main.nf")
            .to_string_lossy()
            .into_owned(),
        process: "GROW".into(),
        name: "GROW".into(),
        singleton: true,
    };
    let mut task = native.start().unwrap().remove(0);
    same(
        &task,
        &run(adapter.prepare(&call, &[], 1, task.id).unwrap()),
    );
    assert_eq!(task.resources.time_seconds, Some(3600));
    assert_eq!(task.resources.memory_bytes, Some(1 << 30));
    for (attempt, seconds, gigabytes) in [(1, 7200, 2), (2, 10800, 3)] {
        let failed = outcome(&task, attempt, 137, &[]);
        let retried = native.complete(failed.clone()).unwrap().remove(0);
        let Completed::Retry(again) = adapter.complete(failed).unwrap() else {
            panic!("a retry")
        };
        same(&retried, &again);
        assert_eq!(
            retried.resources.time_seconds,
            Some(seconds),
            "time after attempt {attempt}"
        );
        assert_eq!(
            retried.resources.memory_bytes.map(|b| b >> 30),
            Some(gigabytes),
            "memory after attempt {attempt}"
        );
        task = retried;
    }
}
