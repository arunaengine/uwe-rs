//! Checks delivered outputs, temporary files, and retry resource evaluation.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::Path;

use workflow_graph::{
    Attempt, Engine, Event, Executor, Launch, Observer, Outcome, OutputFile, Running,
};

#[test]
fn matches_directory_slashes() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("Snakefile"),
        r#"
rule all:
    input: "first/", lambda wildcards: "second/", "third"
rule first:
    output: directory("first")
    shell: "mkdir {output}"
rule second:
    output: directory("second/")
    shell: "mkdir {output}"
rule third:
    output: directory("third/")
    shell: "mkdir {output}"
"#,
    )
    .unwrap();
    let launch = Launch {
        target: folder.path().into(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let mut executor = workflow_graph::Simulator::new(folder.path().join("simulator"));
    let result = workflow_graph::execute("slashes", driver.as_mut(), &mut executor);
    assert!(result.error.is_none(), "{:?}", result.error);
    let mut rules: Vec<_> = result
        .graph
        .nodes
        .iter()
        .map(|node| node.task.step.as_str())
        .collect();
    rules.sort();
    assert_eq!(rules, ["all", "first", "second", "third"]);
    assert_eq!(result.graph.nodes.last().unwrap().task.inputs.len(), 3);
}

const SNAKEFILE: &str = r#"
rule all:
    input: "final.txt"

rule make:
    output: temp("part.txt")
    retries: 1
    resources: mem_mb=lambda wildcards, attempt: attempt * 100
    shell: "echo part > {output}"

rule finish:
    input: "part.txt"
    output: "final.txt"
    shell: "cat {input} > {output}"
"#;

/// Fails the first attempt of `make`, makes each output in a folder of its own, and notes the
/// rule and memory of each attempt.
struct Flaky {
    folder: std::path::PathBuf,
    ran: Vec<(String, u32, Option<u64>)>,
}

impl Executor for Flaky {
    fn run(&mut self, attempt: Attempt) -> Running {
        let task = &attempt.task;
        // Snakemake's megabytes have 10^6 bytes.
        let memory = task.resources.memory_bytes.map(|bytes| bytes / 1_000_000);
        self.ran.push((task.step.clone(), attempt.number, memory));
        if task.step == "make" && attempt.number == 1 {
            return Running::ended(Ok(Outcome {
                id: task.id,
                exit_code: 1,
                ..Outcome::default()
            }));
        }
        let mut files = Vec::new();
        for output in &task.outputs {
            let location = self.folder.join(format!("{}-{output}", task.id));
            std::fs::write(&location, "x\n").expect("writes");
            files.push(OutputFile {
                path: output.clone(),
                location: location.to_string_lossy().into_owned(),
                ..OutputFile::default()
            });
        }
        Running::ended(Ok(Outcome {
            id: task.id,
            files,
            ..Outcome::default()
        }))
    }
}

/// Notes the targets of the deliveries, relative to the working directory.
struct Targets(Vec<String>, std::path::PathBuf);

#[test]
fn validates_delivered_outputs() {
    for ensure in [
        "non_empty=True",
        "sha256=lambda wildcards: 'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad'",
        "md5='900150983cd24fb0d6963f7d28e17f72'",
        "sha1='a9993e364706816aba3e25717850c26c9cd0d89d'",
    ] {
        let folder = tempfile::tempdir().unwrap();
        let snakefile = format!(
            r#"
rule make:
    output: "good.txt", ensure("checked.txt", {ensure})
    retries: 1
    resources: mem_mb=lambda wildcards, attempt: attempt * 100
    shell: "true"
"#
        );
        std::fs::write(folder.path().join("Snakefile"), snakefile).unwrap();
        let launch = Launch {
            target: folder.path().to_path_buf(),
            scratch: folder.path().join("scratch"),
            ..Launch::default()
        };
        let mut driver = snakemake_runtime::driver(&launch).unwrap();
        let first = driver.start().unwrap().remove(0);
        assert_eq!(first.resources.memory_bytes, Some(96 * 1024 * 1024));
        let good = folder.path().join("good");
        let checked = folder.path().join("checked");
        std::fs::write(&good, "good").unwrap();
        std::fs::write(&checked, "").unwrap();
        let outcome = |attempt| Outcome {
            id: first.id,
            attempt,
            files: vec![
                OutputFile {
                    path: "good.txt".into(),
                    location: good.to_string_lossy().into_owned(),
                    ..OutputFile::default()
                },
                OutputFile {
                    path: "checked.txt".into(),
                    location: checked.to_string_lossy().into_owned(),
                    ..OutputFile::default()
                },
            ],
            ..Outcome::default()
        };
        let retry = driver.complete(outcome(1)).unwrap().remove(0);
        assert!(!driver.take_acceptance(first.id, 1));
        assert_eq!(retry.id, first.id);
        assert_eq!(retry.resources.memory_bytes, Some(191 * 1024 * 1024));
        assert!(driver.deliveries().is_empty(), "{ensure}");
        std::fs::write(&checked, "abc").unwrap();
        assert!(driver.complete(outcome(2)).unwrap().is_empty());
        assert!(!driver.take_acceptance(first.id, 3));
        assert!(driver.take_acceptance(first.id, 2));
        assert_eq!(driver.deliveries().len(), 2);
        driver.finish().unwrap();
    }
}

#[test]
fn retries_missing_outputs() {
    for output in ["\"out.txt\"", "ensure(\"out.txt\", non_empty=True)"] {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(
            folder.path().join("Snakefile"),
            format!(
                r#"
rule make:
    output: {output}
    retries: 1
    shell: "true"
"#
            ),
        )
        .unwrap();
        let launch = Launch {
            target: folder.path().to_path_buf(),
            scratch: folder.path().join("scratch"),
            ..Launch::default()
        };
        let mut driver = snakemake_runtime::driver(&launch).unwrap();
        let first = driver.start().unwrap().remove(0);
        let made = folder.path().join("empty");
        std::fs::write(&made, "").unwrap();
        let outcome = |attempt| Outcome {
            id: first.id,
            attempt,
            files: if output.starts_with("ensure") {
                vec![OutputFile {
                    path: "out.txt".into(),
                    location: made.to_string_lossy().into_owned(),
                    ..OutputFile::default()
                }]
            } else {
                Vec::new()
            },
            ..Outcome::default()
        };
        assert_eq!(driver.complete(outcome(1)).unwrap().len(), 1);
        assert!(!driver.take_acceptance(first.id, 1));
        assert!(driver.complete(outcome(2)).unwrap().is_empty());
        assert!(!driver.take_acceptance(first.id, 2));
        assert!(driver.deliveries().is_empty());
        assert!(driver.finish().is_err());
    }
}

#[test]
fn delivers_storage_outputs() {
    use std::path::PathBuf;
    use workflow_graph::{Delivery, Files, LocalFiles};

    struct Bucket(PathBuf);
    impl Files for Bucket {
        fn local(&self, location: &str) -> std::io::Result<PathBuf> {
            Ok(location
                .strip_prefix("s3://bucket/")
                .map_or_else(|| PathBuf::from(location), |key| self.0.join(key)))
        }

        fn deliver(&self, delivery: &Delivery) -> std::io::Result<()> {
            LocalFiles.deliver(&Delivery {
                target: self.local(&delivery.target)?.to_string_lossy().into_owned(),
                ..delivery.clone()
            })
        }
    }

    let folder = tempfile::tempdir().expect("a temporary directory");
    let workdir = folder.path().join("workflow");
    let bucket = std::sync::Arc::new(Bucket(folder.path().join("bucket")));
    std::fs::create_dir_all(&workdir).expect("makes the workflow folder");
    std::fs::create_dir_all(&bucket.0).expect("makes the bucket");
    std::fs::write(bucket.0.join("A.txt"), "old\n").expect("writes old remote bytes");
    std::fs::write(
        workdir.join("Snakefile"),
        r#"
rule all:
    input: "final.txt"
rule produce:
    output: storage("s3://bucket/{sample}.txt")
    shell: "echo new > {output}"
rule consume:
    input: storage("s3://bucket/A.txt")
    output: "final.txt"
    shell: "cat {input} > {output}"
"#,
    )
    .expect("writes the Snakefile");
    let launch = Launch {
        target: workdir,
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).expect("a driver");
    driver.use_files(bucket.clone());
    let first = driver.start().expect("starts");
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].step, "produce");
    let made = folder.path().join("made.txt");
    std::fs::write(&made, "new\n").expect("writes producer bytes");
    let next = driver
        .complete(Outcome {
            id: first[0].id,
            files: vec![OutputFile {
                path: first[0].outputs[0].clone(),
                location: made.to_string_lossy().into_owned(),
                ..OutputFile::default()
            }],
            ..Outcome::default()
        })
        .expect("accepts producer output");
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].step, "consume");
    let input = next[0]
        .inputs
        .iter()
        .find(|input| input.path.ends_with("/A.txt"))
        .expect("storage input");
    assert_eq!(
        std::fs::read(&input.source).expect("reads consumer bytes"),
        b"new\n"
    );
    let deliveries = driver.deliveries();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].target, "s3://bucket/A.txt");
    bucket
        .deliver(&deliveries[0])
        .expect("publishes producer bytes");
    assert_eq!(
        std::fs::read(bucket.0.join("A.txt")).expect("reads remote bytes"),
        b"new\n"
    );
}

