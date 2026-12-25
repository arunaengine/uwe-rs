//! Checks run pins, changed inputs, completion order and reproducible repeats.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::Path;

use run_database::{Database, SourceKind};

use super::common;

use common::WebServer;

/// Reads a sample sheet from the web while it plans, and runs one task per row.
const SHEET_WORKFLOW: &str = r#"
params.sheet = null

process SAY {
    input:
    val id
    output:
    path "${id}.txt"
    script:
    """
    echo ${id} > ${id}.txt
    """
}

workflow {
    channel.of(file(params.sheet)).splitCsv(header: true).map { row -> row.id } | SAY
}
"#;

/// Collects files in the order their tasks finish, unless `SORTED` sorts them.
const COLLECT_WORKFLOW: &str = r#"
process MAKE {
    input:
    val x
    output:
    path "${x}.txt"
    script:
    """
    echo ${x} > ${x}.txt
    """
}

process JOIN {
    input:
    path files
    output:
    path 'all.txt'
    script:
    """
    cat ${files} > all.txt
    """
}

workflow {
    MAKE(channel.of(1, 2, 3))
    JOIN(MAKE.out.collect()SORTED)
}
"#;

/// Counts the bytes of a file on the web, and writes the time, which differs in every run.
const REAL_WORKFLOW: &str = r#"
params.data = null

process COUNT {
    container 'debian:stable-slim'
    input:
    path data
    output:
    path 'count.txt'
    script:
    """
    wc -c < ${data} > count.txt
    """
}

process STAMP {
    container 'debian:stable-slim'
    output:
    path 'stamp.txt'
    script:
    """
    date +%s%N > stamp.txt
    """
}

workflow {
    COUNT(channel.of(file(params.data)))
    STAMP()
}
"#;

/// Lists the network interfaces that the task sees.
const NETWORK_WORKFLOW: &str = r#"
process NETS {
    container 'debian:stable-slim'
    output:
    path 'nets.txt'
    script:
    """
    ls /sys/class/net > nets.txt
    """
}

workflow {
    NETS()
}
"#;

/// Runs the binary in `directory` with the cache folder `cache`, and gives its exit code and
/// what it printed.
fn uwe(directory: &Path, cache: &Path, arguments: &[&str]) -> (i32, String) {
    let output = common::command()
        .args(arguments)
        .current_dir(directory)
        .env("XDG_CACHE_HOME", cache)
        .output()
        .expect("runs uwe");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    (
        output.status.code().unwrap_or(-1),
        format!("{stdout}{stderr}"),
    )
}

fn database(cache: &Path) -> Database {
    Database::open(&cache.join("uwe/runs.sqlite")).expect("opens the run database")
}

/// The id of the latest run in the database.
fn latest(cache: &Path) -> String {
    database(cache).runs(1).expect("lists the runs")[0]
        .id
        .clone()
}

