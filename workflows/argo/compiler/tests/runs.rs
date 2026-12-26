//! Runs small Argo workflows natively and compiled into wir, and compares what the runs did:
//! their tasks, how they ended and the files they delivered.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::{Path, PathBuf};

use workflow_graph::{Attempt, Driver, Executor, Launch, Outcome, OutputFile, Running, execute};

/// Writes the Argo workflow of `spec` into `root`.
fn workflow(root: &Path, spec: &str) -> PathBuf {
    let target = root.join("workflow.yaml");
    let text = format!(
        "apiVersion: argoproj.io/v1alpha1\nkind: Workflow\nmetadata: {{name: runs}}\nspec:\n{spec}"
    );
    std::fs::write(&target, text).unwrap();
    target
}

/// Compiles a workflow fully into wir, next to it.
fn compiled(file: &Path, configs: &[PathBuf]) -> PathBuf {
    let root = file.parent().unwrap();
    let compiled = argo_compiler::compile(file, configs, root).unwrap();
    assert!(compiled.full(), "{:?}", compiled.kept);
    let target = root.join("compiled.wir.json");
    std::fs::write(&target, serde_json::to_string(&compiled.document).unwrap()).unwrap();
    target
}

fn launch(target: &Path, output: &Path) -> Launch {
    Launch {
        target: target.to_owned(),
        scratch: output.with_extension("scratch"),
        output_dir: Some(output.to_owned()),
        ..Launch::default()
    }
}

/// Runs each task by writing its command into each of its outputs; tasks whose name holds
/// `fails` exit with 1, and the first task whose name holds `breaks` cannot run; the first
/// `tails` tasks whose name holds `flip` print `tails`, later ones `heads`.
struct Writer {
    folder: PathBuf,
    fails: &'static str,
    breaks: &'static str,
    broke: bool,
    tails: usize,
}

impl Writer {
    fn new(folder: PathBuf) -> Writer {
        Writer {
            folder,
            fails: "\0",
            breaks: "\0",
            broke: false,
            tails: 0,
        }
    }
}

impl Writer {
    fn said(&mut self, task: &workflow_graph::Task) -> String {
        if !task.name.contains("flip") {
            return "out\n".into();
        }
        let tails = self.tails > 0;
        self.tails = self.tails.saturating_sub(1);
        match tails {
            true => "tails\n".into(),
            false => "heads\n".into(),
        }
    }
}

impl Executor for Writer {
    fn files(&self) -> Option<std::sync::Arc<dyn workflow_graph::Files>> {
        Some(std::sync::Arc::new(workflow_graph::LocalFiles))
    }

    fn run(&mut self, attempt: Attempt) -> Running {
        let task = &attempt.task;
        if task.name.contains(self.breaks) && !std::mem::replace(&mut self.broke, true) {
            let error = workflow_graph::ExecuteError::Machine {
                task: task.name.clone(),
                message: "the node went away".into(),
            };
            return Running::ended(Err(error));
        }
        std::fs::create_dir_all(&self.folder).unwrap();
        let files = (task.outputs.iter())
            .map(|output| {
                let name = output.trim_matches('/').replace('/', "-");
                let location = self
                    .folder
                    .join(format!("{}-{}-{name}", task.id, attempt.number));
                let directory = output.ends_with("tree");
                match directory {
                    true => {
                        std::fs::create_dir_all(&location).unwrap();
                        std::fs::write(location.join("made.txt"), "new").unwrap();
                    }
                    false => std::fs::write(&location, task.command.join(" ")).unwrap(),
                }
                OutputFile {
                    path: output.trim_start_matches('/').to_owned(),
                    location: location.to_string_lossy().into_owned(),
                    directory,
                    ..OutputFile::default()
                }
            })
            .collect();
        Running::ended(Ok(Outcome {
            id: task.id,
            attempt: attempt.number,
            exit_code: i32::from(task.name.contains(self.fails)),
            stdout: self.said(task),
            files,
            ..Outcome::default()
        }))
    }
}

/// How a run ended, and the names of its tasks, sorted.
fn ran(driver: &mut dyn Driver, executor: &mut dyn Executor) -> (Result<(), String>, Vec<String>) {
    let execution = execute("runs", driver, executor);
    let mut names: Vec<String> = (execution.graph.nodes.iter())
        .map(|node| node.task.name.clone())
        .collect();
    names.sort();
    let ended = execution
        .into_result()
        .map(|_| ())
        .map_err(|e| e.to_string());
    (ended, names)
}

/// The native and the compiled run of a workflow: how each ended and its task names.
type Both = (
    (Result<(), String>, Vec<String>),
    (Result<(), String>, Vec<String>),
);