impl Observer for Targets {
    fn event(&mut self, event: Event<'_>) {
        if let Event::Delivered { delivery } = event {
            let target = std::path::Path::new(&delivery.target);
            let target = target.strip_prefix(&self.1).unwrap_or(target);
            self.0.push(target.display().to_string());
        }
    }
}

#[test]
fn delivers_workflow_outputs() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let workdir = folder.path().join("workflow");
    std::fs::create_dir(&workdir).expect("makes the folder");
    std::fs::write(workdir.join("Snakefile"), SNAKEFILE).expect("writes the Snakefile");
    let launch = Launch {
        target: workdir.clone(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).expect("a driver");
    let made = folder.path().join("made");
    std::fs::create_dir(&made).expect("makes the folder");
    let mut executor = Flaky {
        folder: made,
        ran: Vec::new(),
    };
    let mut targets = Targets(
        Vec::new(),
        workdir.canonicalize().unwrap_or(workdir.clone()),
    );
    let execution = Engine::new(&mut executor)
        .observer(&mut targets)
        .run("Snakefile", driver.as_mut());
    assert!(execution.error.is_none(), "{:?}", execution.error);
    let ran: Vec<(&str, u32, Option<u64>)> = (executor.ran.iter())
        .map(|(rule, attempt, memory)| (rule.as_str(), *attempt, *memory))
        .collect();
    // Rules without resources get Snakemake's default of 1000 MB.
    let expected = [
        ("make", 1, Some(100)),
        ("make", 2, Some(200)),
        ("finish", 1, Some(1000)),
        ("all", 1, Some(1000)),
    ];
    assert_eq!(ran, expected);
    // The temporary output of `make` stays out of the working directory.
    assert_eq!(targets.0, ["final.txt"]);
    assert!(Path::new(&targets.1).is_dir());
}