#[test]
fn reports_pinned_changes() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let (folder, cache) = (root.path().join("pipeline"), root.path().join("cache"));
    std::fs::create_dir_all(&folder).expect("makes the folder");
    std::fs::write(folder.join("main.nf"), SHEET_WORKFLOW).expect("writes");
    std::fs::write(folder.join("extra.config"), "params.unused = 1\n").expect("writes");
    let server = WebServer::start(&[("/sheet.csv", "id\na\nb\n")]);
    let sheet = format!("{}/sheet.csv", server.address);
    let (code, output) = uwe(
        &folder,
        &cache,
        &[
            "run",
            "-executor",
            "simulator",
            "main.nf",
            "--sheet",
            &sheet,
            "-c",
            "extra.config",
        ],
    );
    assert_eq!(code, 0, "{output}");
    let run = latest(&cache);
    let database = database(&cache);
    let recorded = database.run(&run).expect("reads").expect("the run");
    assert!(recorded.program.expect("a program").starts_with("uwe "));
    let canonical = folder.canonicalize().expect("a folder");
    let launch = Path::new(recorded.launch.as_deref().expect("a launch folder"));
    assert_eq!(launch.canonicalize().expect("the folder"), canonical);
    let sources = database.sources(&run).expect("reads the sources");
    let kinds: Vec<(SourceKind, String)> = (sources.iter())
        .map(|source| {
            let name = Path::new(&source.path).file_name().expect("a name");
            (source.kind, name.to_string_lossy().into_owned())
        })
        .collect();
    assert!(
        kinds.contains(&(SourceKind::Workflow, "main.nf".into())),
        "{kinds:?}"
    );
    assert!(
        kinds.contains(&(SourceKind::Named, "extra.config".into())),
        "{kinds:?}"
    );
    let remote = database.remote_files(&run).expect("reads the remote files");
    assert_eq!(remote.len(), 1, "{remote:?}");
    assert_eq!(remote[0].address, sheet);
    assert_eq!(remote[0].size, 7);
    assert!(remote[0].version.is_some(), "the ETag of the server");
    let (code, output) = uwe(&folder, &cache, &["changes", &run]);
    assert_eq!(code, 0, "{output}");
    assert!(
        output.contains("Nothing changed since the run."),
        "{output}"
    );
    // The workflow and the sample sheet change.
    std::fs::write(
        folder.join("main.nf"),
        format!("{SHEET_WORKFLOW}// changed\n"),
    )
    .expect("writes");
    server.set("/sheet.csv", "id\na\nc\n");
    let (code, output) = uwe(&folder, &cache, &["changes", &run]);
    assert_eq!(code, 0, "{output}");
    assert!(
        output.contains("The files of the workflow: 1 of"),
        "{output}"
    );
    assert!(output.contains("changed  main.nf"), "{output}");
    assert!(
        output.contains(&format!("changed  {sheet}: its version is")),
        "{output}"
    );
    // A simulated run keeps no copy of its workflow, so its repeat cannot restore it.
    let (code, output) = uwe(&folder, &cache, &["repeat", &run]);
    assert_eq!(code, 1, "{output}");
    assert!(output.contains("keeps no copy"), "{output}");
}

/// Prints a remote file that the build of the pipeline reads, and runs no task.
const READ_WORKFLOW: &str =
    "params.sheet = null\nworkflow {\n  println(file(params.sheet).text.trim())\n}\n";

/// A repeat reads the remote files of the run it repeats as they were, also while the
/// workflow compiles.
#[test]
fn repeats_pinned_reads() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let (folder, cache) = (root.path().join("pipeline"), root.path().join("cache"));
    std::fs::create_dir_all(&folder).expect("makes the folder");
    std::fs::write(folder.join("main.nf"), READ_WORKFLOW).expect("writes");
    let server = WebServer::start(&[("/sheet.txt", "first-sheet\n")]);
    let sheet = format!("{}/sheet.txt", server.address);
    let arguments = ["run", "-executor", "local", "main.nf", "--sheet", &sheet];
    let (code, output) = uwe(&folder, &cache, &arguments);
    assert_eq!(code, 0, "{output}");
    assert!(output.contains("first-sheet"), "{output}");
    let run = latest(&cache);
    server.set("/sheet.txt", "second-sheet\n");
    let (code, output) = uwe(&folder, &cache, &["repeat", &run]);
    assert_eq!(code, 0, "{output}");
    assert!(output.contains("first-sheet"), "{output}");
    assert!(!output.contains("second-sheet"), "{output}");
}

