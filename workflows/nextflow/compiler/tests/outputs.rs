//! Workflow outputs of compiled pipelines publish the files of tasks by their names in the
//! task folders, as the native driver does.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::Path;

use nextflow_runtime::driver::Settings;
use workflow_graph::{
    Delivery, DeliveryMode, Driver, Engine, Event, Launch, Observer, Outcome, OutputFile, Simulator,
};

/// A host in the folder of the test that prints nothing.
struct Quiet(String);

impl nextflow_evaluator::interpreter::Host for Quiet {
    fn print(&mut self, _: &str) {}

    fn launch_dir(&self) -> String {
        self.0.clone()
    }
}

fn settings(folder: &Path) -> Settings {
    Settings {
        host: Box::new(Quiet(folder.to_string_lossy().into_owned())),
        ..Settings::default()
    }
}

/// The deliveries of a run.
#[derive(Default)]
struct Deliveries(Vec<Delivery>);

impl Observer for Deliveries {
    fn event(&mut self, event: Event<'_>) {
        if let Event::Delivered { delivery } = event {
            self.0.push(delivery.clone());
        }
    }
}

/// The delivery targets of a run of the compiled pipeline `script` on the simulator, below
/// `folder`, simulated or not.
fn delivered(folder: &Path, script: &str, simulated: bool) -> Vec<String> {
    delivered_with(folder, script, simulated, "{}")
}

/// The delivery targets of [`delivered`] for a run with these inputs.
fn delivered_with(folder: &Path, script: &str, simulated: bool, inputs: &str) -> Vec<String> {
    let deliveries = deliveries(folder, script, simulated, inputs);
    let mut found: Vec<String> = (deliveries.iter())
        .filter_map(|delivery| {
            let target = delivery.target.strip_prefix(&*folder.to_string_lossy())?;
            Some(target.to_owned())
        })
        .collect();
    found.sort();
    found
}

/// The deliveries of such a run, once it ended and its driver is gone.
fn deliveries(folder: &Path, script: &str, simulated: bool, inputs: &str) -> Vec<Delivery> {
    let mut driver = driver(folder, script, simulated, inputs);
    let mut simulator = Simulator::new(folder.join("simulator"));
    let mut deliveries = Deliveries::default();
    let engine = Engine::new(&mut simulator).observer(&mut deliveries);
    engine.run("outputs", &mut driver).into_result().unwrap();
    deliveries.0
}

/// The driver of a run of the compiled pipeline `script`.
fn driver(folder: &Path, script: &str, simulated: bool, inputs: &str) -> wir_runtime::WirDriver {
    driver_mode(folder, script, simulated, inputs, false)
}

fn driver_mode(
    folder: &Path,
    script: &str,
    simulated: bool,
    inputs: &str,
    keep_going: bool,
) -> wir_runtime::WirDriver {
    std::fs::write(folder.join("inputs.json"), inputs).unwrap();
    std::fs::write(folder.join("main.nf"), script).unwrap();
    let launch = |target: &Path| Launch {
        target: target.to_owned(),
        scratch: folder.join("scratch"),
        simulated,
        keep_going,
        ..Launch::default()
    };
    let compiled = nextflow_compiler::compile(&launch(folder), settings(folder), folder).unwrap();
    assert!(compiled.full(), "{:?}", compiled.kept);
    let document = folder.join("compiled.wir.json");
    std::fs::write(
        &document,
        serde_json::to_string(&compiled.document).unwrap(),
    )
    .unwrap();
    let launched = folder.to_owned();
    let options = wir_runtime::nextflow::Options::new(move |_, _| settings(&launched));
    let mut adapters = wir_runtime::adapter::Adapters::default();
    wir_runtime::nextflow::register(&mut adapters, options.clone());
    let wir = wir_runtime::Settings {
        print: false,
        nextflow: options,
        adapters,
        ..wir_runtime::Settings::default()
    };
    let run = Launch {
        inputs: Some(folder.join("inputs.json")),
        ..launch(&document)
    };
    wir_runtime::WirDriver::new(&run, wir).unwrap()
}