/// `outputflags: temp` makes every output temporary, unless the rule marks it `protected`; a
/// pipe is temporary anyway.
const DEFAULT_FLAGS: &str = r#"
outputflags:
    temp

rule all:
    input: "final.txt", "kept.txt"

rule produce:
    output: "part.txt"
    shell: "echo part > {output}"

rule stream:
    output: pipe("stream.txt")
    shell: "echo stream > {output}"

rule keep:
    output: protected("kept.txt")
    shell: "echo kept > {output}"

rule finish:
    input: "part.txt", "stream.txt"
    output: "final.txt"
    shell: "cat {input} > {output}"
"#;

#[test]
fn applies_output_flags() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let workdir = folder.path().join("workflow");
    std::fs::create_dir(&workdir).expect("makes the folder");
    std::fs::write(workdir.join("Snakefile"), DEFAULT_FLAGS).expect("writes the Snakefile");
    let launch = Launch {
        target: workdir.clone(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).expect("a driver");
    let made = folder.path().join("made");
    std::fs::create_dir(&made).expect("makes the folder");
    let mut executor = Flaky {
        folder: made,
        ran: Vec::new(),
    };
    let mut targets = Targets(
        Vec::new(),
        workdir.canonicalize().unwrap_or(workdir.clone()),
    );
    let execution = Engine::new(&mut executor)
        .observer(&mut targets)
        .run("Snakefile", driver.as_mut());
    assert!(execution.error.is_none(), "{:?}", execution.error);
    // Snakemake 9.27 removes the temporary `part.txt` and the pipe `stream.txt`, and keeps the
    // inputs of the target rule.
    targets.0.sort();
    assert_eq!(targets.0, ["final.txt", "kept.txt"]);
}