/// A repeat keeps the options that a run typed with two hyphens, and so does a repeat of it.
#[test]
fn repeats_posix_options() {
    let demo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../demo");
    let mut wrong = Vec::new();
    for (command, file, parameter) in [
        (&["run"][..], "nextflow/main.nf", "--config=a=1"),
        (&["run"], "snakemake/hello.smk", "--profile=x"),
        (&["run"], "cwl/hello_world.cwl", "--message=x"),
        (&["run"], "wdl/hello.wdl", "--greeting=x"),
        (&["graph"], "wdl/hello.wdl", "--greeting=x"),
        (&["tool", "run"], "tools/sort.cwl", "--text=text.txt"),
    ] {
        let root = tempfile::tempdir().expect("a temporary directory");
        let (folder, cache) = (root.path().join("pipeline"), root.path().join("cache"));
        std::fs::create_dir_all(&folder).expect("makes the folder");
        std::fs::write(folder.join("text.txt"), "b\na\n").expect("writes");
        let name = file.rsplit('/').next().expect("a name");
        std::fs::copy(demo.join(file), folder.join(name)).expect("copies the workflow");
        let options = [
            "--executor",
            "simulator",
            "--no-network",
            "--task-minutes=5",
        ];
        let image = ["--default-image=debian:12", "--", parameter];
        let words = [command, &[name], &options, &image].concat();
        let (code, output) = uwe(&folder, &cache, &words);
        assert_eq!(code, 0, "{words:?}: {output}");
        let first = latest(&cache);
        let database = database(&cache);
        let given = database.run(&first).expect("reads").expect("a run");
        assert_eq!(given.parameters.len(), 1, "{:?}", given.parameters);
        let (code, output) = uwe(&folder, &cache, &["changes", &first]);
        if code != 0 {
            wrong.push(format!("{words:?}: changes: {output}"));
        }
        let mut run = first;
        for number in ["first", "second"] {
            let (code, output) = uwe(&folder, &cache, &["repeat", &run]);
            let last = latest(&cache);
            if code != 0 || last == run {
                wrong.push(format!("{words:?}: {number} repeat: {output}"));
                break;
            }
            let repeated = database.run(&last).expect("reads").expect("a run");
            let kept = [
                &["-no-network"][..],
                &["-default-image", "debian:12"],
                &["-task-minutes", "5"],
            ]
            .iter()
            .all(|words| (repeated.arguments.windows(words.len())).any(|kept| kept == *words));
            if !kept || repeated.parameters != given.parameters || !repeated.simulated {
                let found = (&repeated.arguments, &repeated.parameters);
                wrong.push(format!("{words:?}: {number} repeat: {found:?}"));
            }
            run = last;
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

/// Relative paths start in the folder that a run started in, so its repeat needs that folder.
#[test]
fn needs_launch_folder() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let (launch, cache) = (root.path().join("launch"), root.path().join("cache"));
    let demo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../demo/wdl/hello.wdl");
    let workflow = root.path().join("hello.wdl").to_string_lossy().into_owned();
    std::fs::copy(demo, &workflow).expect("copies the workflow");
    std::fs::create_dir(&launch).expect("makes the folder");
    let words = ["run", "-executor", "simulator", &workflow];
    let (code, output) = uwe(&launch, &cache, &words);
    assert_eq!(code, 0, "{output}");
    let run = latest(&cache);
    let (code, output) = uwe(root.path(), &cache, &["repeat", &run]);
    assert_eq!(code, 0, "{output}");
    std::fs::remove_dir_all(&launch).expect("removes the folder");
    let last = latest(&cache);
    let (code, output) = uwe(root.path(), &cache, &["repeat", &run]);
    assert_ne!(code, 0, "{output}");
    assert!(output.contains(&*launch.to_string_lossy()), "{output}");
    assert_eq!(latest(&cache), last, "no run started");
}

/// `uwe changes` shows a replay of one task, which `uwe repeat` cannot run as a workflow.
#[test]
fn shows_replay_changes() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let cache = root.path().join("cache");
    let workflow = root.path().join("main.nf");
    std::fs::write(&workflow, "workflow {}\n").expect("writes the workflow");
    let start = run_database::RunStart {
        id: "replayed".into(),
        resumes: None,
        workflow: workflow.to_string_lossy().into_owned(),
        language: workflow_graph::Language::Nextflow,
        revision: None,
        arguments: ["replay", "original", "4", "-executor", "local"]
            .map(Into::into)
            .into(),
        parameters: Vec::new(),
        executor: "local".into(),
        simulated: false,
        store: None,
        program: None,
        launch: Some(root.path().to_string_lossy().into_owned()),
        workflow_folder: Some(root.path().to_string_lossy().into_owned()),
        repeats: None,
    };
    std::fs::create_dir_all(cache.join("uwe")).expect("makes the cache folder");
    let mut recorder = database(&cache).record(&start).expect("records");
    recorder.replays("original", 4);
    recorder.ended(None);
    recorder.close().expect("closes");
    let (code, output) = uwe(root.path(), &cache, &["repeat", "replayed"]);
    assert_ne!(code, 0, "{output}");
    assert!(output.contains("uwe replay original 4"), "{output}");
    let (code, output) = uwe(root.path(), &cache, &["changes", "replayed"]);
    assert_eq!(code, 0, "{output}");
    assert!(output.contains("files of the workflow"), "{output}");
}

#[test]
fn identifies_order_dependence() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let cache = root.path().join("cache");
    let script = COLLECT_WORKFLOW.replace("SORTED", "");
    std::fs::write(root.path().join("main.nf"), script).expect("writes");
    let (code, output) = uwe(root.path(), &cache, &["check-order", "main.nf"]);
    assert_eq!(code, 1, "{output}");
    assert!(
        output.contains("1 step depends on the order in which tasks finished"),
        "{output}"
    );
    assert!(
        output.contains("  JOIN: its tasks read the same content"),
        "{output}"
    );
    // Sorted by name, the files come in the same order in both runs.
    let sorted = COLLECT_WORKFLOW.replace("SORTED", ".map { files -> files.sort { it.name } }");
    std::fs::write(root.path().join("main.nf"), sorted).expect("writes");
    let (code, output) = uwe(root.path(), &cache, &["check-order", "main.nf"]);
    assert_eq!(code, 0, "{output}");
    assert!(output.contains("No step depends on the order"), "{output}");
}

