//! Runs the WDL demos with the simulator and checks their tasks, inputs and outputs.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::{Path, PathBuf};

use serde_json::{Value as Json, json};
use wdl_runtime::{Options, WdlDriver};
use workflow_graph::{
    Driver, Files, Launch, LocalFiles, Order, RunOptions, Simulator, Task, execute_with,
};

fn demo(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../demo/wdl")
        .join(name)
}

/// What a simulated run gave: its tasks in the order they were asked for, and its outputs.
struct Simulated {
    tasks: Vec<Task>,
    /// The output patterns of each task.
    patterns: Vec<Vec<String>>,
    outputs: Json,
}

fn simulate(launch: Launch, order: Order) -> Result<Simulated, String> {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let launch = Launch {
        simulated: true,
        scratch: folder.path().join("scratch"),
        ..launch
    };
    let mut driver = WdlDriver::new(&launch, Options::default()).map_err(|error| error.message)?;
    let mut simulator = Simulator::new(folder.path());
    let options = RunOptions {
        max_pending: 8,
        order,
    };
    let execution = execute_with("wdl", &mut driver, &mut simulator, &options);
    if let Some(error) = execution.error {
        return Err(error.to_string());
    }
    let mut tasks = Vec::new();
    let mut patterns = Vec::new();
    let mut entries: Vec<PathBuf> = std::fs::read_dir(folder.path().join("tes"))
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    entries.sort_by_key(|path| {
        path.file_stem()
            .and_then(|stem| stem.to_str()?.parse::<u64>().ok())
    });
    for path in entries {
        let document: Json =
            serde_json::from_str(&std::fs::read_to_string(path).expect("a TES file"))
                .expect("JSON");
        let outputs = document["outputs"].as_array().cloned().unwrap_or_default();
        let paths = outputs.iter().filter_map(|output| output["path"].as_str());
        patterns.push(
            paths
                .map(|path| path.rsplit("/work/").next().unwrap_or(path).to_owned())
                .collect(),
        );
        tasks.push(Task {
            name: document["name"].as_str().unwrap_or_default().to_owned(),
            ..Task::default()
        });
    }
    let outputs = driver.results().unwrap_or(Json::Null);
    Ok(Simulated {
        tasks,
        patterns,
        outputs,
    })
}

fn launch(name: &str) -> Launch {
    Launch {
        target: demo(name),
        ..Launch::default()
    }
}

fn names(run: &Simulated) -> Vec<String> {
    let mut names: Vec<String> = run.tasks.iter().map(|task| task.name.clone()).collect();
    names.sort();
    names
}

#[test]
fn runs_hello() {
    let run = simulate(launch("hello.wdl"), Order::AsAsked).expect("a simulated run");
    assert_eq!(names(&run), ["say_hello"]);
    let outputs = run.outputs.as_object().expect("an output object");
    assert!(
        outputs["hello.greeting_file"]
            .as_str()
            .is_some_and(|path| path.ends_with("greeting.txt")),
        "{outputs:?}"
    );
    assert!(outputs.contains_key("hello.message"), "{outputs:?}");
}

#[test]
fn scatters_names() {
    for order in [Order::AsAsked, Order::Reversed] {
        let run = simulate(launch("scatter.wdl"), order).expect("a simulated run");
        assert_eq!(
            names(&run),
            ["collect", "greet (0)", "greet (1)", "greet (2)"]
        );
        assert!(
            run.outputs["scatter_names.all"]
                .as_str()
                .is_some_and(|path| path.ends_with("all.txt"))
        );
    }
    let mut empty = launch("scatter.wdl");
    empty.params = Vec::new();
    let folder = tempfile::tempdir().expect("a temporary directory");
    let inputs = folder.path().join("inputs.json");
    std::fs::write(&inputs, json!({"scatter_names.names": []}).to_string()).expect("writes inputs");
    empty.inputs = Some(inputs);
    let run = simulate(empty, Order::AsAsked).expect("a simulated run");
    assert_eq!(names(&run), ["collect"]);
}

#[test]
fn branches_on_conditions() {
    let run = simulate(launch("conditional.wdl"), Order::AsAsked).expect("a simulated run");
    assert_eq!(names(&run), ["shout"]);
    let mut quiet = launch("conditional.wdl");
    quiet.params = vec![
        ("loud".into(), "false".into()),
        ("text".into(), "psst".into()),
    ];
    let run = simulate(quiet, Order::AsAsked).expect("a simulated run");
    assert!(run.tasks.is_empty());
    assert_eq!(run.outputs, json!({"conditional.result": "psst"}));
}