/// Makes the outputs of each task in a folder of its own, but no log files.
struct Quiet(std::path::PathBuf);

impl Executor for Quiet {
    fn run(&mut self, attempt: Attempt) -> Running {
        let task = &attempt.task;
        let mut files = Vec::new();
        for output in task
            .outputs
            .iter()
            .filter(|output| !output.starts_with("logs/"))
        {
            let location = self.0.join(format!("{}-{output}", task.id));
            std::fs::write(&location, "x\n").expect("writes");
            files.push(OutputFile {
                path: output.clone(),
                location: location.to_string_lossy().into_owned(),
                ..OutputFile::default()
            });
        }
        Running::ended(Ok(Outcome {
            id: task.id,
            files,
            ..Outcome::default()
        }))
    }
}

#[test]
fn delivers_empty_logs() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let workdir = folder.path().join("workflow");
    std::fs::create_dir(&workdir).expect("makes the folder");
    let snakefile = "rule all:\n    input: \"data.txt\"\n    log: \"logs/all.log\"\n\n\
                     rule A:\n    output: \"data.txt\"\n    log: \"logs/A.log\"\n    \
                     shell: \"touch {output}\"\n";
    std::fs::write(workdir.join("Snakefile"), snakefile).expect("writes the Snakefile");
    let launch = Launch {
        target: workdir.clone(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).expect("a driver");
    let made = folder.path().join("made");
    std::fs::create_dir(&made).expect("makes the folder");
    let mut executor = Quiet(made);
    let mut targets = Targets(
        Vec::new(),
        workdir.canonicalize().unwrap_or(workdir.clone()),
    );
    let execution = Engine::new(&mut executor)
        .observer(&mut targets)
        .run("Snakefile", driver.as_mut());
    assert!(execution.error.is_none(), "{:?}", execution.error);
    // Snakemake 9.27 leaves both logs, empty, as its test_github_issue2142 shows.
    targets.0.sort();
    assert_eq!(targets.0, ["data.txt", "logs/A.log", "logs/all.log"]);
}

/// Makes each directory output with a file `inner.txt` in it, and the other outputs, and notes
/// the steps it ran.
struct Folders(std::path::PathBuf, Vec<String>);

impl Executor for Folders {
    fn run(&mut self, attempt: Attempt) -> Running {
        let task = &attempt.task;
        self.1.push(task.step.clone());
        let mut files = Vec::new();
        for output in &task.outputs {
            let location = self.0.join(format!("{}", task.id));
            if output.ends_with('/') {
                std::fs::create_dir_all(&location).expect("makes the folder");
                std::fs::write(location.join("inner.txt"), "x\n").expect("writes");
            } else {
                std::fs::write(&location, "x\n").expect("writes");
            }
            files.push(OutputFile {
                path: output.clone(),
                location: location.to_string_lossy().into_owned(),
                directory: output.ends_with('/'),
                ..OutputFile::default()
            });
        }
        Running::ended(Ok(Outcome {
            id: task.id,
            files,
            ..Outcome::default()
        }))
    }
}