fn both(root: &Path, file: &Path, configs: &[PathBuf], writer: fn(PathBuf) -> Writer) -> Both {
    let services = argo_runtime::Services::default();
    let mut alone = launch(file, &root.join("native"));
    alone.configs = configs.to_vec();
    let mut native = argo_runtime::load_driver(&alone, services.clone()).unwrap();
    let one = ran(&mut native, &mut writer(root.join("files")));
    let document = compiled(file, configs);
    let settings = wir_runtime::Settings {
        print: false,
        adapters: wir_runtime::argo::register(Default::default(), services),
        ..Default::default()
    };
    let wir = launch(&document, &root.join("wir"));
    let mut compiled = wir_runtime::WirDriver::new(&wir, settings).unwrap();
    let other = ran(&mut compiled, &mut writer(root.join("files")));
    (one, other)
}

/// The files below a folder, by relative path.
fn files(folder: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut open = vec![folder.to_owned()];
    while let Some(next) = open.pop() {
        for entry in std::fs::read_dir(&next).into_iter().flatten().flatten() {
            match entry.path().is_dir() {
                true => open.push(entry.path()),
                false => found.push(
                    entry
                        .path()
                        .strip_prefix(folder)
                        .unwrap()
                        .display()
                        .to_string(),
                ),
            }
        }
    }
    found.sort();
    found
}

const ARTIFACTS: &str = r#"  entrypoint: main
  templates:
  - name: main
    steps:
    - - {name: make, template: make}
    - - name: use
        template: use
        arguments: {artifacts: [{name: data, from: "{{steps.make.outputs.artifacts.data}}"}]}
  - name: make
    container: {image: alpine:3.20, command: [sh, -c, "echo hi > /tmp/data"]}
    outputs: {artifacts: [{name: data, path: /tmp/data, archive: {none: {}}}]}
  - name: use
    inputs: {artifacts: [{name: data, path: /in/data}]}
    container: {image: alpine:3.20, command: [cat, /in/data]}
"#;

#[test]
fn delivers_output_artifacts() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let file = workflow(root, ARTIFACTS);
    let ((one, _), (other, _)) = both(root, &file, &[], Writer::new);
    one.unwrap();
    other.unwrap();
    let native = files(&root.join("native"));
    assert!(!native.is_empty(), "the native run delivers its artifacts");
    assert_eq!(files(&root.join("wir")), native);
}

const BREAKS: &str = r#"  entrypoint: main
  templates:
  - name: main
    steps:
    - - {name: breaks, template: say}
    - - {name: after, template: say}
  - name: say
    retryStrategy: {limit: 1, retryPolicy: Always}
    container: {image: alpine:3.20, command: [echo, hi]}
"#;

#[test]
fn retries_execution_errors() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let file = workflow(root, BREAKS);
    let breaking = |folder| Writer {
        breaks: "breaks",
        ..Writer::new(folder)
    };
    let (one, other) = both(root, &file, &[], breaking);
    one.0.as_ref().unwrap();
    assert_eq!(other, one);
}

const LIBRARY: &str = r#"apiVersion: argoproj.io/v1alpha1
kind: WorkflowTemplate
metadata: {name: library}
spec:
  entrypoint: main
  templates:
  - name: main
    steps:
    - - {name: hello, template: say, arguments: {parameters: [{name: text, value: "{{workflow.name}}-x"}]}}
  - name: say
    inputs: {parameters: [{name: text}]}
    container: {image: alpine:3.20, command: [echo, "{{inputs.parameters.text}}"]}
"#;

#[test]
fn reads_config_templates() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    // The config sits outside the folder of the workflow, whose templates Argo reads anyway.
    std::fs::create_dir_all(root.join("flow")).unwrap();
    let file = workflow(
        &root.join("flow"),
        "  workflowTemplateRef: {name: library}\n",
    );
    let configs = root.join("library.yaml");
    std::fs::write(&configs, LIBRARY).unwrap();
    let (one, other) = both(root, &file, &[configs], Writer::new);
    one.0.as_ref().unwrap();
    assert_eq!(one.1.len(), 1, "{one:?}");
    assert_eq!(other, one);
}

const EMPTY: &str = r#"  entrypoint: main
  templates:
  - name: main
    steps:
    - - {name: none, template: say, withItems: [], arguments: {parameters: [{name: text, value: "{{item}}"}]}}
    - - {name: after, template: say}
  - name: say
    inputs: {parameters: [{name: text, value: x}]}
    container: {image: alpine:3.20, command: [echo, "{{inputs.parameters.text}}"]}
"#;

