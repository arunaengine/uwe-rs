//! Complete runs from a Tokio host use the same recording and resume path as the CLI.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use serde_json::json;
use uwe::{CancellationToken, Resume, RunRequest, run::Settings, setup::Setup};

/// The cache folder of this test process, below the target folder and empty at its start,
/// so that no test writes into the cache folder of the user.
fn cache_folder() -> std::path::PathBuf {
    static EMPTIED: std::sync::Once = std::sync::Once::new();
    let name = format!("embedding-cache-{}", std::process::id());
    let folder = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    EMPTIED.call_once(|| {
        let _ = std::fs::remove_dir_all(&folder);
    });
    folder
}

fn request(root: &std::path::Path) -> RunRequest {
    let target = root.join("tool.cwl");
    std::fs::write(&target,
        "cwlVersion: v1.2\nclass: CommandLineTool\nbaseCommand: echo\ninputs:\n  count: int\noutputs: []\n",
    ).unwrap();
    let mut request = RunRequest::new(Settings::new(target));
    request.settings.executor = Some("simulator".into());
    request.settings.database = Some(root.join("runs.sqlite"));
    request.settings.store = Some(root.join("store").to_string_lossy().into_owned());
    request.settings.cache = false;
    request.settings.cache_folder = Some(cache_folder());
    request.settings.setup = Some(Setup::default());
    request.settings.inputs = Some(json!({"count": 3}));
    request
}

#[tokio::test]
async fn forwards_cwl_image() {
    let root = tempfile::tempdir().unwrap();
    for declared in [None, Some("declared:tag")] {
        let mut request = request(root.path());
        request.settings.default_image = Some("chosen:tag".into());
        if let Some(image) = declared {
            let target = &request.settings.target;
            let text = std::fs::read_to_string(target).unwrap().replace(
                "inputs:\n",
                &format!("requirements:\n  DockerRequirement:\n    dockerPull: {image}\ninputs:\n"),
            );
            std::fs::write(target, text).unwrap();
        }
        let run = request.run().await.unwrap();
        assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
        assert_eq!(
            run.execution.graph.nodes[0].task.image.as_deref(),
            Some(declared.unwrap_or("chosen:tag"))
        );
    }
}

#[tokio::test]
async fn runs_compiled_documents() {
    let root = tempfile::tempdir().unwrap();
    let run = request(root.path()).run().await.unwrap();
    assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
    // The compiled task runs as the native one does, in the output folder of CWL.
    let task = &run.execution.graph.nodes[0].task;
    assert_eq!(task.workdir.as_deref(), Some("/var/spool/cwl"));
    let mut request = request(root.path());
    request.settings.inputs = Some(json!({"count": "three"}));
    let Err(refused) = request.run().await else {
        panic!("a compiled run refuses an input of the wrong type");
    };
    assert!(refused.message.contains("not valid"), "{}", refused.message);
}

/// An embedded Snakemake run takes its values as config, which the compiled document holds,
/// not as inputs of its graph.
#[tokio::test]
async fn runs_compiled_snakefiles() {
    let root = tempfile::tempdir().unwrap();
    let snakefile = "rule all:\n    input: \"a.txt\"\n\nrule a:\n    output: \"a.txt\"\n    shell: \"echo {config[sample_sheet]} > {output}\"\n";
    let target = root.path().join("Snakefile");
    std::fs::write(&target, snakefile).unwrap();
    let mut request = request(root.path());
    request.settings.target = target;
    request.settings.inputs = Some(json!({"sample_sheet": "samples.tsv"}));
    // A Snakemake config has an advisory schema, natively as compiled.
    request.policy = uwe::application::Policy::Relaxed;
    let run = request.run().await.unwrap();
    assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
    let script = run.execution.graph.nodes[0].task.script.clone();
    assert!(script.unwrap_or_default().contains("samples.tsv"));
    // A resume compiles the workflow again into the same document, with the same values.
    let mut resumed = RunRequest::new(request_settings(&run, root.path()));
    resumed.policy = uwe::application::Policy::Relaxed;
    let again = resumed.run().await.expect("resumes the compiled run");
    assert!(
        again.execution.error.is_none(),
        "{:?}",
        again.execution.error
    );
}

/// A resumed embedded Nextflow run takes the inputs that the host gives now.
#[tokio::test]
async fn resumes_new_inputs() {
    let root = tempfile::tempdir().unwrap();
    let script = "params.which = 'script'\n\nprocess SHOW {\n    input:\n    val which\n    output:\n    stdout\n    script:\n    \"echo ${which}\"\n}\n\nworkflow {\n    SHOW(params.which)\n}\n";
    let target = root.path().join("main.nf");
    std::fs::write(&target, script).unwrap();
    for (which, reused) in [("a", false), ("b", false), ("b", true)] {
        let mut request = request(root.path());
        request.settings.target.clone_from(&target);
        request.settings.inputs = Some(json!({"which": which}));
        request.settings.cache = true;
        request.settings.resume = Some(Resume::Last);
        request.policy = uwe::application::Policy::Relaxed;
        let run = request.run().await.unwrap();
        assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
        let node = &run.execution.graph.nodes[0];
        let script = node.task.script.clone().unwrap_or_default();
        let found = (script.contains(&format!("echo {which}")), node.reused);
        assert_eq!(found, (true, reused), "{which}: {script}");
    }
}

/// A resumed embedded Snakemake run starts in the launch folder of the run it continues, so
/// its tasks are those of that run, which it takes from there.
#[tokio::test]
async fn resumes_launch_folder() {
    let root = tempfile::tempdir().unwrap();
    let request = |resume: Option<String>| resume_request(root.path(), resume);
    let first = request(None).run().await.unwrap();
    assert!(
        first.execution.error.is_none(),
        "{:?}",
        first.execution.error
    );
    // A resume of a resume starts in the launch folder of the first run too.
    let again = request(Some(first.id.clone())).run().await.unwrap();
    let third = request(Some(again.id.clone())).run().await.unwrap();
    let database = run_database::Database::open(&root.path().join("runs.sqlite")).unwrap();
    let document = |id: &str| database.run(id).unwrap().unwrap().document;
    for resumed in [&again, &third] {
        let error = &resumed.execution.error;
        assert!(error.is_none(), "{error:?}");
        let nodes = &resumed.execution.graph.nodes;
        assert!(!nodes.is_empty());
        let fresh: Vec<&str> = (nodes.iter())
            .filter(|node| !node.reused)
            .map(|node| node.task.name.as_str())
            .collect();
        assert_eq!(fresh, Vec::<&str>::new(), "tasks that ran again");
        // It runs the document of the first run, whose targets lie in its launch folder.
        assert_eq!(document(&resumed.id), document(&first.id));
    }
    // It continues the run it resumes, in the folder of the first.
    let resumes = database.run(&third.id).unwrap().unwrap().resumes;
    assert_eq!(resumes, Some(again.id.clone()));
}