#[test]
fn tracks_directory_files() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let workdir = folder.path().join("workflow");
    std::fs::create_dir(&workdir).expect("makes the folder");
    // `make` could also make `made/s/inner.txt` with x=s/inner.txt; Snakemake 9.27 plans no
    // such job, as the file is in the folder that the checkpoint made (test_checkpoints_many).
    let snakefile = "def inner(wildcards):\n    folder = checkpoints.make.get(x=\"s\").output[0]\n    \
                     return f\"{folder}/inner.txt\"\n\nrule all:\n    input: inner\n\n\
                     checkpoint make:\n    input: \"src/{x}.txt\"\n    \
                     output: directory(\"made/{x}\")\n    \
                     shell: \"mkdir -p {output} && touch {output}/inner.txt\"\n\n\
                     rule src:\n    output: \"src/{x}.txt\"\n    shell: \"touch {output}\"\n";
    std::fs::write(workdir.join("Snakefile"), snakefile).expect("writes the Snakefile");
    let launch = Launch {
        target: workdir.clone(),
        scratch: folder.path().join("scratch"),
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).expect("a driver");
    let made = folder.path().join("made");
    std::fs::create_dir(&made).expect("makes the folder");
    let mut executor = Folders(made, Vec::new());
    let execution = Engine::new(&mut executor).run("Snakefile", driver.as_mut());
    assert!(execution.error.is_none(), "{:?}", execution.error);
    assert_eq!(executor.1, ["src", "make", "all"]);
}

#[test]
fn exports_target_files() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let snakefile = folder.path().join("Snakefile");
    let text = "rule all:\n    input: reports=expand(\"out/{s}.txt\", s=[\"a\", \"b\"]), \
                total=\"sum.txt\"\n\nrule make:\n    output: \"out/{s}.txt\"\n    \
                shell: \"echo {wildcards.s} > {output}\"\n\nrule sum:\n    \
                input: expand(\"out/{s}.txt\", s=[\"a\", \"b\"])\n    output: \"sum.txt\"\n    \
                shell: \"cat {input} > {output}\"\n";
    std::fs::write(&snakefile, text).expect("writes the Snakefile");
    let work = folder.path().join("work");
    std::fs::create_dir(&work).expect("makes the folder");
    let options = snakemake_runtime::RunSettings {
        workdir: Some(work.clone()),
        ..snakemake_runtime::RunSettings::default()
    };
    let at = |path: &str| work.join(path).to_string_lossy().into_owned();
    for (targets, simulated) in [(Vec::new(), true), (vec!["sum.txt".to_owned()], false)] {
        let launch = Launch {
            target: snakefile.clone(),
            targets: targets.clone(),
            scratch: folder.path().join("scratch"),
            simulated,
            ..Launch::default()
        };
        let settings = snakemake_runtime::Settings::default();
        let mut driver =
            snakemake_runtime::spawn_driver(&launch, settings, options.clone()).expect("a driver");
        let mut simulator = workflow_graph::Simulator::new(folder.path().join("simulator"));
        let mut delivered = Targets(Vec::new(), work.canonicalize().unwrap_or(work.clone()));
        let execution = Engine::new(&mut simulator)
            .observer(&mut delivered)
            .run("sum", &mut driver);
        assert!(execution.error.is_none(), "{:?}", execution.error);
        let exported = driver.exported().expect("the target files");
        assert_eq!(
            workflow_graph::Driver::results(&driver).is_some(),
            !simulated,
            "only a real run has results"
        );
        if targets.is_empty() {
            let reports = exported["reports"].as_array().expect("a group");
            let locations: Vec<&str> = reports
                .iter()
                .map(|file| file["location"].as_str().unwrap())
                .collect();
            assert_eq!(locations, [at("out/a.txt"), at("out/b.txt")], "{exported}");
            assert_eq!(exported["total"]["location"], at("sum.txt"));
            assert_eq!(exported["total"]["class"], "File");
        } else {
            assert_eq!(
                exported["targets"][0]["location"],
                at("sum.txt"),
                "{exported}"
            );
            assert_eq!(
                delivered.0,
                ["out/a.txt", "out/b.txt", "sum.txt"],
                "into its folder"
            );
        }
    }
}

