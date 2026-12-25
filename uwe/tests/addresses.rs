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