/// A compiled run that resumes a run without a compiled document, like a run of an older uwe,
/// starts in its own launch folder, and so does a resume of it.
#[tokio::test]
async fn resumes_legacy_runs() {
    let root = tempfile::tempdir().unwrap();
    let request = |resume: Option<String>| resume_request(root.path(), resume);
    let first = request(None).run().await.unwrap();
    let database = root.path().join("runs.sqlite");
    let connection = rusqlite::Connection::open(&database).unwrap();
    let forget = "UPDATE runs SET document = NULL, document_digest = NULL WHERE id = ?1";
    connection.execute(forget, [&first.id]).unwrap();
    drop(connection);
    let again = request(Some(first.id.clone())).run().await.unwrap();
    let third = request(Some(again.id.clone())).run().await.unwrap();
    for resumed in [&again, &third] {
        let error = &resumed.execution.error;
        assert!(error.is_none(), "{error:?}");
    }
    let database = run_database::Database::open(&database).unwrap();
    let run = |id: &str| database.run(id).unwrap().unwrap();
    assert_eq!(run(&again.id).resumes, Some(first.id.clone()));
    // It runs the document of the run it resumes, which started in its own folder.
    assert_eq!(run(&third.id).document, run(&again.id).document);
}

/// A run of a Snakefile in `root` that makes `a.txt`, which resumes the run `resume`.
fn resume_request(root: &std::path::Path, resume: Option<String>) -> RunRequest {
    let snakefile = "rule all:\n    input: \"a.txt\"\n\nrule a:\n    output: \"a.txt\"\n    shell: \"echo a > {output}\"\n";
    let target = root.join("Snakefile");
    std::fs::write(&target, snakefile).unwrap();
    let mut request = request(root);
    request.settings.target = target;
    request.settings.inputs = None;
    request.settings.cache = true;
    request.settings.resume = resume.map(Resume::Run);
    request.policy = uwe::application::Policy::Relaxed;
    request
}

/// The settings of a resume of the compiled Snakefile run `run` in `root`.
fn request_settings(run: &uwe::Run, root: &std::path::Path) -> Settings {
    let mut settings = request(root).settings;
    settings.target = root.join("Snakefile");
    settings.inputs = Some(json!({"sample_sheet": "samples.tsv"}));
    settings.resume = Some(Resume::Run(run.id.clone()));
    settings
}

#[tokio::test]
async fn defaults_to_local() {
    let root = tempfile::tempdir().unwrap();
    let mut request = request(root.path());
    request.settings.executor = Settings::default().executor;
    request.settings.setup.as_mut().unwrap().executors.engine = Some(
        root.path()
            .join("missing.sock")
            .to_string_lossy()
            .into_owned(),
    );
    let failure = request.run().await.err().unwrap();
    assert!(
        failure
            .message
            .contains("cannot reach a Docker or Podman engine")
    );
    assert!(failure.message.contains("-executor simulator"));
    assert!(failure.message.contains("uwe check-machine"));
    let database = run_database::Database::open(&root.path().join("runs.sqlite")).unwrap();
    let runs = database.runs(1).unwrap();
    assert_eq!(runs[0].executor, "local");
    assert!(!runs[0].simulated);
}

#[tokio::test]
async fn records_async_runs() {
    let root = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let mut submission = request(root.path());
    submission.settings.cancel = cancel.clone();
    let run = submission.run().await.unwrap();
    assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
    assert!(run.execution.graph.is_simulated());
    assert_eq!(run.execution.graph.nodes.len(), 1);
    assert!(
        !cancel.is_cancelled(),
        "completion must not cancel the host token"
    );
    let scratch = cache_folder().join("scratch/simulator").join(&run.id);
    assert!(
        scratch.is_dir(),
        "the run uses the cache folder that it names"
    );

    let database = run_database::Database::open(&root.path().join("runs.sqlite")).unwrap();
    let recorded = database.run(&run.id).unwrap().unwrap();
    assert_ne!(recorded.state, "running");
    assert_eq!(recorded.arguments[0], "run");
    assert!(recorded.simulated);

    let mut resumed = request(root.path());
    resumed.settings.resume = Some(Resume::Run(run.id.clone()));
    resumed.settings.cancel = cancel;
    let resumed = resumed.run().await.unwrap();
    assert!(resumed.execution.error.is_none());
    assert_ne!(run.id, resumed.id);
    assert_eq!(
        database.run(&resumed.id).unwrap().unwrap().resumes,
        Some(run.id)
    );
}

#[tokio::test]
async fn shares_configured_driver() {
    let root = tempfile::tempdir().unwrap();
    let described = request(root.path()).describe().await.unwrap();
    assert_eq!(described.inputs.unwrap().values, json!({"count": 3}));
    let mut invalid = request(root.path());
    invalid.settings.inputs = Some(json!({"count": "3"}));
    assert!(invalid.run().await.is_err());
}

#[tokio::test]
async fn isolates_reused_storage() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("old-input"), "previous request").unwrap();
    let config = config_file::ConfigFile::parse(
        &format!(
            "[storage.mirror]\ntype='folder'\nprefixes='s3://bucket/'\npath='{}'",
            root.path().display()
        ),
        &root.path().join("config.toml"),
    )
    .unwrap();
    let shared = storage::Storage::from_config(&config).unwrap();
    shared
        .fetch("s3://bucket/old-input", &root.path().join("old-downloads"))
        .await
        .unwrap();
    let previous = shared.fetched();
    assert_eq!(previous.len(), 1);
    shared.pin(previous[0].clone());
    let mut described = request(root.path());
    described.settings.setup.as_mut().unwrap().storage = shared.clone();
    described.describe().await.unwrap();
    for _ in 0..2 {
        let mut submission = request(root.path());
        submission.settings.setup.as_mut().unwrap().storage = shared.clone();
        let run = submission.run().await.unwrap();
        assert!(run.execution.error.is_none());
        let database = run_database::Database::open(&root.path().join("runs.sqlite")).unwrap();
        assert!(database.remote_files(&run.id).unwrap().is_empty());
        assert_eq!(shared.fetched(), previous);
    }
}

