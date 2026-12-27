//! Nextflow's `publishDir`: which outputs of a finished task the driver asks the engine to
//! deliver, where, and how, from the process and from the config.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use workflow_graph::{DeliveryMode, Engine, Event, Launch, Observer, Simulator};

#[test]
fn carries_remote_guard() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("main.nf"),
        r#"
process MAKE {
    publishDir 's3://bucket/results', mode: 'copy', overwrite: false
    output:
    path 'result.txt'
    script:
    'touch result.txt'
}
workflow { MAKE() }
"#,
    )
    .unwrap();
    let mut driver = nextflow_runtime::driver(&Launch {
        target: directory.path().to_owned(),
        ..Launch::default()
    })
    .unwrap();
    let tasks = driver.start().unwrap();
    driver
        .complete(workflow_graph::Outcome {
            id: tasks[0].id,
            files: vec![workflow_graph::OutputFile {
                path: "result.txt".into(),
                location: "/work/result.txt".into(),
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();
    let deliveries = driver.deliveries();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].target, "s3://bucket/results/result.txt");
    assert!(!deliveries[0].overwrite);
}

const PIPELINE: &str = r#"
process MAKE {
    publishDir "${params.outdir}/made", mode: 'copy', pattern: '*.txt'
    publishDir "${params.outdir}/all", saveAs: { name -> name.endsWith('.log') ? "logs/${name}" : name }
    input:
    val id
    output:
    path "${id}.txt"
    path "${id}.log"
    path 'versions.yml'
    script:
    """
    echo ${id} > ${id}.txt
    echo log > ${id}.log
    touch versions.yml
    """
}

process CONFIGURED {
    input:
    path text
    output:
    path 'copy.txt'
    path 'versions.yml'
    script:
    """
    cp ${text} copy.txt
    touch versions.yml
    """
}

workflow {
    CONFIGURED(MAKE('a')[0])
}
"#;

const CONFIG: &str = r#"
params.outdir = 'results'
process {
    withName: CONFIGURED {
        publishDir = [
            path: { "${params.outdir}/${task.process.toLowerCase()}" },
            mode: 'rellink',
            saveAs: { filename -> filename.equals('versions.yml') ? null : filename },
        ]
    }
}
"#;

#[test]
fn rejects_publish_options() {
    for (option, diagnostic) in [
        ("failOnError: false", "publishDir option `failOnError`"),
        ("failOnError: 'false'", "publishDir option `failOnError`"),
        ("failOnError: 1", "publishDir option `failOnError`"),
        ("failOnError: { false }", "publishDir option `failOnError`"),
        ("contentType: true", "publishDir option `contentType`"),
        (
            "contentType: 'text/plain'",
            "publishDir option `contentType`",
        ),
        ("tags: [sample: 'a']", "publishDir option `tags`"),
    ] {
        for from_config in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let directive = if from_config {
                String::new()
            } else {
                format!(" publishDir 'published', {option}\n")
            };
            let script = format!(
                "process P {{\n{directive} output:\n path 'out.txt'\n script:\n 'touch out.txt'\n}}\nworkflow {{ P() }}"
            );
            std::fs::write(directory.path().join("main.nf"), script).unwrap();
            if from_config {
                std::fs::write(
                    directory.path().join("nextflow.config"),
                    format!("process.publishDir = [path: 'published', {option}]"),
                )
                .unwrap();
            }
            let mut driver = nextflow_runtime::driver(&Launch {
                target: directory.path().to_owned(),
                ..Launch::default()
            })
            .unwrap();
            let error = driver.start().expect_err("unsupported publishing");
            assert!(error.unsupported, "{error}");
            assert!(error.to_string().contains(diagnostic), "{error}");
        }
    }
}

#[test]
fn accepts_disabled_publish() {
    for options in [
        "mode: 'copy', failOnError: true, contentType: false, tags: [:]",
        "mode: 'copy', failOnError: 'TRUE'",
        "mode: 'copy', failOnError: null, contentType: null, tags: null",
        "enabled: false, mode: 'move', failOnError: false, contentType: true, tags: [sample: 'a']",
    ] {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("main.nf"), format!("process P {{\n publishDir 'published', {options}\n script:\n 'true'\n}}\nworkflow {{ P() }}")).unwrap();
        let mut driver = nextflow_runtime::driver(&Launch {
            target: directory.path().to_owned(),
            ..Launch::default()
        })
        .unwrap();
        assert_eq!(driver.start().expect("supported options").len(), 1);
    }
}

