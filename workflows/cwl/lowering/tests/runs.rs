//! Runs CWL fixtures natively and through their lowered wir documents on the simulator, and
//! compares the commands of their tasks and their outputs.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cwl_runtime::{CwlDriver, Options};
use serde_json::{Value as Json, json};
use wir_runtime::{Settings, WirDriver};
use workflow_graph::{
    Attempt, Driver, Executor, Files, Launch, LocalFiles, Outcome, OutputFile, Running, Simulator,
    execute,
};

/// The names, steps and command words of the tasks of a run, and its outputs.
#[derive(Debug, PartialEq)]
struct Ran {
    tasks: Vec<(String, String, Vec<String>)>,
    /// The reuse rule of each task, in the order of `tasks`.
    reuses: Vec<workflow_graph::Reuse>,
    outputs: Json,
}

fn run(driver: &mut dyn Driver, root: &Path, name: &str) -> Ran {
    let mut simulator = Simulator::new(root.join(format!("simulator-{name}")));
    let execution = execute(name, driver, &mut simulator);
    let graph = execution.into_result().expect("the run succeeds");
    let mut tasks: Vec<(String, String, Vec<String>, workflow_graph::Reuse)> = (graph.nodes)
        .iter()
        .map(|node| {
            let task = &node.task;
            (
                task.name.clone(),
                task.step.clone(),
                words(task),
                task.reuse,
            )
        })
        .collect();
    tasks.sort_by(|one, other| (&one.0, &one.1, &one.2).cmp(&(&other.0, &other.1, &other.2)));
    let reuses = tasks.iter().map(|task| task.3).collect();
    let tasks = (tasks.into_iter())
        .map(|(name, step, words, _)| (name, step, words))
        .collect();
    let outputs = shown(driver.results().expect("a real run has results"));
    Ran {
        tasks,
        reuses,
        outputs,
    }
}

/// The words of a command without the shell around it, with paths as their last segment, as
/// the CWL driver and a wir task stage inputs in other folders.
fn words(task: &workflow_graph::Task) -> Vec<String> {
    let text = task
        .script
        .clone()
        .unwrap_or_else(|| task.command.join(" "));
    (text.split_whitespace())
        .map(|word| word.trim_matches('\''))
        .map(|word| word.rsplit('/').next().unwrap_or(word).to_owned())
        .collect()
}

/// Outputs with each File and Directory as its class and basename, as the folders differ.
fn shown(value: Json) -> Json {
    match value {
        Json::Array(items) => Json::Array(items.into_iter().map(shown).collect()),
        Json::Object(object) => match object.get("class").and_then(Json::as_str) {
            Some(class @ ("File" | "Directory")) => {
                json!({"class": class, "basename": object.get("basename")})
            }
            _ => Json::Object(object.into_iter().map(|(k, v)| (k, shown(v))).collect()),
        },
        other => other,
    }
}

/// Runs a fixture with a job natively and lowered, in a folder of their own.
fn both(name: &str, job: Json) -> (Ran, Ran) {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    for entry in std::fs::read_dir(&fixtures).expect("lists the fixtures") {
        let path = entry.expect("an entry").path();
        std::fs::copy(&path, root.join(path.file_name().unwrap())).expect("copies");
    }
    std::fs::write(root.join("job.json"), job.to_string()).expect("writes the job");
    let document = cwl_parser::load_file(root.join(name), Default::default()).expect("loads");
    let lowering = cwl_lowering::lower(&document, root).expect("lowers");
    assert!(lowering.full(), "{name}: {:?}", lowering.kept);
    let text = serde_json::to_string(&lowering.document).expect("serializes");
    std::fs::write(root.join("lowered.wir.json"), text).expect("writes");
    let launch = |target: &str, output: &str| Launch {
        target: root.join(target),
        inputs: Some(root.join("job.json")),
        scratch: root.join("scratch"),
        output_dir: Some(root.join(output)),
        ..Launch::default()
    };
    let options = Options {
        print: false,
        simulated: false,
        ..Options::default()
    };
    let mut native = CwlDriver::new(&launch(name, "native"), options).expect("a CWL driver");
    let settings = Settings {
        print: false,
        ..Settings::default()
    };
    let target = launch("lowered.wir.json", "lowered");
    let mut lowered = WirDriver::new(&target, settings).expect("a wir driver");
    (
        run(&mut native, root, "native"),
        run(&mut lowered, root, "lowered"),
    )
}

#[test]
fn defaults_match_native() {
    let (native, lowered) = both("defaults.cwl", json!({}));
    assert_eq!(native.tasks.len(), 3, "{native:?}");
    assert_eq!(lowered, native);
}

#[test]
fn values_match_native() {
    let job = json!({"name": "you", "names": ["a", "b"]});
    let (native, lowered) = both("values.cwl", job);
    assert_eq!(native.tasks.len(), 3, "{native:?}");
    assert_eq!(lowered, native);
}

