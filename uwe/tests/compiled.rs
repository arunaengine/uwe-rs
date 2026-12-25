//! Prints the wir documents that Snakefiles compile into with `uwe lower`, names the parts
//! that stay native Snakemake ops, and runs compiled Snakefiles through the wir runtime.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::{Path, PathBuf};

use serde_json::Value as Json;

use super::common;

/// Runs `uwe lower Snakefile` on a Snakefile in a folder of its own; its exit code, what it
/// printed on standard output, and on standard error.
fn lower(snakefile: &str) -> (i32, String, String) {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    std::fs::write(root.join("Snakefile"), snakefile).expect("writes the Snakefile");
    let output = common::command()
        .args(["lower", "Snakefile"])
        .current_dir(root)
        .env("XDG_CACHE_HOME", root.join("cache"))
        .output()
        .expect("runs uwe");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let code = output.status.code().unwrap_or(-1);
    assert!(
        !root.join(".snakemake/locks").exists(),
        "planning takes no lock"
    );
    (code, text(&output.stdout), text(&output.stderr))
}

#[test]
fn prints_compiled_snakefiles() {
    let snakefile = "rule all:\n    input: \"b.txt\"\n\nrule a:\n    output: temp(\"a.txt\")\n    shell: \"echo a > {output}\"\n\nrule b:\n    input: \"a.txt\"\n    output: \"b.txt\"\n    shell: \"cp {input} {output}\"\n";
    let (code, printed, errors) = lower(snakefile);
    assert_eq!((code, errors.as_str()), (0, ""), "{printed}");
    let document: Json = serde_json::from_str(&printed).expect("prints JSON");
    assert_eq!(document["sources"][0]["location"], "Snakefile");
    let ops = document["graphs"][0]["ops"].as_array().expect("ops");
    let calls: Vec<&str> = (ops.iter())
        .filter_map(|op| op["kind"]["task"]["builder"]["snakemake_job"]["task"]["call"].as_str())
        .collect();
    assert_eq!(calls, ["a", "b", "all"]);
    // Two files between jobs, and the target files to the output of the graph.
    assert_eq!(
        document["graphs"][0]["edges"].as_array().map(Vec::len),
        Some(3)
    );
    assert_eq!(document["graphs"][0]["outputs"][0]["name"], "targets");
}

#[test]
fn names_native_parts() {
    let snakefile = "storage:\n    provider=\"xrootd\"\n\nrule all:\n    output: \"a.txt\"\n    shell: \"touch {output}\"\n";
    let (code, printed, errors) = lower(snakefile);
    assert_eq!(code, 0, "{errors}");
    let expected = "uwe: op snakemake stays a native Snakemake op: Snakefile:1: Not supported yet:";
    assert!(errors.starts_with(expected), "{errors}");
    let document: Json = serde_json::from_str(&printed).expect("prints JSON");
    let native = &document["graphs"][0]["ops"][0]["kind"]["native"];
    assert_eq!(native["language"], "snakemake");
}

/// A group of jobs in two images, which keeps a workflow one native op.
const IMAGES: &str = "rule all:\n    input: \"b.txt\"\n\nrule a:\n    input: \"in.txt\"\n    output: \"a.txt\"\n    group: \"g\"\n    container: \"docker://alpine\"\n    shell: \"cp {input} {output}\"\n\nrule b:\n    input: \"a.txt\"\n    output: \"b.txt\"\n    group: \"g\"\n    container: \"docker://debian\"\n    shell: \"cp {input} {output}\"\n";

const WORD: &str = "rule all:\n    input: \"b.txt\"\n\nrule a:\n    output: \"a.txt\"\n    shell: \"echo {config[word]} > {output}\"\n\nrule b:\n    input: \"a.txt\"\n    output: \"b.txt\"\n    shell: \"cp {input} {output}\"\n";