#[test]
fn describes_schemas() {
    let mut driver = WdlDriver::new(&launch("scatter.wdl"), Options::default()).expect("a driver");
    let inputs = driver.inputs().expect("inputs").expect("a schema");
    assert_eq!(
        inputs.schema["properties"]["names"],
        json!({"type": "array", "items": {"type": "string"}})
    );
    assert_eq!(inputs.schema.get("required"), None);
    let outputs = driver.outputs().expect("outputs").expect("a schema");
    assert_eq!(
        outputs["properties"]["all"],
        json!({"type": "string", "format": "file-path"})
    );
    assert_eq!(outputs["required"], json!(["all", "count"]));
}

#[test]
fn rejects_unknown_inputs() {
    let mut wrong = launch("hello.wdl");
    wrong.params = vec![("greting".into(), "Hi".into())];
    let error = simulate(wrong, Order::AsAsked).err().expect("an error");
    assert!(error.contains("no input `greting`"), "{error}");
}

#[test]
fn reports_analysis_errors() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let path = folder.path().join("broken.wdl");
    std::fs::write(&path, "version 1.2\nworkflow w {\n  Int x = \"text\"\n}\n").expect("writes");
    let error = WdlDriver::new(
        &Launch {
            target: path,
            ..Launch::default()
        },
        Options::default(),
    )
    .err()
    .expect("an error");
    assert!(error.message.contains("broken.wdl:3"), "{}", error.message);
}

#[test]
fn plans_task_outputs() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let path = folder.path().join("pick.wdl");
    let document = "version 1.2\ntask pick {\n  command <<<\n    touch a.csv b.csv\n  >>>\n  output {\n    Array[File] csvs = glob(\"*.csv\")\n    File first = csvs[0]\n    Boolean same = read_string(\"a.csv\") == read_string(\"b.csv\")\n  }\n}\n";
    std::fs::write(&path, document).expect("writes");
    let run = simulate(
        Launch {
            target: path,
            ..Launch::default()
        },
        Order::AsAsked,
    )
    .expect("a simulated run");
    assert_eq!(run.outputs["pick.same"], json!(true));
    assert!(
        run.outputs["pick.first"]
            .as_str()
            .is_some_and(|path| path.ends_with("a.csv")),
        "{}",
        run.outputs
    );
    assert_eq!(run.patterns, [["*.csv", "a.csv", "b.csv"]]);
}

#[test]
fn exports_typed_outputs() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let launch = Launch {
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..launch("scatter.wdl")
    };
    let mut driver = WdlDriver::new(&launch, Options::default()).expect("a driver");
    assert_eq!(driver.exported(), None, "no outputs before the run");
    let mut simulator = Simulator::new(folder.path());
    let options = RunOptions {
        max_pending: 8,
        order: Order::AsAsked,
    };
    let execution = execute_with("wdl", &mut driver, &mut simulator, &options);
    assert!(execution.error.is_none(), "{:?}", execution.error);
    let exported = driver.exported().expect("the outputs");
    let all = &exported["all"];
    assert_eq!(all["class"], "File", "{exported}");
    assert_eq!(all["basename"], "all.txt");
    let results = driver.results().expect("the results");
    assert_eq!(all["location"], results["scatter_names.all"]);
    assert!(exported["count"].is_i64(), "{exported}");
}

/// Shows a file and its index, and gives the file and its name back.
const ADDRESSES: &str = "version 1.1\n\ntask show {\n  input { File reads File index }\n  \
    command <<< cat '~{reads}' '~{index}' >>>\n}\n\n\
    workflow check {\n  input { File reads File index }\n  \
    call show { input: reads = reads, index = index }\n  \
    output { String name = basename(reads, \".fastq\") File same = reads }\n}\n";

/// Files from addresses are staged and delivered by the names of the files.
#[test]
fn names_address_files() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    let reads = "aruna://bucket/dir/my%20reads.fastq?version=v7&node=a/b";
    let index = "aruna://bucket/dir/my%20reads.fastq.idx?version=v8";
    std::fs::write(root.join("check.wdl"), ADDRESSES).expect("writes the document");
    let inputs = json!({"check.reads": reads, "check.index": index});
    std::fs::write(root.join("inputs.json"), inputs.to_string()).expect("writes the inputs");
    let launch = Launch {
        target: root.join("check.wdl"),
        inputs: Some(root.join("inputs.json")),
        output_dir: Some(root.join("out")),
        scratch: root.join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = WdlDriver::new(&launch, Options::default()).expect("a driver");
    let mut simulator = Simulator::new(&root.join("simulator"));
    let options = RunOptions {
        max_pending: 8,
        order: Order::AsAsked,
    };
    let execution = execute_with("wdl", &mut driver, &mut simulator, &options);
    assert!(execution.error.is_none(), "{:?}", execution.error);
    let staged: Vec<(&str, &str)> = (execution.graph.nodes[0].task.inputs.iter())
        .filter(|input| !input.source.is_empty())
        .map(|input| (input.path.as_str(), input.source.as_str()))
        .collect();
    assert_eq!(
        staged,
        [
            (".wdl/inputs/0/my reads.fastq", reads),
            (".wdl/inputs/0/my reads.fastq.idx", index)
        ]
    );
    let exported = driver.exported().expect("the outputs");
    assert_eq!(exported["name"], "my reads");
    assert_eq!(exported["same"]["basename"], "my reads.fastq", "{exported}");
}

