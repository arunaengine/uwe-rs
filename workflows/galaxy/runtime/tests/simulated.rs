//! Runs Galaxy tools and a Galaxy workflow with the simulator and checks their tasks, inputs
//! and outputs.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::{Path, PathBuf};

use galaxy_runtime::{GalaxyDriver, Options};
use serde_json::{Value as Json, json};
use workflow_graph::{
    Attempt, Driver, Executor, Files, Launch, LocalFiles, Outcome, OutputFile, Running, Simulator,
    execute,
};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// The folder of the tools-iuc fixtures of galaxy-parser, like `get_hrun.xml`.
fn iuc() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../parser/tests/fixtures")
}

/// The TES documents of a simulated run, in the order of the task ids.
fn tes(folder: &Path) -> Vec<Json> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(folder.join("tes"))
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    entries.sort_by_key(|path| {
        path.file_stem()
            .and_then(|stem| stem.to_str()?.parse::<u64>().ok())
    });
    (entries.iter())
        .map(|path| serde_json::from_str(&std::fs::read_to_string(path).expect("a TES file")))
        .collect::<Result<_, _>>()
        .expect("TES JSON")
}

/// The script of a task, from its TES inputs.
fn script(task: &Json) -> String {
    let inputs = task["inputs"].as_array().cloned().unwrap_or_default();
    let found = inputs.iter().find(|input| {
        input["path"]
            .as_str()
            .is_some_and(|path| path.ends_with("command.sh"))
    });
    found
        .and_then(|input| input["content"].as_str())
        .unwrap_or_default()
        .to_owned()
}

struct Simulated {
    tasks: Vec<Json>,
    results: Option<Json>,
    exported: Option<Json>,
}

fn simulate(target: PathBuf, job: Json) -> Result<Simulated, String> {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let inputs = folder.path().join("job.json");
    std::fs::write(&inputs, job.to_string()).expect("writes the job");
    let launch = Launch {
        target,
        inputs: Some(inputs),
        simulated: true,
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let options = Options {
        tools: vec![iuc()],
        ..Options::default()
    };
    let mut driver = GalaxyDriver::new(&launch, options).map_err(|error| error.message)?;
    let mut simulator = Simulator::new(folder.path());
    let execution = execute("galaxy", &mut driver, &mut simulator);
    if let Some(error) = execution.error {
        return Err(error.to_string());
    }
    Ok(Simulated {
        tasks: tes(folder.path()),
        results: driver.results(),
        exported: driver.exported(),
    })
}

#[test]
fn renders_tool_command() {
    let job = json!({"in_vcf": "in.vcf", "reference": "reference.fasta"});
    let ran = simulate(iuc().join("get_hrun.xml"), job).expect("a simulated run");
    assert_eq!(ran.tasks.len(), 1);
    let task = &ran.tasks[0];
    let script = script(task);
    assert!(
        script.contains("samtools faidx ref.fa && python '/galaxy/tool/get_hrun.py'"),
        "{script}"
    );
    assert!(
        script.contains("--out-vcf '/galaxy/job/outputs/out_vcf.vcf'"),
        "{script}"
    );
    let staged: Vec<&str> = (task["inputs"].as_array().into_iter().flatten())
        .filter_map(|input| input["path"].as_str())
        .collect();
    assert!(
        staged.contains(&"/galaxy/inputs/dataset_0.vcf"),
        "{staged:?}"
    );
    assert!(
        staged.contains(&"/galaxy/tool"),
        "the tool folder: {staged:?}"
    );
    assert_eq!(task["executors"][0]["image"], "debian:stable-slim");
    let exported = ran.exported.expect("exported outputs");
    assert_eq!(exported["out_vcf"]["class"], "File");
    assert_eq!(exported["out_vcf"]["basename"], "out_vcf.vcf");
    assert!(ran.results.is_some());
}

#[test]
fn filters_and_containers() {
    let job = json!({"input": "lines.txt", "header": "true"});
    let ran = simulate(fixture("count_lines.xml"), job).expect("a simulated run");
    let task = &ran.tasks[0];
    assert_eq!(
        task["executors"][0]["image"],
        "quay.io/biocontainers/coreutils:8.31--h14c3975_0"
    );
    let script = script(task);
    assert!(
        script
            .contains("wc -l < '/galaxy/inputs/dataset_0.txt' > '/galaxy/job/outputs/output.txt'"),
        "{script}"
    );
    assert!(script.contains("sed -i '1i lines'"), "the header: {script}");
}

/// Writes each output of a task in this folder.
struct Maker(PathBuf);

impl Executor for Maker {
    fn run(&mut self, attempt: Attempt) -> Running {
        let files = (attempt.task.outputs.iter())
            .map(|output| {
                let name = output.rsplit('/').next().unwrap_or(output);
                let location = self.0.join(name);
                std::fs::write(&location, "new").expect("writes an output");
                OutputFile {
                    path: output.clone(),
                    location: location.to_string_lossy().into_owned(),
                    ..OutputFile::default()
                }
            })
            .collect();
        Running::ended(Ok(Outcome {
            id: attempt.task.id,
            attempt: attempt.number,
            files,
            ..Outcome::default()
        }))
    }

    fn files(&self) -> Option<std::sync::Arc<dyn Files>> {
        Some(std::sync::Arc::new(LocalFiles))
    }
}

#[test]
fn keeps_existing_folders() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    std::fs::write(root.join("lines.txt"), "one\n").expect("writes the input");
    let job = json!({"input": root.join("lines.txt"), "header": "false"});
    std::fs::write(root.join("job.json"), job.to_string()).expect("writes the job");
    // A folder of the user has the name of an output file.
    let notes = root.join("out/output/output.txt/notes.txt");
    std::fs::create_dir_all(notes.parent().expect("a folder")).expect("makes the folder");
    std::fs::write(&notes, "mine").expect("writes the notes");
    let launch = Launch {
        target: fixture("count_lines.xml"),
        inputs: Some(root.join("job.json")),
        scratch: root.join("scratch"),
        output_dir: Some(root.join("out")),
        ..Launch::default()
    };
    let options = Options {
        print: false,
        ..Options::default()
    };
    let mut driver = GalaxyDriver::new(&launch, options).expect("a driver");
    let ended = execute("galaxy", &mut driver, &mut Maker(root.to_owned())).into_result();
    let kept = std::fs::read_to_string(&notes).ok();
    assert_eq!(kept.as_deref(), Some("mine"), "{ended:?}");
    let error = ended.expect_err("a folder is there").to_string();
    assert!(error.contains("is a folder"), "{error}");
}