/// Runs `uwe graph <arguments> -format json` on `snakefile` in a folder of its own,
/// with `files` beside it; the folder and the graph it printed.
fn graph_lowered(
    snakefile: &str,
    files: &[(&str, &str)],
    arguments: &[&str],
) -> (tempfile::TempDir, Json) {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    std::fs::write(root.join("Snakefile"), snakefile).expect("writes the Snakefile");
    for (name, text) in files {
        std::fs::write(root.join(name), text).expect("writes a file");
    }
    let output = common::command()
        .args(["graph", "Snakefile", "-format", "json"])
        .args(arguments)
        .current_dir(root)
        .env("XDG_CACHE_HOME", root.join("cache"))
        .output()
        .expect("runs uwe");
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{errors}");
    let graph = serde_json::from_slice(&output.stdout).expect("prints JSON");
    (folder, graph)
}

/// `uwe graph` runs the jobs of a compiled Snakefile through the job adapter, with
/// the config values of the command line in the document.
#[test]
fn runs_compiled_snakefiles() {
    let (_folder, graph) = graph_lowered(WORD, &[], &["--config", "word=hello"]);
    let nodes = graph["nodes"].as_array().expect("nodes");
    let names: Vec<&str> = (nodes.iter())
        .filter_map(|node| node["task"]["name"].as_str())
        .collect();
    assert_eq!(names, ["a", "b", "all"]);
    assert!(
        nodes[0]["task"]["script"]
            .as_str()
            .is_some_and(|script| script.contains("echo hello"))
    );
}

/// A workflow with a checkpoint, whose jobs read a config value of the command line.
const CHECKPOINT: &str = "rule all:\n    input: \"b.txt\"\n\ncheckpoint a:\n    output: \"a.txt\"\n    shell: \"echo {config[sample]} > {output}\"\n\nrule b:\n    input: \"a.txt\"\n    output: \"b.txt\"\n    shell: \"cp {input} {output}\"\n";

/// The region of a checkpoint plans with the config values of the command line.
#[test]
fn plans_checkpoint_values() {
    let (_folder, graph) = graph_lowered(CHECKPOINT, &[], &["--config", "sample=xyz"]);
    let nodes = graph["nodes"].as_array().expect("nodes");
    let scripts: Vec<&str> = (nodes.iter())
        .filter_map(|node| node["task"]["script"].as_str())
        .collect();
    assert!(
        scripts.iter().any(|script| script.contains("echo xyz")),
        "{scripts:?}"
    );
}

/// A Snakefile that stays one native op plans its jobs with the config values of the command
/// line.
#[test]
fn plans_native_values() {
    let snakefile = IMAGES.replace(
        "cp {input} {output}\"\n\nrule b",
        "echo {config[sample]}\"\n\nrule b",
    );
    let (_folder, graph) = graph_lowered(
        &snakefile,
        &[("in.txt", "raw\n")],
        &["--config", "sample=xyz"],
    );
    let nodes = graph["nodes"].as_array().expect("nodes");
    let scripts: Vec<&str> = (nodes.iter())
        .filter_map(|node| node["task"]["script"].as_str())
        .collect();
    assert!(
        scripts.iter().any(|script| script.contains("echo xyz")),
        "{scripts:?}"
    );
}

/// A config file of `-inputs` is a config source of the document, not an input of its graph.
#[test]
fn takes_config_inputs() {
    let (_folder, graph) = graph_lowered(
        WORD,
        &[("config.yaml", "word: hello\n")],
        &["-inputs", "config.yaml"],
    );
    let nodes = graph["nodes"].as_array().expect("nodes");
    let script = nodes[0]["task"]["script"].as_str().unwrap_or_default();
    assert!(script.contains("echo hello"), "{script}");
}

/// A Snakefile that stays one native op runs in the launch folder, where its inputs are.
#[test]
fn starts_in_place() {
    let (folder, graph) = graph_lowered(IMAGES, &[("in.txt", "raw\n")], &[]);
    let nodes = graph["nodes"].as_array().expect("nodes");
    let copy = (nodes.iter())
        .find(|node| node["task"]["step"] == "a")
        .expect("the task of rule a");
    let source = copy["task"]["inputs"][0]["source"]
        .as_str()
        .unwrap_or_default();
    assert_eq!(std::path::Path::new(source), folder.path().join("in.txt"));
}

