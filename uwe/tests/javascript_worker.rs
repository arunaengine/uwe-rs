//! Runs CWL JavaScript in the local worker process, without a container engine.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cwl_runtime::{Evaluator, Value, Variables};
use serde_json::json;
use uwe::support::Support;
use uwe::{RunRequest, run::Settings, setup::Setup};

/// A backend of a host whose runs start no task.
struct NoTasks;

impl executor::Backend for NoTasks {
    async fn pin(&self, _image: &str) -> Result<Option<String>, executor::ExecutorError> {
        Ok(None)
    }

    async fn run(
        &self,
        job: executor::Job<'_>,
        _cancel: &executor::CancellationToken,
    ) -> Result<executor::Finished, executor::ExecutorError> {
        panic!("{} is a task", job.name);
    }
}

/// A backend whose tasks only note how many workers of a program live while they run.
struct CountsWorkers {
    program: PathBuf,
    scratch: PathBuf,
    counts: Mutex<Vec<usize>>,
}

impl executor::Backend for CountsWorkers {
    async fn pin(&self, _image: &str) -> Result<Option<String>, executor::ExecutorError> {
        Ok(None)
    }

    async fn run(
        &self,
        job: executor::Job<'_>,
        _cancel: &executor::CancellationToken,
    ) -> Result<executor::Finished, executor::ExecutorError> {
        let count = processes(&self.program).len();
        self.counts.lock().unwrap().push(count);
        let root = self.scratch.join(job.name);
        std::fs::create_dir_all(root.join("work"))?;
        std::fs::create_dir_all(root.join("control"))?;
        std::fs::write(root.join("control/exit"), "0\n")?;
        Ok(executor::Finished {
            exit_code: Some(0),
            files: Vec::new(),
            root,
            usage: None,
            address: None,
            receipts: Vec::new(),
        })
    }
}

/// A run of a document with JavaScript for `count: 3` on a machine without a container engine.
fn request(root: &Path, body: &str) -> RunRequest {
    let target = root.join("main.cwl");
    let head = "cwlVersion: v1.2\nrequirements: {InlineJavascriptRequirement: {}}\n";
    std::fs::write(&target, format!("{head}{body}")).unwrap();
    let mut setup = Setup::default();
    setup.executors.engine = Some(root.join("no-engine.sock").to_string_lossy().into_owned());
    let mut request = RunRequest::new(Settings::new(target));
    request.settings.database = Some(root.join("runs.sqlite"));
    request.settings.store = Some(root.join("store").to_string_lossy().into_owned());
    request.settings.cache = false;
    request.settings.cache_folder = Some(root.join("cache"));
    request.settings.setup = Some(setup);
    request.settings.javascript_worker = Some(crate::common::BINARY.into());
    request.settings.inputs = Some(json!({"count": 3}));
    request
}

/// An ExpressionTool with the code, which runs to its real outputs.
fn expression(root: &Path, code: &str) -> RunRequest {
    let body = format!(
        "class: ExpressionTool\ninputs: {{count: int}}\noutputs: {{total: int}}\nexpression: {}\n",
        json!(code)
    );
    let mut request = request(root, &body);
    request.settings.host_executor = Some(uwe::run::HostExecutor::new(Arc::new(NoTasks)));
    request
}

/// The program under a name of its own, by which its processes are found.
fn worker(root: &Path) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    let program = root.join(format!("js-{}-{number}", std::process::id()));
    std::os::unix::fs::symlink(crate::common::BINARY, &program).unwrap();
    program
}

/// The folders in `/proc` of the processes of a program, also of ended ones that nobody
/// waited for.
fn processes(program: &Path) -> Vec<PathBuf> {
    let name = program.file_name().unwrap().to_str().unwrap();
    (std::fs::read_dir("/proc").unwrap().flatten())
        .map(|entry| entry.path())
        .filter(|path| {
            std::fs::read_to_string(path.join("comm")).is_ok_and(|text| text.trim_end() == name)
        })
        .collect()
}

/// The time on a processor that a process used, in ticks of the kernel.
fn used_ticks(process: &Path) -> u64 {
    let text = std::fs::read_to_string(process.join("stat")).unwrap_or_default();
    let fields = text.rsplit(')').next().unwrap_or_default();
    let ticks = fields.split_whitespace().nth(11);
    ticks.and_then(|ticks| ticks.parse().ok()).unwrap_or(0)
}

/// An evaluator whose worker runs, with the time limit for what follows.
fn evaluator(program: &Path, limit: Duration) -> Evaluator {
    let mut evaluator = Evaluator::with_javascript(Vec::new());
    evaluator.settings.worker = Some(program.to_owned());
    assert_eq!(evaluate(&evaluator, "return 1;"), Ok(Value::Integer(1)));
    evaluator.settings.limit = limit;
    evaluator
}