#[test]
fn quotes_staged_names() {
    let job = json!({"input": "it's $(lines).txt", "header": "false"});
    let ran = simulate(fixture("count_lines.xml"), job).expect("a simulated run");
    let script = script(&ran.tasks[0]);
    assert!(
        script.contains("wc -l < '/galaxy/inputs/dataset_0.txt'"),
        "{script}"
    );
    assert!(!script.contains("it's"), "{script}");
}

#[test]
fn runs_workflow_steps() {
    let job = json!({"variants": "calls.vcf", "reference": "ref.fasta", "with_header": true});
    let ran = simulate(fixture("annotate.ga"), job).expect("a simulated run");
    assert_eq!(ran.tasks.len(), 2, "one task per tool step");
    assert_eq!(ran.tasks[0]["name"], "annotate");
    assert_eq!(ran.tasks[1]["name"], "count");
    let second = &ran.tasks[1];
    let sources: Vec<&str> = (second["inputs"].as_array().into_iter().flatten())
        .filter_map(|input| input["url"].as_str())
        .collect();
    assert!(
        sources
            .iter()
            .any(|url| url.ends_with("outputs/out_vcf.vcf")),
        "the count reads the annotated file: {sources:?}"
    );
    assert!(
        script(second).contains("sed -i"),
        "the parameter input sets header"
    );
    let exported = ran.exported.expect("exported outputs");
    assert_eq!(exported["lines"]["basename"], "output.txt");
    assert_eq!(exported["annotated"]["basename"], "out_vcf.vcf");
}

/// A dataset from an address has the datatype that the name of its file gives.
#[test]
fn types_address_datasets() {
    let address = "aruna://bucket/dir/my%20calls.vcf?version=v7&node=a/b.c";
    let job = json!({"variants": address, "reference": "ref.fasta", "with_header": true});
    let ran = simulate(fixture("annotate.ga"), job).expect("a simulated run");
    let inputs = ran.tasks[0]["inputs"].as_array().expect("inputs");
    let path = (inputs.iter().find(|input| input["url"] == address))
        .and_then(|input| input["path"].as_str());
    assert_eq!(path, Some("/galaxy/inputs/dataset_0.vcf"), "{inputs:?}");
}

#[test]
fn describes_inputs() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let launch = |target: PathBuf| Launch {
        target,
        simulated: true,
        scratch: folder.path().to_owned(),
        ..Launch::default()
    };
    let options = Options {
        tools: vec![iuc()],
        ..Options::default()
    };
    let mut tool =
        GalaxyDriver::new(&launch(iuc().join("get_hrun.xml")), options.clone()).expect("a tool");
    let inputs = tool.inputs().expect("inputs").expect("a schema");
    assert_eq!(inputs.schema["properties"]["in_vcf"]["format"], "file-path");
    assert_eq!(inputs.schema["required"], json!(["in_vcf", "reference"]));
    let outputs = tool.outputs().expect("outputs").expect("a schema");
    assert_eq!(outputs["required"], json!(["out_vcf"]));
    let mut workflow =
        GalaxyDriver::new(&launch(fixture("annotate.ga")), options).expect("a workflow");
    let inputs = workflow.inputs().expect("inputs").expect("a schema");
    assert_eq!(
        inputs.schema["properties"]["with_header"]["type"],
        "boolean"
    );
    assert_eq!(inputs.schema["required"], json!(["variants", "reference"]));
    let outputs = workflow.outputs().expect("outputs").expect("a schema");
    assert_eq!(outputs["required"], json!(["annotated", "lines"]));
}