/// Snakemake 9.27 keeps the temporary outputs of a target job, unless its rule is the default
/// target, and removes those that only jobs before it make.
#[test]
fn keeps_target_outputs() {
    let snakefile = "rule first:\n    output: temp('first.txt')\n    shell: 'touch {output}'\nrule named:\n    input: 'before.txt'\n    output: temp('named.txt')\n    shell: 'cp {input} {output}'\nrule before:\n    output: temp('before.txt')\n    shell: 'touch {output}'\n";
    for (target, expected) in [("named", &["named.txt"][..]), ("first", &[])] {
        let folder = tempfile::tempdir().expect("a temporary directory");
        std::fs::write(folder.path().join("Snakefile"), snakefile).expect("writes the Snakefile");
        let launch = Launch {
            target: folder.path().into(),
            targets: vec![target.into()],
            scratch: folder.path().join("scratch"),
            ..Launch::default()
        };
        let mut driver = snakemake_runtime::driver(&launch).expect("a driver");
        let made = folder.path().join("made");
        std::fs::create_dir(&made).expect("makes the folder");
        let workdir = folder.path().canonicalize().expect("the folder");
        let mut targets = Targets(Vec::new(), workdir);
        let execution = Engine::new(&mut Quiet(made))
            .observer(&mut targets)
            .run("Snakefile", driver.as_mut());
        assert!(execution.error.is_none(), "{:?}", execution.error);
        assert_eq!(targets.0, expected, "{target}");
    }
}

/// A folder that is asked for by its path is a Directory of the results and of their schema.
#[test]
fn exports_target_folders() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let snakefile = "rule all:\n    input: 'made/a'\nrule make:\n    output: directory('made/{name}'), 'notes/{name}.txt'\n    shell: 'mkdir {output}'\n";
    std::fs::write(folder.path().join("Snakefile"), snakefile).expect("writes the Snakefile");
    let launch = Launch {
        target: folder.path().into(),
        targets: vec!["made/a".into(), "notes/a.txt".into()],
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let settings = snakemake_runtime::Settings::default();
    let options = snakemake_runtime::RunSettings::default();
    let mut driver = snakemake_runtime::spawn_driver(&launch, settings, options).expect("a driver");
    let outputs = workflow_graph::Driver::outputs(&mut driver);
    let schema = outputs.expect("describes the outputs").expect("a schema");
    let targets = &schema["properties"]["targets"];
    assert_eq!(
        targets["const"],
        serde_json::json!(["made/a", "notes/a.txt"])
    );
    let mut simulator = workflow_graph::Simulator::new(folder.path().join("simulator"));
    let execution = Engine::new(&mut simulator).run("folder", &mut driver);
    assert!(execution.error.is_none(), "{:?}", execution.error);
    let exported = driver.exported().expect("the target files");
    let classes: Vec<_> = (exported["targets"].as_array().expect("a list").iter())
        .map(|file| file["class"].as_str().expect("a class"))
        .collect();
    assert_eq!(classes, ["Directory", "File"], "{exported}");
    let launch = Launch {
        targets: vec!["made/a".into()],
        ..launch
    };
    let mut driver = snakemake_runtime::driver(&launch).expect("a driver");
    let schema = driver.outputs().expect("describes the outputs");
    let items = schema.expect("a schema")["properties"]["targets"]["items"].clone();
    assert_eq!(items["format"], "directory-path", "{items}");
}

/// `ensure(file, True)` asks for a file with content, as `non_empty` is the second argument of
/// Snakemake's `ensure`, and `sha256` the third.
#[test]
fn ensures_positional_options() {
    for (options, content, fails) in [
        ("True", "", true),
        ("True", "x", false),
        ("False, 'abc'", "x", true),
    ] {
        let folder = tempfile::tempdir().expect("a temporary directory");
        let snakefile =
            format!("rule make:\n    output: ensure('out.txt', {options})\n    shell: 'unused'\n");
        std::fs::write(folder.path().join("Snakefile"), snakefile).expect("writes the Snakefile");
        let launch = Launch {
            target: folder.path().into(),
            scratch: folder.path().join("scratch"),
            ..Launch::default()
        };
        let mut driver = snakemake_runtime::driver(&launch).expect("a driver");
        let task = driver.start().expect("starts").remove(0);
        let made = folder.path().join("made");
        std::fs::write(&made, content).expect("writes");
        let file = OutputFile {
            path: "out.txt".into(),
            location: made.to_string_lossy().into_owned(),
            ..OutputFile::default()
        };
        let outcome = Outcome {
            id: task.id,
            files: vec![file],
            ..Outcome::default()
        };
        driver.complete(outcome).expect("takes the outcome");
        assert_eq!(driver.finish().is_err(), fails, "{options}: {content:?}");
    }
}

