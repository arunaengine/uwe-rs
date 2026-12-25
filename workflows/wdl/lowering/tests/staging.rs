//! Runs the commands of WDL tasks with the Bash of this machine, natively and lowered, and
//! checks that they find their input files.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use serde_json::{Value as Json, json};
use wir_runtime::{Settings, WirDriver};
use workflow_graph::files::LocalFiles;
use workflow_graph::simulator::glob_matches;
use workflow_graph::{
    Attempt, Driver, Executor, Files, Launch, Outcome, OutputFile, Running, execute,
};

/// Runs each task in a folder of its own, as an executor that mounts nothing does, and keeps
/// what the commands wrote to standard error.
struct Shell {
    root: PathBuf,
    errors: String,
}

impl Executor for Shell {
    fn run(&mut self, attempt: Attempt) -> Running {
        let task = &attempt.task;
        assert_eq!(task.workdir, None, "the executor picks the folder");
        let work = self.root.join(task.id.to_string());
        std::fs::create_dir_all(&work).expect("makes the work folder");
        for input in &task.inputs {
            let path = work.join(&input.path);
            std::fs::create_dir_all(path.parent().expect("a parent")).expect("makes a folder");
            match &input.content {
                Some(text) => std::fs::write(&path, text).expect("writes"),
                None => symlink(&input.source, &path).expect("a place of its own"),
            }
        }
        let output = Command::new(&task.command[0])
            .args(&task.command[1..])
            .current_dir(&work)
            // An image may set variables with the names that a runner could use.
            .envs(["here", "file", "word", "words"].map(|name| (name, "kept")))
            .output()
            .expect("runs the command");
        self.errors
            .push_str(&String::from_utf8_lossy(&output.stderr));
        let mut made = Vec::new();
        walk(&work, &work, &mut made);
        made.retain(|file| (task.outputs.iter()).any(|rule| glob_matches(rule, &file.path)));
        Running::ended(Ok(Outcome {
            id: task.id,
            exit_code: output.status.code().unwrap_or(-1),
            files: made,
            ..Outcome::default()
        }))
    }

    fn files(&self) -> Option<Arc<dyn Files>> {
        Some(Arc::new(LocalFiles))
    }
}

/// Every file below a folder, with its path from `root`.
fn walk(root: &Path, folder: &Path, found: &mut Vec<OutputFile>) {
    for entry in std::fs::read_dir(folder).expect("lists a folder") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            walk(root, &path, found);
            continue;
        }
        let inside = path.strip_prefix(root).expect("below the root");
        found.push(OutputFile {
            path: inside.to_string_lossy().into_owned(),
            location: path.to_string_lossy().into_owned(),
            ..OutputFile::default()
        });
    }
}

/// The outputs of the native and of the lowered run of a document, with each File as its
/// text, or why it failed. The files lie beside the document and hold their names; `full`
/// tells whether every task of it lowers, and `place` ends the names of the work folders.
fn outputs(
    text: &str,
    (full, place): (bool, &str),
    files: &[&str],
    inputs: Json,
) -> [Result<Json, String>; 2] {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    let save = |name: &str, text: String| {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("makes a folder");
        std::fs::write(&path, text).expect("writes a file");
        path
    };
    for name in files {
        save(name, format!("{name}\n"));
    }
    let (target, job) = (
        save("main.wdl", text.into()),
        save("inputs.json", inputs.to_string()),
    );
    let lowering = wdl_lowering::lower(&target, None, root).expect("the document lowers");
    assert_eq!(lowering.full(), full, "kept {:?}", lowering.kept);
    let document = serde_json::to_string(&lowering.document).expect("serializes");
    let wir = save("main.wir.json", document);
    let converted = lowering.inputs(&inputs, root).expect("the inputs convert");
    let values = save("values.json", converted.to_string());
    let launch = |target: PathBuf, inputs: PathBuf| Launch {
        target,
        inputs: Some(inputs),
        scratch: root.join("scratch"),
        output_dir: Some(root.join("results")),
        ..Launch::default()
    };
    let options = wdl_runtime::Options {
        print: false,
        ..Default::default()
    };
    let mut native = wdl_runtime::WdlDriver::new(&launch(target, job), options).expect("a driver");
    let ended = run(&mut native, &root.join(format!("native{place}")));
    let native = ended.map(|()| read(native.exported().expect("outputs")));
    let settings = Settings {
        print: false,
        ..Settings::default()
    };
    let mut lowered = WirDriver::new(&launch(wir, values), settings).expect("a driver");
    let ended = run(&mut lowered, &root.join(format!("lowered{place}")));
    let lowered = ended.map(|()| read(lowered.outputs().expect("outputs")));
    [native, lowered]
}