/// The config values of a compiled run stay in no file beside its compiled document.
#[test]
fn keeps_values_private() {
    let (folder, graph) = graph_lowered(WORD, &[], &["--config", "word=hush4711"]);
    let script = graph["nodes"][0]["task"]["script"]
        .as_str()
        .unwrap_or_default();
    assert!(script.contains("hush4711"), "{script}");
    let lowered = folder.path().join("cache/uwe/scratch/lowered");
    assert!(lowered.is_dir());
    let mut pending = vec![lowered];
    while let Some(path) = pending.pop() {
        if path.is_dir() {
            pending.extend(
                std::fs::read_dir(&path)
                    .unwrap()
                    .flatten()
                    .map(|entry| entry.path()),
            );
        } else if let Ok(text) = std::fs::read(&path) {
            let text = String::from_utf8_lossy(&text);
            assert!(
                !text.contains("hush4711"),
                "{} keeps the value",
                path.display()
            );
        }
    }
}

const HELLO: &str = "version 1.1\n\ntask hello {\n  input {\n    String name\n  }\n  command <<<\n    echo ~{name}\n  >>>\n  output {\n    File out = stdout()\n  }\n}\n";

/// The files of the values of a compiled run are no source of the run: a run records the
/// files of its workflow and keeps them, longer than the values may stay.
#[test]
fn records_no_values() {
    let wdl = HELLO;
    let runs = [
        ("Snakefile", WORD, ["--config", "word=hush4711"]),
        ("hello.wdl", wdl, ["--name", "hush4711"]),
    ];
    for (name, text, values) in runs {
        let folder = tempfile::tempdir().expect("a temporary directory");
        let (root, cache) = (folder.path(), folder.path().join("cache"));
        std::fs::write(root.join(name), text).expect("writes the workflow");
        let output = common::command()
            .args(["run", "-executor", "simulator", name])
            .args(values)
            .current_dir(root)
            .env("XDG_CACHE_HOME", &cache)
            .output()
            .expect("runs uwe");
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{errors}");
        let database = run_database::Database::open(&cache.join("uwe/runs.sqlite"))
            .expect("opens the run database");
        let run = database.runs(1).expect("lists the runs")[0].id.clone();
        let sources = database.sources(&run).expect("reads the sources");
        assert!(!sources.is_empty());
        for source in sources {
            let file = std::path::Path::new(&source.path)
                .file_name()
                .unwrap_or_default();
            let file = file.to_string_lossy();
            let private = file.starts_with("uwe-config-") || file.starts_with("uwe-inputs-");
            assert!(!private, "{name}: the run records {}", source.path);
        }
    }
}

/// A compiled run records its own document beside its workflow, and no documents and values of
/// other runs in the cache as files of its workflow.
#[test]
fn records_own_document() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let (root, cache) = (folder.path(), folder.path().join("cache"));
    std::fs::write(root.join("hello.wdl"), HELLO).expect("writes the WDL file");
    std::fs::write(root.join("Snakefile"), WORD).expect("writes the Snakefile");
    let run = |arguments: &[&str]| {
        let output = common::command()
            .args(["run", "-executor", "simulator"])
            .args(arguments)
            .current_dir(root)
            .env("XDG_CACHE_HOME", &cache)
            .output()
            .expect("runs uwe");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let database = run_database::Database::open(&cache.join("uwe/runs.sqlite"))
            .expect("opens the run database");
        let recorded = database.runs(1).expect("lists the runs").remove(0);
        let sources = database.sources(&recorded.id).expect("reads the sources");
        let paths: Vec<String> = sources.into_iter().map(|source| source.path).collect();
        (recorded.id, recorded.document.unwrap_or_default(), paths)
    };
    let (_, first, _) = run(&["hello.wdl", "--name", "hush4711"]);
    let (second, document, paths) = run(&["Snakefile", "--config", "word=hello"]);
    assert!(
        document.ends_with(".wir.json") && document != first,
        "{document}"
    );
    assert!(
        paths.iter().all(|path| !path.starts_with("cache")),
        "{paths:?}"
    );
    let output = common::command()
        .args(["export", &second, "-output", "crate"])
        .current_dir(root)
        .env("XDG_CACHE_HOME", &cache)
        .output()
        .expect("runs uwe");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata = std::fs::read_to_string(root.join("crate/ro-crate-metadata.json"))
        .expect("reads the crate");
    assert!(
        !metadata.contains(first.as_str()),
        "the crate names {first}"
    );
    assert!(
        !metadata.contains("hush4711"),
        "the crate holds a value of the first run"
    );
}