#[test]
fn keeps_task_folders() {
    let script = "process P {\n    input:\n    val name\n    output:\n    path(\"${name}/result.txt\")\n    \
                  script:\n    \"mkdir ${name}; touch ${name}/result.txt\"\n}\n\n\
                  workflow {\n    main:\n    P(channel.of('a', 'b'))\n    publish:\n    texts = P.out\n}\n\n\
                  output {\n    texts {\n        path 'res'\n    }\n}\n";
    let directory = tempfile::tempdir().unwrap();
    let found = delivered(directory.path(), script, true);
    assert_eq!(
        found,
        ["/results/res/a/result.txt", "/results/res/b/result.txt"]
    );
}

#[test]
fn publishes_equal_names() {
    let process = |name: &str| {
        format!(
            "process {name} {{\n    output:\n    path 'out.txt'\n    script:\n    'touch out.txt'\n}}\n"
        )
    };
    let script = format!(
        "{}{}workflow {{\n    main:\n    pairs = ONE().combine(TWO())\n    publish:\n    pairs = pairs\n}}\n\
         output {{\n    pairs {{\n        path {{ one, two ->\n            one >> 'one.txt'\n            \
         two >> 'two/'\n        }}\n    }}\n}}\n",
        process("ONE"),
        process("TWO")
    );
    let directory = tempfile::tempdir().unwrap();
    let found = delivered(directory.path(), &script, true);
    assert_eq!(found, ["/results/one.txt", "/results/two/out.txt"]);
}