fn run(driver: &mut dyn Driver, folder: &Path) -> Result<(), String> {
    let mut shell = Shell {
        root: folder.to_owned(),
        errors: String::new(),
    };
    let ended = execute("staging", driver, &mut shell).into_result();
    ended.map_or_else(
        |error| Err(format!("{error}: {}", shell.errors)),
        |_| Ok(()),
    )
}

/// A value with each File as its text.
fn read(value: Json) -> Json {
    match value {
        Json::Array(items) => items.into_iter().map(read).collect(),
        Json::Object(object) => match object.get("location").and_then(Json::as_str) {
            Some(path) if Path::new(path).is_dir() => {
                json!(std::fs::read_to_string(Path::new(path).join("b.txt")).expect("reads a file"))
            }
            Some(path) => json!(std::fs::read_to_string(path).expect("reads an output")),
            None => Json::Object(object.into_iter().map(|(k, v)| (k, read(v))).collect()),
        },
        other => other,
    }
}

/// Files of one folder, given and made by a task, and files of the same names from another.
/// The indexes come in another order than their files.
const INDEXED: &str = r#"version 1.1
workflow indexed {
  input {
    Array[File] bams
    File? first
    File second
  }
  call make
  call view as sent { input: bams = bams, first = first, second = second }
  call view as made { input: bams = make.bams, first = make.first, second = make.second }
  output {
    File sent_text = sent.text
    File made_text = made.text
  }
}

task make {
  input {
    String name = "x.bam"
  }
  command <<<
    mkdir a b
    for folder in a b; do
      echo "$folder/~{name}" > "$folder/~{name}"
      echo "$folder/~{name}.bai" > "$folder/~{name}.bai"
    done
  >>>
  output {
    Array[File] bams = ["a/~{name}", "b/~{name}"]
    File first = "b/~{name}.bai"
    File second = "a/~{name}.bai"
  }
}

task view {
  input {
    Array[File] bams
    File? first
    File second
    File again = second
  }
  command <<<
    set -e
    for bam in ~{sep=" " bams}; do cat "$bam" "$bam.bai"; done
    cat ~{again}
  >>>
  output {
    File text = stdout()
  }
}
"#;

#[test]
fn indexes_lie_beside() {
    let files = ["a/x.bam", "a/x.bam.bai", "b/x.bam", "b/x.bam.bai"];
    let inputs = json!({
        "bams": ["a/x.bam", "b/x.bam"],
        "first": "./b/x.bam.bai",
        "second": "b/../a/x.bam.bai",
    });
    let text = "a/x.bam\na/x.bam.bai\nb/x.bam\nb/x.bam.bai\na/x.bam.bai\n";
    let expected = Ok(json!({"sent_text": text, "made_text": text}));
    // Paths with a space stay relative, as commands do not quote them.
    for place in ["", " here"] {
        let found = outputs(INDEXED, (true, place), &files, inputs.clone());
        assert_eq!(found, [expected.clone(), expected.clone()], "{place:?}");
    }
}

#[test]
fn members_lie_beside() {
    let text = r#"version 1.2
struct Reads {
  File bam
  File bai
}
task view {
  input {
    Reads reads
    Map[String, File] more
    Pair[File, Directory] pair
    env File fasta
  }
  File inner = "~{pair.right}/inner.txt"
  command <<<
    set -e
    cat ~{reads.bam}.bai ~{more["fasta"]}.fai
    cat "$(dirname ~{pair.left})/folder/inner.txt" ~{inner}
    cd / && cat "$fasta"
  >>>
  output {
    File text = stdout()
    File kept = inner
  }
}
"#;
    let files = [
        "d/x.bam",
        "d/x.bam.bai",
        "d/r.fa",
        "d/r.fa.fai",
        "d/folder/inner.txt",
    ];
    let inputs = json!({
        "reads": {"bam": "d/x.bam", "bai": "d/x.bam.bai"},
        "more": {"fasta": "d/r.fa", "index": "d/r.fa.fai"},
        "pair": {"left": "d/x.bam", "right": "d/folder"},
        "fasta": "d/r.fa",
    });
    let shown = "d/x.bam.bai\nd/r.fa.fai\nd/folder/inner.txt\nd/folder/inner.txt\nd/r.fa\n";
    let expected = Ok(json!({"text": shown, "kept": "d/folder/inner.txt\n"}));
    assert_eq!(
        outputs(text, (false, ""), &files, inputs),
        [expected.clone(), expected]
    );
}

