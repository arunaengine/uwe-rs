//! Composes a CWL tool, a Galaxy tool and a WDL task in one graph that maps over a list, checks
//! it, lowers it into wir and runs it on the simulator, also as a `.uwe.yaml` file.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::Path;

use serde_json::{Value as Json, json};
use tool_definition::{Fit, PortKind, SourceKind};
use uwe::tools::{ToolLibrary, composed, lower};
use wir_runtime::{Settings, WirDriver};
use workflow_graph::{Driver as _, Launch, Simulator, execute};

use super::common;

const SORT: &str = r#"#!/usr/bin/env cwl-runner
cwlVersion: v1.2
class: CommandLineTool
label: Sort lines
$namespaces:
  edam: http://edamontology.org/
hints:
  DockerRequirement:
    dockerPull: debian:stable-slim
baseCommand: [sort]
inputs:
  text:
    type: File
    format: edam:format_2330
    inputBinding:
      position: 1
stdout: sorted.txt
outputs:
  sorted:
    type: stdout
    format: edam:format_2330
"#;

const COUNT: &str = r#"<tool id="count_lines" name="Count lines" version="1.0" profile="22.05">
    <command detect_errors="exit_code"><![CDATA[
        wc -l < '$input' > '$output'
    ]]></command>
    <inputs>
        <param name="input" type="data" format="txt" label="Lines to count"/>
    </inputs>
    <outputs>
        <data name="output" format="txt"/>
    </outputs>
</tool>
"#;

const SUMMARY: &str = r#"version 1.1

task summarize {
  input {
    Array[File] counts
  }
  command <<<
    cat ~{sep(" ", counts)} > report.txt
  >>>
  output {
    File report = "report.txt"
  }
  runtime {
    container: "debian:stable-slim"
  }
}
"#;

const WORKFLOW: &str = r#"# Sorts and counts the lines of each file, and sums up the counts.
# Copyright (c) 2026 The uwe Contributors
# SPDX-License-Identifier: MIT or Apache-2.0
uwe_version: "1"
name: polyglot
description: Sorts and counts the lines of each file, and sums up the counts.
tools:
  - tools
inputs:
  texts:
    type: file
    list: true
    format: format_2330
    description: The files to count.
steps:
  sort:
    tool: sort
    in:
      text: texts
  count:
    tool: count_lines
    in:
      input: sort/sorted
  summary:
    tool: summarize
    in:
      counts: count/output
outputs:
  report:
    from: summary/report
    description: The counts of all files.
"#;

const READS: &str = r#"version 1.1

task count_reads {
  input {
    File reads
  }
  command <<<
    wc -l < ~{reads} > count.txt
  >>>
  output {
    File count = "count.txt"
  }
  runtime {
    container: "debian:stable-slim"
  }
}
"#;

const FASTQ: &str = r#"uwe_version: "1"
name: reads
tools:
  - tools
inputs:
  reads:
    type: file
    format: format_1930
steps:
  count:
    tool: count_reads
    in:
      reads: reads
outputs:
  count:
    from: count/count
"#;

/// A folder with the three tools below `tools/`, the composed workflow and two text files.
fn project(root: &Path) {
    let tools = root.join("tools");
    std::fs::create_dir_all(&tools).expect("makes the tool folder");
    std::fs::write(tools.join("sort.cwl"), SORT).expect("writes the CWL tool");
    std::fs::write(tools.join("count.xml"), COUNT).expect("writes the Galaxy tool");
    std::fs::write(tools.join("summary.wdl"), SUMMARY).expect("writes the WDL task");
    std::fs::write(root.join("polyglot.uwe.yaml"), WORKFLOW).expect("writes the workflow");
    std::fs::write(root.join("a.txt"), "b\na\n").expect("writes a text");
    std::fs::write(root.join("b.txt"), "c\n").expect("writes a text");
    // The CWL tool takes plain text only, so the files say that they are.
    let format = "http://edamontology.org/format_2330";
    let texts = json!({"texts": [
        {"class": "File", "location": "a.txt", "format": format},
        {"class": "File", "location": "b.txt", "format": format}
    ]});
    std::fs::write(root.join("inputs.json"), texts.to_string()).expect("writes the inputs");
}

#[test]
fn extracts_three_languages() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    project(folder.path());
    let mut library = ToolLibrary::new();
    assert_eq!(library.scan(&folder.path().join("tools")), 3);
    let kind = |id: &str| {
        let entry = library.get(id, None).expect("a tool");
        entry.definition.source.as_ref().map(|source| source.kind)
    };
    assert_eq!(kind("sort"), Some(SourceKind::Cwl));
    assert_eq!(kind("count_lines"), Some(SourceKind::Galaxy));
    assert_eq!(kind("summarize"), Some(SourceKind::Wdl));
    let count = &library.get("count_lines", None).expect("a tool").definition;
    assert_eq!(
        count.inputs[0].formats,
        ["format_2330"],
        "txt is plain text"
    );
    let sort = &library.get("sort", None).expect("a tool").definition;
    assert_eq!(sort.inputs[0].formats, ["format_2330"]);
    assert_eq!(
        sort.image.as_ref().map(|image| image.name.as_str()),
        Some("debian:stable-slim")
    );
    let summary = &library.get("summarize", None).expect("a tool").definition;
    assert_eq!(summary.inputs[0].kind, PortKind::File);
    assert_eq!(
        summary.inputs[0].cardinality,
        tool_definition::Cardinality::List
    );
}

#[test]
fn runs_polyglot_graph() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    project(root);
    let mut library = ToolLibrary::new();
    let workflow =
        composed::load(&root.join("polyglot.uwe.yaml"), &mut library).expect("a workflow");
    let graph = workflow.graph_with(&library.definitions());
    let report = library.check_graph(&graph);
    assert_ne!(report.fit, Fit::DoesNotFit, "{report:?}");
    let scatter: Vec<bool> = report.nodes.iter().map(|node| node.scatter).collect();
    assert_eq!(
        scatter,
        [true, true, false],
        "sort and count map, summary gathers"
    );
    let lowered = lower(&workflow, &library, (root, &root.join("generated"))).expect("lowers");
    let document = &lowered.document;
    wir::verify(document).expect("the document verifies");
    let entry = &document.graphs[0];
    let kinds: Vec<&str> = (entry.ops.iter())
        .map(|op| match &op.kind {
            wir::Kind::Map(_) => "map",
            wir::Kind::Native(_) => "native",
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, ["map", "map", "native"]);
    let languages: Vec<wir::Language> = document.sources.iter().map(|s| s.language).collect();
    assert_eq!(
        languages,
        [
            wir::Language::Cwl,
            wir::Language::Galaxy,
            wir::Language::Wdl
        ]
    );
    assert_eq!(
        lowered.annotations["texts"]["description"],
        "The files to count."
    );
    let text = serde_json::to_string_pretty(document).expect("JSON");
    std::fs::write(root.join("polyglot.wir.json"), text).expect("writes the document");
    let launch = Launch {
        target: root.join("polyglot.wir.json"),
        inputs: Some(root.join("inputs.json")),
        scratch: root.join("scratch"),
        output_dir: Some(root.join("out")),
        simulated: true,
        ..Launch::default()
    };
    let settings = Settings {
        print: false,
        ..Settings::default()
    };
    let mut driver = WirDriver::new(&launch, settings).expect("a driver");
    let mut simulator = Simulator::new(root.join("simulator"));
    let graph = execute("polyglot", &mut driver, &mut simulator)
        .into_result()
        .expect("the run succeeds");
    let names: Vec<&str> = graph
        .nodes
        .iter()
        .map(|node| node.task.name.as_str())
        .collect();
    let counted = |part: &str| names.iter().filter(|name| name.contains(part)).count();
    assert_eq!(counted("sort"), 2, "one sort per file: {names:?}");
    assert_eq!(counted("count"), 2, "one count per file: {names:?}");
    assert_eq!(counted("summarize"), 1, "{names:?}");
    let outputs = driver.outputs().expect("outputs");
    assert_eq!(outputs["report"]["class"], "File");
}

const MODULE: &str = r#"process COUNT {
    container "${ workflow.containerEngine == 'singularity' ? 'https://depot.galaxyproject.org/singularity/coreutils:9.5' : 'quay.io/biocontainers/coreutils:9.5' }"

    input:
    tuple val(meta), path(text)

    output:
    tuple val(meta), path("*.count"), emit: counts
    path "versions.yml", emit: versions

    script:
    """
    wc -l < ${text} > ${meta.id}.count
    echo 'COUNT: 1' > versions.yml
    """
}
"#;

const META: &str = r#"name: count
description: Counts the lines of a text file
keywords: [count, lines]
input:
  - - meta:
        type: map
        description: The sample
    - text:
        type: file
        description: The text to count
        ontologies:
          - edam: http://edamontology.org/format_2330
output:
  counts:
    - - meta:
          type: map
      - "*.count":
          type: file
          description: The line count
          ontologies:
            - edam: http://edamontology.org/format_2330
authors: ["@uwe"]
"#;

#[test]
fn lowers_nfcore_modules() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    let module = root.join("modules/count");
    std::fs::create_dir_all(&module).expect("makes the module folder");
    std::fs::write(module.join("main.nf"), MODULE).expect("writes the module");
    std::fs::write(module.join("meta.yml"), META).expect("writes its meta.yml");
    let mut library = ToolLibrary::new();
    assert_eq!(library.scan(root), 1, "{:?}", library.skipped());
    let count = &library.get("count", None).expect("the module").definition;
    assert_eq!(
        count.source.as_ref().map(|s| s.kind),
        Some(SourceKind::NfCore)
    );
    assert_eq!(count.keywords, ["count", "lines"]);
    assert_eq!(count.inputs[0].name, "text");
    assert_eq!(count.inputs[0].formats, ["format_2330"]);
    assert_eq!(count.outputs[0].name, "counts");
    let image = count.image.as_ref().map(|image| image.name.as_str());
    assert_eq!(image, Some("quay.io/biocontainers/coreutils:9.5"));
    let text = "uwe_version: \"1\"\nname: counting\ninputs:\n  text:\n    type: file\n\
                steps:\n  count:\n    tool: count\n    in:\n      text: text\n";
    let mut workflow = composed::parse(text).expect("a workflow");
    workflow
        .resolve(&mut library, None)
        .expect("the tools are known");
    let generated = root.join("generated");
    let lowered = lower(&workflow, &library, (root, &generated)).expect("lowers");
    wir::verify(&lowered.document).expect("verifies");
    let (file, script) = &lowered.files[0];
    assert!(file.starts_with(&generated));
    assert!(
        script.contains(
            "COUNT(channel.of([[id: file(params['text']).simpleName], file(params['text'])]))"
        ),
        "{script}"
    );
    assert!(
        script.contains("counts = COUNT.out.counts.map { it[1] }.first()"),
        "{script}"
    );
    let outputs = &lowered.document.graphs[0].outputs;
    let names: Vec<&str> = outputs.iter().map(|port| port.name.as_str()).collect();
    assert_eq!(names, ["count.counts", "count.versions"]);
    for (file, text) in &lowered.files {
        std::fs::create_dir_all(file.parent().expect("a folder")).expect("makes the folder");
        std::fs::write(file, text).expect("writes the entry script");
    }
    let text = serde_json::to_string(&lowered.document).expect("JSON");
    std::fs::write(root.join("counting.wir.json"), text).expect("writes the document");
    std::fs::write(root.join("a.txt"), "a\nb\n").expect("writes a text");
    let inputs = json!({"text": {"class": "File", "location": "a.txt"}});
    std::fs::write(root.join("inputs.json"), inputs.to_string()).expect("writes the inputs");
    let launch = Launch {
        target: root.join("counting.wir.json"),
        inputs: Some(root.join("inputs.json")),
        scratch: root.join("scratch"),
        output_dir: Some(root.join("out")),
        simulated: true,
        ..Launch::default()
    };
    let settings = Settings {
        print: false,
        ..Settings::default()
    };
    let mut driver = WirDriver::new(&launch, settings).expect("a driver");
    let mut simulator = Simulator::new(root.join("simulator"));
    let graph = execute("counting", &mut driver, &mut simulator)
        .into_result()
        .expect("the run succeeds");
    let names: Vec<&str> = graph
        .nodes
        .iter()
        .map(|node| node.task.name.as_str())
        .collect();
    assert_eq!(names.len(), 1, "{names:?}");
}

const PLAIN: &str = r#"process COUNT {
    input:
    path text

    output:
    path "*.count"
    path "log.txt", emit: log

    script:
    """
    wc -l < ${text} > text.count
    """
}
"#;