#[test]
fn delivers_reports() {
    let script = "process P {\n    input:\n    val name\n    output:\n    path(\"${name}.txt\")\n    \
                  script:\n    \"touch ${name}.txt\"\n}\n\nworkflow {\n    P(channel.of('a'))\n}\n";
    let directory = tempfile::tempdir().unwrap();
    let reports = ["trace", "report", "timeline", "dag"]
        .map(|kind| {
            format!("{kind}.enabled = true\n{kind}.file = \"${{params.outdir}}/{kind}.txt\"\n")
        })
        .concat();
    let config = format!("params.outdir = 'results'\n{reports}");
    std::fs::write(directory.path().join("nextflow.config"), config).unwrap();
    let found = delivered_with(directory.path(), script, false, r#"{"outdir": "info"}"#);
    for kind in ["trace", "report", "timeline", "dag"] {
        let target = format!("/info/{kind}.txt");
        assert!(found.contains(&target), "{target} in {found:?}");
    }
}

/// A compiled run keeps the reports of an earlier run without stopping.
#[test]
fn keeps_earlier_reports() {
    let script = "process P {\n    script:\n    'true'\n}\n\nworkflow {\n    P()\n}\n";
    for kind in ["trace", "timeline", "report", "dag"] {
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path();
        let config = format!("{kind}.enabled = true\n{kind}.file = 'old.html'\n");
        std::fs::write(folder.join("nextflow.config"), config).unwrap();
        std::fs::write(folder.join("old.html"), "old").unwrap();
        assert!(delivered(folder, script, false).is_empty(), "{kind}");
        assert_eq!(
            std::fs::read_to_string(folder.join("old.html")).unwrap(),
            "old",
            "{kind}"
        );
    }
}

#[test]
fn records_simulated_writes() {
    let script = "workflow {\n    file(\"${launchDir}/info/params.json\").text = 'x'\n}\n";
    let directory = tempfile::tempdir().unwrap();
    let found = delivered(directory.path(), script, true);
    assert_eq!(
        found,
        ["/info/params.json"],
        "a simulated run records the delivery"
    );
    let written = directory.path().join("info").join("params.json");
    assert!(!written.exists(), "and copies nothing");
}

/// The files of an `exec:` section go with the driver, so they are published as copies.
#[test]
fn copies_run_files() {
    let script = "process P {\n    publishDir 'results'\n    output:\n    path 'made.txt'\n    exec:\n    \
                  task.workDir.resolve('made.txt').text = 'made'\n}\n\n\
                  workflow {\n    main:\n    P()\n    publish:\n    made = P.out\n}\n\n\
                  output {\n    made {\n        path 'out'\n    }\n}\n";
    let directory = tempfile::tempdir().unwrap();
    let mut found = deliveries(directory.path(), script, false, "{}");
    found.sort_by(|a, b| a.target.cmp(&b.target));
    let targets: Vec<&str> = (found.iter())
        .filter_map(|delivery| delivery.target.rsplit_once("/results/"))
        .map(|(_, name)| name)
        .collect();
    assert_eq!(targets, ["made.txt", "out/made.txt"]);
    for delivery in &found {
        assert!(!Path::new(&delivery.location).exists(), "{delivery:?}");
        assert!(
            matches!(delivery.mode, DeliveryMode::Copy),
            "a link into a folder that is gone: {delivery:?}"
        );
    }
}

/// A folder that an `exec:` task made and a closure passed on is published as a copy too,
/// not dropped or left as a dead link in the output or its index.
#[test]
fn copies_exec_folders() {
    let script = "process P {\n    output:\n    path 'made'\n    exec:\n    \
                  def dir = task.workDir.resolve('made')\n    dir.mkdirs()\n    \
                  dir.resolve('a.txt').text = 'hi'\n}\n\n\
                  workflow {\n    main:\n    P()\n    publish:\n    made = P.out.map { it }\n}\n\n\
                  output {\n    made {\n        path 'out'\n        mode 'symlink'\n        \
                  index { path 'index.csv' }\n    }\n}\n";
    let directory = tempfile::tempdir().unwrap();
    let found = deliveries(directory.path(), script, false, "{}");
    let folder = found
        .iter()
        .find(|delivery| delivery.target.ends_with("/results/out/made"));
    let folder = folder.expect("the folder is published");
    assert!(
        matches!(folder.mode, DeliveryMode::Copy),
        "a folder from exec must be copied: {folder:?}"
    );
    let index = found
        .iter()
        .find(|delivery| delivery.target.ends_with("/results/index.csv"))
        .expect("the index is published");
    let text = std::fs::read_to_string(&index.location).unwrap_or_default();
    assert!(
        text.contains("/results/out/made"),
        "index uses published path: {text}"
    );
}

/// With `errorStrategy 'finish'` the running tasks of the process end and publish their files,
/// while the default strategy stops them.
#[test]
fn finishes_running_tasks() {
    for (strategy, kept) in [("finish", true), ("terminate", false)] {
        let script = format!(
            "process P {{\n    errorStrategy '{strategy}'\n    publishDir 'results'\n    input:\n    val x\n    \
             output:\n    path 'out.txt'\n    script:\n    \"touch out.txt; exit ${{x}}\"\n}}\n\n\
             workflow {{\n    P(channel.of(1, 0))\n}}\n"
        );
        let directory = tempfile::tempdir().unwrap();
        let mut driver = driver(directory.path(), &script, false, "{}");
        let tasks = driver.start().unwrap();
        assert_eq!(tasks.len(), 2, "{strategy}");
        let failed = Outcome {
            id: tasks[0].id,
            attempt: 1,
            exit_code: 1,
            ..Outcome::default()
        };
        assert!(driver.complete(failed).unwrap().is_empty());
        assert!(driver.draining(), "{strategy}: no more tasks start");
        let stopped = driver.cancellations();
        assert_eq!(stopped.is_empty(), kept, "{strategy}: {stopped:?}");
        if !kept {
            continue;
        }
        let ended = Outcome {
            id: tasks[1].id,
            attempt: 1,
            files: vec![OutputFile {
                path: "out.txt".into(),
                location: "/work/out.txt".into(),
                ..OutputFile::default()
            }],
            ..Outcome::default()
        };
        assert!(driver.complete(ended).unwrap().is_empty());
        assert!(driver.take_acceptance(tasks[1].id, 1));
        assert_eq!(driver.deliveries().len(), 1, "the file of the other task");
        let error = driver.finish().unwrap_err();
        assert!(error.message.contains("exit status (1)"), "{error}");
    }
}

/// A failure inside a named workflow ends the run as one outside does: running tasks end and
/// publish their files, and no new task starts, with `finish` and with the default strategy.
#[test]
fn finishes_named_workflow() {
    let script = "process P {\n    errorStrategy 'STRATEGY'\n    input:\n    val x\n    output:\n    val x\n    script:\n    \"exit ${x}\"\n}\n\nprocess R {\n    publishDir 'results'\n    input:\n    val y\n    output:\n    path 'out.txt'\n    script:\n    \"echo ${y} > out.txt\"\n}\n\nprocess Q {\n    input:\n    path f\n    output:\n    path 'q.txt'\n    script:\n    \"cp ${f} q.txt\"\n}\n\nworkflow SUB {\n    P(channel.of(1))\n    R(channel.of('a'))\n    Q(R.out)\n}\n\nworkflow {\n    SUB()\n}\n";
    for strategy in ["finish", "terminate"] {
        let script = script.replace("STRATEGY", strategy);
        let directory = tempfile::tempdir().unwrap();
        let mut driver = driver(directory.path(), &script, false, "{}");
        let tasks = driver.start().unwrap();
        assert_eq!(tasks.len(), 2);
        let p = tasks.iter().find(|t| t.step.ends_with('P')).unwrap().id;
        let r = tasks.iter().find(|t| t.step.ends_with('R')).unwrap().id;
        let failed = Outcome {
            id: p,
            attempt: 1,
            exit_code: 1,
            ..Outcome::default()
        };
        assert!(driver.complete(failed).unwrap().is_empty());
        assert!(driver.draining(), "{strategy}: no more tasks start");
        assert!(driver.cancellations().is_empty(), "running R stays");
        let ended = Outcome {
            id: r,
            attempt: 1,
            files: vec![OutputFile {
                path: "out.txt".into(),
                location: "/work/out.txt".into(),
                ..OutputFile::default()
            }],
            ..Outcome::default()
        };
        assert!(
            driver.complete(ended).unwrap().is_empty(),
            "downstream Q must not start"
        );
        assert!(driver.take_acceptance(r, 1));
        assert_eq!(driver.deliveries().len(), 1);
        let error = driver.finish().unwrap_err();
        assert!(error.message.contains("exit status (1)"), "{error}");
    }
}

/// A `storeDir` whose path has a folder `collect-file` is a folder of the user.
#[test]
fn keeps_collected_folders() {
    let script = "workflow {\n    channel.of('a')\n        \
                  .collectFile(name: 'all.txt', storeDir: \"${launchDir}/collect-file/kept\")\n}\n";
    let directory = tempfile::tempdir().unwrap();
    let found = delivered(directory.path(), script, false);
    assert_eq!(found, ["/collect-file/kept/all.txt"]);
}

/// With `-keep-going` and `errorStrategy 'finish'`, an independent branch still starts its
/// downstream process after another process fails, matching the native runtime.
#[test]
fn keeps_going_finish() {
    let script = "process FAIL {\n    errorStrategy 'finish'\n    output:\n    val 1\n    script:\n    'exit 1'\n}\n\nprocess SLOW {\n    output:\n    path 'slow.txt'\n    script:\n    'echo slow > slow.txt'\n}\n\nprocess LATER {\n    input:\n    path f\n    output:\n    path 'later.txt'\n    script:\n    \"cp ${f} later.txt\"\n}\n\nworkflow {\n    FAIL()\n    LATER(SLOW())\n}\n";
    let directory = tempfile::tempdir().unwrap();
    let mut driver = driver_mode(directory.path(), script, false, "{}", true);
    let tasks = driver.start().unwrap();
    assert_eq!(tasks.len(), 2);
    let fail = tasks.iter().find(|t| t.step.ends_with("FAIL")).unwrap().id;
    let slow = tasks.iter().find(|t| t.step.ends_with("SLOW")).unwrap().id;
    let failed = Outcome {
        id: fail,
        attempt: 1,
        exit_code: 1,
        ..Outcome::default()
    };
    assert!(driver.complete(failed).unwrap().is_empty());
    assert!(!driver.draining(), "keep_going overrides finish drain");
    let ended = Outcome {
        id: slow,
        attempt: 1,
        files: vec![OutputFile {
            path: "slow.txt".into(),
            location: "/work/slow.txt".into(),
            ..OutputFile::default()
        }],
        ..Outcome::default()
    };
    let next = driver.complete(ended).unwrap();
    assert_eq!(next.len(), 1, "LATER must start after SLOW");
    assert!(next[0].step.ends_with("LATER"), "{}", next[0].step);
    let later = Outcome {
        id: next[0].id,
        attempt: 1,
        files: vec![OutputFile {
            path: "later.txt".into(),
            location: "/work/later.txt".into(),
            ..OutputFile::default()
        }],
        ..Outcome::default()
    };
    assert!(driver.complete(later).unwrap().is_empty());
    let error = driver.finish().unwrap_err();
    assert!(error.message.contains("exit status (1)"), "{error}");
}