/// Writes its words with `write_lines` for a task that reads them.
const WRITTEN: &str = "version 1.1\n\ntask show {\n  input { File lines }\n  \
    command <<< cat ~{lines} >>>\n  output { String said = read_string(stdout()) }\n}\n\n\
    workflow written {\n  input { Array[String] words }\n  \
    call show { input: lines = write_lines(words) }\n}\n";

#[test]
fn keeps_scratch_apart() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    std::fs::write(folder.path().join("written.wdl"), WRITTEN).expect("writes the document");
    let mut drivers = Vec::new();
    let mut tasks = Vec::new();
    for word in ["first", "second"] {
        let inputs = folder.path().join(format!("{word}.json"));
        let given = json!({"written.words": [word]}).to_string();
        std::fs::write(&inputs, given).expect("writes the inputs");
        let launch = Launch {
            target: folder.path().join("written.wdl"),
            inputs: Some(inputs),
            scratch: folder.path().join("scratch"),
            ..Launch::default()
        };
        let mut driver = WdlDriver::new(&launch, Options::default()).expect("a driver");
        tasks.push(driver.start().expect("the first tasks"));
        drivers.push(driver);
    }
    for (word, started) in ["first", "second"].into_iter().zip(tasks) {
        let [task] = started.as_slice() else {
            panic!("one task: {started:?}");
        };
        let written = (task.inputs.iter())
            .find(|input| input.source.contains("written"))
            .expect("the written file");
        let text = std::fs::read_to_string(&written.source).expect("reads the written file");
        assert_eq!(text, format!("{word}\n"), "{}", written.source);
    }
}

#[test]
fn keeps_delivered_sources() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let document = "version 1.1\n\nworkflow pass {\n  input { File given }\n  \
        output { File result = given }\n}\n";
    std::fs::write(folder.path().join("pass.wdl"), document).expect("writes the document");
    let out = folder.path().join("out");
    let data = out.join("result").join("data.txt");
    std::fs::create_dir_all(data.parent().expect("a folder")).expect("makes the folder");
    std::fs::write(&data, "kept\n").expect("writes the data");
    let inputs = folder.path().join("inputs.json");
    let given = json!({"pass.given": data.to_string_lossy()}).to_string();
    std::fs::write(&inputs, given).expect("writes the inputs");
    let launch = Launch {
        target: folder.path().join("pass.wdl"),
        inputs: Some(inputs),
        scratch: folder.path().join("scratch"),
        output_dir: Some(out),
        ..Launch::default()
    };
    let options = Options {
        print: false,
        ..Options::default()
    };
    let mut driver = WdlDriver::new(&launch, options).expect("a driver");
    assert!(driver.start().expect("starts").is_empty(), "no calls");
    driver.finish().expect("finishes");
    let deliveries = driver.deliveries();
    assert!(
        deliveries.iter().all(|item| item.location != item.target),
        "a delivery onto its own source: {deliveries:?}"
    );
    let results = driver.results().expect("the results");
    assert_eq!(results["pass.result"], json!(data.to_string_lossy()));
}