/// Notes each delivery as its target relative to the launch directory and its mode.
#[derive(Default)]
struct Deliveries(Vec<(String, DeliveryMode)>, std::path::PathBuf);

impl Observer for Deliveries {
    fn event(&mut self, event: Event<'_>) {
        if let Event::Delivered { delivery } = event {
            let target = std::path::Path::new(&delivery.target);
            let target = target.strip_prefix(&self.1).unwrap_or(target);
            self.0.push((target.display().to_string(), delivery.mode));
        }
    }
}

#[test]
fn copies_move_outputs() {
    for configured in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let script = if configured {
            PIPELINE.to_owned()
        } else {
            PIPELINE.replace("mode: 'copy'", "mode: 'move'")
        };
        let config = if configured {
            CONFIG.replace("mode: 'rellink'", "mode: 'move'")
        } else {
            CONFIG.to_owned()
        };
        std::fs::write(directory.path().join("main.nf"), script).unwrap();
        std::fs::write(directory.path().join("nextflow.config"), config).unwrap();
        let mut driver = nextflow_runtime::driver(&Launch {
            target: directory.path().to_owned(),
            simulated: true,
            ..Launch::default()
        })
        .unwrap();
        let mut executor = Simulator::new(directory.path().join("simulator"));
        let mut deliveries = Deliveries(Vec::new(), std::env::current_dir().unwrap());
        let execution = Engine::new(&mut executor)
            .observer(&mut deliveries)
            .run("main.nf", driver.as_mut());
        assert!(execution.error.is_none(), "{:?}", execution.error);
        let target = if configured {
            "results/configured/copy.txt"
        } else {
            "results/made/a.txt"
        };
        assert!(deliveries.0.contains(&(target.into(), DeliveryMode::Copy)));
        assert_eq!(execution.graph.nodes.len(), 2);
    }
}

#[test]
fn publishes_directed_outputs() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    std::fs::write(directory.path().join("main.nf"), PIPELINE).expect("writes the script");
    std::fs::write(directory.path().join("nextflow.config"), CONFIG).expect("writes the config");
    // Relative publish paths are relative to the launch directory, the current one.
    let launch_dir = std::env::current_dir().expect("a current directory");
    let launch = Launch {
        target: directory.path().to_owned(),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = nextflow_runtime::driver(&launch).expect("a driver");
    let mut executor = Simulator::new(directory.path().join("simulator"));
    let mut deliveries = Deliveries(Vec::new(), launch_dir);
    let execution = Engine::new(&mut executor)
        .observer(&mut deliveries)
        .run("main.nf", driver.as_mut());
    assert!(execution.error.is_none(), "{:?}", execution.error);
    let expected = [
        ("results/made/a.txt", DeliveryMode::Copy),
        ("results/all/a.txt", DeliveryMode::Link),
        ("results/all/logs/a.log", DeliveryMode::Link),
        ("results/all/versions.yml", DeliveryMode::Link),
        ("results/configured/copy.txt", DeliveryMode::RelativeLink),
    ];
    let expected: Vec<(String, DeliveryMode)> = expected
        .iter()
        .map(|(target, mode)| (target.to_string(), *mode))
        .collect();
    assert_eq!(deliveries.0, expected);
}

/// Gives each task back its inputs and a file `made.txt`, as a glob in a real work directory
/// finds them.
struct WithInputs(std::path::PathBuf);

impl workflow_graph::Executor for WithInputs {
    fn run(&mut self, attempt: workflow_graph::Attempt) -> workflow_graph::Running {
        let task = &attempt.task;
        let mut files = Vec::new();
        let names = task.inputs.iter().map(|input| input.path.clone());
        for name in names.chain(["made.txt".to_owned()]) {
            let location = self.0.join(format!("{}-{name}", task.id));
            std::fs::write(&location, "x").expect("writes");
            files.push(workflow_graph::OutputFile {
                path: name,
                location: location.to_string_lossy().into_owned(),
                ..Default::default()
            });
        }
        workflow_graph::Running::ended(Ok(workflow_graph::Outcome {
            id: task.id,
            files,
            ..Default::default()
        }))
    }
}

#[test]
fn excludes_staged_inputs() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let script = r#"
process TAKE {
    publishDir 'published', mode: 'copy'
    input:
    path text
    output:
    path '*.txt'
    path 'in.txt', emit: named
    script:
    "touch made.txt"
}