/// A command that changes its folder, links an input into another one and makes a file beside
/// an input, which outputs name by the path of the input.
const MOVED: &str = r#"version 1.1
task moved {
  input {
    File text
    Array[String] words
  }
  String index = sub(text, "\\.txt$", ".idx")
  command <<<
    set -e
    echo "$here $file $word $words /uwe-work/a" > names.txt
    mkdir out
    cd out
    cat ~{text} ~{write_lines(words)} > copy.txt
    ln -s ~{text} linked.txt
    echo index > ~{index}
  >>>
  output {
    File names = "names.txt"
    File copy = "out/copy.txt"
    File linked = "out/linked.txt"
    File named = "out/~{"linked"}.txt"
    File same = text
    File made = index
    File beside = sub(text, "\\.txt$", ".idx")
    Array[File] found = glob("out/*.txt")
    String name = basename(text)
  }
}
"#;

#[test]
fn commands_change_folders() {
    let expected = Ok(json!({
        "names": "kept kept kept kept /uwe-work/a\n",
        "copy": "d/a.txt\none\ntwo\n",
        "linked": "d/a.txt\n",
        "named": "d/a.txt\n",
        "same": "d/a.txt\n",
        "made": "index\n",
        "beside": "index\n",
        "found": ["d/a.txt\none\ntwo\n", "d/a.txt\n"],
        "name": "a.txt",
    }));
    let inputs = json!({"text": "d/a.txt", "words": ["one", "two"]});
    let found = outputs(MOVED, (true, ""), &["d/a.txt"], inputs);
    assert_eq!(found, [expected.clone(), expected]);
}

/// A workflow that stays native, whose first task hands on its input and an index beside it.
const PASSED: &str = r#"version 1.1
workflow passed {
  input {
    File bam
  }
  call index { input: bam = bam }
  call view { input: bam = index.same, bai = index.bai }
  output {
    String text = read_string(view.text)
  }
}

task index {
  input {
    File bam
  }
  command <<<
    echo index > ~{bam}.bai
  >>>
  output {
    File same = bam
    File bai = "~{bam}.bai"
  }
}

task view {
  input {
    File bam
    File bai
  }
  command <<<
    cat ~{bam} ~{bam}.bai
  >>>
  output {
    File text = stdout()
  }
}
"#;

#[test]
fn passed_inputs_stay() {
    let expected = Ok(json!({"text": "d/x.bam\nindex"}));
    let found = outputs(PASSED, (false, ""), &["d/x.bam"], json!({"bam": "d/x.bam"}));
    assert_eq!(found, [expected.clone(), expected]);
}

/// A task that writes the paths of its inputs, which its outputs read.
const PRINTED: &str = r#"version 1.2
task printed {
  input {
    File text
    Directory folder
  }
  command <<<
    echo ~{text}
    echo ~{folder} > folder.txt
    printf 'a\t%s\n' ~{text} > map.txt
    echo '["~{text}"]' > list.json
  >>>
  output {
    File single = read_string(stdout())
    Array[File] lines = read_lines(stdout())
    Map[String, File] mapped = read_map("map.txt")
    Array[File] listed = read_json("list.json")
    Directory whole = read_string("folder.txt")
    Array[File] others = glob("*/f*")
  }
}
"#;

#[test]
fn printed_paths_lead() {
    let files = ["d/a.txt", "d/folder/b.txt"];
    let inputs = json!({"text": "d/a.txt", "folder": "d/folder"});
    for place in ["", " here"] {
        let found = outputs(PRINTED, (false, place), &files, inputs.clone());
        for given in found {
            let mut given = given.expect("the outputs");
            let whole = given["whole"].take();
            let text = "d/a.txt\n";
            let expected = json!({"single": text, "lines": [text], "mapped": {"a": text},
                "listed": [text], "whole": null, "others": []});
            assert_eq!(given, expected, "{place:?}");
            assert_eq!(whole, "d/folder/b.txt\n");
        }
    }
}

/// A command makes a folder `inputs` of its own, as in an example of the WDL specification,
/// and no pattern takes the files that uwe staged.
#[test]
fn makes_inputs_folder() {
    let text = r#"version 1.2
task collect {
  input {
    File text
  }
  command <<<
    set -e
    mkdir inputs
    cp ~{text} inputs/b.txt
  >>>
  output {
    File copy = "inputs/b.txt"
    Array[File] made = glob("inputs/*")
    Array[File] below = glob("*/*/*")
    Array[File] deeper = glob("*/*/*/*")
  }
}
"#;
    let expected = Ok(json!({
        "copy": "d/a.txt\n", "made": ["d/a.txt\n"], "below": [], "deeper": []
    }));
    let found = outputs(text, (true, ""), &["d/a.txt"], json!({"text": "d/a.txt"}));
    assert_eq!(found, [expected.clone(), expected]);
}
