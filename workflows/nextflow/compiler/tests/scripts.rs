//! Compiled callbacks see the variables of their script as the native run set them, and an
//! error in one is shown at its closure in the script.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::Path;

use nextflow_runtime::driver::Settings;
use workflow_graph::{Launch, Simulator, execute};

/// A host in the folder of the test that prints nothing.
struct Quiet(String);

/// The value of `API_TOKEN` in the environment of the test host.
const TOKEN: &str = "token-0123456789";

impl nextflow_evaluator::interpreter::Host for Quiet {
    fn print(&mut self, _: &str) {}

    fn environment(&self, name: &str) -> Option<String> {
        let value = match name {
            "API_TOKEN" => TOKEN,
            "SHORT_TOKEN" => "tok",
            "QUOTED_TOKEN" => "a\"b\\c",
            "LABEL" => "label-value",
            _ => return None,
        };
        Some(value.to_owned())
    }

    fn launch_dir(&self) -> String {
        self.0.clone()
    }
}

fn settings(folder: &Path) -> Settings {
    Settings {
        host: Box::new(Quiet(folder.to_string_lossy().into_owned())),
        ..Settings::default()
    }
}

/// Compiles `script` and runs it simulated: the scripts of its tasks, or the error of the run.
fn run(script: &str) -> Result<Vec<String>, String> {
    run_configured(script, "")
}

/// Runs `script` as [`run`] does, with `config` as its `nextflow.config` when it is not empty.
fn run_configured(script: &str, config: &str) -> Result<Vec<String>, String> {
    ran(script, config, None).map(|(scripts, _)| scripts)
}