#[tokio::test]
async fn validates_then_runs() {
    use uwe::application::Policy;
    use uwe::forms::{Form, ValidationResponse};

    let root = tempfile::tempdir().unwrap();
    let form = Form::new(
        request(root.path()).describe().await.unwrap(),
        Policy::Strict,
    )
    .unwrap();
    let ValidationResponse::Checked(checked) = form.validate_response(json!({"count": 7})) else {
        panic!("the driver provides a form");
    };
    assert!(checked.accepted);
    let mut request = request(root.path());
    request.settings.inputs = Some(checked.values.clone());
    let run = request.run().await.unwrap();
    assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
    assert_eq!(run.execution.graph.nodes.len(), 1);
    let database = run_database::Database::open(&root.path().join("runs.sqlite")).unwrap();
    assert_eq!(
        database.run_inputs(&run.id).unwrap().unwrap().values,
        checked.values
    );
}

#[tokio::test]
async fn params_keep_types() {
    let root = tempfile::tempdir().unwrap();
    let mut valid = request(root.path());
    valid.settings.params.insert("count".into(), json!(7));
    assert_eq!(
        valid.describe().await.unwrap().inputs.unwrap().values,
        json!({"count": 7})
    );
    let mut invalid = request(root.path());
    invalid.settings.params.insert("count".into(), json!("7"));
    assert!(invalid.run().await.is_err());
}

#[tokio::test]
async fn forwards_host_cancellation() {
    let root = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let mut request = request(root.path());
    request.settings.cancel = cancel;
    let run = request.run().await.unwrap();
    assert!(matches!(
        run.execution.error,
        Some(workflow_graph::ExecuteError::Cancelled)
    ));
}

#[tokio::test]
async fn concurrent_receipts_differ() {
    let root = tempfile::tempdir().unwrap();
    let first = request(root.path());
    let second = request(root.path());
    let (first, second) = tokio::join!(first.run(), second.run(),);
    let (first, second) = (first.unwrap(), second.unwrap());
    assert!(first.execution.error.is_none());
    assert!(second.execution.error.is_none());
    assert_ne!(first.id, second.id);
    let database = run_database::Database::open(&root.path().join("runs.sqlite")).unwrap();
    assert_eq!(database.runs(10).unwrap().len(), 2);
}

#[tokio::test]
async fn records_target_controls() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("Snakefile"),
        "rule make:\n    output: 'out'\n    shell: 'touch {output}'\n",
    )
    .unwrap();
    let mut request = RunRequest::new(Settings::new(root.path()));
    request.policy = uwe::application::Policy::Relaxed;
    request.settings.executor = Some("simulator".into());
    request.settings.database = Some(root.path().join("runs.sqlite"));
    request.settings.until = vec!["out".into()];
    request.settings.omit_from = vec!["absent".into()];
    request.settings.forcerun = vec!["make".into()];
    request.settings.forceall = true;
    request.settings.no_cache_steps = vec!["make".into()];
    request.settings.strict_provenance = true;
    request.settings.cache_folder = Some(cache_folder());
    request.settings.setup = Some(Setup::default());
    let run = request.run().await.unwrap();
    assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
    let database = run_database::Database::open(&root.path().join("runs.sqlite")).unwrap();
    let recorded = database.run(&run.id).unwrap().unwrap();
    for pair in [
        ["-until", "out"],
        ["-omit-from", "absent"],
        ["-forcerun", "make"],
        ["-no-cache-steps", "make"],
    ] {
        assert!(recorded.arguments.windows(2).any(|words| words == pair));
    }
    for flag in ["-forceall", "-strict-provenance"] {
        assert!(recorded.arguments.iter().any(|word| word == flag), "{flag}");
    }
}

#[tokio::test]
async fn uses_chosen_id() {
    let root = tempfile::tempdir().unwrap();
    let mut first = request(root.path());
    first.settings.run_id = Some("01JBHOSTRUN_7".into());
    let run = first.run().await.unwrap();
    assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
    assert_eq!(run.id, "01JBHOSTRUN_7");
    assert!(
        cache_folder()
            .join("scratch/simulator/01JBHOSTRUN_7")
            .is_dir()
    );
    let database = run_database::Database::open(&root.path().join("runs.sqlite")).unwrap();
    assert!(database.run("01JBHOSTRUN_7").unwrap().is_some());

    let mut again = request(root.path());
    again.settings.run_id = Some("01JBHOSTRUN_7".into());
    let failure = again.run().await.err().unwrap();
    assert_eq!(failure.code, 2, "{}", failure.message);
    assert!(failure.message.contains("already in the run database"));
    assert_eq!(database.runs(10).unwrap().len(), 1);

    for invalid in [
        "",
        "../escape",
        "a/b",
        "-dash",
        "tab\there",
        &"a".repeat(65),
    ] {
        let mut request = request(root.path());
        request.settings.run_id = Some(invalid.into());
        let failure = request.run().await.err().unwrap();
        assert!(failure.message.contains("is not allowed"), "{invalid:?}");
    }
    assert_eq!(database.runs(10).unwrap().len(), 1);
}

#[tokio::test]
async fn refuses_zero_time() {
    let root = tempfile::tempdir().unwrap();
    let mut zero = request(root.path());
    zero.settings.default_time = Some(std::time::Duration::ZERO);
    let failure = zero.run().await.err().unwrap();
    assert!(
        failure.message.contains("at least one second"),
        "{failure:?}"
    );
    let mut short = request(root.path());
    short.settings.default_time = Some(std::time::Duration::from_millis(1));
    let run = short.run().await.unwrap();
    assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
}