/// A Nextflow pipeline whose compile reads the time, as nf-core's `trace_report_suffix` does.
const TIMED: &str = "params.stamp = new Date().getTime()\n\nprocess HELLO {\n    input:\n    val stamp\n    output:\n    path 'out.txt'\n    script:\n    \"echo ${stamp} > out.txt\"\n}\n\nworkflow {\n    HELLO(Channel.of(params.stamp))\n}\n";

/// A resume of a compiled run runs the document of the run it continues, with the same values
/// kept apart, also when compiling again gives another document, as with the time.
#[test]
fn resumes_compiled_runs() {
    let runs: [(&str, &str, &[&str]); 3] = [
        ("Snakefile", WORD, &["--config", "word=hush4711"]),
        ("hello.wdl", HELLO, &["--name", "hush4711"]),
        ("main.nf", TIMED, &[]),
    ];
    for (name, text, values) in runs {
        let folder = tempfile::tempdir().expect("a temporary directory");
        let (root, cache) = (folder.path(), folder.path().join("cache"));
        std::fs::write(root.join(name), text).expect("writes the workflow");
        let run = |resume: &[&str]| {
            let output = common::command()
                .args(["run", "-executor", "simulator", name])
                .args(values)
                .args(resume)
                .current_dir(root)
                .env("XDG_CACHE_HOME", &cache)
                .output()
                .expect("runs uwe");
            let errors = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(output.status.success(), "{name}: {errors}");
            let database = run_database::Database::open(&cache.join("uwe/runs.sqlite"))
                .expect("opens the run database");
            database.runs(1).expect("lists the runs").remove(0).id
        };
        let first = run(&[]);
        // A document that no run wrote for over a week goes when another compiles.
        let lowered = cache.join("uwe/scratch/lowered");
        let stale = lowered.join("stale.wir.json");
        std::fs::write(&stale, "{}").expect("writes a stale document");
        let weeks = std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 24 * 3600);
        let file = std::fs::File::options()
            .write(true)
            .open(&stale)
            .expect("opens it");
        file.set_modified(weeks).expect("ages it");
        let resumed = run(&["-resume", &first]);
        // Every task of the resumed run comes from the first run.
        let database = run_database::Database::open(&cache.join("uwe/runs.sqlite"))
            .expect("opens the run database");
        let tasks = database.tasks(&resumed).expect("reads the tasks");
        assert!(!tasks.is_empty(), "{name}: the resumed run has tasks");
        let fresh: Vec<i64> = (tasks.iter())
            .filter(|task| task.reused.is_none())
            .map(|task| task.id as i64)
            .collect();
        assert!(fresh.is_empty(), "{name}: tasks {fresh:?} ran again");
        assert!(!stale.exists(), "{name}: the stale document went");
        let documents = (std::fs::read_dir(&lowered)
            .expect("lists the documents")
            .flatten())
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".wir.json"))
        .count();
        // The resume runs the document of the first run and writes no other.
        assert_eq!(documents, 1, "{name}: the documents of both runs");
    }
}

/// A resume runs the document of the run it continues also when nothing wrote that document
/// for over a week, as the run database still names it.
#[test]
fn keeps_recorded_documents() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let (root, cache) = (folder.path(), folder.path().join("cache"));
    std::fs::write(root.join("main.nf"), TIMED).expect("writes the pipeline");
    let run = |resume: &[&str]| {
        let output = common::command()
            .args(["run", "-executor", "simulator", "main.nf"])
            .args(resume)
            .current_dir(root)
            .env("XDG_CACHE_HOME", &cache)
            .output()
            .expect("runs uwe");
        let errors = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{errors}");
        let database = run_database::Database::open(&cache.join("uwe/runs.sqlite"))
            .expect("opens the run database");
        database.runs(1).expect("lists the runs").remove(0)
    };
    let first = run(&[]);
    let document = first.document.clone().expect("a document");
    let weeks = std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 24 * 3600);
    let file = std::fs::File::options()
        .write(true)
        .open(&document)
        .expect("opens it");
    file.set_modified(weeks).expect("ages it");
    let resumed = run(&["-resume", &first.id]);
    assert_eq!(resumed.document, Some(document));
}

