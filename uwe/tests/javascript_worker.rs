//! Runs CWL JavaScript in the local worker process, without a container engine.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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
        let report = self::request(root.path(), &body).support().await.unwrap();
        assert_eq!(report.parts[0].support, support);
        let run = request.run().await.unwrap();
        assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
        let task = format!("{:?}", run.execution.graph.nodes[0].task);
        assert!(task.contains("42"), "{task}");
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
