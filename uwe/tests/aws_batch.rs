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

/// The templates of an Argo workflow: `make` gives a file and a parameter, which `use` takes.
const TEMPLATES: &str = r#"  - name: pause
    suspend: {duration: 1s}
  - name: make
    container:
      image: ubuntu@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
      command: [sh, -c]
      args: ["mkdir -p FOLDER/made && echo hello > FOLDER/made/data && echo there > FOLDER/made/word"]
    outputs:
      parameters: [{name: word, valueFrom: {path: FOLDER/made/word}}]
      artifacts: [{name: data, path: FOLDER/made/data}]
  - name: use
    inputs:
      parameters: [{name: word}]
      artifacts: [{name: data, path: FOLDER/given/data}]
    container:
      image: ubuntu@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
      command: [sh, -c]
      args: ["mkdir -p FOLDER/seen && { cat FOLDER/given/data; echo {{inputs.parameters.word}}; } > FOLDER/seen/data"]
    outputs:
      artifacts: [{name: seen, path: FOLDER/seen/data}]
"#;

/// The steps of the workflow: a pause keeps it a native op, and `use` takes an artifact.
const PAUSE: &str = "    - - {name: wait, template: pause}\n";
const MAKE: &str = "    - - {name: make, template: make}\n";
const USE: &str = "    - - {name: use, template: use, arguments: {parameters: [{name: word, value: \
                   \"{{steps.make.outputs.parameters.word}}\"}], artifacts: [{name: data, from: \
                   \"{{steps.make.outputs.artifacts.data}}\"}]}}\n";

/// Runs an Argo workflow of `steps` in `root`, its `templates` changed as they are.
fn argo(root: &Path, fake: &FakeBatch, steps: &str, templates: &str) -> (i32, String) {
    let text = format!(
        "apiVersion: argoproj.io/v1alpha1\nkind: Workflow\nmetadata: {{name: files}}\nspec:\n  \
         entrypoint: main\n  templates:\n  - name: main\n    steps:\n{steps}{templates}"
    );
    let text = text.replace("FOLDER", &root.to_string_lossy());
    std::fs::write(root.join("files.yaml"), text).expect("writes the workflow");
    let options = ["-executor", "aws-batch", "-output-dir", "out", "files.yaml"];
    launch(root, fake, &options)
}

/// Argo tasks without a user of their own run as the user of their image, compiled or native,
/// and hand on their files and parameters.
#[test]
fn runs_argo_steps() {
    for (wait, first) in [("", 0), (PAUSE, 1)] {
        for (next, made, text) in [
            ("", "make/data", "hello\n"),
            (USE, "use/seen", "hello\nthere\n"),
        ] {
            let folder = tempfile::tempdir().expect("a folder");
            let root = folder.path();
            let fake = FakeBatch::start(&root.join("fake"));
            let (code, output) = argo(root, &fake, &format!("{wait}{MAKE}{next}"), TEMPLATES);
            assert_eq!(code, 0, "{output}");
            let native = output.contains("stays a native Argo op");
            assert_eq!(native, !wait.is_empty(), "{output}");
            let step = first + usize::from(!next.is_empty());
            let place = if native { "out/workflow" } else { "out" };
            let made = root.join(place).join(format!("files[{step}].{made}"));
            let seen = std::fs::read_to_string(&made);
            assert_eq!(
                seen.unwrap_or_default(),
                text,
                "{}: {output}",
                made.display()
            );
        }
    }
}