fn evaluate(evaluator: &Evaluator, body: &str) -> Result<Value, String> {
    let expression = cwl_parser::model::Expression::parse(&format!("${{{body}}}"), false)?;
    let variables = Variables {
        inputs: &Value::Null,
        this: &Value::Null,
        runtime: &Value::Null,
    };
    evaluator.evaluate(&expression, variables)
}

#[tokio::test]
async fn runs_tool_expressions() {
    for (input, support) in [
        ("int", Support::Compiled),
        // A position that code computes has no lowering, so the native CWL driver runs it.
        (
            "{type: int, inputBinding: {position: '${return 1 + 1;}'}}",
            Support::Native,
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let body = format!(
            "class: CommandLineTool\nbaseCommand: echo\ninputs:\n  count: {input}\n\
             arguments: ['$(inputs.count * 14)']\noutputs: []\n"
        );
        let mut request = request(root.path(), &body);
        request.settings.executor = Some("simulator".into());
        let program = worker(root.path());
        request.settings.javascript_worker = Some(program.clone());
        let report = self::request(root.path(), &body).support().await.unwrap();
        assert_eq!(report.parts[0].support, support);
        let run = request.run().await.unwrap();
        assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
        let task = format!("{:?}", run.execution.graph.nodes[0].task);
        assert!(task.contains("42"), "{task}");
        assert_eq!(processes(&program), Vec::<PathBuf>::new());
    }
}

#[tokio::test]
async fn runs_expression_tools() {
    let root = tempfile::tempdir().unwrap();
    let mut request = expression(root.path(), "${return {total: inputs.count * 14};}");
    let program = worker(root.path());
    request.settings.javascript_worker = Some(program.clone());
    let run = request.run().await.unwrap();
    assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
    assert_eq!(run.outputs, Some(json!({"total": 42})));
    assert_eq!(processes(&program), Vec::<PathBuf>::new());
}

#[tokio::test]
async fn runs_snakemake_tools() {
    let root = tempfile::tempdir().unwrap();
    let body = "class: CommandLineTool\nbaseCommand: echo\ninputs: {size: int}\n\
                arguments: ['$(inputs.size * 14)']\noutputs: []\n";
    let mut request = request(root.path(), body);
    let snakefile = root.path().join("Snakefile");
    let rule = "rule shout:\n    output: 'said.txt'\n    params: size=3\n    cwl: 'main.cwl'\n";
    std::fs::write(&snakefile, rule).unwrap();
    request.policy = uwe::application::Policy::Relaxed;
    request.settings.target = snakefile;
    request.settings.inputs = None;
    request.settings.executor = Some("simulator".into());
    let run = request.run().await.unwrap();
    let nodes = format!("{:?} {:?}", run.execution.error, run.execution.graph.nodes);
    assert!(nodes.contains("42"), "{nodes}");
}

/// Many jobs wait at the same time here, each with a CWL run of its own.
#[tokio::test]
async fn jobs_share_worker() {
    let tool = "class: CommandLineTool\nbaseCommand: echo\ninputs:\n  size:\n    type: int\n    \
                inputBinding: {position: '${return 1 + 1;}'}\noutputs: []\n";
    let steps = "cwlVersion: v1.2\nclass: Workflow\nrequirements: {ScatterFeatureRequirement: {}}\n\
                 inputs: {sizes: {type: 'int[]', default: [1, 2, 3, 4]}}\noutputs: []\n\
                 steps:\n  each:\n    run: main.cwl\n    scatter: size\n    \
                 in: {size: sizes}\n    out: []\n";
    let block = |name: &str, source: &str, language: &str| {
        json!({"path": name, "kind": {"native": {"source": source, "language": language}},
            "inputs": [], "outputs": []})
    };
    let blocks = json!({"wir_version": "0.1", "entry": "main",
        "sources": [{"id": "rules", "language": "snakemake", "location": "Snakefile"},
            {"id": "steps", "language": "cwl", "location": "steps.cwl"}],
        "graphs": [{"name": "main", "inputs": [], "outputs": [], "edges": [],
            "ops": [block("one", "rules", "snakemake"), block("two", "rules", "snakemake"),
                block("three", "steps", "cwl")]}]});
    let rules = "rule all:\n    input: [f'{n}.txt' for n in range(4)]\nrule each:\n    \
                 output: touch('{n}.txt')\n    params: size=1\n    cwl: 'main.cwl'\n";
    for (name, text, jobs) in [
        ("steps.cwl", steps, 4),
        ("Snakefile", rules, 4),
        ("blocks.wir.json", &blocks.to_string(), 12),
    ] {
        let root = tempfile::tempdir().unwrap();
        let mut request = request(root.path(), tool);
        let program = worker(root.path());
        let backend = Arc::new(CountsWorkers {
            program: program.clone(),
            scratch: root.path().join("tasks"),
            counts: Mutex::default(),
        });
        std::fs::write(root.path().join("Snakefile"), rules).unwrap();
        std::fs::write(root.path().join("steps.cwl"), steps).unwrap();
        std::fs::write(root.path().join(name), text).unwrap();
        request.policy = uwe::application::Policy::Relaxed;
        request.settings.target = root.path().join(name);
        request.settings.inputs = None;
        request.settings.javascript_worker = Some(program.clone());
        request.settings.host_executor = Some(uwe::run::HostExecutor::new(backend.clone()));
        let run = request.run().await.unwrap();
        let counts = backend.counts.lock().unwrap().clone();
        assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
        assert_eq!(counts, vec![1; jobs], "{name}");
        assert_eq!(processes(&program), Vec::<PathBuf>::new());
    }
}

#[tokio::test]
async fn cancel_ends_worker() {
    let root = tempfile::tempdir().unwrap();
    let mut request = expression(root.path(), "${while (true) {}}");
    let program = worker(root.path());
    request.settings.javascript_worker = Some(program.clone());
    let cancel = request.settings.cancel.clone();
    let run = tokio::spawn(request.run());
    // More time than a start takes, so that the evaluation is what the cancel meets.
    while !run.is_finished() && !processes(&program).iter().any(|it| used_ticks(it) > 20) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(processes(&program).len(), 1);
    cancel.cancel();
    let run = run.await.unwrap().unwrap();
    let error = format!("{:?}", run.execution.error);
    assert!(error.to_lowercase().contains("cancelled"), "{error}");
    assert_eq!(processes(&program), Vec::<PathBuf>::new());
}

#[test]
fn runs_share_nothing() {
    let root = tempfile::tempdir().unwrap();
    let program = worker(root.path());
    let mut first = evaluator(&program, Duration::from_secs(20));
    let cancel = executor::CancellationToken::new();
    first.settings.bind_cancel(cancel.clone());
    assert_eq!(evaluate(&first, "return 1;"), Ok(Value::Integer(1)));
    let (mut part, mut other) = (first.clone(), first.clone());
    part.settings.bind_cancel(cancel);
    assert_eq!(evaluate(&part, "return 1;"), Ok(Value::Integer(1)));
    assert_eq!(processes(&program).len(), 1);
    other
        .settings
        .bind_cancel(executor::CancellationToken::new());
    assert_eq!(evaluate(&other, "return 1;"), Ok(Value::Integer(1)));
    assert_eq!(processes(&program).len(), 2);
}

#[test]
fn time_limit_kills() {
    let root = tempfile::tempdir().unwrap();
    let program = worker(root.path());
    let mut evaluator = evaluator(&program, Duration::from_millis(500));
    // The engine checks no limit inside the match of a regular expression or an `eval`.
    for body in [
        "while (true) {}",
        "return /(a+)+$/.test('a'.repeat(60) + '!');",
        "return eval('while (true) {}');",
    ] {
        let error = evaluate(&evaluator, body).unwrap_err();
        assert!(error.contains("longer than its limit of 500ms"), "{error}");
        assert_eq!(processes(&program), Vec::<PathBuf>::new());
    }
    evaluator.settings.limit = Duration::from_secs(20);
    assert_eq!(evaluate(&evaluator, "return 2;"), Ok(Value::Integer(2)));
}

#[test]
fn memory_limit_kills() {
    let root = tempfile::tempdir().unwrap();
    let evaluator = evaluator(&worker(root.path()), Duration::from_secs(20));
    let body = "var a = [], x = 'x'.repeat(1024); while (true) a.push(x.repeat(8192));";
    let error = evaluate(&evaluator, body).unwrap_err();
    assert!(error.contains("limit of 256 MiB of memory"), "{error}");
    assert_eq!(evaluate(&evaluator, "return 2;"), Ok(Value::Integer(2)));
    // What an evaluation leaves behind takes nothing from the limit of the next one.
    let body = "leaked = 'x'.repeat(1024).repeat(150 << 10); return leaked.length;";
    for _ in 0..4 {
        let length = evaluate(&evaluator, body);
        assert_eq!(length, Ok(Value::Integer(150 << 20)));
    }
    let left = evaluate(&evaluator, "return typeof leaked;");
    assert_eq!(left, Ok(Value::string("undefined")));
}

#[test]
fn refuses_oversized_values() {
    let root = tempfile::tempdir().unwrap();
    let evaluator = evaluator(&worker(root.path()), Duration::from_secs(20));
    let nested = |levels: usize| {
        format!("var x = null; for (var i = 0; i < {levels}; i++) x = [x]; return x;")
    };
    let source = format!("return {}{};", "[".repeat(100_000), "]".repeat(100_000));
    for (body, limit) in [
        (nested(80), "nesting exceeds 64"),
        (nested(100_000), "nested too deeply for its limit of 8 MiB"),
        (source, "nested too deeply for its limit of 8 MiB"),
        (
            "return 'x'.repeat(1024).repeat(20 << 10);".into(),
            "exceeded 16 MiB",
        ),
    ] {
        let error = evaluate(&evaluator, &body).unwrap_err();
        assert!(error.contains(limit), "{limit}: {error}");
        assert_eq!(evaluate(&evaluator, "return 2;"), Ok(Value::Integer(2)));
    }
}

#[test]
fn survives_hostile_scripts() {
    let root = tempfile::tempdir().unwrap();
    let evaluator = evaluator(&worker(root.path()), Duration::from_secs(20));
    let (memory, stack) = ("limit of 256 MiB of memory", "limit of 8 MiB of stack");
    for (body, reason) in [
        // The engine allocates each of these in one call.
        ("return 'a'.repeat(200000000);", memory),
        ("return 1n << 2147483647n;", memory),
        ("var a = []; a.length = 4294967295; return a;", memory),
        ("return new Uint8Array(300 << 20).length;", "RangeError"),
        // The engine recurses here, not the script.
        (
            "var p = {}; for (var i = 0; i < 20000; i++) p = new Proxy(p, {}); return p.x;",
            stack,
        ),
        (
            "function next() { return {toJSON: () => ({a: next()})}; } return next();",
            stack,
        ),
        (
            "function next() { return next(); } return next();",
            "recursive",
        ),
        // These grow only on their way into the reply.
        ("return '\\u2028'.repeat(5 << 20);", "exceeded 16 MiB"),
        (
            "throw Error('x'.repeat(1024).repeat(17 << 10));",
            "exceeded 16 MiB",
        ),
        ("var a = {}; a.a = a; return a;", "cyclic"),
        (
            "return Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0);",
            "cannot be suspended",
        ),
        (
            "Object.prototype.leak = 1; JSON.stringify = null; return 1;",
            "TypeError",
        ),
    ] {
        let error = evaluate(&evaluator, body).expect_err(body);
        assert!(error.contains(reason), "{body}: {error}");
        assert_eq!(evaluate(&evaluator, "return 2;"), Ok(Value::Integer(2)));
    }
    // Nothing of the script before is left, and nothing of the machine is there.
    for (body, value) in [
        (
            "return typeof {}.leak + typeof JSON.stringify;",
            "undefinedfunction",
        ),
        (
            "return [typeof require, typeof process, typeof fetch, typeof setTimeout].join();",
            "undefined,undefined,undefined,undefined",
        ),
        (
            "Promise.resolve().then(function f() { return Promise.resolve().then(f); }); return 'x';",
            "x",
        ),
        (
            "return 'a\\nb\\u2028\\0undefined';",
            "a\nb\u{2028}\0undefined",
        ),
    ] {
        assert_eq!(
            evaluate(&evaluator, body),
            Ok(Value::string(value)),
            "{body}"
        );
    }
}

#[test]
fn worker_inherits_nothing() {
    let root = tempfile::tempdir().unwrap();
    // Without this flag of Rust every child of this process gets the file.
    let file = std::fs::File::open(root.path()).unwrap();
    rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::empty()).unwrap();
    let program = worker(root.path());
    let _evaluator = evaluator(&program, Duration::from_secs(20));
    let [process] = processes(&program).try_into().unwrap();
    assert_eq!(std::fs::read(process.join("environ")).unwrap(), b"");
    let folder = std::fs::read_link(process.join("cwd")).unwrap();
    assert_eq!(folder, Path::new("/"));
    let mut files: Vec<_> = (std::fs::read_dir(process.join("fd")).unwrap().flatten())
        .map(|file| file.file_name())
        .collect();
    files.sort();
    assert_eq!(files, ["0", "1", "2"]);
    let limits = std::fs::read_to_string(process.join("limits")).unwrap();
    for (name, limit) in [
        ("Max core file size", "0"),
        ("Max file size", "0"),
        ("Max data size", "268435456"),
    ] {
        let line = limits
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .unwrap();
        let values: Vec<_> = line.split_whitespace().take(2).collect();
        assert_eq!(values, [limit, limit], "{name}");
    }
}

#[test]
fn closed_input_ends() {
    let status = std::process::Command::new(crate::common::BINARY)
        .arg(uwe::run::WORKER_ARGUMENT)
        .stdin(std::process::Stdio::null())
        .status();
    assert!(status.unwrap().success());
}
