//! Simulated runs of compiled workflows give their tasks the input files of addresses by the
//! names of the files, without the versions of the addresses.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use serde_json::{Value as Json, json};

use super::common;

const READS: &str = "aruna://bucket/dir/my%20reads.fastq?version=v7&node=a/b";

/// The first task of a simulated run of the document `name` with `arguments`, which may name
/// the file `inputs.json` with `inputs`.
fn first_task((name, document): (&str, &str), inputs: &Json, arguments: &[&str]) -> Json {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    std::fs::write(root.join(name), document).expect("writes the document");
    std::fs::write(root.join("inputs.json"), inputs.to_string()).expect("writes the inputs");
    let output = common::command()
        .args(["graph", name, "-format", "json"])
        .args(arguments)
        .current_dir(root)
        .env("XDG_CACHE_HOME", root.join("cache"))
        .output()
        .expect("runs uwe");
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{errors}");
    let graph: Json = serde_json::from_slice(&output.stdout).expect("prints JSON");
    graph["nodes"][0]["task"].clone()
}

/// The places and the addresses of the inputs of a task that come from one.
fn staged(task: &Json) -> Vec<(&str, &str)> {
    (task["inputs"].as_array().expect("inputs").iter())
        .filter_map(|input| Some((input["path"].as_str()?, input["source"].as_str()?)))
        .filter(|(_, source)| source.contains("://"))
        .collect()
}

#[test]
fn names_cwl_inputs() {
    let tool = "cwlVersion: v1.2\nclass: CommandLineTool\nbaseCommand: echo\n\
                arguments: [$(inputs.reads.basename), $(inputs.reads.nameroot), \
                $(inputs.reads.nameext)]\n\
                inputs:\n  reads: {type: File, secondaryFiles: [.idx], inputBinding: {position: 1}}\n\
                outputs: []\n";
    let index = "aruna://bucket/dir/my%20reads.fastq.idx?version=v8";
    let file = |location: &str| json!({"class": "File", "location": location});
    let mut reads = file(READS);
    reads["secondary_files"] = json!([file(index)]);
    let task = first_task(
        ("tool.cwl", tool),
        &json!({"reads": reads}),
        &["inputs.json"],
    );
    let place = "/var/lib/cwl/inputs/0/my reads.fastq";
    let beside = "/var/lib/cwl/inputs/0/my reads.fastq.idx";
    assert_eq!(staged(&task), [(place, READS), (beside, index)]);
    let command = json!(["echo", "my reads.fastq", "my reads", ".fastq", place]);
    assert_eq!(task["command"], command);
}

#[test]
fn names_wdl_inputs() {
    let workflow = "version 1.1\nworkflow check {\n  input { File reads File index }\n  \
                    call show { input: reads = reads, index = index, \
                    name = basename(reads, \".fastq\") }\n}\n\
                    task show {\n  input { File reads File index String name }\n  \
                    command <<< echo '~{name}' '~{basename(reads)}' '~{reads}' >>>\n}\n";
    let index = "aruna://bucket/dir/my%20reads.fastq.idx?version=v8";
    let inputs = json!({"check.reads": READS, "check.index": index});
    let task = first_task(("main.wdl", workflow), &inputs, &["inputs.json"]);
    let mut places = staged(&task);
    places.sort_unstable();
    assert_eq!(
        places,
        [
            (".wdl/inputs/0/my reads.fastq", READS),
            (".wdl/inputs/0/my reads.fastq.idx", index)
        ]
    );
    let words = task["command"].to_string();
    assert!(
        words.contains("'my reads' 'my reads.fastq' '/@uwe@/.wdl/inputs/0/my reads.fastq'"),
        "{words}"
    );
}

/// Nextflow keeps the escapes of a web address in the name of its file.
#[test]
fn names_nextflow_inputs() {
    let pipeline = "process SHOW {\n    input:\n    path reads\n    script:\n    \
                    \"echo ${reads.baseName} $reads\"\n}\n\
                    workflow {\n    SHOW(channel.fromPath(params.reads))\n}\n";
    let pipeline = [pipeline, &pipeline.replace("channel.fromPath", "file")];
    for pipeline in pipeline {
        let task = first_task(("main.nf", pipeline), &json!({}), &["--reads", READS]);
        assert_eq!(staged(&task), [("my%20reads.fastq", READS)], "{pipeline}");
        let script = task["script"].as_str().unwrap_or_default();
        let command = "echo my%20reads my%20reads.fastq";
        assert!(script.trim_end().ends_with(command), "{script}");
    }
}

/// Snakemake's storage plugins leave the query of an address out of the local path.
#[test]
fn names_snakemake_inputs() {
    let address = "http://127.0.0.1:9/dir/reads.fastq?download=1";
    let snakefile = format!(
        "rule show:\n    input: storage.http(\"{address}\")\n    output: \"out.txt\"\n    \
         shell: \"cat {{input}} > {{output}}\"\n"
    );
    let task = first_task(("Snakefile", &snakefile), &json!({}), &[]);
    let place = ".snakemake/storage/http/127.0.0.1:9/dir/reads.fastq";
    assert_eq!(staged(&task), [(place, address)]);
}

/// Argo gives each artifact the path that its template names.
#[test]
fn names_argo_inputs() {
    let address = "https://host/dir/my%20reads.fastq?download=1";
    let workflow = format!(
        "apiVersion: argoproj.io/v1alpha1\nkind: Workflow\nmetadata: {{name: show}}\nspec:\n  \
         entrypoint: main\n  templates:\n  - name: main\n    inputs:\n      artifacts:\n      \
         - {{name: reads, path: /data/reads.fastq, http: {{url: '{address}'}}}}\n    \
         container: {{image: alpine:3.20, command: [cat, /data/reads.fastq]}}\n"
    );
    let task = first_task(("workflow.yaml", &workflow), &json!({}), &[]);
    assert_eq!(staged(&task), [("/data/reads.fastq", address)]);
}