#[test]
fn digests_name_wrappers() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    let generated = root.join("generated");
    let text = "uwe_version: \"1\"\nname: counting\ninputs:\n  text:\n    type: file\n\
                steps:\n  count:\n    tool: count\n    in:\n      text: text\n";
    let mut lowered = Vec::new();
    for (name, module) in [("it's", MODULE), ("plain", PLAIN)] {
        let folder = root.join("modules").join(name);
        std::fs::create_dir_all(&folder).expect("makes the module folder");
        std::fs::write(folder.join("main.nf"), module).expect("writes the module");
        let mut library = ToolLibrary::new();
        library.add_file(&folder.join("main.nf")).expect("a tool");
        let mut workflow = composed::parse(text).expect("a workflow");
        workflow
            .resolve(&mut library, None)
            .expect("the tools are known");
        lowered.push(lower(&workflow, &library, (root, &generated)).expect("lowers"));
    }
    let files: Vec<&Path> = lowered.iter().map(|one| one.files[0].0.as_path()).collect();
    assert_ne!(files[0], files[1], "two workflows with one step name");
    for one in &lowered {
        let (file, script) = &one.files[0];
        let digest = task_model::Digest::sha256(script.as_bytes());
        let name = format!("count-{}.nf", &digest.hex()[..12]);
        assert_eq!(
            file.file_name().and_then(|name| name.to_str()),
            Some(name.as_str())
        );
        let source = &one.document.sources[0];
        assert_eq!(source.location, file.to_string_lossy());
        assert_eq!(source.digest, Some(format!("sha256:{}", digest.hex())));
    }
    let quoted = &lowered[0].files[0].1;
    assert!(quoted.contains("/it\\'s/main.nf'"), "{quoted}");
    let plain = &lowered[1].files[0].1;
    assert!(plain.contains("output_1 = COUNT.out[0].first()"), "{plain}");
    assert!(plain.contains("log = COUNT.out.log.first()"), "{plain}");
}

#[test]
fn keeps_sources_apart() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    let tools = root.join("tools");
    std::fs::create_dir_all(&tools).expect("makes the tool folder");
    std::fs::write(tools.join("trim galore.cwl"), SORT).expect("writes a tool");
    std::fs::write(tools.join("trim_galore.cwl"), SORT).expect("writes a tool");
    let text = "uwe_version: \"1\"\nname: trims\ntools:\n  - tools\ninputs:\n  text:\n\
                \x20   type: file\n    format: format_2330\nsteps:\n  one:\n    tool: trim galore\n\
                \x20   in:\n      text: text\n  two:\n    tool: trim_galore\n    in:\n      text: text\n";
    std::fs::write(root.join("trims.uwe.yaml"), text).expect("writes the workflow");
    let mut library = ToolLibrary::new();
    let workflow = composed::load(&root.join("trims.uwe.yaml"), &mut library).expect("a workflow");
    let lowered = lower(&workflow, &library, (root, &root.join("generated"))).expect("lowers");
    let sources = &lowered.document.sources;
    assert_eq!(sources.len(), 2, "{sources:?}");
    assert_ne!(sources[0].id, sources[1].id);
    assert_ne!(sources[0].location, sources[1].location);
}

const SPLIT: &str = r#"cwlVersion: v1.2
class: CommandLineTool
baseCommand: [split, -l, "1"]
inputs:
  text:
    type: File
    inputBinding:
      position: 1
outputs:
  parts:
    type: File[]
    outputBinding:
      glob: "x*"
"#;

const JOIN: &str = r#"cwlVersion: v1.2
class: CommandLineTool
baseCommand: [cat]
inputs:
  parts:
    type: File[]
    inputBinding:
      position: 1
stdout: joined.txt
outputs:
  joined:
    type: stdout
"#;

#[test]
fn maps_sample_lists() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    let tools = root.join("tools");
    std::fs::create_dir_all(&tools).expect("makes the tool folder");
    std::fs::write(tools.join("split.cwl"), SPLIT).expect("writes a tool");
    std::fs::write(tools.join("join.cwl"), JOIN).expect("writes a tool");
    let text = "uwe_version: \"1\"\nname: samples\ntools:\n  - tools\ninputs:\n  texts:\n\
                \x20   type: file\n    list: true\nsteps:\n  split:\n    tool: split\n\
                \x20   in:\n      text: texts\n  join:\n    tool: join\n    in:\n      parts: split/parts\n";
    std::fs::write(root.join("samples.uwe.yaml"), text).expect("writes the workflow");
    let mut library = ToolLibrary::new();
    let workflow =
        composed::load(&root.join("samples.uwe.yaml"), &mut library).expect("a workflow");
    let report = library.check_graph(&workflow.graph_with(&library.definitions()));
    let over: Vec<Vec<String>> = report.nodes.iter().map(|node| node.over.clone()).collect();
    assert_eq!(over, [["text"], ["parts"]], "a list per sample maps too");
    let lowered = lower(&workflow, &library, (root, &root.join("generated"))).expect("lowers");
    let maps: Vec<Vec<String>> = (lowered.document.graphs[0].ops.iter())
        .map(|op| match &op.kind {
            wir::Kind::Map(map) => map.over.clone(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(maps, [["text"], ["parts"]]);
}

const STATS: &str = r#"cwlVersion: v1.2
class: CommandLineTool
requirements:
  InlineJavascriptRequirement: {}
baseCommand: ["true"]
inputs:
  text:
    type: File
    inputBinding:
      position: 1
outputs:
  extra:
    type: File?
    outputBinding:
      glob: extra.txt
  summary:
    type:
      type: record
      fields:
        lines: int
    outputBinding:
      outputEval: '$({"lines": 1})'
"#;

#[test]
fn keeps_output_shapes() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    let tools = root.join("tools");
    std::fs::create_dir_all(&tools).expect("makes the tool folder");
    std::fs::write(tools.join("stats.cwl"), STATS).expect("writes a tool");
    let text = "uwe_version: \"1\"\nname: stats\ntools:\n  - tools\ninputs:\n  text:\n\
                \x20   type: file\nsteps:\n  stats:\n    tool: stats\n    in:\n      text: text\n";
    std::fs::write(root.join("stats.uwe.yaml"), text).expect("writes the workflow");
    let mut library = ToolLibrary::new();
    assert_eq!(library.scan(&tools), 1, "{:?}", library.skipped());
    let workflow = composed::load(&root.join("stats.uwe.yaml"), &mut library).expect("a workflow");
    let stats = &library.get("stats", None).expect("the tool").definition;
    assert!(stats.outputs[0].optional && !stats.outputs[1].optional);
    let lowered = lower(&workflow, &library, (root, &root.join("generated"))).expect("lowers");
    let outputs = &lowered.document.graphs[0].outputs;
    assert!(
        matches!(outputs[0].r#type, wir::Type::Optional(_)),
        "{outputs:?}"
    );
    let lines = wir::Field {
        name: "lines".into(),
        r#type: wir::Type::Optional(Box::new(wir::Type::Int)),
    };
    assert_eq!(
        outputs[1].r#type,
        wir::Type::Record(vec![lines]),
        "{outputs:?}"
    );
}

/// Runs the binary in `directory` with the cache folder `cache`; its exit code and what it
/// printed on standard output and standard error.
fn uwe(directory: &Path, arguments: &[&str]) -> (i32, String, String) {
    let output = common::command()
        .args(arguments)
        .current_dir(directory)
        .env("XDG_CACHE_HOME", directory.join("cache"))
        .output()
        .expect("runs uwe");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    (
        output.status.code().unwrap_or(-1),
        text(&output.stdout),
        text(&output.stderr),
    )
}

#[test]
fn runs_composed_files() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    project(root);
    let (code, printed, errors) = uwe(root, &["lower", "polyglot.uwe.yaml"]);
    assert_eq!(code, 0, "{errors}");
    let document: Json = serde_json::from_str(&printed).expect("prints JSON");
    assert_eq!(document["entry"], "polyglot");
    assert_eq!(document["sources"][0]["location"], "tools/sort.cwl");
    let (code, printed, errors) = uwe(root, &["inputs", "polyglot.uwe.yaml"]);
    assert_eq!(code, 0, "{errors}");
    let schema: Json = serde_json::from_str(&printed).expect("prints JSON");
    let texts = &schema["properties"]["texts"];
    assert_eq!(texts["items"]["format"], "file-path");
    assert_eq!(texts["description"], "The files to count.");
    assert_eq!(
        texts["fileFormat"],
        json!(["http://edamontology.org/format_2330"])
    );
    let (code, printed, errors) = uwe(root, &["outputs", "polyglot.uwe.yaml"]);
    assert_eq!(code, 0, "{errors}");
    assert!(printed.contains("\"report\""), "{printed}");
    let words = [
        "run",
        "-executor",
        "simulator",
        "polyglot.uwe.yaml",
        "-inputs",
        "inputs.json",
    ];
    let (code, printed, errors) = uwe(root, &words);
    assert_eq!(code, 0, "{printed}\n{errors}");
    let items = &document["graphs"][0]["inputs"][0]["type"]["array"]["items"];
    assert_eq!(
        items["file"]["format"],
        "http://edamontology.org/format_2330"
    );
    // Plain paths take the format of the workflow input, which the CWL tool checks; a file of
    // another format does not fit.
    let plain = json!({"texts": ["a.txt", "b.txt"]});
    std::fs::write(root.join("plain.json"), plain.to_string()).expect("writes the inputs");
    let words = [
        "run",
        "-executor",
        "simulator",
        "polyglot.uwe.yaml",
        "-inputs",
        "plain.json",
    ];
    let (code, printed, errors) = uwe(root, &words);
    assert_eq!(code, 0, "{printed}\n{errors}");
    let bam = "http://edamontology.org/format_2572";
    let other = json!({"texts": [{"class": "File", "location": "a.txt", "format": bam}]});
    std::fs::write(root.join("other.json"), other.to_string()).expect("writes the inputs");
    let words = [
        "run",
        "-executor",
        "simulator",
        "polyglot.uwe.yaml",
        "-inputs",
        "other.json",
    ];
    let (code, _, errors) = uwe(root, &words);
    assert_ne!(code, 0, "a file of another format does not fit");
    assert!(errors.contains("does not fit its type"), "{errors}");
    let check = ["check", "polyglot.uwe.yaml", "-inputs", "inputs.json"];
    let (code, printed, errors) = uwe(root, &check);
    assert_eq!(code, 0, "{printed}\n{errors}");
    let graph = [
        "graph",
        "polyglot.uwe.yaml",
        "-inputs",
        "inputs.json",
        "-format",
        "summary",
    ];
    let (code, printed, errors) = uwe(root, &graph);
    assert_eq!(code, 0, "{printed}\n{errors}");
    let missing = ["run", "-executor", "simulator", "polyglot.uwe.yaml"];
    let (code, _, errors) = uwe(root, &missing);
    assert_ne!(code, 0, "a run without its required input stops");
    assert!(errors.contains("texts"), "{errors}");
}

#[test]
fn runs_galaxy_tools() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    project(root);
    std::fs::write(
        root.join("count.json"),
        json!({"input": "a.txt"}).to_string(),
    )
    .expect("writes the job");
    let (code, printed, errors) = uwe(root, &["inputs", "tools/count.xml"]);
    assert_eq!(code, 0, "{errors}");
    let schema: Json = serde_json::from_str(&printed).expect("prints JSON");
    assert_eq!(schema["properties"]["input"]["format"], "file-path");
    let words = [
        "run",
        "-executor",
        "simulator",
        "tools/count.xml",
        "-inputs",
        "count.json",
    ];
    let (code, printed, errors) = uwe(root, &words);
    assert_eq!(code, 0, "{printed}\n{errors}");
    let (code, printed, errors) = uwe(root, &["lower", "tools/count.xml"]);
    assert_eq!(code, 0, "{errors}");
    let document: Json = serde_json::from_str(&printed).expect("prints JSON");
    assert_eq!(document["sources"][0]["language"], "galaxy");
    assert_eq!(
        document["graphs"][0]["ops"][0]["kind"]["native"]["language"],
        "galaxy"
    );
}

#[test]
fn fits_format_kinds() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    std::fs::create_dir_all(root.join("tools")).expect("makes the tool folder");
    std::fs::write(root.join("tools/reads.wdl"), READS).expect("writes the WDL task");
    std::fs::write(root.join("reads.uwe.yaml"), FASTQ).expect("writes the workflow");
    std::fs::write(root.join("r.fq"), "@r\nACGT\n+\nIIII\n").expect("writes the reads");
    // FASTQ-sanger fits the FASTQ input, as the check of the graph says; BAM does not.
    for (format, fits) in [("format_1932", true), ("format_2572", false)] {
        let format = format!("http://edamontology.org/{format}");
        let file = json!({"class": "File", "location": "r.fq", "format": format});
        let inputs = json!({"reads": file});
        std::fs::write(root.join("inputs.json"), inputs.to_string()).expect("writes the inputs");
        let words = [
            "run",
            "-executor",
            "simulator",
            "reads.uwe.yaml",
            "-inputs",
            "inputs.json",
        ];
        let (code, printed, errors) = uwe(root, &words);
        assert_eq!(code == 0, fits, "{format}: {printed}\n{errors}");
        assert!(fits || errors.contains("does not fit its type"), "{errors}");
    }
}

const PACKED: &str = r##"cwlVersion: v1.2
$graph:
  - id: sort
    class: CommandLineTool
    hints:
      DockerRequirement:
        dockerPull: debian:stable-slim
    baseCommand: [sort]
    inputs:
      text:
        type: File
        inputBinding: {position: 1}
    stdout: sorted.txt
    outputs:
      sorted: stdout
  - id: main
    class: Workflow
    inputs:
      text: File
    outputs:
      sorted:
        type: File
        outputSource: sort/sorted
    steps:
      sort:
        run: "#sort"
        in: {text: text}
        out: [sorted]