#[test]
fn crosses_match_native() {
    let job = json!({"messages": ["a", "b"], "lists": [["x"], ["y", "z"]]});
    let (native, lowered) = both("cross.cwl", job);
    let names: Vec<&str> = (native.tasks.iter()).map(|task| task.0.as_str()).collect();
    assert_eq!(names, ["say[0,0]", "say[0,1]", "say[1,0]", "say[1,1]"]);
    assert_eq!(lowered, native);
}

#[test]
fn reruns_match_native() {
    let (native, lowered) = both("rerun.cwl", json!({"message": "hi"}));
    assert_eq!(native.reuses, [workflow_graph::Reuse::Denied]);
    assert_eq!(lowered, native);
}

#[test]
fn ontologies_match_native() {
    // The formats are a subclass and an equivalent class of the wanted one.
    let file = |format: &str| json!({"class": "File", "location": "echo.cwl", "format": format});
    let job = json!({"narrow": file("ex:narrow"), "same": file("ex:fa")});
    let (native, lowered) = both("narrow.cwl", job);
    assert_eq!(native.tasks.len(), 1, "{native:?}");
    assert_eq!(lowered, native);
}

#[test]
fn links_match_native() {
    let job = json!({"name": "you", "names": ["a", "b"]});
    let (native, lowered) = both("links.cwl", job);
    assert_eq!(native.tasks.len(), 5, "{native:?}");
    assert_eq!(lowered, native);
}

#[test]
#[ignore = "needs the CWL JavaScript helper image, which `just test` builds"]
fn expressions_match_native() {
    let (native, lowered) = both("sum.cwl", json!({"a": 1}));
    assert_eq!(native.outputs, json!({"sum": 3, "both": [1, 2]}));
    assert_eq!(lowered, native);
}

#[test]
fn bindings_match_native() {
    let (native, lowered) = both("shout.cwl", json!({"message": "hi"}));
    let words = ["exec", ">", "out.txt", "echo", "hi!", "hi", "2"];
    assert_eq!(
        native.tasks,
        [(
            "shout".to_owned(),
            "shout".to_owned(),
            words.map(str::to_owned).to_vec()
        )]
    );
    assert_eq!(lowered, native);
}

/// Ends each task as if it had made this file or folder.
struct Maker(PathBuf);

impl Executor for Maker {
    fn run(&mut self, attempt: Attempt) -> Running {
        let made = OutputFile {
            path: "results".into(),
            location: self.0.to_string_lossy().into_owned(),
            directory: self.0.is_dir(),
            ..OutputFile::default()
        };
        Running::ended(Ok(Outcome {
            id: attempt.task.id,
            attempt: attempt.number,
            files: vec![made],
            ..Outcome::default()
        }))
    }

    fn files(&self) -> Option<Arc<dyn Files>> {
        Some(Arc::new(LocalFiles))
    }
}

/// Runs a tool that made `made`, natively and lowered, and delivers it as `results` into two
/// folders that `prepare` fills; the folders with the errors of their runs.
fn delivered(
    made: &Path,
    listing: &str,
    prepare: &dyn Fn(&Path),
) -> Vec<(PathBuf, Option<String>)> {
    let root = made.parent().expect("a folder");
    let class = if made.is_dir() { "Directory" } else { "File" };
    let tool = format!(
        "cwlVersion: v1.2\nclass: CommandLineTool\nbaseCommand: make\ninputs: []\noutputs:\n  \
         made: {{type: {class}, outputBinding: {{glob: results, loadListing: {listing}}}}}\n"
    );
    std::fs::write(root.join("make.cwl"), tool).expect("writes the tool");
    let document = cwl_parser::load_file(root.join("make.cwl"), Default::default());
    let lowering = cwl_lowering::lower(&document.expect("loads"), root).expect("lowers");
    assert!(lowering.full(), "{:?}", lowering.kept);
    let text = serde_json::to_string(&lowering.document).expect("serializes");
    std::fs::write(root.join("make.wir.json"), text).expect("writes");
    let launch = |target: &str, name: &str| {
        let folder = root.join(name);
        std::fs::create_dir(&folder).expect("makes the output folder");
        prepare(&folder);
        Launch {
            target: root.join(target),
            scratch: root.join("scratch"),
            output_dir: Some(folder),
            ..Launch::default()
        }
    };
    let options = Options {
        print: false,
        simulated: false,
        ..Options::default()
    };
    let settings = Settings {
        print: false,
        ..Settings::default()
    };
    let native = launch("make.cwl", "native");
    let lowered = launch("make.wir.json", "lowered");
    let drivers: [(Launch, Box<dyn Driver>); 2] = [
        (
            native.clone(),
            Box::new(CwlDriver::new(&native, options).expect("a CWL driver")),
        ),
        (
            lowered.clone(),
            Box::new(WirDriver::new(&lowered, settings).expect("a wir driver")),
        ),
    ];
    (drivers.into_iter())
        .map(|(launch, mut driver)| {
            let ended = execute("make", driver.as_mut(), &mut Maker(made.to_owned()));
            let error = ended.into_result().err().map(|error| error.to_string());
            (launch.output_dir.expect("an output folder"), error)
        })
        .collect()
}