/// Runs `script` as [`run_configured`] does, or its workflow `entry` in a run that keeps its
/// results: the scripts of its tasks and the results.
fn ran(
    script: &str,
    config: &str,
    entry: Option<&str>,
) -> Result<(Vec<String>, Option<serde_json::Value>), String> {
    let directory = tempfile::tempdir().unwrap();
    let folder = directory.path();
    std::fs::write(folder.join("main.nf"), script).unwrap();
    if !config.is_empty() {
        std::fs::write(folder.join("nextflow.config"), config).unwrap();
    }
    let launch = |target: &Path| Launch {
        target: target.to_owned(),
        scratch: folder.join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let compiling = Launch {
        targets: entry.map(str::to_owned).into_iter().collect(),
        ..launch(folder)
    };
    let compiled = nextflow_compiler::compile(&compiling, settings(folder), folder)
        .map_err(|error| error.message)?;
    let document = folder.join("compiled.wir.json");
    let text = serde_json::to_string(&compiled.document).unwrap();
    std::fs::write(&document, text).unwrap();
    // A native op starts in its own folder below the output folder.
    let options = wir_runtime::nextflow::Options::new(|_, at| settings(at));
    let mut adapters = wir_runtime::adapter::Adapters::default();
    wir_runtime::nextflow::register(&mut adapters, options.clone());
    let wir = wir_runtime::Settings {
        print: false,
        nextflow: options,
        adapters,
        ..wir_runtime::Settings::default()
    };
    let running = Launch {
        output_dir: Some(folder.join("output")),
        simulated: entry.is_none(),
        ..launch(&document)
    };
    let mut driver = wir_runtime::WirDriver::new(&running, wir).map_err(|error| error.message)?;
    let mut simulator = Simulator::new(folder.join("simulator"));
    let execution = execute("scripts", &mut driver, &mut simulator);
    let graph = execution.into_result().map_err(|error| error.to_string())?;
    let scripts = (graph.nodes.iter()).flat_map(|node| &node.task.inputs);
    let scripts = scripts.filter(|input| input.path == ".command.sh");
    let scripts = scripts.filter_map(|input| input.content.clone()).collect();
    Ok((scripts, workflow_graph::Driver::results(&driver)))
}

/// Memory and time values cross the ports of callbacks and processes with their exact bytes
/// and milliseconds, and a result shows them as Nextflow prints them.
#[test]
fn keeps_exact_units() {
    let script = "process first {\n    input:\n    tuple val(size), val(time)\n    output:\n    \
                  tuple val(size), val([time: time])\n    script:\n    \
                  \"echo first ${size.toBytes()} ${time.toMillis()}\"\n}\n\
                  process second {\n    input:\n    tuple val(size), val(map)\n    script:\n    \
                  \"echo second ${size.toBytes()} ${map.time.toMillis()}\"\n}\n\
                  workflow UNITS {\n    main:\n    sizes = channel.of(1).map { n ->\n        \
                  [MemoryUnit.of(1610612736 + n), Duration.of(5400000 + n)] }\n    \
                  second(first(sizes))\n    emit:\n    sizes = sizes\n}\n";
    let (mut scripts, results) = ran(script, "", Some("UNITS")).unwrap();
    scripts.sort_unstable();
    let shown: Vec<&str> = (scripts.iter())
        .filter_map(|script| script.lines().find(|line| line.starts_with("echo")))
        .collect();
    let exact = "1610612737 5400001";
    assert_eq!(
        shown,
        [
            format!("echo first {exact}"),
            format!("echo second {exact}")
        ]
    );
    let expected = serde_json::json!([["1.5 GB", "1h 30m"]]);
    assert_eq!(results.unwrap()["sizes"], expected);
}

/// As nf-core viralrecon, the cases of a `branch` write into a map of the script.
#[test]
fn reads_script_variables() {
    let script = "def seen = [:]\nworkflow {\n    channel.of(1, 2).branch { n ->\n        \
                  small: n < 2\n            seen[n] = 'small'\n            return n\n        \
                  large: true\n            seen[n] = 'large'\n            return n\n    \
                  }.set { parts }\n    parts.large.view()\n}\n";
    run(script).unwrap();
}

/// An error in a compiled callback names the line of its closure in the script.
#[test]
fn locates_callback_errors() {
    let script = "def missing = null\nworkflow {\n    channel.of(1, 2).branch { n ->\n        \
                  small: n < 2\n            missing.put(n, 1)\n            return n\n        \
                  large: true\n            return n\n    }.set { parts }\n    \
                  parts.small.view()\n}\n";
    let error = run(script).unwrap_err();
    assert!(error.contains("main.nf:5:"), "{error}");
}

/// A value of the environment that a callback reads, like a token, stays out of the document.
#[test]
fn keeps_environment_values() {
    let directory = tempfile::tempdir().unwrap();
    let folder = directory.path();
    let script = "def token = System.getenv('API_TOKEN')\nworkflow {\n    \
                  channel.of(1).map { n -> token.size() + n }.view()\n}\n";
    std::fs::write(folder.join("main.nf"), script).unwrap();
    let launch = Launch {
        target: folder.to_owned(),
        scratch: folder.join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let compiled = nextflow_compiler::compile(&launch, settings(folder), folder).unwrap();
    let text = serde_json::to_string(&compiled.document).unwrap();
    assert!(!text.contains(TOKEN));
}

/// The callbacks of a run share the variables of their script, as native code does: a map
/// that one item fills is there for the next.
#[test]
fn shares_script_variables() {
    let script = "def seen = [:]\nprocess SAY {\n    input:\n    val n\n    script:\n    \
                  \"echo $n\"\n}\nworkflow {\n    \
                  SAY(channel.of('a', 'b').map { x -> seen[x] = true; seen.size() })\n}\n";
    let mut said: Vec<String> = (run(script).unwrap().iter())
        .filter_map(|script| script.lines().find(|line| line.starts_with("echo")))
        .map(str::to_owned)
        .collect();
    said.sort();
    assert_eq!(said, ["echo 1", "echo 2"]);
}

/// Compiles `script` in a folder of its own.
fn compiled(script: &str) -> nextflow_compiler::Compilation {
    configured(script, "")
}

/// Compiles `script` with `config` as its `nextflow.config` when it is not empty.
fn configured(script: &str, config: &str) -> nextflow_compiler::Compilation {
    let directory = tempfile::tempdir().unwrap();
    let folder = directory.path();
    std::fs::write(folder.join("main.nf"), script).unwrap();
    if !config.is_empty() {
        std::fs::write(folder.join("nextflow.config"), config).unwrap();
    }
    let launch = Launch {
        target: folder.to_owned(),
        scratch: folder.join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    nextflow_compiler::compile(&launch, settings(folder), folder).unwrap()
}

/// A short value of the environment, or one with quotes and backslashes, stays out of the
/// document too: the workflow stays native.
#[test]
fn keeps_every_value() {
    for name in ["SHORT_TOKEN", "QUOTED_TOKEN"] {
        let script = format!(
            "def token = System.getenv('{name}')\nworkflow {{\n    \
             channel.of(1).map {{ n -> token.size() + n }}.view()\n}}\n"
        );
        assert!(!compiled(&script).full(), "{name}");
    }
}

/// What one compile read from the environment does not count for the next one, whose own
/// text may equal it.
#[test]
fn notes_one_compile() {
    let reads = "def label = System.getenv('LABEL')\nworkflow {\n    \
                 channel.of(1).map { n -> label + n }.view()\n}\n";
    assert!(!compiled(reads).full());
    let writes = "def label = 'label-value'\nworkflow {\n    \
                  channel.of(1).map { n -> label + n }.view()\n}\n";
    assert!(compiled(writes).full());
}

/// A callback that assigns a variable of its script again leaves it for the next one, as
/// native code does.
#[test]
fn reassigns_script_variables() {
    let script = "def count = 0\nprocess SAY {\n    input:\n    val n\n    script:\n    \
                  \"echo $n\"\n}\nworkflow {\n    \
                  SAY(channel.of('a', 'b').map { x -> count = count + 1; count })\n}\n";
    let mut said: Vec<String> = (run(script).unwrap().iter())
        .filter_map(|script| script.lines().find(|line| line.starts_with("echo")))
        .map(str::to_owned)
        .collect();
    said.sort();
    assert_eq!(said, ["echo 1", "echo 2"]);
}

/// A closure of the script that a callback calls assigns the variables of the script for
/// later callbacks too.
#[test]
fn reassigns_nested_variables() {
    let script = "def count = 0\ndef increment = { count = count + 1; count }\n\
                  process SAY {\n    input:\n    val n\n    script:\n    \"echo $n\"\n}\n\
                  workflow {\n    SAY(channel.of('a', 'b').map { x -> increment() })\n}\n";
    let mut said: Vec<String> = (run(script).unwrap().iter())
        .filter_map(|script| script.lines().find(|line| line.starts_with("echo")))
        .map(str::to_owned)
        .collect();
    said.sort();
    assert_eq!(said, ["echo 1", "echo 2"]);
}

/// A param that the config reads from the environment has no default in the document: the
/// pipeline stays native, and its native op reads the param at run time.
#[test]
fn reads_environment_params() {
    let config = "params.token = System.getenv('API_TOKEN')\n";
    let script = "process SAY {\n    input:\n    val n\n    script:\n    \"echo $n\"\n}\n\
                  workflow {\n    SAY(channel.of(params.token.size()))\n}\n";
    let compilation = configured(script, config);
    let text = serde_json::to_string(&compilation.document).unwrap();
    assert!(!text.contains(TOKEN));
    assert!(!compilation.full());
    let said = run_configured(script, config).unwrap();
    let said: Vec<&str> = (said.iter())
        .filter_map(|script| script.lines().find(|line| line.starts_with("echo")))
        .collect();
    assert_eq!(said, [format!("echo {}", TOKEN.len())]);
}

/// A value of the environment in a channel of the workflow stays out of the document too.
#[test]
fn keeps_channel_values() {
    let script = "workflow {\n    channel.of(System.getenv('API_TOKEN')).view()\n}\n";
    let compilation = compiled(script);
    let text = serde_json::to_string(&compilation.document).unwrap();
    assert!(!text.contains(TOKEN));
}

/// A config that reads a variable of the environment by its bare name, as legacy configs
/// do, keeps the pipeline native, and its native op reads the param at run time.
#[test]
fn reads_legacy_variables() {
    let config = "params.token = API_TOKEN\n";
    let script = "process SAY {\n    input:\n    val n\n    script:\n    \"echo $n\"\n}\n\
                  workflow {\n    SAY(channel.of(params.token.size()))\n}\n";
    let compilation = configured(script, config);
    let text = serde_json::to_string(&compilation.document).unwrap();
    assert!(!text.contains(TOKEN));
    assert!(!compilation.full());
    let said = run_configured(script, config).unwrap();
    let said: Vec<&str> = (said.iter())
        .filter_map(|script| script.lines().find(|line| line.starts_with("echo")))
        .collect();
    assert_eq!(said, [format!("echo {}", TOKEN.len())]);
}

/// A file that the build reads at a place named by a value of the environment is no source
/// of the native op.
#[test]
fn keeps_read_places() {
    let directory = tempfile::tempdir().unwrap();
    let folder = directory.path();
    std::fs::write(folder.join(format!("{TOKEN}.csv")), "a,b\n").unwrap();
    let script = "workflow {\n    channel.of(file(\"${projectDir}/\" + System.getenv('API_TOKEN') \
                  + '.csv').text).view()\n}\n";
    std::fs::write(folder.join("main.nf"), script).unwrap();
    let launch = Launch {
        target: folder.to_owned(),
        scratch: folder.join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let compilation = nextflow_compiler::compile(&launch, settings(folder), folder).unwrap();
    let text = serde_json::to_string(&compilation.document).unwrap();
    assert!(!text.contains(TOKEN));
    assert!(!compilation.full());
}

/// A value of the environment that the compiler would write into Groovy code, escaped, stays
/// out of the document too.
#[test]
fn keeps_escaped_values() {
    let script =
        "workflow {\n    channel.of('x').filter(System.getenv('QUOTED_TOKEN')).view()\n}\n";
    let compilation = compiled(script);
    let text = serde_json::to_string(&compilation.document).unwrap();
    assert!(!text.contains("a\\\"b"), "the document holds the value");
    assert!(!compilation.full());
}

/// Reading a variable that the environment does not set reads nothing: the pipeline still
/// compiles.
#[test]
fn ignores_unset_variables() {
    let script = "def first = System.getenv('MISSING_TOKEN')\ndef second = env('MISSING_TOKEN')\n\
                  workflow {\n    channel.of(1).map { n -> [n, first, second] }.view()\n}\n";
    assert!(compiled(script).full());
}

/// A file that the workflow body wrote is in a listing of its folder later in the body.
#[test]
fn lists_written_files() {
    let process = "process P {\n    input:\n    val x\n    script:\n    \"echo got ${x}\"\n}\n\n";
    for listing in [
        "files(\"${launchDir}/in/*.txt\")",
        "file(\"${launchDir}/in\").listFiles().toList()",
    ] {
        let script = format!(
            "{process}workflow {{\n    def made = file(\"${{launchDir}}/in/a.txt\")\n    \
             made.parent.mkdirs()\n    made.text = 'x'\n    \
             P(channel.fromList({listing}.collect {{ it.name }}))\n}}\n"
        );
        let scripts = run(&script).expect("runs");
        assert_eq!(scripts.len(), 1, "{listing}: {scripts:?}");
        assert!(scripts[0].contains("echo got a.txt"), "{scripts:?}");
    }
}