"##;

const RULES: &str = r#"rule all:
    input: "numbered/a.txt"

rule number:
    input:
        text="texts/{sample}.txt",
    output:
        numbered="numbered/{sample}.txt",
    container: "docker://debian:stable-slim"
    shell: "(echo {wildcards.sample}; cat -n {input.text}) > {output.numbered}"
"#;

const TEMPLATE: &str = r#"apiVersion: argoproj.io/v1alpha1
kind: WorkflowTemplate
metadata:
  name: lines
spec:
  templates:
    - name: reverse
      inputs:
        artifacts:
          - name: text
            path: /tmp/in/text.txt
      container:
        image: debian:stable-slim
        command: [sh, -c]
        args: ["tac /tmp/in/text.txt > /tmp/reversed.txt"]
      outputs:
        artifacts:
          - name: reversed
            path: /tmp/reversed.txt
"#;

const STEPS: &str = r#"uwe_version: "1"
name: steps
tools:
  - tools
inputs:
  text:
    type: file
steps:
  sort:
    tool: sort
    in:
      text: text
  number:
    tool: number
    in:
      text: sort/sorted
  reverse:
    tool: reverse
    in:
      text: number/numbered
outputs:
  reversed: reverse/reversed
"#;

/// A folder with a packed CWL document, a Snakefile and an Argo template below `tools/`, a
/// composed workflow of one step of each, and a text.
fn steps(root: &Path) {
    let tools = root.join("tools");
    std::fs::create_dir_all(&tools).expect("makes the tool folder");
    std::fs::write(tools.join("packed.cwl"), PACKED).expect("writes the CWL document");
    std::fs::write(tools.join("Snakefile"), RULES).expect("writes the Snakefile");
    std::fs::write(tools.join("lines.yaml"), TEMPLATE).expect("writes the Argo template");
    std::fs::write(tools.join("notes.yaml"), "title: not a tool\n").expect("writes YAML");
    std::fs::write(root.join("steps.uwe.yaml"), STEPS).expect("writes the workflow");
    std::fs::write(root.join("a.txt"), "b\na\n").expect("writes a text");
}

#[test]
fn runs_extracted_steps() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    steps(root);
    let mut library = ToolLibrary::new();
    assert_eq!(
        library.scan(&root.join("tools")),
        4,
        "{:?}",
        library.skipped()
    );
    assert!(
        library.skipped().is_empty(),
        "other YAML files are no candidates"
    );
    let kind = |id: &str| (library.get(id, None)).and_then(|entry| entry.definition.source.clone());
    assert_eq!(
        kind("reverse").map(|source| source.kind),
        Some(SourceKind::Argo)
    );
    let sort = kind("sort").expect("the packed tool");
    assert!(
        sort.address.ends_with("packed.cwl#sort"),
        "{}",
        sort.address
    );
    let workflow = composed::load(&root.join("steps.uwe.yaml"), &mut library).expect("a workflow");
    let generated = root.join("generated");
    let lowered = lower(&workflow, &library, (root, &generated)).expect("lowers");
    let entries: Vec<Option<&str>> = (lowered.document.graphs[0].ops.iter())
        .map(|op| match &op.kind {
            wir::Kind::Native(native) => native.entry.as_deref(),
            _ => None,
        })
        .collect();
    assert_eq!(entries, [Some("sort"), Some("number"), Some("node")]);
    let wrappers: Vec<String> = (lowered.files.iter())
        .map(|(file, _)| {
            file.extension()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        wrappers,
        ["smk", "yaml"],
        "the rule and the template run from a wrapper"
    );
    for (file, text) in &lowered.files {
        std::fs::create_dir_all(file.parent().expect("a folder")).expect("makes the folder");
        std::fs::write(file, text).expect("writes the wrapper");
    }
    let text = serde_json::to_string(&lowered.document).expect("JSON");
    std::fs::write(root.join("steps.wir.json"), text).expect("writes the document");
    let inputs = json!({"text": {"class": "File", "location": "a.txt"}});
    std::fs::write(root.join("inputs.json"), inputs.to_string()).expect("writes the inputs");
    let launch = Launch {
        target: root.join("steps.wir.json"),
        inputs: Some(root.join("inputs.json")),
        scratch: root.join("scratch"),
        output_dir: Some(root.join("out")),
        simulated: true,
        ..Launch::default()
    };
    let settings = Settings {
        print: false,
        ..Settings::default()
    };
    let mut driver = WirDriver::new(&launch, settings).expect("a driver");
    let mut simulator = Simulator::new(root.join("simulator"));
    let graph = execute("steps", &mut driver, &mut simulator)
        .into_result()
        .expect("the run succeeds");
    assert_eq!(graph.nodes.len(), 3, "one task per step");
    let outputs = driver.outputs().expect("outputs");
    assert_eq!(outputs["reversed"]["class"], "File", "{outputs}");
}

#[test]
fn runs_one_tool() {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let root = folder.path();
    steps(root);
    let (code, printed, errors) = uwe(
        root,
        &["tool", "extract", "tools/Snakefile", "-save", "saved"],
    );
    assert_eq!(code, 0, "{errors}");
    assert!(printed.contains("saved/number.tool.json"), "{printed}");
    let saved = std::fs::read_to_string(root.join("saved/number.tool.json")).expect("a file");
    let saved: Json = serde_json::from_str(&saved).expect("JSON");
    let address = saved["source"]["address"].as_str().unwrap_or_default();
    assert!(Path::new(address).is_absolute(), "{address}");
    let run = |words: &[&str]| {
        let mut all = vec!["tool", "run", "-executor", "simulator"];
        all.extend(words);
        uwe(root, &all)
    };
    let (code, printed, errors) = run(&["-tools", "saved", "number", "--text", "a.txt"]);
    assert_eq!(code, 0, "{printed}\n{errors}");
    let (code, printed, errors) = run(&["tools/packed.cwl#sort", "--text", "a.txt"]);
    assert_eq!(code, 0, "{printed}\n{errors}");
    let (code, printed, errors) = run(&["tools/lines.yaml", "--text", "a.txt"]);
    assert_eq!(code, 0, "{printed}\n{errors}");
    let (code, _, errors) = run(&["tools/Snakefile", "--text", "a.txt"]);
    assert_ne!(code, 0, "a file of two tools needs a step");
    assert!(errors.contains("holds the tools all, number"), "{errors}");
    let (code, _, errors) = run(&["tools/Snakefile", "-entry", "number"]);
    assert_ne!(code, 0, "a required input is missing");
    assert!(errors.contains("needs text"), "{errors}");
    let (code, _, errors) = run(&["tools/Snakefile#number", "--txt", "a.txt"]);
    assert_ne!(code, 0, "an unknown input");
    assert!(errors.contains("has no input txt"), "{errors}");
}

#[test]
fn extracts_command_bindings() {
    let folder = tempfile::tempdir().expect("a folder");
    let cwl_path = folder.path().join("sort.cwl");
    std::fs::write(&cwl_path, SORT).expect("writes sort.cwl");
    let found = uwe::tools::extract(&cwl_path).expect("extracts CWL tool");
    let command = found[0].command.as_ref().expect("CWL command extracted");
    assert_eq!(command.base, ["sort"]);
    assert_eq!(command.stdout.as_deref(), Some("sorted.txt"));
    assert_eq!(
        found[0].inputs[0].binding,
        Some(tool_definition::InputBinding {
            position: Some(1),
            prefix: None,
            separate: true,
            separator: None,
        })
    );
    assert_eq!(
        found[0].outputs[0].capture,
        Some(tool_definition::OutputCapture::Stdout)
    );
}