workflow {
    TAKE(file('in.txt'))
}
"#;
    std::fs::write(directory.path().join("main.nf"), script).expect("writes the script");
    std::fs::write(directory.path().join("in.txt"), "in\n").expect("writes the input");
    let launch = Launch {
        target: directory.path().join("main.nf"),
        ..Launch::default()
    };
    let mut driver = nextflow_runtime::driver(&launch).expect("a driver");
    let mut executor = WithInputs(directory.path().to_owned());
    let mut deliveries = Deliveries(Vec::new(), std::env::current_dir().expect("a directory"));
    let execution = Engine::new(&mut executor)
        .observer(&mut deliveries)
        .run("main.nf", driver.as_mut());
    assert!(execution.error.is_none(), "{:?}", execution.error);
    // The glob takes only what the task made; the name of an input takes it.
    let targets: Vec<&str> = deliveries
        .0
        .iter()
        .map(|(target, _)| target.as_str())
        .collect();
    assert_eq!(targets, ["published/made.txt", "published/in.txt"]);
}

/// Gives each task these files, whatever its outputs ask for; a name with `/` at its end is a
/// folder.
struct Listed(&'static [&'static str]);

impl workflow_graph::Executor for Listed {
    fn run(&mut self, attempt: workflow_graph::Attempt) -> workflow_graph::Running {
        let files = (self.0.iter()).map(|name| workflow_graph::OutputFile {
            path: name.trim_end_matches('/').to_owned(),
            location: format!("/store/{}", name.trim_end_matches('/')),
            directory: name.ends_with('/'),
            ..Default::default()
        });
        workflow_graph::Running::ended(Ok(workflow_graph::Outcome {
            id: attempt.task.id,
            files: files.collect(),
            ..Default::default()
        }))
    }
}

/// The files that a process with this output publishes when its task leaves `files`.
fn published(output: &str, files: &'static [&'static str]) -> String {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let types = output.contains("files(");
    let script = format!(
        "nextflow.enable.types = {types}\nprocess MAKE {{\n    publishDir 'published'\n    \
         output:\n    {output}\n    script:\n    'make'\n}}\nworkflow {{\n    MAKE()\n}}\n"
    );
    std::fs::write(directory.path().join("main.nf"), script).expect("writes the script");
    let launch = Launch {
        target: directory.path().join("main.nf"),
        ..Launch::default()
    };
    let mut driver = nextflow_runtime::driver(&launch).expect("a driver");
    let mut deliveries = Deliveries(Vec::new(), std::env::current_dir().expect("a directory"));
    let execution = Engine::new(&mut Listed(files))
        .observer(&mut deliveries)
        .run("main.nf", driver.as_mut());
    assert!(execution.error.is_none(), "{output}: {:?}", execution.error);
    let names = (deliveries.0.iter()).map(|(target, _)| target.trim_start_matches("published/"));
    names.collect::<Vec<_>>().join(" ")
}

#[test]
fn matches_hidden_files() {
    let files = &[
        ".command.sh",
        ".b.txt",
        "a.txt",
        "out/.c/d.txt",
        "out/.c/.f.txt",
        "out/e.txt",
    ];
    for (output, expected) in [
        ("path '*'", "a.txt"),
        ("path '*.txt'", "a.txt"),
        ("path '**.txt'", "a.txt out/e.txt"),
        ("path '*', hidden: true", ".command.sh .b.txt a.txt"),
        ("path '.command.*'", ".command.sh"),
        ("path '.b.txt'", ".b.txt"),
        ("path '{.b,a}*'", ".b.txt a.txt"),
        ("path '*{.txt,.sh}'", "a.txt"),
        ("path '{.b.txt,*.txt}'", ".b.txt a.txt"),
        ("path '{*,.b}{.txt,.sh}'", ".b.txt a.txt"),
        ("path 'out/{.c,e}{/d,}.txt'", "out/.c/d.txt out/e.txt"),
        ("path 'out/.c/*'", "out/.c/d.txt"),
        ("path 'out/{.c,*}/*.txt'", "out/.c/d.txt"),
        ("all = files('*')", "a.txt"),
        ("all = files('*', hidden: true)", ".command.sh .b.txt a.txt"),
    ] {
        assert_eq!(published(output, files), expected, "{output}");
    }
}