/// A run with another run database that shares the cache folder keeps the documents that the
/// runs of the first database ran, also when nothing wrote them for over a week.
#[test]
fn keeps_shared_documents() {
    shared_resume(&|_| {}, &|_| {});
}

/// A document that a run ran before the cache folder named its databases stays, as the run
/// database that ran it may not be named there.
#[test]
fn keeps_unlisted_documents() {
    shared_resume(
        &|cache| std::fs::remove_file(listed(cache)).expect("removes the list"),
        &|_| {},
    );
}

/// A named run database that cannot be looked at keeps every document.
#[test]
fn keeps_unreadable_databases() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |mode: u32| {
        move |cache: &Path| {
            let folder = cache.parent().expect("the root").join("first");
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode))
                .expect("sets the mode");
        }
    };
    shared_resume(&mode(0o000), &mode(0o755));
}

/// The file of the cache folder below `cache` that names its run databases.
fn listed(cache: &Path) -> PathBuf {
    cache.join("uwe/scratch/lowered/databases")
}

/// Runs a pipeline with a first database, ages its document, runs `before` on the cache
/// folder, runs it with a second database, runs `after`, and resumes the first run.
fn shared_resume(before: &dyn Fn(&Path), after: &dyn Fn(&Path)) {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let (root, cache) = (folder.path(), folder.path().join("cache"));
    std::fs::write(root.join("main.nf"), TIMED).expect("writes the pipeline");
    std::fs::create_dir_all(root.join("first")).expect("makes a folder");
    let run = |database: &str, resume: &[&str]| {
        let database = root.join(database);
        let output = common::command()
            .args(["run", "-executor", "simulator", "main.nf", "-database"])
            .arg(&database)
            .args(resume)
            .current_dir(root)
            .env("XDG_CACHE_HOME", &cache)
            .output()
            .expect("runs uwe");
        let errors = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{errors}");
        let database = run_database::Database::open(&database).expect("opens the run database");
        database.runs(1).expect("lists the runs").remove(0)
    };
    let first = run("first/a.sqlite", &[]);
    let document = first.document.clone().expect("a document");
    let weeks = std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 24 * 3600);
    let file = std::fs::File::options()
        .write(true)
        .open(&document)
        .expect("opens it");
    file.set_modified(weeks).expect("ages it");
    before(&cache);
    run("b.sqlite", &[]);
    after(&cache);
    let resumed = run("first/a.sqlite", &["-resume", &first.id]);
    assert_eq!(resumed.document, Some(document));
}

/// A pipeline that passes the name of its run to a task.
const NAMED: &str = "process SAY {\n    input:\n    val name\n    output:\n    stdout\n    script:\n    \"echo ${name}\"\n}\n\nworkflow {\n    SAY(Channel.of(workflow.runName))\n}\n";

/// A compiled pipeline sees the name of its run, as the native driver gives it.
#[test]
fn names_compiled_runs() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let (root, cache) = (folder.path(), folder.path().join("cache"));
    std::fs::write(root.join("main.nf"), NAMED).expect("writes the pipeline");
    let output = common::command()
        .args(["run", "-executor", "simulator", "main.nf"])
        .current_dir(root)
        .env("XDG_CACHE_HOME", &cache)
        .output()
        .expect("runs uwe");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let database = run_database::Database::open(&cache.join("uwe/runs.sqlite"))
        .expect("opens the run database");
    let run = database.runs(1).expect("lists the runs").remove(0);
    let tasks = database.tasks(&run.id).expect("reads the tasks");
    let task = database
        .task(&run.id, tasks[0].id)
        .expect("reads")
        .expect("a task");
    let script = task.description.script.unwrap_or_default();
    assert!(script.contains(&format!("echo {}", run.id)), "{script}");
}