#[test]
fn keeps_existing_files() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    let write = |name: &str, text: &str| {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("makes the folder");
        std::fs::write(&path, text).expect("writes a file");
        path
    };
    let document = "version 1.2\n\nworkflow pass {\n  input {\n    Directory given\n    File one\n  }\n  \
        output {\n    Directory tree = given\n    File note = one\n  }\n}\n";
    let made = write("made/data/a.txt", "new");
    let given = json!({"pass.given": made.parent(), "pass.one": write("made/one.txt", "new")});
    let launch = Launch {
        target: write("pass.wdl", document),
        inputs: Some(write("inputs.json", &given.to_string())),
        scratch: root.join("scratch"),
        output_dir: Some(root.join("out")),
        ..Launch::default()
    };
    let notes = [
        write("out/tree/data/notes.txt", "mine"),
        write("out/note/one.txt/notes.txt", "mine"),
    ];
    let options = Options {
        print: false,
        ..Options::default()
    };
    let mut driver = WdlDriver::new(&launch, options).expect("a driver");
    assert!(driver.start().expect("starts").is_empty(), "no calls");
    driver.finish().expect("finishes");
    // The folder merges into the one there, and the file replaces no folder.
    let delivered: Vec<bool> = (driver.deliveries().iter())
        .map(|delivery| LocalFiles.deliver(delivery).is_ok())
        .collect();
    let kept = notes.map(|path| std::fs::read_to_string(path).unwrap_or_default());
    assert_eq!(
        (delivered, kept),
        (vec![true, false], ["mine".to_owned(), "mine".to_owned()])
    );
    let merged = std::fs::read_to_string(root.join("out/tree/data/a.txt"));
    assert_eq!(merged.expect("the new file"), "new");
}

#[test]
fn confines_local_reads() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let run = folder.path().join("run");
    std::fs::create_dir_all(&run).expect("a run folder");
    let secret = folder.path().join("secret.txt");
    std::fs::write(&secret, "outside").expect("a file outside the run");
    let document = "version 1.1\n\nworkflow peek {\n  input {\n    File secret\n  }\n\
                    \x20 output {\n    String text = read_string(secret)\n  }\n}\n";
    std::fs::write(run.join("peek.wdl"), document).expect("a document");
    let inputs = json!({"peek.secret": secret});
    std::fs::write(run.join("inputs.json"), inputs.to_string()).expect("the inputs");
    let launch = Launch {
        target: run.join("peek.wdl"),
        inputs: Some(run.join("inputs.json")),
        scratch: run.join("scratch"),
        ..Launch::default()
    };
    let outcome = |roots: Option<workflow_graph::Roots>| {
        let options = Options {
            print: false,
            roots,
            ..Options::default()
        };
        let mut driver = WdlDriver::new(&launch, options).expect("a driver");
        let mut simulator = Simulator::new(folder.path().join("simulator"));
        let execution = execute_with("wdl", &mut driver, &mut simulator, &RunOptions::default());
        (
            execution.error.map(|error| error.to_string()),
            driver.results(),
        )
    };
    let (error, results) = outcome(None);
    assert_eq!(error, None);
    assert_eq!(results.expect("results")["peek.text"], "outside");
    let (error, _) = outcome(Some(workflow_graph::Roots::new([run.clone()])));
    let error = error.expect("an isolated run cannot read the file");
    assert!(error.contains("outside the folders of the run"), "{error}");
}

#[test]
fn simulates_return_codes() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let target = folder.path().join("one.wdl");
    let text = "version 1.1\ntask t {\n  command <<< false >>>\n  output { Int one = 1 }\n  \
                runtime { returnCodes: 1 }\n}\nworkflow w { call t }\n";
    std::fs::write(&target, text).expect("writes the workflow");
    let launch = Launch {
        target,
        ..Launch::default()
    };
    let simulated = simulate(launch, Order::default());
    assert!(simulated.is_ok(), "{:?}", simulated.err());
}

#[test]
fn rejects_unknown_codes() {
    use workflow_graph::{Attempt, Executor, Outcome, Running};
    struct Exits(i32);
    impl Executor for Exits {
        fn run(&mut self, attempt: Attempt) -> Running {
            Running::ended(Ok(Outcome {
                id: attempt.task.id,
                exit_code: self.0,
                ..Outcome::default()
            }))
        }
    }
    let folder = tempfile::tempdir().expect("a temporary directory");
    let target = folder.path().join("any.wdl");
    let text = "version 1.1\ntask t {\n  command <<< true >>>\n  output { Int one = 1 }\n  \
                runtime { returnCodes: \"*\" }\n}\nworkflow w { call t }\n";
    std::fs::write(&target, text).expect("writes the workflow");
    // A task that did not end by itself has the code -1, which `*` does not mean.
    for (code, accepted) in [(0, true), (7, true), (-1, false)] {
        let launch = Launch {
            target: target.clone(),
            scratch: folder.path().join("scratch"),
            ..Launch::default()
        };
        let mut driver = WdlDriver::new(&launch, Options::default()).expect("a driver");
        let options = RunOptions::default();
        let execution = execute_with("wdl", &mut driver, &mut Exits(code), &options);
        assert_eq!(execution.error.is_none(), accepted, "{code}");
    }
}