#[tokio::test]
async fn reports_task_states() {
    use uwe::run::{Event, TaskState};
    let root = tempfile::tempdir().unwrap();
    let heard = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut request = request(root.path());
    let sink = heard.clone();
    request.settings.listener = Some(std::sync::Arc::new(move |event: Event| {
        sink.lock().unwrap().push(event);
    }));
    let run = request.run().await.unwrap();
    assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
    let heard = heard.lock().unwrap().clone();
    assert!(matches!(&heard[0], Event::Started { run: id, .. } if *id == run.id));
    assert!(
        matches!(heard.last().unwrap(), Event::Ended { run: id, error: None, .. } if *id == run.id)
    );
    let tasks: Vec<_> = heard[1..heard.len() - 1]
        .iter()
        .map(|event| match event {
            Event::Task(task) => task,
            other => panic!("only task events come between start and end: {other:?}"),
        })
        .collect();
    let states: Vec<_> = tasks.iter().map(|task| task.state).collect();
    assert_eq!(
        states,
        [
            TaskState::Requested,
            TaskState::Started,
            TaskState::Finished
        ]
    );
    let node = &run.execution.graph.nodes[0].task;
    for task in &tasks {
        assert_eq!((task.run.as_str(), task.task), (run.id.as_str(), node.id.0));
        assert_eq!(task.name, node.name);
    }
    assert_eq!(tasks[0].attempt, None);
    assert_eq!(tasks[1].attempt, Some(1));
    let finished = tasks[2];
    assert_eq!((finished.attempt, finished.exit_code), (Some(1), Some(0)));
    assert!(!finished.cached && finished.error.is_none());
    assert!(finished.started.is_some() && finished.ended >= finished.started);
    let json = serde_json::to_value(&heard[3]).unwrap();
    assert_eq!(
        (json["kind"].as_str(), json["state"].as_str()),
        (Some("task"), Some("finished"))
    );
}

#[tokio::test]
async fn pins_repository_revision() {
    let root = tempfile::tempdir().unwrap();
    let cache = root.path().join("cache");
    let commits = [
        ("0123456789abcdef0123456789abcdef01234567", "FIRST"),
        ("89abcdef0123456789abcdef0123456789abcdef", "SECOND"),
    ];
    // A cached checkout of a full commit is used without asking the server.
    for (commit, step) in commits {
        let folder = cache.join("pipelines/github.com/owner/demo").join(commit);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(".uwe-revision"), commit).unwrap();
        std::fs::write(
            folder.join("main.nf"),
            format!("process {step} {{\n  script:\n  \"echo\"\n}}\nworkflow {{ {step}() }}\n"),
        )
        .unwrap();
    }
    let settings = |target: &str, revision: &str| {
        let mut settings = Settings::new(target);
        settings.revision = Some(revision.into());
        settings.executor = Some("simulator".into());
        settings.database = Some(root.path().join("runs.sqlite"));
        settings.cache_folder = Some(cache.clone());
        settings.setup = Some(Setup::default());
        settings
    };
    let database = |run: &str| {
        let database = run_database::Database::open(&root.path().join("runs.sqlite")).unwrap();
        database.run(run).unwrap().unwrap().revision
    };
    for (commit, step) in commits {
        let mut request = RunRequest::new(settings("owner/demo", commit));
        request.policy = uwe::application::Policy::Relaxed;
        let run = request.run().await.unwrap();
        assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
        assert_eq!(run.execution.graph.nodes[0].task.step, step);
        assert_eq!(database(&run.id).as_deref(), Some(commit));
    }

    let local = RunRequest::new(settings(root.path().to_str().unwrap(), commits[0].0));
    let failure = local.run().await.err().unwrap();
    assert!(
        failure
            .message
            .contains("-r and -latest require a repository")
    );
    let empty = RunRequest::new(settings("owner/demo", ""));
    let failure = empty.run().await.err().unwrap();
    assert!(failure.message.contains("needs a tag, branch or commit"));
    let config = root.path().join("uwe.toml");
    std::fs::write(
        &config,
        format!(
            "[workflows.demo]\nsource='owner/demo'\nrevision='{}'\n",
            commits[0].0
        ),
    )
    .unwrap();
    let mut preset = RunRequest::new(settings("", commits[0].0));
    preset.settings.preset = Some("demo".into());
    preset.settings.config_file = Some(config);
    let failure = preset.run().await.err().unwrap();
    assert!(failure.message.contains("a preset supplies its source"));
}

/// The words that an embedded run must not write to the standard output of its host.
const SAID: &str = "said-by-the-workflow";

/// One run, in a child process of this test, of a Nextflow workflow that prints and of a CWL
/// workflow without steps whose output object holds a string; the parent reads its stdout.
#[test]
fn keeps_stdout_free() {
    if let Ok(language) = std::env::var("UWE_EMBEDDED_LANGUAGE") {
        let root = tempfile::tempdir().unwrap();
        let print = std::env::var("UWE_EMBEDDED_PRINT").is_ok();
        let run = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(printing(root.path(), &language, print).run())
            .unwrap();
        assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
        return;
    }
    for language in ["nextflow", "cwl"] {
        for print in [false, true] {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", "embedding::keeps_stdout_free", "--nocapture"]);
            command.env("UWE_EMBEDDED_LANGUAGE", language);
            if print {
                command.env("UWE_EMBEDDED_PRINT", "1");
            }
            let output = command.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{language}: {stdout}\n{stderr}");
            assert_eq!(stdout.contains(SAID), print, "{language}: {stdout}");
        }
    }
}

/// A secret value of a run that its Nextflow workflow prints.
const PRINTED: &str = "sentinel-printed-secret";