#[test]
fn matches_nested_files() {
    let files = &["a.txt", "out/", "out/b/", "out/b/c.txt"];
    for (output, expected) in [
        ("path '*'", "a.txt out"),
        ("path '**'", "a.txt out/b/c.txt"),
        ("path 'out/**'", "out/b/c.txt"),
        ("path '**', type: 'any'", "a.txt out out/b out/b/c.txt"),
        ("path 'out/**', type: 'file'", "out/b/c.txt"),
        ("path '*', type: 'dir', arity: '1'", "out"),
        ("path 'out**', type: 'dir'", "out out/b"),
        ("all = files('**', type: 'dir')", "out out/b"),
        ("all = files('**')", "a.txt out/b/c.txt"),
    ] {
        assert_eq!(published(output, files), expected, "{output}");
    }
}

const OUTPUTS: &str = r#"
process MAKE {
    input:
    val id
    output:
    tuple val(id), path("${id}.txt"), path("${id}.log")
    script:
    "touch ${id}.txt ${id}.log"
}

workflow {
    main:
    made = MAKE(channel.of('a'))
    publish:
    texts = made.map { id, text, log -> [id: id, text: text] }
    logs = made
}

output {
    texts {
        path 'texts'
        index {
            path 'texts.csv'
            header true
        }
    }
    logs {
        path { id, text, log -> log >> "logs/${id}/" }
    }
}
"#;

/// Makes each output of a task as a file named after it.
struct Maker(std::path::PathBuf);

impl workflow_graph::Executor for Maker {
    fn run(&mut self, attempt: workflow_graph::Attempt) -> workflow_graph::Running {
        let task = &attempt.task;
        let files = (task.outputs.iter())
            .map(|name| {
                let location = self.0.join(name);
                std::fs::write(&location, "x").expect("writes");
                workflow_graph::OutputFile {
                    path: name.clone(),
                    location: location.to_string_lossy().into_owned(),
                    ..Default::default()
                }
            })
            .collect();
        workflow_graph::Running::ended(Ok(workflow_graph::Outcome {
            id: task.id,
            files,
            ..Default::default()
        }))
    }
}

#[test]
fn publishes_workflow_outputs() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    std::fs::write(directory.path().join("main.nf"), OUTPUTS).expect("writes the script");
    let results = directory.path().join("results");
    let launch = Launch {
        target: directory.path().join("main.nf"),
        output_dir: Some(results.clone()),
        ..Launch::default()
    };
    let made = directory.path().join("made");
    std::fs::create_dir(&made).expect("makes the folder");
    let mut driver = nextflow_runtime::driver(&launch).expect("a driver");
    let mut deliveries = Deliveries(Vec::new(), results.clone());
    let execution = Engine::new(&mut Maker(made))
        .observer(&mut deliveries)
        .run("main.nf", driver.as_mut());
    assert!(execution.error.is_none(), "{:?}", execution.error);
    let mut targets: Vec<&str> = deliveries
        .0
        .iter()
        .map(|(target, _)| target.as_str())
        .collect();
    targets.sort_unstable();
    assert_eq!(targets, ["logs/a/a.log", "texts/a.txt"]);
    // The index names the files at their new places.
    let index = std::fs::read_to_string(results.join("texts.csv")).expect("an index");
    let text = results.join("texts/a.txt");
    assert_eq!(
        index,
        format!("\"id\",\"text\"\n\"a\",\"{}\"\n", text.display())
    );
}

/// Two files of one name from two tasks each go where their publish statement says, also in the
/// index.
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
         two >> 'two/'\n        }}\n        index {{\n            path 'pairs.csv'\n        }}\n    }}\n}}\n",
        process("ONE"),
        process("TWO")
    );
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("main.nf"), script).unwrap();
    let results = directory.path().join("results");
    let mut driver = nextflow_runtime::driver(&Launch {
        target: directory.path().join("main.nf"),
        output_dir: Some(results.clone()),
        ..Launch::default()
    })
    .unwrap();
    let mut places = std::collections::BTreeMap::new();
    for task in driver.start().unwrap() {
        let outcome = workflow_graph::Outcome {
            id: task.id,
            files: vec![workflow_graph::OutputFile {
                path: "out.txt".into(),
                location: format!("/work/{}/out.txt", task.step),
                ..Default::default()
            }],
            ..Default::default()
        };
        driver.complete(outcome).unwrap();
        for delivery in driver.deliveries() {
            places.insert(delivery.location, delivery.target);
        }
    }
    driver.finish().unwrap();
    let place = |name: &str| results.join(name).to_string_lossy().into_owned();
    let (one, two) = (place("one.txt"), place("two/out.txt"));
    let expected = [
        ("/work/ONE/out.txt".to_owned(), one.clone()),
        ("/work/TWO/out.txt".to_owned(), two.clone()),
    ];
    assert_eq!(places, expected.into());
    let index = std::fs::read_to_string(results.join("pairs.csv")).unwrap();
    assert_eq!(index, format!("\"{one}\",\"{two}\"\n"));
}