#[test]
fn runs_container_tool() {
    let folder = tempfile::tempdir().expect("a folder");
    let root = folder.path();
    let digest = format!("sha256:{}", "a".repeat(64));
    let definition: tool_definition::Definition = serde_json::from_value(json!({
        "id": "sorter",
        "version": "1.0",
        "title": "Container Sort",
        "source": {"kind": "container", "address": "oci://debian", "revision": "stable"},
        "image": {"name": "debian:stable-slim", "digest": digest},
        "command": {
            "base": ["sort"],
            "bindings": {
                "reverse": {"position": 1, "prefix": "-r"},
                "threads": {"position": 2, "prefix": "--parallel=", "separate": false},
                "keys": {"position": 3, "prefix": "-k", "separator": ","}
            },
            "stdout": "sorted.txt"
        },
        "inputs": [{
            "name": "text",
            "kind": "file",
            "formats": ["format_2330"],
            "binding": {"position": 10}
        }],
        "parameters": {
            "type": "object",
            "properties": {
                "reverse": {"type": "boolean"},
                "threads": {"type": "integer", "default": 2},
                "keys": {"type": "array", "items": {"type": "string"}}
            }
        },
        "outputs": [{
            "name": "sorted",
            "kind": "file",
            "format": {"terms": ["format_2330"]},
            "capture": "stdout"
        }],
        "resources": {"cpus": 2, "memory": 268435456, "time": 120}
    }))
    .expect("container tool");
    let yaml = r#"
uwe_version: "1"
name: sort_container
inputs:
  text:
    type: file
    format: format_2330
steps:
  sort:
    tool: sorter
    version: "1.0"
    in:
      text: text
    parameters:
      reverse: true
      keys: ["1", "2"]
    extra_args: ["--unique", "--stable"]
outputs:
  sorted: sort/sorted
"#;
    let mut library = ToolLibrary::new();
    library.add(definition, None);
    let mut workflow = composed::parse(yaml).expect("parses");
    workflow.resolve(&mut library, None).expect("resolves");
    let lowered = lower(&workflow, &library, (root, &root.join("generated"))).expect("lowers");
    wir::verify(&lowered.document).expect("verifies");

    let op = &lowered.document.graphs[0].ops[0];
    let wir::Kind::Task(task) = &op.kind else {
        panic!("expected Kind::Task, got {:?}", op.kind);
    };
    assert_eq!(
        task.image.as_deref(),
        Some(format!("debian:stable-slim@{digest}").as_str())
    );
    assert_eq!(
        task.stdout,
        Some(wir::FileName::Text("sorted.txt".to_owned()))
    );
    assert_eq!(
        task.command,
        vec![
            wir::Argument::Text("sort".into()),
            wir::Argument::Input {
                input: "reverse".into(),
                prefix: Some("-r".into()),
                separate: true,
                separator: None,
                quote: true,
                each: false,
            },
            wir::Argument::Input {
                input: "threads".into(),
                prefix: Some("--parallel=".into()),
                separate: false,
                separator: None,
                quote: true,
                each: true,
            },
            wir::Argument::Input {
                input: "keys".into(),
                prefix: Some("-k".into()),
                separate: true,
                separator: Some(",".into()),
                quote: true,
                each: false,
            },
            wir::Argument::Input {
                input: "text".into(),
                prefix: None,
                separate: true,
                separator: None,
                quote: true,
                each: false,
            },
            wir::Argument::Text("--unique".into()),
            wir::Argument::Text("--stable".into()),
        ]
    );
    assert_eq!(
        op.attributes.resources.as_ref().and_then(|r| r.cpus),
        Some(2)
    );
    assert_eq!(op.attributes.time, Some(120));

    // Run lowered container task on simulator and verify resolved command argv.
    std::fs::write(root.join("a.txt"), "b\na\n").expect("writes input");
    std::fs::write(
        root.join("inputs.json"),
        json!({"text": {"class": "File", "location": "a.txt", "format": "http://edamontology.org/format_2330"}})
            .to_string(),
    )
    .expect("writes inputs");
    std::fs::write(
        root.join("sort.wir.json"),
        serde_json::to_string_pretty(&lowered.document).expect("json"),
    )
    .expect("writes wir");
    let launch = Launch {
        target: root.join("sort.wir.json"),
        inputs: Some(root.join("inputs.json")),
        scratch: root.join("scratch"),
        output_dir: Some(root.join("out")),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = WirDriver::new(
        &launch,
        Settings {
            print: false,
            ..Settings::default()
        },
    )
    .expect("driver");
    let mut simulator = Simulator::new(root.join("simulator"));
    let graph = execute("sort_container", &mut driver, &mut simulator)
        .into_result()
        .expect("run succeeds");
    assert_eq!(graph.nodes.len(), 1);
    let ran = &graph.nodes[0].task.command;
    let joined = ran.join(" ");
    assert!(joined.contains("sort") && joined.contains("-r") && joined.contains("--parallel=2"));
    assert!(joined.contains("-k") && joined.contains("1,2") && joined.contains("--unique"));
    assert!(joined.contains("--stable"));
}

#[test]
fn scatters_template_tool() {
    let folder = tempfile::tempdir().expect("a folder");
    let root = folder.path();
    let definition: tool_definition::Definition = serde_json::from_value(json!({
        "id": "tagger",
        "version": "1.0",
        "title": "Tag Files",
        "source": {"kind": "container", "address": "oci://tagger", "revision": "1.0"},
        "image": {"name": "debian:stable-slim"},
        "command": {
            "base": ["tag"],
            "arguments": [
                {"input": "label"},
                "-o",
                "tagged.txt",
                {"input": "item"}
            ],
            "bindings": {
                "label": {"prefix": "--label"}
            }
        },
        "inputs": [{
            "name": "item",
            "kind": "file",
            "formats": ["format_2330"],
            "binding": {"prefix": "-i"}
        }],
        "parameters": {
            "type": "object",
            "properties": {
                "label": {"type": "string"}
            }
        },
        "outputs": [{
            "name": "out",
            "kind": "file",
            "format": {"terms": ["format_2330"]},
            "capture": {"glob": "tagged.txt"}
        }]
    }))
    .expect("template tool");
    let yaml = r#"
uwe_version: "1"
name: scatter_tags
inputs:
  items:
    type: file
    list: true
    format: format_2330
steps:
  tag:
    tool: tagger
    version: "1.0"
    in:
      item: items
    parameters:
      label: demo
    extra_args: ["--quiet"]
outputs:
  tagged: tag/out
"#;
    let mut library = ToolLibrary::new();
    library.add(definition, None);
    let mut workflow = composed::parse(yaml).expect("parses");
    workflow.resolve(&mut library, None).expect("resolves");
    let lowered = lower(&workflow, &library, (root, &root.join("generated"))).expect("lowers");
    wir::verify(&lowered.document).expect("verifies");
    assert!(matches!(
        lowered.document.graphs[0].ops[0].kind,
        wir::Kind::Map(_)
    ));
    let inner = &lowered.document.graphs[1].ops[0];
    let wir::Kind::Task(task) = &inner.kind else {
        panic!("expected inner Kind::Task, got {:?}", inner.kind);
    };
    assert_eq!(
        task.command,
        vec![
            wir::Argument::Text("tag".into()),
            wir::Argument::Input {
                input: "label".into(),
                prefix: Some("--label".into()),
                separate: true,
                separator: None,
                quote: true,
                each: false,
            },
            wir::Argument::Text("-o".into()),
            wir::Argument::Text("tagged.txt".into()),
            wir::Argument::Input {
                input: "item".into(),
                prefix: Some("-i".into()),
                separate: true,
                separator: None,
                quote: true,
                each: false,
            },
            wir::Argument::Text("--quiet".into()),
        ]
    );
    std::fs::write(root.join("a.txt"), "a\n").expect("writes a");
    std::fs::write(root.join("b.txt"), "b\n").expect("writes b");
    let format = "http://edamontology.org/format_2330";
    std::fs::write(
        root.join("inputs.json"),
        json!({"items": [
            {"class": "File", "location": "a.txt", "format": format},
            {"class": "File", "location": "b.txt", "format": format}
        ]})
        .to_string(),
    )
    .expect("writes inputs");
    std::fs::write(
        root.join("scatter.wir.json"),
        serde_json::to_string_pretty(&lowered.document).expect("json"),
    )
    .expect("writes wir");
    let launch = Launch {
        target: root.join("scatter.wir.json"),
        inputs: Some(root.join("inputs.json")),
        scratch: root.join("scratch"),
        output_dir: Some(root.join("out")),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = WirDriver::new(
        &launch,
        Settings {
            print: false,
            ..Settings::default()
        },
    )
    .expect("driver");
    let mut simulator = Simulator::new(root.join("simulator"));
    let graph = execute("scatter_tags", &mut driver, &mut simulator)
        .into_result()
        .expect("run succeeds");
    assert_eq!(graph.nodes.len(), 2, "one container task per input file");
}

#[test]
fn refuses_invalid_container() {
    let folder = tempfile::tempdir().expect("a folder");
    let root = folder.path();
    let check_err = |def_json: Json, step_yaml: &str, expected: &str| {
        let definition: tool_definition::Definition =
            serde_json::from_value(def_json).expect("valid definition");
        let mut library = ToolLibrary::new();
        library.add(definition, None);
        let mut workflow = composed::parse(step_yaml).expect("valid yaml");
        workflow.resolve(&mut library, None).expect("resolves");
        let error = lower(&workflow, &library, (root, &root.join("generated")))
            .expect_err("must refuse")
            .to_string();
        assert!(
            error.contains(expected),
            "expected `{expected}` in `{error}`"
        );
    };
    let plain_yaml = "uwe_version: \"1\"\nname: t\ninputs:\n  f: {type: file}\nsteps:\n  s:\n    tool: t\n    in: {f: f}\n";

    // Container tool without command.
    check_err(
        json!({
            "id": "t", "version": "1", "title": "T",
            "source": {"kind": "container", "address": "oci://x", "revision": "1"},
            "image": {"name": "debian:stable-slim"},
            "inputs": [{"name": "f", "kind": "file"}],
            "outputs": [{"name": "o", "kind": "file"}]
        }),
        plain_yaml,
        "has no command",
    );
    // Container tool without image.
    check_err(
        json!({
            "id": "t", "version": "1", "title": "T",
            "source": {"kind": "container", "address": "oci://x", "revision": "1"},
            "command": {"base": ["cat"]},
            "inputs": [{"name": "f", "kind": "file", "binding": {"position": 1}}],
            "outputs": [{"name": "o", "kind": "file", "capture": "stdout"}]
        }),
        plain_yaml,
        "names no image",
    );
    // Conflicting digest.
    let d1 = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    let d2 = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
    check_err(
        json!({
            "id": "t", "version": "1", "title": "T",
            "source": {"kind": "container", "address": "oci://x", "revision": "1"},
            "image": {"name": format!("debian@{d1}"), "digest": d2},
            "command": {"base": ["cat"]},
            "inputs": [{"name": "f", "kind": "file", "binding": {"position": 1}}],
            "outputs": [{"name": "o", "kind": "file", "capture": "stdout"}]
        }),
        plain_yaml,
        "conflicts with digest",
    );
    // Unbound supplied parameter (no silent drop).
    check_err(
        json!({
            "id": "t", "version": "1", "title": "T",
            "source": {"kind": "container", "address": "oci://x", "revision": "1"},
            "image": {"name": "debian:stable-slim"},
            "command": {"base": ["cat"]},
            "inputs": [{"name": "f", "kind": "file", "binding": {"position": 1}}],
            "parameters": {"type": "object", "properties": {"threads": {"type": "integer"}}},
            "outputs": [{"name": "o", "kind": "file", "capture": "stdout"}]
        }),
        "uwe_version: \"1\"\nname: t\ninputs:\n  f: {type: file}\nsteps:\n  s:\n    tool: t\n    in: {f: f}\n    parameters: {threads: 4}\n",
        "no command line binding",
    );
    // Unknown input in command.arguments.
    check_err(
        json!({
            "id": "t", "version": "1", "title": "T",
            "source": {"kind": "container", "address": "oci://x", "revision": "1"},
            "image": {"name": "debian:stable-slim"},
            "command": {"base": ["cat"], "arguments": [{"input": "missing"}]},
            "inputs": [{"name": "f", "kind": "file"}],
            "outputs": [{"name": "o", "kind": "file", "capture": "stdout"}]
        }),
        plain_yaml,
        "unknown input or parameter missing",
    );
    // Output glob escaping working directory.
    check_err(
        json!({
            "id": "t", "version": "1", "title": "T",
            "source": {"kind": "container", "address": "oci://x", "revision": "1"},
            "image": {"name": "debian:stable-slim"},
            "command": {"base": ["cat"]},
            "inputs": [{"name": "f", "kind": "file", "binding": {"position": 1}}],
            "outputs": [{"name": "o", "kind": "file", "capture": {"glob": "../escape.txt"}}]
        }),
        plain_yaml,
        "stay inside the working folder",
    );
    // Missing output capture.
    check_err(
        json!({
            "id": "t", "version": "1", "title": "T",
            "source": {"kind": "container", "address": "oci://x", "revision": "1"},
            "image": {"name": "debian:stable-slim"},
            "command": {"base": ["cat"]},
            "inputs": [{"name": "f", "kind": "file", "binding": {"position": 1}}],
            "outputs": [{"name": "o", "kind": "file"}]
        }),
        plain_yaml,
        "has no capture",
    );
    // Value output on container tool.
    check_err(
        json!({
            "id": "t", "version": "1", "title": "T",
            "source": {"kind": "container", "address": "oci://x", "revision": "1"},
            "image": {"name": "debian:stable-slim"},
            "command": {"base": ["cat"]},
            "inputs": [{"name": "f", "kind": "file", "binding": {"position": 1}}],
            "outputs": [{"name": "o", "kind": {"value": "string"}, "capture": "stdout"}]
        }),
        plain_yaml,
        "must be a file or directory",
    );
    // Brace-expanded glob escaping working directory, newline glob, and colliding streams.
    for bad in ["{a,/etc/passwd}", "{a,../secret}", "a\n/etc/passwd"] {
        check_err(
            json!({
                "id": "t", "version": "1", "title": "T",
                "source": {"kind": "container", "address": "oci://x", "revision": "1"},
                "image": {"name": "debian:stable-slim"},
                "command": {"base": ["cat"]},
                "inputs": [{"name": "f", "kind": "file", "binding": {"position": 1}}],
                "outputs": [{"name": "o", "kind": "file", "capture": {"glob": bad}}]
            }),
            plain_yaml,
            "stay inside the working folder",
        );
    }
    check_err(
        json!({
            "id": "t", "version": "1", "title": "T",
            "source": {"kind": "container", "address": "oci://x", "revision": "1"},
            "image": {"name": "debian:stable-slim"},
            "command": {"base": ["cat"], "stdout": "same.log", "stderr": "same.log"},
            "inputs": [{"name": "f", "kind": "file", "binding": {"position": 1}}],
            "outputs": [{"name": "o", "kind": "file", "capture": "stdout"}]
        }),
        plain_yaml,
        "same file",
    );
    // Empty command cannot receive extra_args, and NUL bytes / bad image / duplicate input fail.
    check_err(
        json!({
            "id": "t", "version": "1", "title": "T",
            "source": {"kind": "container", "address": "oci://x", "revision": "1"},
            "image": {"name": "debian:stable-slim"},
            "command": {},
            "inputs": [{"name": "f", "kind": "file"}],
            "outputs": [{"name": "o", "kind": "file", "capture": "stdout"}]
        }),
        "uwe_version: \"1\"\nname: t\ninputs:\n  f: {type: file}\nsteps:\n  s:\n    tool: t\n    in: {f: f}\n    extra_args: [sh]\n",
        "extra_args",
    );
    check_err(
        json!({
            "id": "t", "version": "1", "title": "T",
            "source": {"kind": "container", "address": "oci://x", "revision": "1"},
            "image": {"name": "https://example.org/debian:1"},
            "command": {"base": ["cat"]},
            "inputs": [{"name": "f", "kind": "file", "binding": {"position": 1}}],
            "outputs": [{"name": "o", "kind": "file", "capture": "stdout"}]
        }),
        plain_yaml,
        "invalid container image",
    );
    check_err(
        json!({
            "id": "t", "version": "1", "title": "T",
            "source": {"kind": "container", "address": "oci://x", "revision": "1"},
            "image": {"name": "registry.example/Team/tool:1"},
            "command": {"base": ["cat"]},
            "inputs": [{"name": "f", "kind": "file", "binding": {"position": 1}}],
            "outputs": [{"name": "o", "kind": "file", "capture": "stdout"}]
        }),
        plain_yaml,
        "invalid container image",
    );
    check_err(
        json!({
            "id": "t", "version": "1", "title": "T",
            "source": {"kind": "container", "address": "oci://x", "revision": "1"},
            "image": {"name": "debian:stable-slim"},
            "command": {"base": ["cat\0x"]},
            "inputs": [{"name": "f", "kind": "file", "binding": {"position": 1}}],
            "outputs": [{"name": "o", "kind": "file", "capture": "stdout"}]
        }),
        plain_yaml,
        "NUL bytes",
    );
    check_err(
        json!({
            "id": "t", "version": "1", "title": "T",
            "source": {"kind": "container", "address": "oci://x", "revision": "1"},
            "image": {"name": "debian:stable-slim"},
            "command": {"base": ["cat"]},
            "inputs": [
                {"name": "f", "kind": "file", "binding": {"position": 1}},
                {"name": "f", "kind": "file", "binding": {"position": 2}}
            ],
            "outputs": [{"name": "o", "kind": "file", "capture": "stdout"}]
        }),
        plain_yaml,
        "duplicate input port",
    );
}

#[test]
fn verifies_container_semantics() {
    let folder = tempfile::tempdir().expect("a folder");
    let root = folder.path();
    let tool_dir = root.join("catalog");
    std::fs::create_dir_all(&tool_dir).expect("makes tool dir");
    std::fs::write(tool_dir.join("ref.txt"), "ref\n").expect("writes tool default");
    let definition: tool_definition::Definition = serde_json::from_value(json!({
        "id": "align",
        "version": "1.0",
        "title": "Align",
        "source": {"kind": "container", "address": "oci://align", "revision": "1.0"},
        "image": {"name": "registry:5000/org/align:1.0"},
        "command": {
            "base": ["align"],
            "bindings": {"threads": {"prefix": "-t", "position": 1}}
        },
        "inputs": [
            {
                "name": "reads",
                "kind": "file",
                "cardinality": "list",
                "formats": ["format_2330"],
                "binding": {"prefix": "-i", "position": 2}
            },
            {
                "name": "reference",
                "kind": "file",
                "required": false,
                "default": {"class": "File", "location": "ref.txt"},
                "binding": {"prefix": "-r", "position": 3}
            }
        ],
        "parameters": {
            "type": "object",
            "properties": {"threads": {"type": "integer", "minimum": 1}},
            "required": ["threads"]
        },
        "outputs": [
            {
                "name": "aligned",
                "kind": "file",
                "format": {"follows": "reads"},
                "capture": "stdout"
            },
            {
                "name": "copy",
                "kind": "file",
                "capture": "stdout"
            },
            {
                "name": "maybe",
                "kind": "file",
                "optional": true,
                "capture": {"glob": "missing.txt"}
            }
        ]
    }))
    .expect("definition");
    let yaml = r#"
uwe_version: "1"
name: align_run
inputs:
  read:
    type: file
    format: format_2330
  ref_file:
    type: file
    required: false
  threads:
    type: integer
steps:
  run:
    tool: align
    version: "1.0"
    in:
      reads: read
      reference: ref_file
      threads: threads
outputs:
  aligned: run/aligned
  copy: run/copy
  maybe: run/maybe
"#;
    let mut library = ToolLibrary::new();
    library.add(definition, Some(tool_dir.join("align.tool.json")));
    let mut workflow = composed::parse(yaml).expect("parses");
    workflow.resolve(&mut library, None).expect("resolves");
    let lowered = lower(&workflow, &library, (root, &root.join("generated"))).expect("lowers");
    wir::verify(&lowered.document).expect("verifies");
    let op = &lowered.document.graphs[0].ops[0];
    let wir::Kind::Task(task) = &op.kind else {
        panic!("expected Kind::Task");
    };
    assert!(task.replaces_entrypoint, "container replaces entrypoint");
    assert!(task.parameter_schema.is_some(), "carries parameter schema");
    assert_eq!(
        task.stdout,
        Some(wir::FileName::Text("aligned.stdout".into()))
    );
    assert!(
        task.captures.iter().all(|capture| !capture.optional),
        "optional outputs yield null instead of empty channel"
    );
    // Relative file default resolves against the tool definition directory.
    let reference = op
        .inputs
        .iter()
        .find(|port| port.name == "reference")
        .expect("reference port");
    let expected_ref = std::path::absolute(tool_dir.join("ref.txt")).expect("abs");
    assert_eq!(
        reference
            .default
            .as_ref()
            .and_then(|value| value["location"].as_str()),
        Some(expected_ref.to_string_lossy().as_ref())
    );
    // Followed EDAM format propagates onto the output File port.
    let aligned = op
        .outputs
        .iter()
        .find(|port| port.name == "aligned")
        .expect("aligned output");
    assert_eq!(
        aligned.r#type,
        wir::Type::File(wir::FileType {
            format: Some("http://edamontology.org/format_2330".into()),
            secondary_files: Vec::new(),
        })
    );
    // Dynamic parameter schema passes for threads=4 and fails before dispatch for threads=0.
    std::fs::write(root.join("r.txt"), "reads\n").expect("writes input");
    std::fs::write(
        root.join("align.wir.json"),
        serde_json::to_string_pretty(&lowered.document).expect("json"),
    )
    .expect("writes wir");
    for (threads, expect_ok) in [(4, true), (0, false)] {
        let inputs_path = root.join(format!("inputs-{threads}.json"));
        std::fs::write(
            &inputs_path,
            json!({
                "read": {"class": "File", "location": "r.txt", "format": "http://edamontology.org/format_2330"},
                "threads": threads
            })
            .to_string(),
        )
        .expect("writes inputs");
        let launch = Launch {
            target: root.join("align.wir.json"),
            inputs: Some(inputs_path),
            scratch: root.join(format!("scratch-{threads}")),
            output_dir: Some(root.join(format!("out-{threads}"))),
            simulated: true,
            ..Launch::default()
        };
        let mut driver = WirDriver::new(
            &launch,
            Settings {
                print: false,
                ..Settings::default()
            },
        )
        .expect("driver");
        let mut simulator = Simulator::new(root.join(format!("sim-{threads}")));
        let outcome = execute("align_run", &mut driver, &mut simulator).into_result();
        assert_eq!(outcome.is_ok(), expect_ok, "threads={threads}: {outcome:?}");
    }
}

#[test]
fn checks_cwl_commands() {
    let folder = tempfile::tempdir().expect("a folder");
    let static_path = folder.path().join("static.cwl");
    std::fs::write(
        &static_path,
        "cwlVersion: v1.2\nclass: CommandLineTool\nbaseCommand: [echo]\n\
         arguments:\n  - position: 1\n    prefix: -n\n    valueFrom: hello\n\
         inputs:\n  item:\n    type: string\n    inputBinding:\n      position: 2\n\
         outputs:\n  out:\n    type: stdout\nstdout: out.txt\n",
    )
    .expect("writes static cwl");
    let defs = uwe::tools::extract(&static_path).expect("extracts static");
    let command = defs[0].command.as_ref().expect("faithful command");
    assert_eq!(command.base, ["echo"]);
    assert_eq!(
        command.arguments,
        vec![
            tool_definition::CommandPart::Text("-n".into()),
            tool_definition::CommandPart::Text("hello".into()),
            tool_definition::CommandPart::Input {
                input: "item".into(),
                prefix: None,
                separate: None,
                separator: None,
            },
        ]
    );

    let dynamic_path = folder.path().join("dynamic.cwl");
    std::fs::write(
        &dynamic_path,
        "cwlVersion: v1.2\nclass: CommandLineTool\nbaseCommand: [echo]\n\
         inputs:\n  item:\n    type: string\n    inputBinding:\n      valueFrom: $(self)\n\
         outputs:\n  out:\n    type: File\n    outputBinding:\n      glob: a.txt\n      outputEval: $(self)\n",
    )
    .expect("writes dynamic cwl");
    let defs = uwe::tools::extract(&dynamic_path).expect("extracts dynamic");
    assert!(defs[0].command.is_none(), "omits dynamic CWL command");
    assert!(
        defs[0].outputs[0].capture.is_none(),
        "omits outputEval capture"
    );

    // Equal-position inputs break ties lexicographically by name, and `type: stdin` omits command.
    let tied_path = folder.path().join("tied.cwl");
    std::fs::write(
        &tied_path,
        "cwlVersion: v1.2\nclass: CommandLineTool\nbaseCommand: [echo]\n\
         arguments: [\"-n\"]\n\
         inputs:\n  zeta:\n    type: string\n    inputBinding:\n      position: 1\n  \
         alpha:\n    type: string\n    inputBinding:\n      position: 1\n\
         outputs:\n  out:\n    type: stdout\n",
    )
    .expect("writes tied cwl");
    let tied = uwe::tools::extract(&tied_path).expect("extracts tied");
    let command = tied[0].command.as_ref().expect("command");
    assert_eq!(
        command.arguments,
        vec![
            tool_definition::CommandPart::Text("-n".into()),
            tool_definition::CommandPart::Input {
                input: "alpha".into(),
                prefix: None,
                separate: None,
                separator: None,
            },
            tool_definition::CommandPart::Input {
                input: "zeta".into(),
                prefix: None,
                separate: None,
                separator: None,
            },
        ]
    );
    let stdin_path = folder.path().join("stdin.cwl");
    std::fs::write(
        &stdin_path,
        "cwlVersion: v1.2\nclass: CommandLineTool\nbaseCommand: [cat]\n\
         inputs:\n  data:\n    type: stdin\n\
         outputs:\n  out:\n    type: stdout\n",
    )
    .expect("writes stdin cwl");
    let stdin_defs = uwe::tools::extract(&stdin_path).expect("extracts stdin");
    assert!(stdin_defs[0].command.is_none(), "omits type: stdin command");

    // Equal-position inputs without `arguments` still emit name-sorted command.arguments.
    let input_only = folder.path().join("input_only.cwl");
    std::fs::write(
        &input_only,
        "cwlVersion: v1.2\nclass: CommandLineTool\nbaseCommand: [tool]\n\
         inputs:\n  zeta:\n    type: File\n    inputBinding:\n      position: 1\n  \
         alpha:\n    type: string\n    inputBinding:\n      position: 1\n\
         outputs:\n  out:\n    type: stdout\n",
    )
    .expect("writes input_only cwl");
    let extracted = uwe::tools::extract(&input_only).expect("extracts input_only");
    let command = extracted[0].command.as_ref().expect("command");
    assert_eq!(
        command.arguments,
        vec![
            tool_definition::CommandPart::Input {
                input: "alpha".into(),
                prefix: None,
                separate: None,
                separator: None,
            },
            tool_definition::CommandPart::Input {
                input: "zeta".into(),
                prefix: None,
                separate: None,
                separator: None,
            },
        ]
    );
}

#[test]
fn checks_dynamic_conditions() {
    let folder = tempfile::tempdir().expect("a folder");
    let root = folder.path();
    let definition: tool_definition::Definition = serde_json::from_value(json!({
        "id": "cond",
        "version": "1",
        "title": "Conditional",
        "source": {"kind": "container", "address": "oci://cond", "revision": "1"},
        "image": {"name": "debian:stable-slim"},
        "command": {
            "base": ["run"],
            "bindings": {
                "mode": {"prefix": "--mode", "position": 1},
                "fragment": {"prefix": "--frag", "position": 2}
            }
        },
        "inputs": [{
            "name": "meta",
            "kind": {"value": "object"},
            "required": true,
            "binding": {"prefix": "--meta", "position": 3}
        }],
        "parameters": {
            "type": "object",
            "properties": {
                "mode": {"type": "string", "enum": ["single", "paired"]},
                "fragment": {"type": "integer", "minimum": 1},
                "seed": {"type": ["integer", "null"]}
            },
            "required": ["mode", "seed"],
            "if": {"properties": {"mode": {"const": "single"}}},
            "then": {"required": ["fragment"]}
        },
        "outputs": [{"name": "out", "kind": "file", "capture": "stdout"}]
    }))
    .expect("definition");
    let yaml = r#"
uwe_version: "1"
name: cond_run
inputs:
  mode: {type: string}
  meta: {type: object}
steps:
  run:
    tool: cond
    version: "1"
    in:
      mode: mode
      meta: meta
    parameters:
      seed: null
outputs:
  out: run/out
"#;
    let mut library = ToolLibrary::new();
    library.add(definition, None);
    let mut workflow = composed::parse(yaml).expect("parses");
    workflow.resolve(&mut library, None).expect("resolves");
    let lowered = lower(&workflow, &library, (root, &root.join("generated"))).expect("lowers");
    wir::verify(&lowered.document).expect("verifies");
    std::fs::write(
        root.join("cond.wir.json"),
        serde_json::to_string_pretty(&lowered.document).expect("json"),
    )
    .expect("writes wir");
    let cases = [
        (
            "paired-ok",
            json!({"mode": "paired", "meta": {"a": 1}}),
            true,
        ),
        (
            "single-missing-frag",
            json!({"mode": "single", "meta": {"a": 1}}),
            false,
        ),
        ("scalar-meta", json!({"mode": "paired", "meta": 42}), false),
        ("missing-meta", json!({"mode": "paired"}), false),
    ];
    for (label, inputs, expect_ok) in cases {
        let inputs_path = root.join(format!("{label}.json"));
        std::fs::write(&inputs_path, inputs.to_string()).expect("writes inputs");
        let launch = Launch {
            target: root.join("cond.wir.json"),
            inputs: Some(inputs_path),
            scratch: root.join(format!("scratch-{label}")),
            output_dir: Some(root.join(format!("out-{label}"))),
            simulated: true,
            ..Launch::default()
        };
        let mut driver = match WirDriver::new(
            &launch,
            Settings {
                print: false,
                ..Settings::default()
            },
        ) {
            Ok(driver) => driver,
            Err(error) => {
                assert!(!expect_ok, "{label}: unexpected init error {error}");
                continue;
            }
        };
        let mut simulator = Simulator::new(root.join(format!("sim-{label}")));
        let result = execute("cond_run", &mut driver, &mut simulator).into_result();
        assert_eq!(result.is_ok(), expect_ok, "{label}: {result:?}");
    }
}

#[test]
fn tracks_parameter_presence() {
    let folder = tempfile::tempdir().expect("a folder");
    let root = folder.path();
    let definition: tool_definition::Definition = serde_json::from_value(json!({
        "id": "pres",
        "version": "1",
        "title": "Presence",
        "source": {"kind": "container", "address": "oci://pres", "revision": "1"},
        "image": {"name": "[::1]:5000/team/tool:1"},
        "command": {
            "base": ["run"],
            "bindings": {
                "seed": {"prefix": "--seed", "position": 1},
                "choice": {"prefix": "--choice", "position": 2}
            }
        },
        "inputs": [{
            "name": "item",
            "kind": "file",
            "required": true,
            "binding": {"position": 3}
        }],
        "parameters": {
            "$defs": {"maybe_int": {"type": ["integer", "null"]}},
            "type": "object",
            "properties": {
                "seed": {"$ref": "#/$defs/maybe_int"},
                "choice": {"type": ["integer", "string", "null"]}
            },
            "required": ["seed"]
        },
        "outputs": [{"name": "out", "kind": "file", "capture": {"glob": "{a,{b,c}}.txt"}}]
    }))
    .expect("definition");
    let yaml = r#"
uwe_version: "1"
name: pres_run
inputs:
  items: {type: file, list: true}
  seed: {type: integer, required: false}
  choice: {type: [integer, string], required: false}
steps:
  run:
    tool: pres
    version: "1"
    in:
      item: items
      seed: seed
      choice: choice
outputs:
  out: run/out
"#;
    let mut library = ToolLibrary::new();
    library.add(definition.clone(), None);
    let mut workflow = composed::parse(yaml).expect("parses");
    workflow.resolve(&mut library, None).expect("resolves");
    let lowered = lower(&workflow, &library, (root, &root.join("generated"))).expect("lowers");
    wir::verify(&lowered.document).expect("verifies");
    std::fs::write(
        root.join("pres.wir.json"),
        serde_json::to_string_pretty(&lowered.document).expect("json"),
    )
    .expect("writes wir");
    let sample = root.join("sample.txt");
    std::fs::write(&sample, "hello\n").expect("writes sample");
    let files = json!([{"class": "File", "location": sample.to_string_lossy()}]);
    let cases = [
        (
            "explicit-null-string",
            json!({"items": files, "seed": null, "choice": "fast"}),
            true,
        ),
        (
            "explicit-int-int",
            json!({"items": files, "seed": 7, "choice": 3}),
            true,
        ),
        ("omitted-required-nullable", json!({"items": files}), false),
        (
            "wrong-union-type",
            json!({"items": files, "seed": 1, "choice": true}),
            false,
        ),
    ];
    for (label, inputs, expect_ok) in cases {
        let inputs_path = root.join(format!("{label}.json"));
        std::fs::write(&inputs_path, inputs.to_string()).expect("writes inputs");
        let launch = Launch {
            target: root.join("pres.wir.json"),
            inputs: Some(inputs_path),
            scratch: root.join(format!("scratch-{label}")),
            output_dir: Some(root.join(format!("out-{label}"))),
            simulated: true,
            ..Launch::default()
        };
        let mut driver = match WirDriver::new(
            &launch,
            Settings {
                print: false,
                ..Settings::default()
            },
        ) {
            Ok(driver) => driver,
            Err(error) => {
                assert!(!expect_ok, "{label}: unexpected init error {error}");
                continue;
            }
        };
        let mut simulator = Simulator::new(root.join(format!("sim-{label}")));
        let result = execute("pres_run", &mut driver, &mut simulator).into_result();
        assert_eq!(result.is_ok(), expect_ok, "{label}: {result:?}");
    }

    // Malformed parameter schema and malformed registry authorities fail lowering.
    for (label, image, schema) in [
        ("bad-schema", "debian:stable-slim", json!({"type": "bogus"})),
        (
            "bad-registry-colons",
            "registry:bad:5000/team/tool:1",
            Json::Null,
        ),
        (
            "bad-registry-plus",
            "registry:+5000/team/tool:1",
            Json::Null,
        ),
        (
            "bad-registry-ipv6",
            "[not-ipv6]:5000/team/tool:1",
            Json::Null,
        ),
    ] {
        let mut bad = definition.clone();
        bad.id = label.into();
        bad.image = Some(tool_definition::Image {
            name: image.into(),
            digest: None,
        });
        bad.parameters = schema;
        let bad_yaml = format!(
            "uwe_version: \"1\"\nname: bad\ninputs:\n  item: {{type: file}}\n\
             steps:\n  run:\n    tool: {label}\n    version: \"1\"\n    in:\n      item: item\n\
             outputs:\n  out: run/out\n"
        );
        let mut bad_lib = ToolLibrary::new();
        bad_lib.add(bad, None);
        let mut bad_wf = composed::parse(&bad_yaml).expect("parses bad");
        bad_wf.resolve(&mut bad_lib, None).expect("resolves bad");
        assert!(
            lower(&bad_wf, &bad_lib, (root, &root.join("generated"))).is_err(),
            "{label} must fail lowering"
        );
    }

    // CWL record output feeds a container required object input cleanly.
    let producer_cwl = root.join("producer.cwl");
    std::fs::write(&producer_cwl, "cwlVersion: v1.2\nclass: CommandLineTool\n").expect("cwl");
    let producer: tool_definition::Definition = serde_json::from_value(json!({
        "id": "make_rec",
        "version": "1",
        "title": "Producer",
        "source": {"kind": "cwl", "address": "producer.cwl", "revision": "1"},
        "outputs": [{
            "name": "meta",
            "kind": {"value": "object"},
            "schema": {
                "type": "object",
                "properties": {"sample": {"type": "string"}},
                "required": ["sample"]
            }
        }]
    }))
    .expect("producer");
    let consumer: tool_definition::Definition = serde_json::from_value(json!({
        "id": "use_obj",
        "version": "1",
        "title": "Consumer",
        "source": {"kind": "container", "address": "oci://use", "revision": "1"},
        "image": {"name": "debian:stable-slim"},
        "command": {"base": ["echo"]},
        "inputs": [{
            "name": "meta",
            "kind": {"value": "object"},
            "required": true,
            "binding": {"prefix": "--meta", "position": 1}
        }],
        "outputs": [{"name": "out", "kind": "file", "capture": "stdout"}]
    }))
    .expect("consumer");
    let rec_yaml = r#"
uwe_version: "1"
name: rec_pipe
steps:
  make:
    tool: make_rec
    version: "1"
  use:
    tool: use_obj
    version: "1"
    in:
      meta: make/meta
outputs:
  out: use/out
"#;
    let mut rec_lib = ToolLibrary::new();
    rec_lib.add(producer, Some(producer_cwl));
    rec_lib.add(consumer, None);
    let mut rec_wf = composed::parse(rec_yaml).expect("parses rec");
    rec_wf.resolve(&mut rec_lib, None).expect("resolves rec");
    let rec_lowered =
        lower(&rec_wf, &rec_lib, (root, &root.join("generated"))).expect("lowers record->object");
    wir::verify(&rec_lowered.document).expect("verifies record->object");
}

#[test]
fn guards_null_staging() {
    let folder = tempfile::tempdir().expect("a folder");
    let root = folder.path();
    let definition: tool_definition::Definition = serde_json::from_value(json!({
        "id": "guard",
        "version": "1",
        "title": "Guard",
        "source": {"kind": "container", "address": "oci://guard", "revision": "1"},
        "image": {"name": "debian:stable-slim"},
        "command": {
            "base": ["run"],
            "bindings": {
                "threads": {"prefix": "-t", "position": 1},
                "seed": {"prefix": "-s", "position": 2},
                "choice": {"prefix": "-c", "position": 3},
                "cfg": {"prefix": "--cfg", "position": 4},
                "dyn_cfg": {"prefix": "--dyn", "position": 5},
                "mix": {"prefix": "--mix", "position": 6},
                "marker": {"prefix": "--mark", "position": 7}
            }
        },
        "parameters": {
            "type": "object",
            "properties": {
                "threads": {"type": "integer", "default": 4},
                "seed": {"type": ["integer", "null"], "default": 9},
                "choice": {"type": ["integer", "string", "null"], "default": 9},
                "cfg": {"type": "object"},
                "dyn_cfg": {"type": "object"},
                "mix": {"type": "array", "default": [1, "auto"]},
                "marker": {"type": ["string", "null"]}
            },
            "required": ["threads"]
        },
        "outputs": [{"name": "out", "kind": "file", "capture": "stdout"}]
    }))
    .expect("definition");
    let yaml = r#"
uwe_version: "1"
name: guard_run
inputs:
  threads: {type: integer, required: false}
  seed: {type: [integer, "null"], required: false}
  choice: {type: [integer, string, "null"], default: null}
  dyn_cfg: {type: object, required: false}
  marker: {type: "null", required: false}
steps:
  run:
    tool: guard
    version: "1"
    in:
      threads: threads
      seed: seed
      choice: choice
      dyn_cfg: dyn_cfg
      marker: marker
    parameters:
      cfg:
        class: File
        location: /etc/passwd
      mix: [1, "auto"]
outputs:
  out: run/out
"#;
    let mut library = ToolLibrary::new();
    library.add(definition.clone(), None);
    let mut workflow = composed::parse(yaml).expect("parses");
    workflow.resolve(&mut library, None).expect("resolves");
    let lowered = lower(&workflow, &library, (root, &root.join("generated"))).expect("lowers");
    wir::verify(&lowered.document).expect("verifies heterogeneous array and null default");
    std::fs::write(
        root.join("guard.wir.json"),
        serde_json::to_string_pretty(&lowered.document).expect("json"),
    )
    .expect("writes wir");

    let run_case = |label: &str, inputs: Json, secrets: wir_runtime::SecretInputs| {
        let inputs_path = root.join(format!("{label}.json"));
        std::fs::write(&inputs_path, inputs.to_string()).expect("writes inputs");
        let launch = Launch {
            target: root.join("guard.wir.json"),
            inputs: Some(inputs_path),
            scratch: root.join(format!("scratch-{label}")),
            output_dir: Some(root.join(format!("out-{label}"))),
            simulated: true,
            ..Launch::default()
        };
        let mut driver = WirDriver::new(
            &launch,
            Settings {
                print: false,
                secret_inputs: secrets,
                ..Settings::default()
            },
        )
        .expect("driver");
        let preflight = driver
            .inputs()
            .expect("preflight reads")
            .expect("has inputs");
        let validation = input_schema::validate(&preflight, true);
        let preflight_errors: Vec<_> = validation
            .diagnostics
            .iter()
            .filter(|d| d.severity == input_schema::Severity::Error)
            .collect();
        if !preflight_errors.is_empty() {
            return Err(format!("preflight: {preflight_errors:?}"));
        }
        driver
            .use_inputs(validation.values)
            .map_err(|error| error.to_string())?;
        let mut simulator = Simulator::new(root.join(format!("sim-{label}")));
        execute("guard_run", &mut driver, &mut simulator)
            .into_result()
            .map_err(|error| format!("{error:?}"))
    };

    // Omitting threads & seed applies schema defaults; choice's workflow `default: null` survives
    // WIR round-trip and suppresses `-c 9`; file-shaped dyn_cfg passes CLI preflight unmodified.
    let file_like = json!({"class": "File", "location": "/etc/passwd"});
    let omitted = run_case(
        "omitted",
        json!({"marker": null, "dyn_cfg": file_like}),
        wir_runtime::SecretInputs::default(),
    )
    .expect("omitted + file-shaped dyn_cfg succeeds");
    let task = &omitted.nodes[0].task;
    let line = task.command.join(" ");
    assert!(
        task.inputs.is_empty(),
        "JSON object parameter must not stage files: {:?}",
        task.inputs
    );
    assert!(
        line.contains("run -t 4 -s 9") && !line.contains("-c 9"),
        "defaults apply on omission while workflow default:null suppresses -c 9: {line}"
    );
    assert!(
        line.contains("--dyn '{\"class\":\"File\",\"location\":\"/etc/passwd\"}'")
            && !line.contains("\"size\""),
        "cfg and dyn_cfg stay unmodified JSON data without host size probe: {line}"
    );

    // File-shaped secret object parameter does not get host-probed `size`.
    let mut secret_map = serde_json::Map::new();
    secret_map.insert("dyn_cfg".into(), file_like);
    let secret_run = run_case(
        "secret-cfg",
        json!({"marker": null}),
        wir_runtime::SecretInputs(secret_map),
    )
    .expect("secret file-shaped object succeeds");
    let secret_line = secret_run.nodes[0].task.command.join(" ");
    assert!(
        secret_line.contains("--dyn '{\"class\":\"File\",\"location\":\"/etc/passwd\"}'")
            && !secret_line.contains("\"size\""),
        "secret object parameter must not probe host metadata: {secret_line}"
    );

    // Explicit `null` for non-nullable defaulted `threads` fails instead of becoming `4`.
    assert!(
        run_case(
            "null-threads",
            json!({"threads": null, "marker": null}),
            wir_runtime::SecretInputs::default(),
        )
        .is_err(),
        "explicit null must not be overwritten by default"
    );

    // Explicit `null` for nullable defaulted `seed` passes and suppresses `-s 9`.
    let explicit_null = run_case(
        "null-seed",
        json!({"seed": null, "marker": null}),
        wir_runtime::SecretInputs::default(),
    )
    .expect("explicit null on nullable defaulted parameter passes");
    let line = explicit_null.nodes[0].task.command.join(" ");
    assert!(
        !line.contains(" -s "),
        "explicit null must suppress default seed flag: {line}"
    );
    assert!(
        line.contains("run -t 4"),
        "omitted threads still uses default: {line}"
    );

    // String for workflow `type: "null"` fails entry validation even when tool allows string|null.
    assert!(
        run_case(
            "bad-marker",
            json!({"marker": "nope"}),
            wir_runtime::SecretInputs::default(),
        )
        .is_err(),
        "string must fail workflow type: null even when tool allows string|null"
    );

    // Static YAML integer above i64::MAX fails via normal `.uwe.yaml` parsing instead of rounding.
    let overflow_yaml = "\
uwe_version: \"1\"
name: big_int
steps:
  run:
    tool: guard
    version: \"1\"
    parameters:
      threads: 9223372036854775809
outputs:
  out: run/out
";
    let mut big_wf = composed::parse(overflow_yaml).expect("parses yaml with exact u64");
    big_wf.resolve(&mut library, None).expect("resolves");
    let overflow = lower(&big_wf, &library, (root, &root.join("generated")));
    assert!(
        overflow.is_err(),
        "YAML integer above i64::MAX must fail lowering: {overflow:?}"
    );
    let neg_overflow = "\
uwe_version: \"1\"
name: neg_int
steps:
  run:
    tool: guard
    version: \"1\"
    parameters:
      threads: -9223372036854775809
outputs:
  out: run/out
";
    assert!(
        composed::parse(neg_overflow).is_err(),
        "negative integer below i64::MIN must fail YAML parsing"
    );

    // Map<String, File> keeps relative path normalization (`path` -> `location`).
    let map_doc = json!({
        "wir_version": "0.1",
        "entry": "main",
        "graphs": [{
            "name": "main",
            "inputs": [{"name": "files", "type": {"map": {"key": "string", "value": {"file": {}}}}}],
            "outputs": [],
            "ops": [{
                "path": "echo",
                "kind": {"task": {"command": ["echo", {"input": "files"}]}},
                "inputs": [{"name": "files", "type": {"map": {"key": "string", "value": {"file": {}}}}}],
                "outputs": []
            }],
            "edges": [{"from": {"port": "files"}, "to": {"op": "echo", "port": "files"}}]
        }]
    });
    let map_wir = root.join("map.wir.json");
    std::fs::write(&map_wir, map_doc.to_string()).expect("writes map wir");
    std::fs::write(root.join("a.txt"), "hi").expect("writes a.txt");
    let map_in = root.join("map.in.json");
    std::fs::write(&map_in, json!({"files": {"one": "a.txt"}}).to_string()).expect("writes in");
    let map_launch = Launch {
        target: map_wir,
        inputs: Some(map_in),
        scratch: root.join("scratch-map"),
        output_dir: Some(root.join("out-map")),
        simulated: true,
        ..Launch::default()
    };
    let mut map_driver = WirDriver::new(
        &map_launch,
        Settings {
            print: false,
            ..Settings::default()
        },
    )
    .expect("map driver");
    let mut map_sim = Simulator::new(root.join("sim-map"));
    execute("map_run", &mut map_driver, &mut map_sim)
        .into_result()
        .expect("Map<String, File> relative path normalizes and runs");
}

#[test]
fn preserves_object_defaults() {
    use uwe::tools::composed;
    use uwe::tools::lowering::lower;
    use wir_runtime::{Settings, WirDriver};
    use workflow_graph::{Driver, Launch, Simulator, execute};

    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let tools_dir = root.join("tools");
    std::fs::create_dir_all(&tools_dir).expect("tools dir");
    std::fs::write(tools_dir.join("ref.txt"), "ref").expect("writes ref");
    let definition: tool_definition::Definition = serde_json::from_value(json!({
        "id": "objdef",
        "version": "1",
        "title": "Object default guard",
        "source": {"kind": "container", "address": "oci://objdef", "revision": "1"},
        "image": {"name": "alpine:3.20"},
        "command": {
            "base": ["run"],
            "bindings": {
                "marker": {"prefix": "--mark", "position": 3},
                "choice": {"prefix": "--choice", "position": 4},
                "opt_null": {"prefix": "--opt", "position": 5}
            }
        },
        "inputs": [
            {
                "name": "cfg",
                "kind": {"value": "object"},
                "required": false,
                "default": {"class": "File", "path": "sample.txt"},
                "binding": {"prefix": "--cfg", "position": 1}
            },
            {
                "name": "ref_file",
                "kind": "file",
                "required": false,
                "default": {"class": "File", "path": "ref.txt"},
                "binding": {"prefix": "--ref", "position": 2}
            }
        ],
        "parameters": {
            "type": "object",
            "properties": {
                "marker": {"type": ["string", "null"]},
                "choice": {"type": ["integer", "null"]},
                "opt_null": {"type": ["string", "null"]}
            }
        },
        "outputs": [{"name": "out", "kind": "file", "capture": "stdout"}]
    }))
    .expect("definition");
    let mut library = ToolLibrary::new();
    library.add(definition, Some(tools_dir.join("objdef.tool.json")));

    // Required null-only and required nullable inputs reject omission at preflight and runtime.
    let workflow_yaml = "\
uwe_version: \"1\"
name: null_req
inputs:
  marker:
    type: \"null\"
    required: true
  choice:
    type: [integer, \"null\"]
    required: true
  opt_null:
    type: \"null\"
steps:
  run:
    tool: objdef
    version: \"1\"
    in:
      marker: marker
      choice: choice
      opt_null: opt_null
outputs:
  out: run/out
";
    let mut wf = composed::parse(workflow_yaml).expect("parses workflow");
    wf.resolve(&mut library, None).expect("resolves");
    let lowered = lower(&wf, &library, (root, &root.join("generated"))).expect("lowers");
    let task_op = lowered
        .document
        .graphs
        .iter()
        .find(|g| g.name == lowered.document.entry)
        .expect("entry")
        .ops
        .iter()
        .find(|o| o.path == "run")
        .expect("run op");
    let cfg_port = task_op
        .inputs
        .iter()
        .find(|p| p.name == "cfg")
        .expect("cfg port");
    assert_eq!(
        cfg_port.default,
        Some(json!({"class": "File", "path": "sample.txt"})),
        "object input default must not rewrite relative path to absolute location"
    );
    let ref_port = task_op
        .inputs
        .iter()
        .find(|p| p.name == "ref_file")
        .expect("ref port");
    assert!(
        ref_port
            .default
            .as_ref()
            .and_then(|v| v.get("location"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|loc| loc.ends_with("ref.txt") && loc.starts_with('/')),
        "file input default still resolves relative to tool dir: {:?}",
        ref_port.default
    );

    let wir_path = root.join("null_req.wir.json");
    let wir_text = serde_json::to_string_pretty(&lowered.document).expect("serializes");
    std::fs::write(&wir_path, wir_text).expect("writes wir");

    let check_case = |label: &str, payload: serde_json::Value| {
        let in_path = root.join(format!("{label}.json"));
        std::fs::write(&in_path, payload.to_string()).expect("writes inputs");
        let launch = Launch {
            target: wir_path.clone(),
            inputs: Some(in_path),
            scratch: root.join(format!("scratch-{label}")),
            output_dir: Some(root.join(format!("out-{label}"))),
            simulated: true,
            ..Launch::default()
        };
        let mut driver = WirDriver::new(
            &launch,
            Settings {
                print: false,
                ..Settings::default()
            },
        )
        .expect("driver");
        let preflight = driver
            .inputs()
            .expect("check_inputs")
            .expect("inputs schema");
        let errors = input_schema::validate_json(&preflight, true)
            .diagnostics
            .into_iter()
            .filter(|d| d.severity == input_schema::Severity::Error)
            .count();
        let mut sim = Simulator::new(root.join(format!("sim-{label}")));
        let runtime = execute(label, &mut driver, &mut sim).into_result();
        (preflight.schema, errors, runtime)
    };

    let (schema, omit_marker_err, omit_marker_run) =
        check_case("omit-marker", json!({"choice": 1}));
    assert_eq!(schema["required"], json!(["marker", "choice"]));
    assert!(
        omit_marker_err > 0,
        "preflight must reject missing required null"
    );
    assert!(
        omit_marker_run.is_err(),
        "runtime must reject missing required null"
    );

    let (_, omit_choice_err, omit_choice_run) = check_case("omit-choice", json!({"marker": null}));
    assert!(
        omit_choice_err > 0,
        "preflight must reject missing required nullable"
    );
    assert!(
        omit_choice_run.is_err(),
        "runtime must reject missing required nullable"
    );

    let (_, ok_err, ok_run) = check_case("valid-nulls", json!({"marker": null, "choice": null}));
    assert_eq!(
        ok_err, 0,
        "explicit nulls pass preflight with opt_null omitted"
    );
    assert!(ok_run.is_ok(), "explicit nulls pass runtime: {ok_run:?}");

    let (_, bad_opt_err, bad_opt_run) = check_case(
        "bad-opt-null",
        json!({"marker": null, "choice": 1, "opt_null": "nope"}),
    );
    assert!(
        bad_opt_err > 0,
        "string must fail optional null-only preflight"
    );
    assert!(
        bad_opt_run.is_err(),
        "string must fail optional null-only runtime"
    );

    // Duplicate step keys differing only in quoting fail parsing instead of overwriting.
    let dup_steps = "\
uwe_version: \"1\"
name: dup_steps
steps:
  align:
    tool: objdef
    version: \"1\"
  \"align\":
    tool: objdef
    version: \"1\"
";
    assert!(
        composed::parse(dup_steps).is_err(),
        "quoted and unquoted duplicate step names must be rejected"
    );

    // Optional null-only parameter stays dynamic in graph check so dependentRequired checks run.
    let dep_tool: tool_definition::Definition = serde_json::from_value(json!({
        "id": "depnull",
        "version": "1",
        "title": "Dependent null guard",
        "source": {"kind": "container", "address": "oci://depnull", "revision": "1"},
        "image": {"name": "alpine:3.20"},
        "command": {
            "base": ["run"],
            "bindings": {
                "marker": {"prefix": "--mark", "position": 1},
                "reason": {"prefix": "--reason", "position": 2}
            }
        },
        "parameters": {
            "type": "object",
            "properties": {
                "marker": {"type": ["string", "null"]},
                "reason": {"type": "string"}
            },
            "dependentRequired": {"marker": ["reason"]}
        },
        "outputs": [{"name": "out", "kind": "file", "capture": "stdout"}]
    }))
    .expect("dep tool");
    library.add(dep_tool, None);
    let opt_dep_yaml = "\
uwe_version: \"1\"
name: opt_dep
inputs:
  marker:
    type: \"null\"
steps:
  run:
    tool: depnull
    version: \"1\"
    in:
      marker: marker
outputs:
  out: run/out
";
    let mut opt_wf = composed::parse(opt_dep_yaml).expect("parses opt_dep");
    opt_wf.resolve(&mut library, None).expect("resolves");
    let used = opt_wf.used_tools(&library);
    let opt_report = tool_definition::graph::check(&opt_wf.graph_with(&used), &used);
    assert_eq!(
        opt_report.fit,
        tool_definition::Fit::Fits,
        "optional null-only input must stay dynamic for dependentRequired: {opt_report:?}"
    );
    let opt_lowered = lower(&opt_wf, &library, (root, &root.join("gen-dep"))).expect("lowers");
    let dep_wir = root.join("opt_dep.wir.json");
    std::fs::write(
        &dep_wir,
        serde_json::to_string_pretty(&opt_lowered.document).expect("json"),
    )
    .expect("writes dep wir");
    let run_dep = |label: &str, payload: serde_json::Value| {
        let in_path = root.join(format!("{label}.json"));
        std::fs::write(&in_path, payload.to_string()).expect("writes inputs");
        let launch = Launch {
            target: dep_wir.clone(),
            inputs: Some(in_path),
            scratch: root.join(format!("scratch-{label}")),
            output_dir: Some(root.join(format!("out-{label}"))),
            simulated: true,
            ..Launch::default()
        };
        let mut driver = WirDriver::new(
            &launch,
            Settings {
                print: false,
                ..Settings::default()
            },
        )
        .expect("driver");
        let mut sim = Simulator::new(root.join(format!("sim-{label}")));
        execute(label, &mut driver, &mut sim).into_result()
    };
    assert!(
        run_dep("dep-omit", json!({})).is_ok(),
        "omitting optional null-only marker skips dependentRequired"
    );
    assert!(
        run_dep("dep-null", json!({"marker": null})).is_err(),
        "explicit null marker triggers dependentRequired for missing reason"
    );

    let req_dep_yaml = "\
uwe_version: \"1\"
name: req_dep
inputs:
  marker:
    type: \"null\"
    required: true
steps:
  run:
    tool: depnull
    version: \"1\"
    in:
      marker: marker
outputs:
  out: run/out
";
    let mut req_wf = composed::parse(req_dep_yaml).expect("parses req_dep");
    req_wf.resolve(&mut library, None).expect("resolves");
    let req_used = req_wf.used_tools(&library);
    let req_report = tool_definition::graph::check(&req_wf.graph_with(&req_used), &req_used);
    assert_eq!(
        req_report.fit,
        tool_definition::Fit::DoesNotFit,
        "required null-only marker without reason fails dependentRequired statically"
    );

    // Required null-only input overrides a step parameter fallback during static validation.
    let cond_tool: tool_definition::Definition = serde_json::from_value(json!({
        "id": "condnull",
        "version": "1",
        "title": "Conditional fallback guard",
        "source": {"kind": "container", "address": "oci://condnull", "revision": "1"},
        "image": {"name": "alpine:3.20"},
        "command": {
            "base": ["run"],
            "bindings": {
                "marker": {"prefix": "--mark", "position": 1},
                "reason": {"prefix": "--reason", "position": 2}
            }
        },
        "parameters": {
            "type": "object",
            "properties": {
                "marker": {"type": ["string", "null"]},
                "reason": {"type": "string"}
            },
            "if": {"properties": {"marker": {"const": "manual"}}, "required": ["marker"]},
            "then": {"required": ["reason"]}
        },
        "outputs": [{"name": "out", "kind": "file", "capture": "stdout"}]
    }))
    .expect("cond tool");
    library.add(cond_tool, None);
    let override_yaml = "\
uwe_version: \"1\"
name: override_null
inputs:
  marker:
    type: \"null\"
    required: true
steps:
  run:
    tool: condnull
    version: \"1\"
    in:
      marker: marker
    parameters:
      marker: manual
outputs:
  out: run/out
";
    let mut ov_wf = composed::parse(override_yaml).expect("parses override");
    ov_wf.resolve(&mut library, None).expect("resolves");
    let ov_used = ov_wf.used_tools(&library);
    let ov_report = tool_definition::graph::check(&ov_wf.graph_with(&ov_used), &ov_used);
    assert_eq!(
        ov_report.fit,
        tool_definition::Fit::Fits,
        "guaranteed null overrides step fallback manual in graph check: {ov_report:?}"
    );
    lower(&ov_wf, &library, (root, &root.join("gen-override")))
        .expect("guaranteed null overrides step fallback manual during lowering");
}

#[test]
fn replays_recorded_tools() {
    use uwe::tools::composed;
    use uwe::tools::lowering::lower;
    use wir_runtime::{Settings, WirDriver};
    use workflow_graph::{Launch, Simulator, execute};

    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    let replay_cwl = |label: &str, cwl_path: &Path| -> Vec<String> {
        let doc = cwl_parser::load_file(cwl_path, Default::default()).expect("loads cwl");
        let base = cwl_path.parent().expect("cwl dir");
        let lowered = cwl_lowering::lower(&doc, base).expect("lowers cwl");
        let wir_path = root.join(format!("{label}-cwl.wir.json"));
        std::fs::write(
            &wir_path,
            serde_json::to_string_pretty(&lowered.document).expect("json"),
        )
        .expect("writes cwl wir");
        let in_path = root.join(format!("{label}-cwl.in.json"));
        std::fs::write(&in_path, "{}").expect("writes empty inputs");
        let launch = Launch {
            target: wir_path,
            inputs: Some(in_path),
            scratch: root.join(format!("scratch-{label}-cwl")),
            output_dir: Some(root.join(format!("out-{label}-cwl"))),
            simulated: true,
            ..Launch::default()
        };
        let mut driver = WirDriver::new(
            &launch,
            Settings {
                print: false,
                ..Settings::default()
            },
        )
        .expect("cwl driver");
        let mut sim = Simulator::new(root.join(format!("sim-{label}-cwl")));
        let run = execute(label, &mut driver, &mut sim)
            .into_result()
            .expect("replays cwl");
        run.nodes[0].task.command.clone()
    };

    let replay_tool =
        |label: &str, mut def: tool_definition::Definition, params: serde_json::Value| {
            def.source = None;
            def.image = Some(tool_definition::Image {
                name: "alpine:3.20".into(),
                digest: None,
            });
            let id = def.id.clone();
            let version = def.version.clone();
            let mut lib = ToolLibrary::new();
            lib.add(def, None);
            let wf_json = json!({
                "uwe_version": "1",
                "name": label,
                "steps": {
                    "run": {
                        "tool": id,
                        "version": version,
                        "parameters": params
                    }
                }
            });
            let mut wf = composed::from_json(&wf_json).expect("parses");
            wf.resolve(&mut lib, None).expect("resolves");
            let lowered = lower(&wf, &lib, (root, &root.join(format!("gen-{label}"))))?;
            let wir_path = root.join(format!("{label}-tool.wir.json"));
            std::fs::write(
                &wir_path,
                serde_json::to_string_pretty(&lowered.document).expect("json"),
            )
            .expect("writes tool wir");
            let in_path = root.join(format!("{label}-tool.in.json"));
            std::fs::write(&in_path, "{}").expect("writes empty inputs");
            let launch = Launch {
                target: wir_path,
                inputs: Some(in_path),
                scratch: root.join(format!("scratch-{label}-tool")),
                output_dir: Some(root.join(format!("out-{label}-tool"))),
                simulated: true,
                ..Launch::default()
            };
            let mut driver = WirDriver::new(
                &launch,
                Settings {
                    print: false,
                    ..Settings::default()
                },
            )
            .expect("tool driver");
            let mut sim = Simulator::new(root.join(format!("sim-{label}-tool")));
            let run = execute(label, &mut driver, &mut sim)
                .into_result()
                .expect("replays tool");
            Ok::<Vec<String>, uwe::tools::LoweringError>(run.nodes[0].task.command.clone())
        };

    // Subcommand followed by attached option keeps exact argument order in both formats.
    let order_dir = root.join("rec-order");
    std::fs::create_dir_all(&order_dir).expect("order dir");
    let order_rec = tool_record::record(&tool_record::Request {
        command: vec!["echo".into(), "log".into(), "--format=oneline".into()],
        name: Some("ordered".into()),
        image: None,
        folder: order_dir.clone(),
        format: tool_record::Format::Both,
    })
    .expect("records ordered");
    assert_eq!(
        replay_cwl("ordered", &order_rec.path),
        ["echo", "log", "--format=oneline"]
    );
    let order_def: tool_definition::Definition = serde_json::from_str(
        &std::fs::read_to_string(order_rec.definition.expect("tool json")).expect("reads"),
    )
    .expect("parses def");
    assert_eq!(
        replay_tool("ordered", order_def, json!({})).expect("replays ordered tool"),
        ["echo", "log", "--format=oneline"]
    );

    // Empty attached value (`--suffix=`) replays as the single word `--suffix=` in both formats.
    let empty_dir = root.join("rec-empty");
    std::fs::create_dir_all(&empty_dir).expect("empty dir");
    let empty_rec = tool_record::record(&tool_record::Request {
        command: vec!["echo".into(), "--suffix=".into()],
        name: Some("emptyval".into()),
        image: None,
        folder: empty_dir.clone(),
        format: tool_record::Format::Both,
    })
    .expect("records empty attached value");
    assert_eq!(
        replay_cwl("emptyval", &empty_rec.path),
        ["echo", "--suffix="]
    );
    let empty_def: tool_definition::Definition = serde_json::from_str(
        &std::fs::read_to_string(empty_rec.definition.expect("tool json")).expect("reads"),
    )
    .expect("parses def");
    assert_eq!(
        replay_tool("emptyval", empty_def, json!({})).expect("replays empty tool"),
        ["echo", "--suffix="]
    );

    // Standalone `.tool.json` requires unsupplied redacted credentials and forwards replacements.
    let cred_dir = root.join("rec-cred");
    std::fs::create_dir_all(&cred_dir).expect("cred dir");
    let cred_rec = tool_record::record(&tool_record::Request {
        command: vec![
            "echo".into(),
            "--api-key=secret_token_99".into(),
            "ok".into(),
        ],
        name: Some("credtool".into()),
        image: None,
        folder: cred_dir.clone(),
        format: tool_record::Format::Tool,
    })
    .expect("records cred tool");
    let cred_text = std::fs::read_to_string(&cred_rec.path).expect("reads cred tool");
    assert!(!cred_text.contains("secret_token_99"), "{cred_text}");
    let cred_def: tool_definition::Definition =
        serde_json::from_str(&cred_text).expect("parses cred def");
    assert!(
        replay_tool("cred-missing", cred_def.clone(), json!({})).is_err(),
        "omitting redacted credential must fail before launch"
    );
    assert_eq!(
        replay_tool("cred-given", cred_def, json!({"api_key": "fresh_tok"}))
            .expect("replays with replacement credential"),
        ["echo", "--api-key=fresh_tok", "ok"]
    );

    // Leading-zero numeric value (`--sample-id=0017`) replays verbatim without schema mismatch.
    let zero_dir = root.join("rec-zero");
    std::fs::create_dir_all(&zero_dir).expect("zero dir");
    let zero_rec = tool_record::record(&tool_record::Request {
        command: vec!["echo".into(), "--sample-id=0017".into()],
        name: Some("sampleid".into()),
        image: None,
        folder: zero_dir.clone(),
        format: tool_record::Format::Tool,
    })
    .expect("records leading zero sample id");
    let zero_def: tool_definition::Definition =
        serde_json::from_str(&std::fs::read_to_string(&zero_rec.path).expect("reads"))
            .expect("parses zero def");
    assert_eq!(
        replay_tool("sampleid", zero_def, json!({})).expect("replays 0017 verbatim"),
        ["echo", "--sample-id=0017"]
    );

    // Numeric password redacts to opaque string so rotating to an alphanumeric secret succeeds.
    let num_dir = root.join("rec-numpw");
    std::fs::create_dir_all(&num_dir).expect("numpw dir");
    let num_rec = tool_record::record(&tool_record::Request {
        command: vec![
            "echo".into(),
            "--password=123456".into(),
            "--token".into(),
            "987654".into(),
        ],
        name: Some("numpw".into()),
        image: None,
        folder: num_dir.clone(),
        format: tool_record::Format::Tool,
    })
    .expect("records numeric password");
    let num_text = std::fs::read_to_string(&num_rec.path).expect("reads numpw");
    assert!(
        !num_text.contains("123456") && !num_text.contains("987654"),
        "{num_text}"
    );
    let num_def: tool_definition::Definition =
        serde_json::from_str(&num_text).expect("parses numpw def");
    assert_eq!(
        replay_tool(
            "numpw-rotated",
            num_def,
            json!({"password": "alpha-password", "token": "alpha-token"})
        )
        .expect("rotates numeric password to alphanumeric"),
        [
            "echo",
            "--password=alpha-password",
            "--token",
            "alpha-token"
        ]
    );

    // `uwe tool run` resolves plain-name `$anchor` references (`#limit`) to integer CLI flags.
    let anchor_dir = root.join("anchor-tools");
    std::fs::create_dir_all(&anchor_dir).expect("anchor dir");
    let anchor_tool = json!({
        "id": "anchored",
        "version": "1",
        "title": "Anchored integer tool",
        "source": {"kind": "container", "address": "oci://anchored", "revision": "1"},
        "image": {"name": "alpine:3.20"},
        "command": {
            "base": ["echo"],
            "bindings": {
                "count": {"prefix": "--count", "position": 1},
                "counts": {"prefix": "--item", "position": 2},
                "choice": {"prefix": "--choice", "position": 3}
            }
        },
        "parameters": {
            "$id": "https://example.com/schemas/root.json",
            "$defs": {
                "min_five": {"$anchor": "limit", "type": "integer", "minimum": 5},
                "outer_str": {"$anchor": "reused", "type": "string"}
            },
            "type": "object",
            "properties": {
                "count": {"$ref": "#limit"},
                "counts": {
                    "$id": "https://example.com/schemas/counts.json",
                    "$defs": {"inner_int": {"$anchor": "reused", "type": "integer", "minimum": 5}},
                    "type": "array",
                    "items": {"$ref": "#reused"}
                },
                "choice": {
                    "$id": "https://example.com/schemas/choice.json",
                    "$defs": {"inner_int": {"$anchor": "reused", "type": "integer", "minimum": 5}},
                    "anyOf": [{"$ref": "#reused"}, {"type": "null"}]
                }
            },
            "required": ["count"]
        },
        "outputs": [{"name": "out", "kind": "file", "capture": "stdout"}]
    });
    std::fs::write(
        anchor_dir.join("anchored.tool.json"),
        serde_json::to_string_pretty(&anchor_tool).expect("json"),
    )
    .expect("writes anchored tool");
    let (ok_code, ok_out, ok_err) = uwe(
        root,
        &[
            "tool",
            "run",
            "-executor",
            "simulator",
            "-tools",
            "anchor-tools",
            "anchored",
            "--count",
            "6",
            "--counts",
            "7",
            "--choice",
            "8",
        ],
    );
    assert_eq!(
        ok_code, 0,
        "anchored integer #limit and nested #reused must run:\n{ok_out}\n{ok_err}"
    );
    let (bad_code, _, _) = uwe(
        root,
        &[
            "tool",
            "run",
            "-executor",
            "simulator",
            "-tools",
            "anchor-tools",
            "anchored",
            "--count",
            "2",
        ],
    );
    assert_ne!(bad_code, 0, "--count 2 must fail minimum: 5 behind #limit");
}