/// One run, in a child process of this test, of a Nextflow workflow that prints a secret value
/// to a print sink: the sink gets the line with `[secret]`, and the process prints nothing.
#[test]
fn prints_to_sink() {
    if std::env::var_os("UWE_EMBEDDED_SINK").is_some() {
        let root = tempfile::tempdir().unwrap();
        let mut request = printing(root.path(), "nextflow", false);
        let target = &request.settings.target;
        std::fs::write(
            target,
            "workflow {\n  println \"token ${env('LAB_TOKEN')}\"\n  \
            log.info 'logged'\n  System.out.println('said')\n}\n",
        )
        .unwrap();
        let config = target.with_file_name("nextflow.config");
        let line = "System.out.println(\"config ${System.getenv('LAB_TOKEN')}\")\n";
        std::fs::write(config, line).unwrap();
        request
            .settings
            .secrets
            .insert("LAB_TOKEN", PRINTED)
            .unwrap();
        let printed = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let sink = printed.clone();
        request.settings.print_sink = Some(uwe::run::PrintSink::new(move |text: &str| {
            sink.lock().unwrap().push_str(text);
        }));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let run = runtime.block_on(request.run()).unwrap();
        assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
        let printed = printed.lock().unwrap();
        assert!(printed.contains("token [secret]\n"), "{printed}");
        assert!(printed.contains("config [secret]\n"), "{printed}");
        assert!(
            printed.contains("logged\n") && printed.contains("said\n"),
            "{printed}"
        );
        assert!(!printed.contains(PRINTED));
        return;
    }
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "embedding::prints_to_sink", "--nocapture"]);
    let output = command.env("UWE_EMBEDDED_SINK", "1").output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    for text in [&stdout, &stderr] {
        assert!(
            !text.contains(PRINTED) && !text.contains("token ") && !text.contains("config "),
            "{text}"
        );
    }
}

/// A TES server that answers every request with an empty list, enough for a run without tasks.
fn empty_server() -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().map_while(Result::ok) {
            let mut request = [0; 4096];
            let _ = stream.read(&mut request);
            let answer = r#"{"tasks":[]}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    address
}

/// A run that would print: a Nextflow workflow in the simulator, and a real CWL run on a TES
/// server that runs nothing, since the workflow has no step.
fn printing(root: &std::path::Path, language: &str, print: bool) -> RunRequest {
    let (file, text, inputs, executor) = match language {
        "nextflow" => (
            "main.nf",
            format!("workflow {{\n  println '{SAID}'\n  System.out.println('{SAID}')\n}}\n"),
            None,
            "simulator",
        ),
        _ => (
            "flow.cwl",
            "cwlVersion: v1.2\nclass: Workflow\ninputs:\n  said: string\noutputs:\n  out:\n    type: string\n    outputSource: said\nsteps: []\n".into(),
            Some(json!({"said": SAID})),
            "tes",
        ),
    };
    std::fs::write(root.join(file), text).unwrap();
    let mut settings = Settings::new(root.join(file));
    settings.executor = Some(executor.into());
    settings.database = Some(root.join("runs.sqlite"));
    settings.store = Some(root.join("store").to_string_lossy().into_owned());
    settings.output_dir = Some(root.join("outputs"));
    settings.cache = false;
    settings.cache_folder = Some(root.join("cache"));
    let mut setup = Setup::default();
    setup.executors.tes_server = Some(empty_server());
    settings.setup = Some(setup);
    settings.inputs = inputs;
    settings.print = print;
    let mut request = RunRequest::new(settings);
    request.policy = uwe::application::Policy::Relaxed;
    request
}

/// A pipeline whose process `MAKE` sits in a subworkflow and passes its file to `USE`; `SIDE`
/// depends on neither.
const STEPS: &str = r#"
process MAKE {
    output:
    path('made.txt')
    script:
    'echo made > made.txt'
}

process USE {
    input:
    path(made)
    output:
    path('used.txt')
    script:
    "cat ${made} > used.txt"
}

process SIDE {
    output:
    path('side.txt')
    script:
    'echo side > side.txt'
}

workflow PREPARE {
    main:
    MAKE()
    emit:
    made = MAKE.out
}

workflow {
    USE(PREPARE().made)
    SIDE()
}
"#;

#[tokio::test]
async fn reruns_uncached_steps() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("main.nf");
    std::fs::write(&target, STEPS).unwrap();
    let request = |steps: Vec<String>| {
        let mut request = RunRequest::new(Settings::new(&target));
        request.policy = uwe::application::Policy::Relaxed;
        request.settings.executor = Some("simulator".into());
        request.settings.database = Some(root.path().join("runs.sqlite"));
        request.settings.cache_folder = Some(cache_folder());
        request.settings.setup = Some(Setup::default());
        request.settings.resume = Some(Resume::Last);
        request.settings.no_cache_steps = steps;
        request
    };
    let never = || vec!["MAKE".to_owned()];
    let mut graphs = Vec::new();
    for steps in [never(), Vec::new(), never()] {
        let run = request(steps).run().await.unwrap();
        assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
        graphs.push(run.execution.graph);
    }
    let node = |graph: &workflow_graph::ExecutionGraph, step: &str| {
        let found = graph.nodes.iter().find(|node| node.task.step == step);
        found
            .cloned()
            .unwrap_or_else(|| panic!("no task of {step}"))
    };
    // The first run left no result of `MAKE` to resume, as with Nextflow's `cache false`.
    let made = node(&graphs[1], "PREPARE:MAKE");
    assert!(!made.reused);
    assert_eq!(made.task.reuse, workflow_graph::Reuse::Allowed);
    assert!(node(&graphs[1], "SIDE").reused);
    let graph = &graphs[2];
    let (made, used, side) = (
        node(graph, "PREPARE:MAKE"),
        node(graph, "USE"),
        node(graph, "SIDE"),
    );
    assert!(!made.reused, "the named step runs again");
    assert_eq!(made.task.reuse, workflow_graph::Reuse::Disabled);
    assert!(side.reused, "the other steps come from the earlier run");
    assert_eq!(side.task.reuse, workflow_graph::Reuse::Allowed);
    // The file of the step that ran again reaches the step after it.
    assert!(graph.edges.iter().any(|edge| edge.from == made.task.id
        && edge.to == used.task.id
        && matches!(edge.kind, workflow_graph::EdgeKind::File { .. })));
}