#[test]
fn loops_without_items() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let file = workflow(root, EMPTY);
    let (one, other) = both(root, &file, &[], Writer::new);
    one.0.as_ref().unwrap();
    assert_eq!(one.1, ["runs[1].after"]);
    assert_eq!(other, one);
}

const REGIONS: &str = r#"  entrypoint: main
  templates:
  - name: main
    steps:
    - - name: cut
        template: cut
        withItems: [{chrom: chr1, start: 1000000, end: 5000000, files: [a, b]}]
        arguments: {parameters: [{name: region, value: "{{item.chrom}}:{{item.start}}-{{item.end}} {{item.files}}"}]}
  - name: cut
    inputs: {parameters: [{name: region}]}
    container: {image: alpine:3.20, command: [echo, "{{inputs.parameters.region}}"]}
    outputs: {artifacts: [{name: out, path: /tmp/out, archive: {none: {}}}]}
"#;

#[test]
fn keeps_item_fields() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let file = workflow(root, REGIONS);
    let (one, other) = both(root, &file, &[], Writer::new);
    one.0.as_ref().unwrap();
    assert_eq!(other, one);
    let commands = ["native", "wir"].map(|run| {
        let delivered = files(&root.join(run));
        std::fs::read_to_string(root.join(run).join(&delivered[0])).unwrap()
    });
    assert_eq!(commands, [r#"echo chr1:1000000-5000000 ["a","b"]"#; 2]);
}

const SKIPPED: &str = r#"  entrypoint: main
  templates:
  - name: main
    steps:
    - - {name: produce, template: make, when: "1 == 2"}
    - - name: use
        template: say
        arguments: {parameters: [{name: text, value: "{{steps.produce.outputs.parameters.out}}"}]}
  - name: make
    container: {image: alpine:3.20, command: [sh, -c, "echo made > /tmp/out"]}
    outputs: {parameters: [{name: out, valueFrom: {path: /tmp/out, default: fallback}}]}
  - name: say
    inputs: {parameters: [{name: text}]}
    container: {image: alpine:3.20, command: [echo, "{{inputs.parameters.text}}"]}
"#;

#[test]
fn reads_skipped_defaults() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let file = workflow(root, SKIPPED);
    let (one, other) = both(root, &file, &[], Writer::new);
    one.0.as_ref().unwrap();
    assert_eq!(one.1, ["runs[1].use"]);
    assert_eq!(other, one);
}

const CONTINUES: &str = r#"  entrypoint: main
  templates:
  - name: main
    steps:
    - - {name: breaks, template: say, continueOn: {error: true}}
    - - {name: after, template: say}
  - name: say
    container: {image: alpine:3.20, command: [echo, hi]}
"#;

#[test]
fn continues_on_errors() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let file = workflow(root, CONTINUES);
    let breaking = |folder| Writer {
        breaks: "breaks",
        ..Writer::new(folder)
    };
    let (one, other) = both(root, &file, &[], breaking);
    one.0.as_ref().unwrap();
    assert_eq!(one.1, ["runs[0].breaks", "runs[1].after"]);
    assert_eq!(other, one);
}

const COINFLIP: &str = r#"  entrypoint: coinflip
  templates:
  - name: coinflip
    steps:
    - - {name: flip, template: say}
    - - {name: heads, template: say, when: "{{steps.flip.outputs.result}} == heads"}
      - {name: tails, template: coinflip, when: "{{steps.flip.outputs.result}} == tails"}
  - name: say
    container: {image: alpine:3.20, command: [echo, hi]}
"#;

#[test]
fn recurses_in_rounds() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let file = workflow(root, COINFLIP);
    let flipping = |folder| Writer {
        tails: 2,
        ..Writer::new(folder)
    };
    let (one, other) = both(root, &file, &[], flipping);
    one.0.as_ref().unwrap();
    assert_eq!(one.1.len(), 4, "three flips and heads: {one:?}");
    assert_eq!(other, one);
}

const CONSUMER: &str = r#"  entrypoint: main
  templates:
  - name: main
    dag:
      tasks:
      - {name: producer, template: make, when: "1 == 2"}
      - name: consumer
        template: say
        depends: "producer.Succeeded || producer.Skipped"
        arguments: {parameters: [{name: text, value: "{{tasks.producer.outputs.parameters.out}}"}]}
  - name: make
    container: {image: alpine:3.20, command: [sh, -c, "echo made > /tmp/out"]}
    outputs: {parameters: [{name: out, valueFrom: {path: /tmp/out}}]}
  - name: say
    inputs: {parameters: [{name: text, default: fallback}]}
    container: {image: alpine:3.20, command: [echo, "{{inputs.parameters.text}}"]}
"#;