/// Makes the outputs of each task but the benchmark, with a run that takes as many seconds as its
/// attempt, and fails the attempt `fails`.
struct Timed {
    folder: std::path::PathBuf,
    fails: u32,
    ran: u32,
}

impl Executor for Timed {
    fn run(&mut self, attempt: Attempt) -> Running {
        self.ran += 1;
        let mut files = Vec::new();
        for output in (attempt.task.outputs.iter()).filter(|output| !output.starts_with("time")) {
            let location = self.folder.join(output);
            std::fs::write(&location, "x\n").expect("writes");
            files.push(OutputFile {
                path: output.clone(),
                location: location.to_string_lossy().into_owned(),
                ..OutputFile::default()
            });
        }
        let started = std::time::SystemTime::UNIX_EPOCH;
        let seconds = std::time::Duration::from_secs(attempt.number.into());
        Running::ended(Ok(Outcome {
            id: attempt.task.id,
            exit_code: i32::from(attempt.number == self.fails),
            files,
            started: Some(started),
            ended: Some(started + seconds),
            ..Outcome::default()
        }))
    }

    fn files(&self) -> Option<std::sync::Arc<dyn workflow_graph::Files>> {
        Some(std::sync::Arc::new(workflow_graph::LocalFiles))
    }
}

/// `repeat("times.tsv", 3)` runs the job three times and gives the file a line of each run, as in
/// Snakemake 9.27; a failed run starts the measurement again.
#[test]
fn repeats_measured_jobs() {
    for (name, fails, ran, expected) in [
        ("times.tsv", 0, 3, ["1.00", "2.00", "3.00"]),
        ("times.jsonl", 2, 5, ["3.0", "4.0", "5.0"]),
    ] {
        let folder = tempfile::tempdir().expect("a temporary directory");
        let snakefile = format!(
            "rule all:\n    input: 'out.txt'\nrule make:\n    output: '{{name}}.txt'\n    benchmark: repeat('times{{name}}.{}', 3)\n    retries: 1\n    shell: 'touch {{output}}'\n",
            &name[6..]
        );
        std::fs::write(folder.path().join("Snakefile"), snakefile).expect("writes the Snakefile");
        let launch = Launch {
            target: folder.path().into(),
            targets: vec!["out.txt".into()],
            scratch: folder.path().join("scratch"),
            ..Launch::default()
        };
        let mut driver = snakemake_runtime::driver(&launch).expect("a driver");
        let made = folder.path().join("made");
        std::fs::create_dir(&made).expect("makes the folder");
        let mut executor = Timed {
            folder: made,
            fails,
            ran: 0,
        };
        let execution = Engine::new(&mut executor).run("Snakefile", driver.as_mut());
        assert!(execution.error.is_none(), "{:?}", execution.error);
        assert_eq!(executor.ran, ran, "{name}");
        let file = folder.path().join(name.replace("times", "timesout"));
        let text = std::fs::read_to_string(file).expect("the benchmark");
        let lines: Vec<_> = (text.lines())
            .filter(|line| !line.starts_with("s\t"))
            .collect();
        assert_eq!(lines.len(), 3, "{text}");
        for (line, seconds) in lines.iter().zip(expected) {
            let found = line.starts_with(&format!("{seconds}\t"))
                || line.ends_with(&format!("\"s\": {seconds}}}"));
            assert!(found, "{seconds}: {line}");
        }
    }
}