/// The callbacks of a compiled embedded Nextflow run start in the launch folder of the run
/// too: a `map` that writes a relative path writes there, never into the working directory
/// of the host. The run goes in a child process whose working directory is a temporary folder.
#[test]
fn confines_callback_writes() {
    if std::env::var_os("UWE_EMBEDDED_CALLBACK").is_none() {
        let folder = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "embedding::confines_callback_writes",
                "--nocapture",
            ])
            .env("UWE_EMBEDDED_CALLBACK", "1")
            .current_dir(folder.path())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&[output.stdout, output.stderr].concat()).into_owned();
        assert!(output.status.success(), "the child failed:\n{text}");
        assert!(text.contains("1 passed"), "the child ran no test:\n{text}");
        assert!(!folder.path().join("marker.txt").exists());
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let script =
        "workflow {\n  channel.of('a').map { file('marker.txt').text = it; it }.view()\n}\n";
    std::fs::write(root.path().join("main.nf"), script).unwrap();
    let mut settings = Settings::new(root.path().join("main.nf"));
    settings.executor = Some("simulator".into());
    settings.database = Some(root.path().join("runs.sqlite"));
    settings.cache = false;
    settings.cache_folder = Some(root.path().join("cache"));
    settings.setup = Some(Setup::default());
    let mut request = RunRequest::new(settings);
    request.policy = uwe::application::Policy::Relaxed;
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run = runtime.block_on(request.run()).unwrap();
    assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
    let launch = root.path().join("cache/scratch/launch").join(&run.id);
    assert_eq!(
        std::fs::read_to_string(launch.join("marker.txt")).unwrap(),
        "a"
    );
    assert!(!std::env::current_dir().unwrap().join("marker.txt").exists());
}

/// Two embedded Nextflow runs at the same time write the same relative path, each into a
/// launch folder of its own, never into the working directory of the host. The runs go in a
/// child process whose working directory is a temporary folder.
#[test]
fn launches_own_folder() {
    if std::env::var_os("UWE_EMBEDDED_LAUNCH").is_none() {
        let folder = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "embedding::launches_own_folder", "--nocapture"])
            .env("UWE_EMBEDDED_LAUNCH", "1")
            .current_dir(folder.path())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&[output.stdout, output.stderr].concat()).into_owned();
        assert!(output.status.success(), "the child failed:\n{text}");
        assert!(text.contains("1 passed"), "the child ran no test:\n{text}");
        assert!(!folder.path().join("marker.txt").exists());
        return;
    }
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("main.nf"),
        "workflow {\n  file('marker.txt').text = params.word\n}\n",
    )
    .unwrap();
    let request = |word: &str| {
        let mut settings = Settings::new(root.path().join("main.nf"));
        settings.executor = Some("simulator".into());
        settings.database = Some(root.path().join(format!("{word}.sqlite")));
        settings.cache = false;
        settings.cache_folder = Some(root.path().join("cache"));
        settings.setup = Some(Setup::default());
        settings.params.insert("word".into(), json!(word));
        let mut request = RunRequest::new(settings);
        request.policy = uwe::application::Policy::Relaxed;
        request
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (first, second) =
        runtime.block_on(async { tokio::join!(request("a").run(), request("b").run()) });
    for (run, word) in [(first.unwrap(), "a"), (second.unwrap(), "b")] {
        assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
        let marker = root
            .path()
            .join("cache/scratch/launch")
            .join(&run.id)
            .join("marker.txt");
        // A simulated run records what workflow code writes there and copies nothing.
        let database = root.path().join(format!("{word}.sqlite"));
        let database = run_database::Database::open(&database).unwrap();
        let delivered = database.deliveries(&run.id).unwrap();
        let targets: Vec<&str> = delivered.iter().map(|file| file.target.as_str()).collect();
        assert_eq!(targets, [marker.to_string_lossy()]);
    }
    assert!(!std::env::current_dir().unwrap().join("marker.txt").exists());
}

/// An embedded run with a cache folder writes nothing into the cache folder of the user,
/// which `XDG_CACHE_HOME` and `HOME` name, also not the journal of its JavaScript helper
/// container. The run goes in a child process with both set.
#[test]
fn keeps_user_cache() {
    if let Some(root) = std::env::var_os("UWE_EMBEDDED_CACHE") {
        let root = std::path::PathBuf::from(root);
        let target = root.join("tool.cwl");
        std::fs::write(
            &target,
            "cwlVersion: v1.2\nclass: CommandLineTool\nrequirements:\n  InlineJavascriptRequirement: {}\n\
             baseCommand: echo\ninputs:\n  count: int\narguments: [$(inputs.count + 1)]\noutputs: []\n",
        )
        .unwrap();
        let mut settings = Settings::new(target);
        settings.executor = Some("simulator".into());
        settings.database = Some(root.join("runs.sqlite"));
        settings.cache = false;
        settings.cache_folder = Some(root.join("cache"));
        settings.inputs = Some(json!({"count": 3}));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let run = runtime.block_on(RunRequest::new(settings).run()).unwrap();
        assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("user");
    std::fs::create_dir(&user).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "embedding::keeps_user_cache", "--nocapture"])
        .env("UWE_EMBEDDED_CACHE", root.path())
        // The helper image that `just test` builds, as the test binary makes none.
        .env(
            "UWE_CWL_JS_IMAGE",
            std::env::var("UWE_CWL_JS_IMAGE").unwrap_or("uwe-cwl-js:0.1.0".into()),
        )
        .env("XDG_CACHE_HOME", user.join(".cache"))
        .env("HOME", &user)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&[output.stdout, output.stderr].concat()).into_owned();
    assert!(output.status.success(), "the child failed:\n{text}");
    assert!(text.contains("1 passed"), "the child ran no test:\n{text}");
    let written: Vec<_> = walk(&user);
    assert!(
        written.is_empty(),
        "written into the user cache: {written:?}"
    );
}

/// The files below a folder.
fn walk(folder: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        match entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            true => files.extend(walk(&entry.path())),
            false => files.push(entry.path()),
        }
    }
    files
}