fn fill(folder: &Path, files: &[(&str, &str)]) {
    for (name, text) in files {
        let path = folder.join(name);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("makes a folder");
        std::fs::write(path, text).expect("writes a file");
    }
}

/// The files that do not hold what `wanted` says, of both ways to run, so that one failure
/// shows each of them.
fn wrong(folder: &Path, wanted: &[(&str, &str)]) -> Vec<String> {
    let read = |name: &str| std::fs::read_to_string(folder.join(name)).unwrap_or_default();
    (wanted.iter())
        .filter(|(name, text)| read(name) != *text)
        .map(|(name, text)| format!("{} is not {text:?}", folder.join(name).display()))
        .collect()
}

#[test]
fn merges_result_folders() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let made = root.path().join("made");
    fill(&made, &[("b.txt", "new"), ("sub/c.txt", "new")]);
    std::fs::create_dir(made.join("empty")).expect("makes a folder");
    let before = [
        ("results/notes.txt", "mine"),
        ("results/b.txt", "old"),
        ("results/sub/kept.txt", "mine"),
    ];
    let after = [
        ("results/notes.txt", "mine"),
        ("results/sub/kept.txt", "mine"),
        ("results/b.txt", "new"),
        ("results/sub/c.txt", "new"),
    ];
    let mut problems = Vec::new();
    for (folder, error) in delivered(&made, "no_listing", &|folder| fill(folder, &before)) {
        problems.extend(error);
        problems.extend(wrong(&folder, &after));
        assert!(folder.join("results/empty").is_dir());
        let mut names: Vec<_> = std::fs::read_dir(folder.join("results"))
            .expect("lists the results")
            .map(|entry| entry.expect("an entry").file_name())
            .collect();
        names.retain(|name| name.to_string_lossy().starts_with('.'));
        assert!(names.is_empty(), "staging folders stay: {names:?}");
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn keeps_other_kinds() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let away = root.path().join("away");
    fill(&away, &[("notes.txt", "mine")]);
    let link = |place: PathBuf| std::os::unix::fs::symlink(&away, place).expect("links");
    let mut problems = Vec::new();
    // What the tool makes, a file that has to stay, and what is in the output folder before.
    let mut check = |made: &str, kept: &str, prepare: &dyn Fn(&Path)| {
        let place = tempfile::tempdir().expect("a temporary directory");
        fill(place.path(), &[(made, "new")]);
        for (folder, error) in delivered(&place.path().join("made"), "no_listing", prepare) {
            problems.extend(wrong(&folder, &[(kept, "mine")]));
            match error {
                Some(error) => assert!(error.contains("results"), "{error}"),
                None => problems.push(format!("{made} went to {}", folder.display())),
            }
        }
        assert_eq!(std::fs::read_dir(&away).expect("lists").count(), 1);
    };
    let notes = "results/notes.txt";
    check("made", notes, &|folder| fill(folder, &[(notes, "mine")]));
    check("made/sub/c.txt", "results", &|folder| {
        fill(folder, &[("results", "mine")]);
    });
    check("made/sub/c.txt", notes, &|folder| {
        link(folder.join("results"));
    });
    check("made/sub/c.txt", "results/sub/notes.txt", &|folder| {
        std::fs::create_dir(folder.join("results")).expect("makes a folder");
        link(folder.join("results/sub"));
    });
    assert!(problems.is_empty(), "{problems:#?}");
}

/// The files that a listing names are in the delivered folder, and go nowhere else.
#[test]
fn delivers_listings_once() {
    let mut problems = Vec::new();
    for listing in ["shallow_listing", "deep_listing"] {
        let root = tempfile::tempdir().expect("a temporary directory");
        let made = root.path().join("results");
        fill(&made, &[("b.txt", "new"), ("sub/c.txt", "new")]);
        let before = [("b.txt", "mine")];
        for (folder, error) in delivered(&made, listing, &|folder| fill(folder, &before)) {
            problems.extend(error);
            let after = [
                ("b.txt", "mine"),
                ("results/b.txt", "new"),
                ("results/sub/c.txt", "new"),
            ];
            problems.extend(wrong(&folder, &after));
            let count = std::fs::read_dir(&folder).expect("lists").count();
            if count != 2 {
                problems.push(format!("{} entries in {}", count, folder.display()));
            }
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}