/// A workflow of `steps` in `folder`, beside a copy of the count_lines tool.
fn workflow(folder: &Path, steps: Json) -> PathBuf {
    let tool = folder.join("count_lines.xml");
    std::fs::copy(fixture("count_lines.xml"), tool).expect("copies the tool");
    let path = folder.join("workflow.ga");
    let text = json!({"a_galaxy_workflow": "true", "name": "w", "steps": steps});
    std::fs::write(&path, text.to_string()).expect("writes the workflow");
    path
}

#[test]
fn refuses_broken_workflows() {
    let input = json!({"id": 0, "type": "data_input", "label": "lines", "tool_state": "{}"});
    let step = |id: u64, from: u64, output: &str, label: &str| {
        json!({"id": id, "type": "tool", "tool_id": "count_lines", "tool_version": "1.0",
            "tool_state": "{}", "input_connections": {"input": {"id": from, "output_name": output}},
            "workflow_outputs": [{"output_name": "output", "label": label}]})
    };
    let cases = [
        (
            json!({"0": input, "1": step(1, 0, "output", "a"), "2": step(2, 1, "missing", "b")}),
            "step 1 has no output missing",
        ),
        (
            json!({"0": input, "1": step(1, 2, "output", "a"), "2": step(2, 1, "output", "b")}),
            "read from each other in a cycle",
        ),
        (
            json!({"0": input, "1": step(1, 0, "output", "../outside")}),
            "is not a plain file name",
        ),
    ];
    for (steps, expected) in cases {
        let folder = tempfile::tempdir().expect("a temporary directory");
        let target = workflow(folder.path(), steps);
        let Err(error) = simulate(target, json!({"lines": "lines.txt"})) else {
            panic!("the run should fail: {expected}");
        };
        assert!(error.contains(expected), "{error}");
    }
}

/// A tool that reads one file and a list of files.
const JOIN: &str = r#"<tool id="join" name="Join" version="1.0" profile="22.05">
    <command><![CDATA[join.py --one '$one' --all '$all' > '$output']]></command>
    <inputs><param name="one" type="data"/><param name="all" type="data" multiple="true"/></inputs>
    <outputs><data name="output" format="txt"/></outputs>
</tool>"#;

#[test]
fn refuses_mapped_collections() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    std::fs::write(folder.path().join("join.xml"), JOIN).expect("writes the tool");
    let target = |one: u64, all: u64| {
        let link = |id: u64| json!({"id": id, "output_name": "output"});
        let steps = json!({
            "0": {"id": 0, "type": "data_collection_input", "label": "samples", "tool_state": "{}"},
            "1": {"id": 1, "type": "data_input", "label": "lines", "tool_state": "{}"},
            "2": {"id": 2, "type": "tool", "tool_id": "count_lines", "tool_version": "1.0",
                "tool_state": "{}", "input_connections": {"input": link(1)}},
            "3": {"id": 3, "type": "tool", "tool_id": "join", "tool_version": "1.0",
                "tool_state": "{}", "input_connections": {"one": link(one), "all": link(all)}},
        });
        workflow(folder.path(), steps)
    };
    let two = json!({"samples": ["a.txt", "b.txt"], "lines": "lines.txt"});
    let ran = simulate(target(2, 0), two.clone()).expect("a list input takes every file");
    let script = script(&ran.tasks[1]);
    assert_eq!(script.matches("/galaxy/inputs/").count(), 3, "{script}");
    let one = json!({"samples": ["a.txt"], "lines": "lines.txt"});
    let ran = simulate(target(0, 2), one).expect("one file fits an input of one file");
    assert_eq!(ran.tasks.len(), 2);

    // The step that gets the collection waits for another step, but the run must not start.
    let inputs = folder.path().join("job.json");
    std::fs::write(&inputs, two.to_string()).expect("writes the job");
    let launch = Launch {
        target: target(0, 2),
        inputs: Some(inputs),
        simulated: true,
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let mut driver = GalaxyDriver::new(&launch, Options::default()).expect("a workflow");
    let error = driver.start().expect_err("no task may start").message;
    assert!(
        error.contains("join: the input one takes one file but gets 2"),
        "{error}"
    );
}
