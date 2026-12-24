//! Runs a small Nextflow and a WDL workflow through a local fake of AWS Batch, which runs each
//! job here with the uwe binary as its helper.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use super::common;
#[path = "../../executors/aws-batch/tests/common/mod.rs"]
mod fake;

use std::path::Path;

use fake::FakeBatch;

const SCRIPT: &str = "process UPPER {
    container 'ubuntu@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'
    input:
    path text
    output:
    path 'out.txt'
    script:
    \"tr a-z A-Z < ${text} > out.txt\"
}

workflow {
    UPPER(file('input.txt')).view { it.text.trim() }
}
";

/// Runs `uwe run main.nf` with `options` in `folder`, whose `nextflow.config` is `config`, and
/// gives the exit code and the output.
fn run(folder: &Path, fake: &FakeBatch, config: &str, options: &[&str]) -> (i32, String) {
    std::fs::write(folder.join("main.nf"), SCRIPT).expect("writes the script");
    std::fs::write(folder.join("nextflow.config"), config).expect("writes the config");
    std::fs::write(folder.join("input.txt"), "hello batch\n").expect("writes the input");
    launch(folder, fake, &[&["main.nf"], options].concat())
}

/// Runs `uwe run` with `arguments` in `folder`, with jobs of the fake.
fn launch(folder: &Path, fake: &FakeBatch, arguments: &[&str]) -> (i32, String) {
    let settings = format!(
        "[executor.aws-batch]\nregion = 'eu-west-1'\nqueue = 'other-queue'\nstaging = 'object-store'\n\
         staging_root = '{}'\nhelper_path = '{}'\ntask_folder = '{}'\npoll_seconds = 1\n",
        folder.join("staging").display(),
        common::BINARY,
        folder.join("node").display(),
    );
    let file = folder.join("uwe.toml");
    std::fs::write(&file, settings).expect("writes the settings");
    let output = common::command()
        .args(["run", "-uwe-config"])
        .arg(&file)
        .args(arguments)
        .current_dir(folder)
        .env("XDG_CACHE_HOME", folder.join("cache"))
        .env("AWS_ENDPOINT_URL_BATCH", &fake.address)
        .env("AWS_ENDPOINT_URL_CLOUDWATCH_LOGS", &fake.address)
        .env("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE")
        .env("AWS_SECRET_ACCESS_KEY", "secret")
        .env_remove("AWS_PROFILE")
        .output()
        .expect("runs uwe");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.code().unwrap_or(-1), text)
}

/// The pipeline's `process.executor = 'awsbatch'` picks the AWS Batch executor, which runs the
/// task as a job of the queue of the process.
#[test]
fn runs_awsbatch_pipelines() {
    let folder = tempfile::tempdir().expect("a folder");
    let fake = FakeBatch::start(&folder.path().join("fake"));
    let config = "process.executor = 'awsbatch'\nprocess.queue = 'probe-queue'\n";
    let (code, output) = run(folder.path(), &fake, config, &[]);
    assert_eq!(code, 0, "{output}");
    assert!(output.contains("HELLO BATCH"), "{output}");
    let submitted = fake.requests("submitjob");
    assert_eq!(submitted.len(), 1);
    assert_eq!(submitted[0].body["jobQueue"], "probe-queue");
    assert!(!fake.requests("describejobs").is_empty());
}

/// `-executor aws-batch` runs a pipeline without an executor of its own; a pipeline whose
/// processes name several executors is refused before any job starts.
#[test]
fn runs_chosen_executor() {
    let folder = tempfile::tempdir().expect("a folder");
    let fake = FakeBatch::start(&folder.path().join("fake"));
    let config = "process.queue = 'probe-queue'\n";
    let (code, output) = run(folder.path(), &fake, config, &["-executor", "aws-batch"]);
    assert_eq!(code, 0, "{output}");
    assert!(output.contains("HELLO BATCH"), "{output}");
    assert_eq!(fake.requests("submitjob").len(), 1);
    let mixed = "process {\n executor = 'awsbatch'\n queue = 'q'\n withName: UPPER { executor = 'local' }\n}\n";
    let (code, output) = run(folder.path(), &fake, mixed, &[]);
    assert_ne!(code, 0, "{output}");
    assert!(output.contains("several executors"), "{output}");
    assert_eq!(fake.requests("submitjob").len(), 1);
}