/// The text of the output `path` of the task of `step` in a run.
fn output_text(cache: &Path, run: &str, step: &str) -> String {
    let database = database(cache);
    let tasks = database.tasks(run).expect("reads the tasks");
    let task = (tasks.iter())
        .find(|task| task.step.ends_with(step))
        .expect("the task");
    let detail = database
        .task(run, task.id)
        .expect("reads")
        .expect("the task");
    std::fs::read_to_string(&detail.outputs[0].location).expect("reads the output")
}

#[test]
#[ignore = "needs Docker and the debian:stable-slim image"]
fn repeats_pinned_workflow() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let (folder, cache) = (root.path().join("pipeline"), root.path().join("cache"));
    std::fs::create_dir_all(&folder).expect("makes the folder");
    std::fs::write(folder.join("main.nf"), REAL_WORKFLOW).expect("writes");
    let server = WebServer::start(&[("/data.txt", "twelve bytes")]);
    let data = format!("{}/data.txt", server.address);
    let run = |extra: &[&str]| {
        let mut arguments = vec!["run", "main.nf", "-executor", "local", "--data", &data];
        arguments.extend(extra);
        let (code, output) = uwe(&folder, &cache, &arguments);
        assert_eq!(code, 0, "{output}");
        (latest(&cache), output)
    };
    let (first, _) = run(&[]);
    assert_eq!(output_text(&cache, &first, "COUNT").trim(), "12");
    let images = database(&cache).images(&first).expect("reads the images");
    assert!(images.iter().all(|image| image.pinned()), "{images:?}");
    // Every cached task runs again: COUNT gives the same bytes, STAMP does not.
    let (second, output) = run(&["-check-reproducibility", "100%"]);
    assert!(
        output.contains("[checked] COUNT") && output.contains("gave the same bytes"),
        "{output}"
    );
    assert!(output.contains("gave other bytes"), "{output}");
    let checks = database(&cache)
        .checks(&second, None)
        .expect("reads the checks");
    let mut verdicts: Vec<&str> = checks.iter().map(|check| check.verdict.as_str()).collect();
    verdicts.sort();
    assert_eq!(verdicts, ["differs", "same"]);
    // STAMP shares no results any more; COUNT still comes from the cache.
    let (_, output) = run(&[]);
    assert!(output.contains("[cached] COUNT"), "{output}");
    assert!(output.contains("[done] STAMP"), "{output}");
    // The workflow and the file on the web change; a repeat of the first run has neither
    // change: it counts the bytes the first run read.
    std::fs::write(
        folder.join("main.nf"),
        REAL_WORKFLOW.replace("wc -c", "wc -l"),
    )
    .expect("writes");
    server.set("/data.txt", "now it has more bytes");
    let (code, output) = uwe(&folder, &cache, &["repeat", &first]);
    assert_eq!(code, 0, "{output}");
    assert!(output.contains("changed  main.nf"), "{output}");
    assert!(output.contains(&format!("changed  {data}")), "{output}");
    let repeat = latest(&cache);
    assert_eq!(output_text(&cache, &repeat, "COUNT").trim(), "12");
    let recorded = database(&cache)
        .run(&repeat)
        .expect("reads")
        .expect("the run");
    assert_eq!(recorded.repeats.as_deref(), Some(first.as_str()));
    assert!(
        output.contains("STAMP"),
        "the repeat names the step that differs: {output}"
    );
    // The crate of the first run holds its workflow as it ran, not as it is now.
    let (code, output) = uwe(&folder, &cache, &["export", &first, "-output", "crate"]);
    assert_eq!(code, 0, "{output}");
    let main = std::fs::read_to_string(folder.join("crate/main.nf")).expect("reads");
    assert_eq!(main, REAL_WORKFLOW);
    let kept = std::fs::read_to_string(folder.join("crate/workflow/main.nf")).expect("reads");
    assert_eq!(kept, REAL_WORKFLOW);
}