/// A resume with other config values than the run it continues is refused.
#[test]
fn refuses_other_values() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let (root, cache) = (folder.path(), folder.path().join("cache"));
    std::fs::write(root.join("Snakefile"), WORD).expect("writes the Snakefile");
    let run = |value: &str, resume: &[&str]| {
        common::command()
            .args([
                "run",
                "-executor",
                "simulator",
                "Snakefile",
                "--config",
                value,
            ])
            .args(resume)
            .current_dir(root)
            .env("XDG_CACHE_HOME", &cache)
            .output()
            .expect("runs uwe")
    };
    assert!(run("word=one", &[]).status.success());
    let database = run_database::Database::open(&cache.join("uwe/runs.sqlite"))
        .expect("opens the run database");
    let first = database.runs(1).expect("lists the runs").remove(0).id;
    let output = run("word=two", &["-resume", &first]);
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && errors.contains("ran with other values"),
        "{errors}"
    );
}

/// Workflows of three languages with two entries that take the same inputs.
const ENTRIES: [(&str, &str); 3] = [
    (
        "steps.wdl",
        "version 1.1\n\ntask prepare {\n    input { String word }\n    command <<< echo prepare ~{word} >>>\n    output { String shown = read_string(stdout()) }\n}\n\ntask analyse {\n    input { String word }\n    command <<< echo analyse ~{word} >>>\n    output { String shown = read_string(stdout()) }\n}\n",
    ),
    (
        "main.nf",
        "params.word = 'none'\n\nprocess PREPARE {\n    input:\n    val word\n    output:\n    stdout\n    script:\n    \"echo prepare ${word}\"\n}\n\nprocess ANALYSE {\n    input:\n    val word\n    output:\n    stdout\n    script:\n    \"echo analyse ${word}\"\n}\n\nworkflow prepare {\n    PREPARE(params.word)\n}\n\nworkflow analyse {\n    ANALYSE(params.word)\n}\n",
    ),
    (
        "steps.yaml",
        "apiVersion: argoproj.io/v1alpha1\nkind: Workflow\nmetadata:\n  generateName: steps-\nspec:\n  entrypoint: prepare\n  arguments:\n    parameters:\n      - name: word\n        value: none\n  templates:\n    - name: prepare\n      container:\n        image: debian:12\n        command: [echo, prepare, \"{{workflow.parameters.word}}\"]\n    - name: analyse\n      container:\n        image: debian:12\n        command: [echo, analyse, \"{{workflow.parameters.word}}\"]\n",
    ),
];

/// The words of the only task of the last run of `uwe run` with `arguments` in `root`, and
/// whether its result came from an earlier run.
fn last_task(root: &Path, arguments: &[&str]) -> (String, bool) {
    let cache = root.join("cache");
    let output = common::command()
        .args(["run", "-executor", "simulator"])
        .args(arguments)
        .current_dir(root)
        .env("XDG_CACHE_HOME", &cache)
        .output()
        .expect("runs uwe");
    let errors = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{arguments:?}: {errors}");
    let database = run_database::Database::open(&cache.join("uwe/runs.sqlite"))
        .expect("opens the run database");
    let run = database.runs(1).expect("lists the runs").remove(0).id;
    let tasks = database.tasks(&run).expect("reads the tasks");
    assert_eq!(tasks.len(), 1, "{arguments:?}: {tasks:?}");
    let detail = database.task(&run, tasks[0].id).expect("reads");
    let detail = detail.expect("a task");
    let task = &detail.description;
    let script = task.script.clone().unwrap_or_default();
    let words = format!("{} {script}", task.command.join(" "));
    (words, detail.row.reused.is_some())
}