/// `-resume` takes the task of an earlier run, so the second run submits no job.
#[test]
fn resumes_earlier_runs() {
    let folder = tempfile::tempdir().expect("a folder");
    let fake = FakeBatch::start(&folder.path().join("fake"));
    let config = "process.executor = 'awsbatch'\nprocess.queue = 'probe-queue'\n";
    for _ in 0..2 {
        let (code, output) = run(folder.path(), &fake, config, &["-resume"]);
        assert_eq!(code, 0, "{output}");
        assert!(output.contains("HELLO BATCH"), "{output}");
    }
    assert_eq!(fake.requests("submitjob").len(), 1);
}

/// A task that compiles and one that stays native, as it reads a file that it makes. Both leave
/// their folder and link an input.
const MOVED: &str = r#"version 1.1
workflow moved {
  input {
    File text
  }
  call compiled { input: text = text }
  call kept { input: text = text }
  output {
    File copied = compiled.copied
    File linked = kept.linked
    String shown = kept.shown
  }
}

task compiled {
  input {
    File text
  }
  command <<<
    mkdir out && cd out && cat ~{text} ~{write_lines(["one"])} > copied.txt
  >>>
  output {
    File copied = "out/copied.txt"
  }
}

task kept {
  input {
    File text
  }
  command <<<
    mkdir out && cd out && ln -s ~{text} linked.txt && cat ~{text} ~{write_lines(["two"])}
  >>>
  output {
    File linked = "out/linked.txt"
    String shown = read_string(stdout())
  }
}
"#;

/// AWS Batch mounts no work folder, so a job finds its files only where its helper put them.
#[test]
fn stages_wdl_inputs() {
    let folder = tempfile::tempdir().expect("a folder");
    let root = folder.path();
    let fake = FakeBatch::start(&root.join("fake"));
    std::fs::write(root.join("moved.wdl"), MOVED).expect("writes the document");
    std::fs::write(root.join("input.txt"), "hello\n").expect("writes the input");
    let arguments = ["-executor", "aws-batch", "moved.wdl", "--text", "input.txt"];
    let (code, output) = launch(root, &fake, &arguments);
    assert_eq!(code, 0, "{output}");
    let printed = output
        .split_once("{\n")
        .and_then(|(_, rest)| rest.split_once("\n}"))
        .map(|(outputs, _)| format!("{{{outputs}}}"))
        .expect("printed outputs");
    let outputs: serde_json::Value = serde_json::from_str(&printed).expect("JSON");
    let read = |name: &str| {
        let place = outputs[name]["location"].as_str().expect("a file");
        std::fs::read_to_string(place).expect("reads an output")
    };
    assert_eq!(read("copied"), "hello\none\n");
    assert_eq!(read("linked"), "hello\n");
    assert_eq!(outputs["shown"], "hello\ntwo");
}

/// A CWL tool that names its output folder, takes a note there and names its output in JSON.
const NAMED: &str = r#"cwlVersion: v1.2
class: CommandLineTool
requirements:
  DockerRequirement:
    dockerPull: ubuntu@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
    dockerOutputDirectory: FOLDER/place
  NetworkAccess: {networkAccess: true}
  InitialWorkDirRequirement:
    listing: [{entryname: note.txt, entry: noted}]
baseCommand: [sh, -c]
arguments:
  - |
    cat note.txt > made.txt
    echo '{"shown": {"class": "File", "path": "made.txt"}}' > cwl.output.json
inputs: []
outputs: {shown: File}
"#;

/// A task finds its inputs in the work folder that it names and at absolute paths, and its
/// outputs come back.
#[test]
fn stages_named_folders() {
    let folder = tempfile::tempdir().expect("a folder");
    let root = folder.path();
    let fake = FakeBatch::start(&root.join("fake"));
    std::fs::write(root.join("input.txt"), "hello\n").expect("writes the input");
    std::fs::write(root.join("a.wir.yaml"), common::named_folder(root)).expect("writes wir");
    let options = [
        "-executor",
        "aws-batch",
        "a.wir.yaml",
        "--text",
        "input.txt",
    ];
    let (code, output) = launch(root, &fake, &options);
    assert_eq!(code, 0, "{output}");
    assert_eq!(common::printed_file(&output, "shown"), "noted\nhello\n");
    std::fs::remove_dir_all(root.join("place")).expect("a new container");
    let tool = NAMED.replace("FOLDER", &root.to_string_lossy());
    std::fs::write(root.join("a.cwl"), tool).expect("writes the tool");
    let options = ["-executor", "aws-batch", "-output-dir", "out", "a.cwl"];
    let (code, output) = launch(root, &fake, &options);
    assert_eq!(code, 0, "{output}");
    let made = std::fs::read_to_string(root.join("out/made.txt"));
    assert_eq!(made.expect("the output"), "noted");
}