#[test]
fn rejects_unsupported_isolation() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let cache = root.path().join("cache");
    std::fs::write(root.path().join("main.nf"), NETWORK_WORKFLOW).expect("writes");
    let singularity = &["-executor", "slurm", "-slurm-container", "singularity"][..];
    for executor in [
        &["-executor", "tes"][..],
        &["-executor", "kubernetes"][..],
        singularity,
    ] {
        let mut arguments = vec!["run", "main.nf", "-no-network"];
        arguments.extend(executor);
        let (code, output) = uwe(root.path(), &cache, &arguments);
        assert_eq!(code, 2, "{output}");
        assert!(
            output.contains("cannot run without network there yet"),
            "{output}"
        );
    }
}

#[test]
#[ignore = "needs Docker and the debian:stable-slim image"]
fn enforces_network_policy() {
    let root = tempfile::tempdir().expect("a temporary directory");
    std::fs::write(root.path().join("main.nf"), NETWORK_WORKFLOW).expect("writes");
    let nets = |cache: &str, extra: &[&str], config: Option<&str>| {
        let cache = root.path().join(cache);
        let mut arguments = vec!["run", "main.nf", "-executor", "local"];
        arguments.extend(extra);
        let mut command = common::command();
        if let Some(text) = config {
            let file = root.path().join("network.toml");
            std::fs::write(&file, text).expect("writes the config file");
            arguments.extend(["-uwe-config", "network.toml"]);
        }
        let output = command
            .args(&arguments)
            .current_dir(root.path())
            .env("XDG_CACHE_HOME", &cache)
            .output()
            .expect("runs uwe");
        assert!(output.status.success(), "{output:?}");
        output_text(&cache, &latest(&cache), "NETS")
    };
    assert!(nets("open", &[], None).contains("eth0"));
    assert_eq!(nets("closed", &["-no-network"], None).trim(), "lo");
    let allowed = "[network]\ndefault = \"none\"\nallowed_steps = [\"NE*\"]\n";
    assert!(nets("allowed", &[], Some(allowed)).contains("eth0"));
}