/// A resume with another `-entry` than the run it continues runs the entry that it names.
#[test]
fn resumes_other_entry() {
    let mut wrong = Vec::new();
    for (name, text) in ENTRIES {
        let folder = tempfile::tempdir().expect("a temporary directory");
        let root = folder.path();
        std::fs::write(root.join(name), text).expect("writes the workflow");
        for (entry, resume, reused) in [
            ("prepare", &[][..], false),
            ("analyse", &["-resume"], false),
            ("analyse", &["-resume"], true),
            ("prepare", &["-resume"], true),
        ] {
            let arguments = [&[name, "-entry", entry], resume, &["--word", "same"]].concat();
            let (words, taken) = last_task(root, &arguments);
            if !words.contains(&format!("echo {entry}")) || taken != reused {
                wrong.push(format!("{arguments:?}: {words:?}, reused: {taken}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A resume of an edited pipeline, or one with another parameter, runs what it asks for and
/// takes the tasks that stayed the same.
#[test]
fn resumes_edited_pipelines() {
    let process = |name: &str| {
        format!(
            "process {name} {{\n    input:\n    val word\n    output:\n    stdout\n    script:\n    \
             \"echo {name} ${{word}}\"\n}}\n"
        )
    };
    let (one, two) = (process("ONE"), process("TWO"));
    let first = format!("params.word = 'a'\n{one}workflow {{ ONE(params.word) }}\n");
    let second =
        format!("params.word = 'a'\n{one}{two}workflow {{ ONE('a')\n TWO(params.word) }}\n");
    let folder = tempfile::tempdir().expect("a temporary directory");
    let (root, cache) = (folder.path(), folder.path().join("cache"));
    let run = |text: &str, more: &[&str]| -> Vec<(String, bool)> {
        std::fs::write(root.join("main.nf"), text).expect("writes the pipeline");
        let output = common::command()
            .args(["run", "-executor", "simulator", "main.nf"])
            .args(more)
            .current_dir(root)
            .env("XDG_CACHE_HOME", &cache)
            .output()
            .expect("runs uwe");
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{errors}");
        let database = run_database::Database::open(&cache.join("uwe/runs.sqlite"))
            .expect("opens the run database");
        let run = database.runs(1).expect("lists the runs").remove(0).id;
        let tasks = database.tasks(&run).expect("reads the tasks");
        (tasks.into_iter())
            .map(|task| (task.step, task.reused.is_some()))
            .collect()
    };
    let step = |name: &str, reused: bool| (name.to_owned(), reused);
    assert_eq!(run(&first, &[]), [step("ONE", false)]);
    assert_eq!(run(&first, &["-resume"]), [step("ONE", true)]);
    assert_eq!(
        run(&second, &["-resume"]),
        [step("ONE", true), step("TWO", false)]
    );
    let other = run(&second, &["-resume", "--word", "b"]);
    assert_eq!(other, [step("ONE", true), step("TWO", false)]);
}

/// A resume runs what the user gives now, by its content: the values of a params file, the
/// profiles, and a config with the file it includes. A value of the time changes nothing.
#[test]
fn resumes_given_values() {
    let which = |value: &str| format!("params.which = '{value}'\n");
    let values = |value: &str| format!("{{\"which\": \"{value}\"}}");
    let config = "params.stamp = new Date().getTime()\nincludeConfig 'more.config'\nprofiles {\n    one { params.which = 'one' }\n    two { params.which = 'two' }\n}\n";
    let script = "process SHOW {\n    input:\n    val which\n    val stamp\n    output:\n    stdout\n    script:\n    \"echo ${which} ${stamp}\"\n}\n\nworkflow {\n    SHOW(params.which, params.stamp)\n}\n";
    // A build that deletes a file keeps the pipeline one native op.
    let native = script.replace("    SHOW(p", "    file('old.txt').delete()\n    SHOW(p");
    let mut wrong = Vec::new();
    for (kind, script) in [("compiled", script), ("native", &native)] {
        let folder = tempfile::tempdir().expect("a temporary directory");
        let root = folder.path();
        let write = |name: &str, text: &str| {
            std::fs::write(root.join(name), text).expect("writes a file");
        };
        write("main.nf", script);
        write("nextflow.config", config);
        write("more.config", &which("more"));
        let given = |file: &'static str| ["-params-file", file];
        for (name, text, options, expected, reused) in [
            ("a.json", values("a"), &given("a.json")[..], "a", false),
            ("b.json", values("a"), &given("b.json"), "a", true),
            ("b.json", values("b"), &given("b.json"), "b", false),
            ("b.json", values("b"), &["-profile", "one"], "one", false),
            ("b.json", values("b"), &["-profile", "one"], "one", true),
            ("b.json", values("b"), &["-profile", "two"], "two", false),
            ("more.config", which("more"), &[], "more", false),
            ("more.config", which("less"), &[], "less", false),
            ("more.config", which("less"), &[], "less", true),
        ] {
            write(name, &text);
            let (words, taken) = last_task(root, &[&["main.nf", "-resume"], options].concat());
            if !words.contains(&format!("echo {expected} ")) || taken != reused {
                wrong.push(format!(
                    "{kind}, {expected}, {options:?}: {words:?}, reused: {taken}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A resume writes its results where the user asks for them now, also from another folder.
#[test]
fn resumes_other_places() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path().canonicalize().expect("a path");
    let script = "process SHOW {\n    output:\n    path 'out.txt'\n    script:\n    'echo shown > out.txt'\n}\n\nworkflow {\n    main:\n    SHOW()\n    publish:\n    shown = SHOW.out\n}\n\noutput {\n    shown { path '.' }\n}\n";
    std::fs::write(root.join("main.nf"), script).expect("writes the pipeline");
    let mut wrong = Vec::new();
    for (launch, options, expected) in [
        ("one", &["-output-dir", "first"][..], "one/first"),
        ("one", &["-output-dir", "second"], "one/second"),
        ("two", &["-output-dir", "second"], "two/second"),
        ("one", &[], "one/results"),
        ("two", &[], "two/results"),
        ("three", &[], "three/archive"),
        ("three", &["-output-dir", "results"], "three/results"),
    ] {
        std::fs::create_dir_all(root.join(launch)).expect("makes the folder");
        if launch == "three" {
            let config = root.join("three/nextflow.config");
            std::fs::write(config, "outputDir = 'archive'\n").expect("writes the config");
        }
        let output = common::command()
            .args(["run", "-executor", "simulator", "-resume"])
            .arg(root.join("main.nf"))
            .args(options)
            .current_dir(root.join(launch))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .output()
            .expect("runs uwe");
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{errors}");
        let database = run_database::Database::open(&root.join("cache/uwe/runs.sqlite"))
            .expect("opens the run database");
        let run = database.runs(1).expect("lists the runs").remove(0);
        let document = std::fs::read_to_string(run.document.expect("a document")).expect("reads");
        let document: Json = serde_json::from_str(&document).expect("holds JSON");
        let ops = document["graphs"][0]["ops"].as_array().expect("ops");
        let published = ops
            .iter()
            .find_map(|op| op["effects"][0]["publish"].as_str());
        if published != root.join(expected).to_str() {
            wrong.push(format!("{expected}: {published:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A resumed pipeline runs with the profile that its preset names now.
#[test]
fn resumes_changed_presets() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    let revision = "a".repeat(40);
    let project = root
        .join("cache/uwe/pipelines/github.com/team/pipeline")
        .join(&revision);
    std::fs::create_dir_all(&project).expect("makes the folder");
    for (name, text) in [
        (".uwe-revision", revision.as_str()),
        (
            "nextflow.config",
            "params.which = 'plain'\nprofiles { lab { params.which = 'lab' } }\n",
        ),
        (
            "main.nf",
            "process SHOW {\n    script:\n    \"echo ${params.which}\"\n}\n\nworkflow {\n    SHOW()\n}\n",
        ),
    ] {
        std::fs::write(project.join(name), text).expect("writes the pipeline");
    }
    for (profiles, expected) in [("profiles=['lab']\n", "echo lab"), ("", "echo plain")] {
        let preset =
            format!("[workflows.demo]\nsource='team/pipeline'\nrevision='{revision}'\n{profiles}");
        std::fs::write(root.join("lab.toml"), preset).expect("writes the preset");
        let output = common::command()
            .args(["run", "-executor", "simulator", "-resume"])
            .args(["-preset", "demo", "-uwe-config", "lab.toml"])
            .current_dir(root)
            .env("XDG_CACHE_HOME", root.join("cache"))
            .output()
            .expect("runs uwe");
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{errors}");
        let database = run_database::Database::open(&root.join("cache/uwe/runs.sqlite"))
            .expect("opens the run database");
        let run = database.runs(1).expect("lists the runs").remove(0);
        let row = database.tasks(&run.id).expect("lists the tasks").remove(0);
        let task = database
            .task(&run.id, row.id)
            .expect("reads")
            .expect("a task");
        let script = task.description.script.unwrap_or_default();
        assert!(script.contains(expected), "{expected}: {script}");
    }
}