#[test]
fn uses_consumer_defaults() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let file = workflow(root, CONSUMER);
    let (one, other) = both(root, &file, &[], Writer::new);
    one.0.as_ref().unwrap();
    assert_eq!(one.1, ["runs.consumer"]);
    assert_eq!(other, one);
}

const INHERITED: &str = r#"  entrypoint: main
  templates:
  - name: main
    dag:
      tasks:
      - {name: bad, template: say}
      - {name: b, template: say, depends: bad.Succeeded}
      - {name: c, template: say, depends: bad.Failed}
  - name: say
    container: {image: alpine:3.20, command: [echo, hi]}
"#;

#[test]
fn targets_inherit_failures() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let file = workflow(root, INHERITED);
    let failing = |folder| Writer {
        fails: "bad",
        ..Writer::new(folder)
    };
    let (one, other) = both(root, &file, &[], failing);
    assert!(one.0.is_err(), "target b inherits the failure: {one:?}");
    assert_eq!(other.1, one.1);
    assert!(other.0.is_err(), "{other:?}");
}

#[test]
fn reads_config_folders() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    std::fs::create_dir_all(root.join("flow")).unwrap();
    std::fs::create_dir_all(root.join("templates")).unwrap();
    let spec = "  workflowTemplateRef: {name: library}\n";
    let file = workflow(&root.join("flow"), spec);
    std::fs::write(root.join("templates/library.yaml"), LIBRARY).unwrap();
    let (one, other) = both(root, &file, &[root.join("templates")], Writer::new);
    one.0.as_ref().unwrap();
    assert_eq!(other, one);
}

const RECOVERED: &str = r#"  entrypoint: main
  templates:
  - name: main
    dag:
      tasks:
      - {name: bad, template: say}
      - {name: b, template: say, depends: bad.Failed}
      - {name: c, template: say, depends: b.Failed}
  - name: say
    container: {image: alpine:3.20, command: [echo, hi]}
"#;

#[test]
fn targets_inherit_recoveries() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let file = workflow(root, RECOVERED);
    let failing = |folder| Writer {
        fails: "bad",
        ..Writer::new(folder)
    };
    let (one, other) = both(root, &file, &[], failing);
    one.0.as_ref().unwrap();
    assert_eq!(one.1, ["runs.b", "runs.bad"]);
    assert_eq!(other, one);
}

/// Artifacts that go to folders which exist: a folder merges, and a file replaces no folder.
#[test]
fn keeps_existing_files() {
    let mut problems = Vec::new();
    for (path, merges) in [("/tmp/tree", true), ("/tmp/note", false)] {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let file = root.join("workflow.yaml");
        let text = format!(
            "apiVersion: argoproj.io/v1alpha1\nkind: Workflow\nmetadata: {{name: one}}\nspec:\n  \
             entrypoint: make\n  templates:\n  - name: make\n    \
             container: {{image: alpine:3.20, command: [make]}}\n    \
             outputs: {{artifacts: [{{name: out, path: {path}, archive: {{none: {{}}}}}}]}}\n"
        );
        std::fs::write(&file, text).unwrap();
        let places = ["native", "wir"].map(|way| root.join(way).join("one/out"));
        for place in &places {
            std::fs::create_dir_all(place).unwrap();
            std::fs::write(place.join("notes.txt"), "mine").unwrap();
        }
        let (native, compiled) = both(root, &file, &[], Writer::new);
        let wanted: &[&str] = match merges {
            true => &["made.txt", "notes.txt"],
            false => &["notes.txt"],
        };
        for (place, (ended, _)) in places.iter().zip([native, compiled]) {
            let found = files(place);
            if found != wanted || ended.is_ok() != merges {
                problems.push(format!(
                    "{path} at {}: {found:?}, {ended:?}",
                    place.display()
                ));
            }
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

const CALLED_BRANCHES: &str = r#"  entrypoint: main
  templates:
  - name: main
    steps:
    - - name: run
        template: sub
  - name: sub
    dag:
      failFast: false
      tasks:
      - {name: check, template: say}
      - {name: prepare, template: say}
      - {name: publish, template: say, depends: prepare.Succeeded}
  - name: say
    container: {image: alpine:3.20, command: [echo, hi]}
"#;

#[test]
fn finishes_called_branches() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let file = workflow(root, CALLED_BRANCHES);
    let failing = |folder| Writer {
        fails: "check",
        ..Writer::new(folder)
    };
    let (one, other) = both(root, &file, &[], failing);
    assert!(one.0.is_err(), "{one:?}");
    assert_eq!(
        one.1,
        [
            "runs[0].run.check",
            "runs[0].run.prepare",
            "runs[0].run.publish"
        ]
    );
    assert!(other.0.is_err(), "{other:?}");
    assert_eq!(other.1, one.1);
}