/// A chain as flowy runs it: a document of two native CWL blocks without graph outputs, the
/// first feeding the second. A real run on a TES server that runs nothing, as no block has a
/// step, delivers each block's output below the folder of its op, and records those files.
#[tokio::test]
async fn delivers_chain_blocks() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let pass = "cwlVersion: v1.2\nclass: Workflow\ninputs:\n  text: File\n\
                outputs:\n  out:\n    type: File\n    outputSource: text\nsteps: []\n";
    std::fs::write(root.join("pass.cwl"), pass).unwrap();
    std::fs::write(root.join("a.txt"), "chained\n").unwrap();
    let file = json!({"file": {}});
    let block = |path: &str| {
        json!({
            "path": path, "kind": {"native": {"source": path, "language": "cwl"}},
            "inputs": [{"name": "text", "type": file}],
            "outputs": [{"name": "out", "type": file}]
        })
    };
    let source = |id: &str| json!({"id": id, "language": "cwl", "location": root.join("pass.cwl")});
    let document = json!({
        "wir_version": "0.1",
        "sources": [source("first"), source("second")],
        "graphs": [{
            "name": "main",
            "inputs": [{"name": "first.text", "type": file}],
            "ops": [block("first"), block("second")],
            "edges": [
                {"from": {"port": "first.text"}, "to": {"op": "first", "port": "text"}},
                {"from": {"op": "first", "port": "out"}, "to": {"op": "second", "port": "text"}}
            ]
        }],
        "entry": "main"
    });
    std::fs::write(root.join("chain.wir.json"), document.to_string()).unwrap();
    let mut settings = Settings::new(root.join("chain.wir.json"));
    settings.language = Some(uwe::run::Language::Wir);
    settings.executor = Some("tes".into());
    settings.database = Some(root.join("runs.sqlite"));
    settings.store = Some(root.join("store").to_string_lossy().into_owned());
    settings.output_dir = Some(root.join("outputs"));
    settings.cache = false;
    settings.cache_folder = Some(root.join("cache"));
    let mut setup = Setup::default();
    setup.executors.tes_server = Some(empty_server());
    settings.setup = Some(setup);
    let text = json!({"class": "File", "location": root.join("a.txt")});
    settings.inputs = Some(json!({"first.text": text}));
    settings.print = false;
    let mut request = RunRequest::new(settings);
    request.policy = uwe::application::Policy::Relaxed;
    let run = request.run().await.unwrap();
    assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
    let outputs = root.join("outputs");
    for node in ["first", "second"] {
        let delivered = std::fs::read_to_string(outputs.join(node).join("a.txt"));
        assert_eq!(
            delivered.unwrap(),
            "chained\n",
            "a block delivers below its node"
        );
    }
    let database = run_database::Database::open(&root.join("runs.sqlite")).unwrap();
    let mut recorded: Vec<String> = (database.deliveries(&run.id).unwrap().into_iter())
        .map(|delivered| delivered.target)
        .collect();
    recorded.sort();
    let expected: Vec<String> = ["first/a.txt", "second/a.txt"]
        .iter()
        .map(|name| outputs.join(name).to_string_lossy().into_owned())
        .collect();
    assert_eq!(recorded, expected, "the run records the files that stay");
}

/// A backend of the host that ends each task well and keeps the names of its attempts.
struct HostBackend {
    scratch: std::path::PathBuf,
    jobs: std::sync::Mutex<Vec<String>>,
    /// The images it was asked to pin, and those its jobs ran.
    pins: std::sync::Mutex<Vec<String>>,
    images: std::sync::Mutex<Vec<String>>,
}

impl executor::Backend for HostBackend {
    async fn pin(&self, image: &str) -> Result<Option<String>, executor::ExecutorError> {
        self.pins.lock().unwrap().push(image.to_owned());
        Ok(Some(format!("{image}@sha256:{}", "a".repeat(64))))
    }

    async fn run(
        &self,
        job: executor::Job<'_>,
        _cancel: &executor::CancellationToken,
    ) -> Result<executor::Finished, executor::ExecutorError> {
        self.jobs.lock().unwrap().push(job.name.to_owned());
        let image = job.spec.image.as_ref().map(|image| image.reference.clone());
        self.images.lock().unwrap().extend(image);
        let finished = executor::Finished {
            exit_code: Some(0),
            files: Vec::new(),
            root: self.scratch.join(job.name),
            usage: None,
            address: None,
            receipts: Vec::new(),
        };
        std::fs::create_dir_all(finished.root.join("work"))?;
        std::fs::create_dir_all(finished.root.join("control"))?;
        std::fs::write(finished.stdout(), "3\n")?;
        std::fs::write(finished.root.join("control/exit"), "0\n")?;
        Ok(finished)
    }
}

#[tokio::test]
async fn runs_host_executor() {
    let root = tempfile::tempdir().unwrap();
    let backend = std::sync::Arc::new(HostBackend {
        scratch: root.path().join("host"),
        jobs: Default::default(),
        pins: Default::default(),
        images: Default::default(),
    });
    for _ in 0..2 {
        let mut request = request(root.path());
        request.settings.executor = None;
        request.settings.cache = true;
        request.settings.host_executor = Some(uwe::run::HostExecutor::new(backend.clone()));
        let run = request.run().await.unwrap();
        assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
        assert!(!run.execution.graph.is_simulated());
    }
    // The second run takes the result that the first one cached.
    assert_eq!(backend.jobs.lock().unwrap().len(), 1);
    let database = run_database::Database::open(&root.path().join("runs.sqlite")).unwrap();
    let runs = database.runs(10).unwrap();
    assert_eq!(runs.len(), 2);
    assert!(
        runs.iter()
            .all(|run| run.executor == "host" && !run.simulated)
    );

    let mut both = request(root.path());
    both.settings.host_executor = Some(uwe::run::HostExecutor::new(backend.clone()));
    let failure = both.run().await.err().unwrap();
    assert!(failure.message.contains("not both"), "{}", failure.message);
}

/// A backend of the host that says which variables and scripts its tasks get.
#[derive(Default)]
struct TellingBackend(std::sync::Mutex<Vec<String>>);

impl executor::Backend for TellingBackend {
    async fn pin(&self, _image: &str) -> Result<Option<String>, executor::ExecutorError> {
        Ok(None)
    }

    async fn run(
        &self,
        job: executor::Job<'_>,
        _cancel: &executor::CancellationToken,
    ) -> Result<executor::Finished, executor::ExecutorError> {
        let mut told = format!("{:?}", job.spec);
        for input in &job.staging.inputs {
            told.push_str(&std::fs::read_to_string(&input.source).unwrap_or_default());
        }
        self.0.lock().unwrap().push(told);
        Err(executor::ExecutorError::Unsupported("told".into()))
    }
}