/// Two published files with the same path in different storages (`s3://data/run/x` and
/// `/data/run/x`) keep their own targets and index entries.
#[test]
fn separates_storage_paths() {
    let process = |name: &str| {
        format!("process {name} {{\n    output:\n    path 'x'\n    script:\n    'touch x'\n}}\n")
    };
    let script = format!(
        "{}{}workflow {{\n    main:\n    pairs = ONE().combine(TWO())\n    publish:\n    pairs = pairs\n}}\n\
         output {{\n    pairs {{\n        path {{ one, two ->\n            one >> 'remote.txt'\n            \
         two >> 'local.txt'\n        }}\n        index {{\n            path 'pairs.csv'\n        }}\n    }}\n}}\n",
        process("ONE"),
        process("TWO")
    );
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("main.nf"), script).unwrap();
    let results = directory.path().join("results");
    let mut driver = nextflow_runtime::driver(&Launch {
        target: directory.path().join("main.nf"),
        output_dir: Some(results.clone()),
        ..Launch::default()
    })
    .unwrap();
    let mut places = std::collections::BTreeMap::new();
    for task in driver.start().unwrap() {
        let location = match task.step.as_str() {
            "ONE" => "s3://data/run/x",
            _ => "/data/run/x",
        };
        let outcome = workflow_graph::Outcome {
            id: task.id,
            files: vec![workflow_graph::OutputFile {
                path: "x".into(),
                location: location.into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        driver.complete(outcome).unwrap();
        for delivery in driver.deliveries() {
            places.insert(delivery.location, delivery.target);
        }
    }
    driver.finish().unwrap();
    let place = |name: &str| results.join(name).to_string_lossy().into_owned();
    let (remote, local) = (place("remote.txt"), place("local.txt"));
    let expected = [
        ("s3://data/run/x".to_owned(), remote.clone()),
        ("/data/run/x".to_owned(), local.clone()),
    ];
    assert_eq!(places, expected.into());
    let index = std::fs::read_to_string(results.join("pairs.csv")).unwrap();
    assert_eq!(index, format!("\"{remote}\",\"{local}\"\n"));
}

#[test]
fn excludes_work_directory() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    // nf-core's EPANG_PLACE with the default publishDir of nf-core pipelines: Nextflow gives
    // the work directory the empty name, which saveAs turns down.
    let script = r#"
process PLACE {
    publishDir 'published', saveAs: { filename -> filename.equals('versions.yml') ? null : filename }
    output:
    path("./."), emit: all
    path "*.log", emit: log
    script:
    """
    echo log > x.log
    """
}

workflow {
    PLACE()
}
"#;
    std::fs::write(directory.path().join("main.nf"), script).expect("writes the script");
    let launch_dir = std::env::current_dir().expect("a current directory");
    let launch = Launch {
        target: directory.path().to_owned(),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = nextflow_runtime::driver(&launch).expect("a driver");
    let mut executor = Simulator::new(directory.path().join("simulator"));
    let mut deliveries = Deliveries(Vec::new(), launch_dir);
    let execution = Engine::new(&mut executor)
        .observer(&mut deliveries)
        .run("main.nf", driver.as_mut());
    assert!(execution.error.is_none(), "{:?}", execution.error);
    let targets: Vec<&str> = deliveries
        .0
        .iter()
        .map(|(target, _)| target.as_str())
        .collect();
    assert_eq!(targets, ["published/x.log"]);
}

/// A host whose launch folder is not the working directory of the process.
struct Launched(std::path::PathBuf);

impl nextflow_evaluator::interpreter::Host for Launched {
    fn print(&mut self, _: &str) {}

    fn launch_dir(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }
}

#[test]
fn publishes_below_launch() {
    let directory = tempfile::tempdir().unwrap();
    let (project, launch) = (
        directory.path().join("project"),
        directory.path().join("launch"),
    );
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&launch).unwrap();
    std::fs::write(
        project.join("main.nf"),
        r#"
process MAKE {
    publishDir "${params.outdir}/made", mode: 'copy'
    output:
    path 'result.txt'
    script:
    'touch result.txt'
}
workflow { MAKE() }
"#,
    )
    .unwrap();
    std::fs::write(launch.join("nextflow.config"), "params.outdir = 'chosen'\n").unwrap();
    let settings = nextflow_runtime::driver::Settings {
        host: Box::new(Launched(launch.clone())),
        ..Default::default()
    };
    let target = Launch {
        target: project.join("main.nf"),
        ..Launch::default()
    };
    let mut driver = nextflow_runtime::driver::Nextflow::new(&target, settings).unwrap();
    let inputs = workflow_graph::Driver::inputs(&mut driver)
        .unwrap()
        .unwrap();
    assert_eq!(
        inputs.base, launch,
        "relative inputs start from the launch folder"
    );
    let tasks = workflow_graph::Driver::start(&mut driver).unwrap();
    let outcome = workflow_graph::Outcome {
        id: tasks[0].id,
        files: vec![workflow_graph::OutputFile {
            path: "result.txt".into(),
            location: "/work/result.txt".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    workflow_graph::Driver::complete(&mut driver, outcome).unwrap();
    let deliveries = workflow_graph::Driver::deliveries(&mut driver);
    let wanted = launch.join("chosen/made/result.txt");
    assert_eq!(deliveries[0].target, wanted.to_string_lossy());
}

/// As Nextflow documents it, `overwrite` is off by default for a task that a resumed run takes
/// from an earlier one, so that a published file that the user edited stays.
#[test]
fn keeps_published_files() {
    let directory = tempfile::tempdir().unwrap();
    let launched = directory.path().to_owned();
    let replaces = std::cell::Cell::new(false);
    let deliver = |option: &str, folder: bool, (resume, cached): (bool, bool)| {
        let path = if folder {
            "s3://bucket/results"
        } else {
            "results"
        };
        let script = format!(
            "process MAKE {{\n    publishDir '{path}', mode: 'copy'{option}\n    output:\n    path 'result'\n    script:\n    'true'\n}}\nworkflow {{ MAKE() }}\n"
        );
        std::fs::write(launched.join("main.nf"), script).unwrap();
        let settings = nextflow_runtime::driver::Settings {
            host: Box::new(Keeper(Launched(launched.clone()), replaces.get())),
            resume,
            ..Default::default()
        };
        let launch = Launch {
            target: launched.join("main.nf"),
            ..Launch::default()
        };
        let mut driver = nextflow_runtime::driver::Nextflow::new(&launch, settings).unwrap();
        let tasks = workflow_graph::Driver::start(&mut driver).unwrap();
        let outcome = workflow_graph::Outcome {
            id: tasks[0].id,
            cached,
            files: vec![workflow_graph::OutputFile {
                path: "result".into(),
                location: "/work/result".into(),
                directory: folder,
                ..Default::default()
            }],
            ..Default::default()
        };
        workflow_graph::Driver::complete(&mut driver, outcome).unwrap();
        workflow_graph::Driver::deliveries(&mut driver)[0].overwrite
    };
    assert!(!deliver("", false, (true, true)), "a resumed task");
    assert!(deliver("", false, (true, false)), "a task that ran again");
    assert!(deliver("", false, (false, true)), "a run that is no resume");
    assert!(deliver(", overwrite: true", false, (true, true)));
    assert!(!deliver(", overwrite: false", false, (false, false)));
    // A storage provider cannot keep an existing folder, so a folder there is written again.
    assert!(deliver("", true, (true, true)), "a remote folder");
    // A host that keeps the delivered files itself hears only what the workflow says.
    replaces.set(true);
    assert!(deliver("", false, (true, true)), "a host that replaces");
    assert!(!deliver(", overwrite: false", false, (true, true)));
}

/// A host that may look after the delivered files itself.
struct Keeper(Launched, bool);

impl nextflow_evaluator::interpreter::Host for Keeper {
    fn print(&mut self, text: &str) {
        self.0.print(text);
    }

    fn launch_dir(&self) -> String {
        self.0.launch_dir()
    }

    fn replaces_saved(&self) -> bool {
        self.1
    }
}
