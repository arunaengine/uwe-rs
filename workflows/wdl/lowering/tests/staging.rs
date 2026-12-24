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

/// Runs each task in a folder of its own, which stands for the work folder that it names, and
/// keeps what the commands wrote to standard error. As the work folder of a container, the
/// folder has another path once the command ended.
struct Shell {
    root: PathBuf,
    errors: String,
}

impl Executor for Shell {
    fn run(&mut self, attempt: Attempt) -> Running {
        let task = &attempt.task;
        let work = self.root.join(format!("{}-inside", task.id));
        let here = |text: &str| match &task.workdir {
            Some(place) => text.replace(&format!("{place}/"), &format!("{}/", work.display())),
            None => text.to_owned(),
        };
        std::fs::create_dir_all(&work).expect("makes the work folder");
        for input in &task.inputs {
            let path = work.join(&input.path);
            std::fs::create_dir_all(path.parent().expect("a parent")).expect("makes a folder");
            match &input.content {
                Some(text) => std::fs::write(&path, here(text)).expect("writes"),
                None => symlink(&input.source, &path).expect("a place of its own"),
            }
        }
        let words: Vec<String> = task.command.iter().map(|word| here(word)).collect();
        let output = Command::new(&words[0])
            .args(&words[1..])
            .current_dir(&work)
            .output()
            .expect("runs the command");
        self.errors
            .push_str(&String::from_utf8_lossy(&output.stderr));
        let inside = work;
        let work = self.root.join(task.id.to_string());
        std::fs::rename(inside, &work).expect("moves the work folder");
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
/// tells whether every task of it lowers.
fn outputs(text: &str, full: bool, files: &[&str], inputs: Json) -> [Result<Json, String>; 2] {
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
    let ended = run(&mut native, &root.join("native"));
    let native = ended.map(|()| read(native.exported().expect("outputs")));
    let settings = Settings {
        print: false,
        ..Settings::default()
    };
    let mut lowered = WirDriver::new(&launch(wir, values), settings).expect("a driver");
    let ended = run(&mut lowered, &root.join("lowered"));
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
        "first": "b/x.bam.bai",
        "second": "a/x.bam.bai",
    });
    let text = "a/x.bam\na/x.bam.bai\nb/x.bam\nb/x.bam.bai\na/x.bam.bai\n";
    let expected = Ok(json!({"sent_text": text, "made_text": text}));
    let found = outputs(INDEXED, true, &files, inputs);
    assert_eq!(found, [expected.clone(), expected]);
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
  }
  File inner = "~{pair.right}/inner.txt"
  command <<<
    set -e
    cat ~{reads.bam}.bai ~{more["fasta"]}.fai
    cat "$(dirname ~{pair.left})/folder/inner.txt" ~{inner}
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
    });
    let shown = "d/x.bam.bai\nd/r.fa.fai\nd/folder/inner.txt\nd/folder/inner.txt\n";
    let expected = Ok(json!({"text": shown, "kept": "d/folder/inner.txt\n"}));
    assert_eq!(
        outputs(text, false, &files, inputs),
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
    mkdir out
    cd out
    cat ~{text} ~{write_lines(words)} > copy.txt
    ln -s ~{text} linked.txt
    echo index > ~{index}
  >>>
  output {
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
    let found = outputs(MOVED, true, &["d/a.txt"], inputs);
    assert_eq!(found, [expected.clone(), expected]);
}