/// Runs the pipeline `script` with a backend of the host that refuses every task, and gives the
/// error of the run and what the backend heard.
async fn told(root: &std::path::Path, script: &str, secrets: bool) -> (String, String) {
    std::fs::write(root.join("main.nf"), script).unwrap();
    let backend = std::sync::Arc::new(TellingBackend::default());
    let mut host = uwe::run::HostExecutor::new(backend.clone());
    if secrets {
        host = host.with_secrets();
    }
    let mut settings = Settings::new(root.join("main.nf"));
    settings.host_executor = Some(host);
    settings.database = Some(root.join("runs.sqlite"));
    settings.store = Some(root.join("store").to_string_lossy().into_owned());
    settings.cache_folder = Some(root.join("cache"));
    settings.print = false;
    let mut request = RunRequest::new(settings);
    request.policy = uwe::application::Policy::Relaxed;
    let failed = match request.run().await {
        Ok(run) => run.execution.error.map(|error| error.to_string()),
        Err(failure) => Some(failure.message),
    };
    let told = backend.0.lock().unwrap().join("\n");
    (failed.expect("no task succeeds"), told)
}

fn process(head: &str, body: &str) -> String {
    format!("process USE {{\n    container 'tool:1'\n{head}\n{body}\n}}\n\nworkflow {{ USE() }}\n")
}

/// The backend of a host gets the names of the secrets that a process asks for, when it says that
/// it sets them, and no script of the task reads a file of values.
#[tokio::test]
async fn names_process_secrets() {
    let root = tempfile::tempdir().unwrap();
    let named = process(
        "    secret 'TOKEN'\n    secret 'TOKEN'\n",
        "    script:\n    'test -n \"$TOKEN\"'",
    );
    let (failed, heard) = told(root.path(), &named, false).await;
    assert!(failed.contains("requires the local executor"), "{failed}");
    assert_eq!(heard, "");
    let (failed, heard) = told(root.path(), &named, true).await;
    assert!(heard.contains(uwe::run::SECRET_NAMES), "{failed}: {heard}");
    assert!(heard.contains("[\\\"TOKEN\\\"]"), "{heard}");
    // Without hooks nothing needs a script around the command, which may run in any shell.
    assert!(!heard.contains(".command.hooks"), "{heard}");
    assert!(!heard.contains("/run/uwe/secrets"), "{heard}");
    // The hook of a user stays as it is, whatever it holds.
    for head in ["", "    secret 'TOKEN'\n"] {
        let hook = format!("{head}    beforeScript 'source /run/uwe/secrets'\n");
        let hooked = process(&hook, "    script:\n    'true'");
        let (_, heard) = told(root.path(), &hooked, true).await;
        assert_eq!(
            heard.matches("source /run/uwe/secrets").count(),
            1,
            "{heard}"
        );
    }
}

/// A secret does not reach an `exec:` section, and the output of its task is kept back, so a
/// process that needs either is refused before it does anything.
#[tokio::test]
async fn refuses_lost_secrets() {
    let root = tempfile::tempdir().unwrap();
    let made = root.path().join("made.txt");
    let body = format!(
        "    exec:\n    new File('{}').text = 'made'",
        made.display()
    );
    let (failed, heard) = told(root.path(), &process("    secret 'TOKEN'\n", &body), true).await;
    assert!(failed.contains("`exec:` section"), "{failed}");
    assert!(!made.exists() && heard.is_empty(), "{heard}");
    let head = "    secret 'TOKEN'\n\n    output:\n    stdout\n";
    let printing = process(head, "    script:\n    'echo done'");
    let (failed, heard) = told(root.path(), &printing, true).await;
    assert!(failed.contains("write it to a file"), "{failed}");
    assert!(heard.is_empty(), "{heard}");
    let head = "    secret 'TOKEN'\n\n    output:\n    env 'TOKEN'\n";
    let showing = process(head, "    script:\n    'echo done'");
    let (failed, heard) = told(root.path(), &showing, true).await;
    assert!(failed.contains("would show its value"), "{failed}");
    assert!(heard.is_empty(), "{heard}");
}

/// Only the `secret` directives of a process give it secrets, no variable with their list.
#[tokio::test]
async fn ignores_forged_names() {
    let root = tempfile::tempdir().unwrap();
    let config = "env { UWE_SECRET_NAMES = '[\"OTHER\"]' }\n";
    std::fs::write(root.path().join("nextflow.config"), config).unwrap();
    let option = "    containerOptions '-e UWE_SECRET_NAMES=OTHER'\n";
    for (head, listed) in [
        ("", None),
        (option, None),
        ("    secret 'TOKEN'\n", Some("[\\\"TOKEN\\\"]")),
    ] {
        let (_, heard) = told(root.path(), &process(head, "    script:\n    'true'"), true).await;
        assert!(
            !heard.is_empty() && !heard.contains("OTHER"),
            "{head}: {heard}"
        );
        let named = heard.contains(uwe::run::SECRET_NAMES);
        assert_eq!(named, listed.is_some(), "{head}: {heard}");
        assert!(heard.contains(listed.unwrap_or_default()), "{heard}");
    }
}

/// A run takes the digests that the host pins images to; it resolves the other images itself
/// and records how each one ran, as a repeat reads it.
#[tokio::test]
async fn uses_pinned_images() {
    let root = tempfile::tempdir().unwrap();
    let backend = std::sync::Arc::new(HostBackend {
        scratch: root.path().join("host"),
        jobs: Default::default(),
        pins: Default::default(),
        images: Default::default(),
    });
    let given = format!("tool@sha256:{}", "b".repeat(64));
    let resolved = format!("tool:1@sha256:{}", "a".repeat(64));
    let pins = [
        std::collections::HashMap::from([("tool:1".to_owned(), given.clone())]),
        std::collections::HashMap::new(),
    ];
    let database = run_database::Database::open(&root.path().join("runs.sqlite")).unwrap();
    for (pins, ran) in pins.into_iter().zip([&given, &resolved]) {
        let mut request = request(root.path());
        request.settings.executor = None;
        request.settings.default_image = Some("tool:1".into());
        request.settings.host_executor = Some(uwe::run::HostExecutor::new(backend.clone()));
        request.settings.pinned_images = pins;
        let run = request.run().await.unwrap();
        assert!(run.execution.error.is_none(), "{:?}", run.execution.error);
        let recorded = database.images(&run.id).unwrap();
        let recorded: Vec<(&str, &str)> = (recorded.iter())
            .map(|image| (image.named.as_str(), image.ran.as_str()))
            .collect();
        assert_eq!(recorded, [("tool:1", ran.as_str())]);
    }
    assert_eq!(*backend.images.lock().unwrap(), [given, resolved]);
    assert_eq!(
        *backend.pins.lock().unwrap(),
        ["tool:1"],
        "only the image without a pin"
    );
}