/// A task that writes a parameter into a mounted volume leaves the other files of the volume
/// there, in a folder of the user as in one that steps share.
#[test]
fn keeps_volume_files() {
    let step = |name: &str, script: &str, more: &str| {
        format!(
            "  - name: {name}\n    container:\n      image: {}\n      command: [sh, -c]\n      \
             args: ['{script}']\n      volumeMounts: [{{name: work, mountPath: FOLDER/{name}}}]\n{more}",
            "ubuntu@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        )
    };
    let result = |name: &str| {
        format!(
            "    outputs: {{parameters: [{{name: result, valueFrom: {{path: \
             FOLDER/{name}/result.txt}}}}]}}\n"
        )
    };
    let mine = "    volumes: [{name: work, hostPath: {path: FOLDER/host, type: Directory}}]\n";
    let host = step(
        "make",
        "echo made > FOLDER/make/result.txt",
        &(result("make") + mine),
    );
    let shared = step("first", "echo keep > FOLDER/first/keep.txt", "")
        + &step(
            "second",
            "echo made > FOLDER/second/result.txt",
            &result("second"),
        )
        + &step(
            "third",
            "cat FOLDER/third/keep.txt FOLDER/third/result.txt",
            "",
        )
        + "  volumeClaimTemplates: [{metadata: {name: work}, spec: {accessModes: \
           [ReadWriteOnce], resources: {requests: {storage: 1Mi}}}}]\n";
    let steps = ["first", "second", "third"]
        .map(|name| format!("    - - {{name: {name}, template: {name}}}\n"))
        .concat();
    for (steps, templates) in [(MAKE, host), (steps.as_str(), shared)] {
        let folder = tempfile::tempdir().expect("a folder");
        let root = folder.path();
        let fake = FakeBatch::start(&root.join("fake"));
        std::fs::create_dir(root.join("host")).expect("makes the folder");
        std::fs::write(root.join("host/mine.txt"), "mine\n").expect("writes a file");
        let (code, output) = argo(root, &fake, steps, &templates);
        let kept = std::fs::read_to_string(root.join("host/mine.txt"));
        assert_eq!(kept.unwrap_or_default(), "mine\n", "{output}");
        assert_eq!(code, 0, "{output}");
        if steps == MAKE {
            let made = std::fs::read_to_string(root.join("host/result.txt"));
            assert_eq!(made.expect("the new file"), "made\n");
        }
    }
}

/// A volume hides what the image has in its place, which a job of AWS Batch cannot do, so the
/// task does not start there and the folder of the user gets no files of the image. A volume
/// that comes as single files does so too, and one file by `subPath` hides nothing.
#[test]
fn refuses_filled_mounts() {
    let digest = "0123456789abcdef".repeat(4);
    let host = "{name: work, hostPath: {path: FOLDER/host, type: Directory}}";
    let config = "{name: work, configMap: {name: settings}}";
    let claim = "{name: work, persistentVolumeClaim: {claimName: shared}}";
    let (whole, one) = (
        "mountPath: FOLDER/image",
        "mountPath: FOLDER/image/key, subPath: key",
    );
    let cases = [
        (MAKE.to_owned(), host, whole, true),
        (MAKE.to_owned(), config, whole, true),
        (format!("{PAUSE}{MAKE}"), config, whole, true),
        (MAKE.to_owned(), config, one, false),
        (
            format!("    - - {{name: fill, template: fill}}\n{MAKE}"),
            claim,
            "readOnly: true, mountPath: FOLDER/image",
            true,
        ),
    ];
    for (steps, volume, mount, hides) in cases {
        let container = |script: &str, mount: &str| {
            format!(
                "    container:\n      image: ubuntu@sha256:{digest}\n      command: [sh, -c]\n      \
                 args: ['{script}']\n      volumeMounts: [{{name: work, {mount}}}]\n"
            )
        };
        let templates = format!(
            "  - name: pause\n    suspend: {{duration: 1s}}\n  - name: fill\n{}  - name: make\n{}  \
             volumes: [{volume}]\n  volumeClaimTemplates: [{{metadata: {{name: shared}}, spec: \
             {{accessModes: [ReadWriteOnce], resources: {{requests: {{storage: 1Mi}}}}}}}}]\n---\n\
             apiVersion: v1\nkind: ConfigMap\nmetadata: {{name: settings}}\ndata: {{key: value}}\n",
            container("echo mine > FOLDER/fill/key", "mountPath: FOLDER/fill"),
            container("echo ran > FOLDER/ran", mount)
        );
        for filled in [true, false] {
            let folder = tempfile::tempdir().expect("a folder");
            let root = folder.path();
            let fake = FakeBatch::start(&root.join("fake"));
            for name in ["host", "image"] {
                std::fs::create_dir(root.join(name)).expect("makes the folder");
            }
            std::fs::write(root.join("host/mine.txt"), "mine\n").expect("writes a file");
            if filled {
                std::fs::write(root.join("image/tool.cfg"), "image\n").expect("writes a file");
            }
            let (code, output) = argo(root, &fake, &steps, &templates);
            let names: Vec<_> = (std::fs::read_dir(root.join("host")).expect("lists"))
                .map(|entry| entry.expect("an entry").file_name())
                .collect();
            assert_eq!(names, ["mine.txt"], "{output}");
            let runs = !(filled && hides);
            assert_eq!(code == 0, runs, "{volume} {mount}: {output}");
            assert_eq!(root.join("ran").exists(), runs, "{output}");
            let said = output.contains("the image has files in");
            assert_eq!(said, !runs, "{output}");
        }
    }
}

/// A folder input in the work folder that a tool names must not mix with files of the image,
/// also a literal one; the work folder itself may hold some.
#[test]
fn refuses_filled_inputs() {
    let given = "location: 'file://FOLDER/given'";
    let literal = "listing: [{class: File, basename: a, contents: b}]";
    for tree in [given, literal] {
        for (file, runs) in [("node/tool.cfg", true), ("node/data/tool.cfg", false)] {
            let folder = tempfile::tempdir().expect("a folder");
            let root = folder.path();
            let fake = FakeBatch::start(&root.join("fake"));
            for name in ["given", "node/data"] {
                std::fs::create_dir_all(root.join(name)).expect("makes the folder");
            }
            std::fs::write(root.join("given/mine.txt"), "mine\n").expect("writes a file");
            std::fs::write(root.join(file), "image\n").expect("writes a file");
            let entries = format!("entry: noted}}, {{class: Directory, basename: data, {tree}}}]");
            let tool = NAMED
                .replace("entry: noted}]", &entries)
                .replace("FOLDER/place", "FOLDER/node")
                .replace("FOLDER", &root.to_string_lossy());
            std::fs::write(root.join("a.cwl"), tool).expect("writes the tool");
            let (code, output) = launch(root, &fake, &["-executor", "aws-batch", "a.cwl"]);
            assert_eq!(code == 0, runs, "{tree}: {output}");
            let said = output.contains("the image has files in");
            assert_eq!(said, !runs, "{output}");
        }
    }
}

/// The folder of the attempt in the work folder of a CWL tool, with the signed addresses of
/// its plan, is no output, neither of a pattern nor of the results file.
#[test]
fn hides_attempt_folder() {
    let tool = |script: &str, output: &str| {
        NAMED
            .replace("FOLDER/place", "FOLDER/node")
            .replace("cat note.txt > made.txt\n", script)
            .replace("{shown: File}", output)
    };
    let listed =
        "{shown: {type: {type: array, items: [File, Directory]}, outputBinding: {glob: '*'}}}";
    let whole = NAMED
        .replace("FOLDER/place", "FOLDER/node")
        .replace(
            "File\", \"path\": \"made.txt\"",
            "Directory\", \"path\": \".\"",
        )
        .replace("{shown: File}", "{shown: Directory}");
    let pattern = tool("cat note.txt > made.txt; exit 0\n", listed);
    for (text, works) in [(pattern, true), (whole, false)] {
        let folder = tempfile::tempdir().expect("a folder");
        let root = folder.path();
        let fake = FakeBatch::start(&root.join("fake"));
        std::fs::write(
            root.join("a.cwl"),
            text.replace("FOLDER", &root.to_string_lossy()),
        )
        .expect("writes the tool");
        let (code, output) = launch(root, &fake, &["-executor", "aws-batch", "a.cwl"]);
        assert_eq!(code == 0, works, "{output}");
        assert_eq!(output.contains("made.txt"), works, "{output}");
        let found = std::process::Command::new("find")
            .arg(root.join("cache"))
            .args(["-name", "plan.json"])
            .output()
            .expect("lists the store");
        assert_eq!(String::from_utf8_lossy(&found.stdout), "", "{output}");
    }
}

/// What a job of AWS Batch cannot do for an Argo task is refused before any job starts.
#[test]
fn refuses_argo_features() {
    let folder = tempfile::tempdir().expect("a folder");
    let root = folder.path();
    let fake = FakeBatch::start(&root.join("fake"));
    let container = "  - name: make\n    container:\n";
    let sidecar = "sidecars: [{name: beside, image: alpine, command: [sleep, '9']}]";
    let volume = "volumes: [{name: all, emptyDir: {}}]";
    let mount = "volumeMounts: [{name: all, mountPath: FOLDER}]";
    for (template, field, reason) in [
        (
            "",
            "securityContext: {runAsUser: 1000}",
            "cannot set runAsUser",
        ),
        ("", "securityContext: {runAsGroup: 5}", "or runAsGroup"),
        ("daemon: true", "", "cannot run a daemon"),
        (sidecar, "", "only tasks of one container"),
        (volume, mount, "set another task_folder"),
    ] {
        let changed = format!("  - name: make\n    {template}\n    container:\n      {field}\n");
        let (code, output) = argo(root, &fake, MAKE, &TEMPLATES.replace(container, &changed));
        assert_ne!(code, 0, "{output}");
        assert!(output.contains(reason), "{reason}: {output}");
        assert!(fake.requests("submitjob").is_empty(), "{output}");
    }
}
